//! Interpreter discovery + validation, uv-style: build an ordered candidate
//! list, probe each (confirm it runs and imports the worker shim), commit to
//! the first that passes. Positive probes are cached on disk keyed by mtime.

mod cache;
mod candidates;
mod probe;
mod request;

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use anyhow::{bail, Result};

/// Lock a best-effort cache mutex, recovering from poisoning instead of
/// panicking. These mutexes guard only in-memory cache maps; if a thread
/// panicked while holding one, the map may be stale but is never unsafe, and
/// the discovery caches must never turn a poisoned lock into a run-killing
/// panic (the "never fail the run on cache IO" contract).
pub(super) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

use candidates::{discovery_candidates, python_version_arg, venv_candidates, venv_python};
use probe::{cached_probe, Probe};
pub(crate) use request::split_matrix;
use request::{matches, parse_pyarg, PyArg, Request};

/// Minimum interpreter we'll run workers on: the vendored pytest core and
/// the worker need 3.10 (`requires-python` in pyproject.toml). A 3.9 that got
/// past discovery would fail later with an obscure ImportError.
const MIN_VERSION: (u8, u8) = (3, 10);

/// Resolve the interpreter to run workers with. `scope` anchors the upward
/// `.venv` / `.python-version` walk. An explicit `--python` is authoritative:
/// still probed, but never silently replaced by a different interpreter.
/// Non-fatal discovery notes (a skipped venv, an overridden pin) go to stderr.
pub fn resolve(scope: &Path, explicit: Option<&str>) -> Result<PathBuf> {
    let resolved = resolve_policy(scope, explicit)?;
    for w in &resolved.warnings {
        eprintln!("rstest: warning: {w}");
    }
    Ok(resolved.executable)
}

/// The project virtualenv the run did NOT use: the nearest `.venv` found
/// walking up from `scope` (as discovery does) when `used` is some other
/// interpreter, e.g. pre-commit's or tox's `$VIRTUAL_ENV` won discovery.
/// Returns the venv directory and whether `used` came from `$VIRTUAL_ENV`.
/// Venv roots are compared, not interpreter files: two venvs' `bin/python`
/// usually resolve to the same base interpreter through symlinks.
pub fn skipped_project_venv(scope: &Path, used: &Path) -> Option<(PathBuf, bool)> {
    let root_of = |python: &Path| {
        let root = python.parent()?.parent()?;
        Some(root.canonicalize().unwrap_or_else(|_| root.to_path_buf()))
    };
    let used_root = root_of(used);
    let from_virtual_env = std::env::var_os("VIRTUAL_ENV")
        .and_then(|v| venv_python(Path::new(&v)))
        .is_some_and(|p| p == used);
    for dir in scope.ancestors() {
        let venv = dir.join(".venv");
        if let Some(p) = venv_python(&venv) {
            if root_of(&p) != used_root {
                return Some((venv, from_virtual_env));
            }
            return None;
        }
        if dir.join(".git").exists() {
            break;
        }
    }
    None
}

/// Resolve every entry of a `--python` list ([`split_matrix`]) up front, each
/// as an explicit `--python` would be. Returns `(label, executable)` per
/// entry, in order (labels from [`matrix_labels`]). Any entry that fails
/// aborts the whole list: a matrix that silently loses a cell is a CI hole.
pub fn resolve_matrix(scope: &Path, entries: &[String]) -> Result<Vec<(String, PathBuf)>> {
    let mut probes = Vec::new();
    for e in entries {
        let r = resolve_single(scope, Some(e)).map_err(|err| {
            anyhow::anyhow!(
                "--python entry '{e}': {err}\n\nEach entry needs an interpreter with rstest \
                 and the project's dependencies installed, e.g.:\n    \
                 uv venv -p {e} .venv-{e} && uv pip install --python .venv-{e} -e . rstest\n\
                 then pass that venv's path in the list."
            )
        })?;
        for w in &r.warnings {
            eprintln!("rstest: warning: {w}");
        }
        probes.push(r.probe);
    }
    let labels = matrix_labels(&probes)?;
    Ok(labels
        .into_iter()
        .zip(probes)
        .map(|(l, p)| (l, p.executable))
        .collect())
}

/// One label per matrix interpreter: `py3.12`, `py3.13t`, `pypy3.10`; a clash
/// (two venvs on one version) gets `-2`, `-3`. Two entries naming the same
/// executable are an error: they would run the same cell twice.
fn matrix_labels(probes: &[Probe]) -> Result<Vec<String>> {
    let mut labels: Vec<String> = Vec::new();
    for (i, p) in probes.iter().enumerate() {
        if let Some(j) = probes[..i]
            .iter()
            .position(|q| q.executable == p.executable)
        {
            bail!(
                "--python entries {} and {} both resolve to {}",
                j + 1,
                i + 1,
                p.executable.display()
            );
        }
        let imp = if p.implementation.eq_ignore_ascii_case("cpython") {
            "py"
        } else {
            &p.implementation
        };
        let t = if p.freethreaded { "t" } else { "" };
        let base = format!("{imp}{}.{}{t}", p.version.0, p.version.1);
        let mut label = base.clone();
        let mut n = 2;
        while labels.contains(&label) {
            label = format!("{base}-{n}");
            n += 1;
        }
        labels.push(label);
    }
    Ok(labels)
}

fn resolve_policy(scope: &Path, explicit: Option<&str>) -> Result<Resolved> {
    if explicit.and_then(split_matrix).is_some() {
        bail!(
            "a --python list ({}) only applies to a test run; pass one interpreter",
            explicit.unwrap_or_default()
        );
    }
    resolve_single(scope, explicit)
}

fn resolve_single(scope: &Path, explicit: Option<&str>) -> Result<Resolved> {
    // Explicit --python: its version request filters the pool with no fallback
    // to a mismatching interpreter, and the user's choice is never second-guessed
    // by the venv guard below.
    if let Some(s) = explicit {
        return match parse_pyarg(s) {
            PyArg::Path(p) => resolve_with(
                &[interpreter_path(p)],
                &Policy::explicit(None),
                cached_probe,
            ),
            PyArg::Request(r) => resolve_with(
                &discovery_candidates(scope),
                &Policy::explicit(Some(&r)),
                cached_probe,
            ),
        };
    }
    let venvs = venv_candidates(scope);
    match python_version_arg(scope) {
        // Concrete path in `.python-version`: the one candidate, authoritative.
        Some((PyArg::Path(p), file)) => resolve_with(
            &[interpreter_path(p)],
            &Policy {
                origin: Origin::PinFile(&file),
                ..Policy::explicit(None)
            },
            cached_probe,
        ),
        // A version in `.python-version` is a *soft* pin: it filters system
        // interpreters, but a usable virtualenv (active `$VIRTUAL_ENV` or the
        // project's `.venv`) wins over it. The venv holds the project's deps,
        // and a stale pin (the venv was rebuilt on a newer Python, the file
        // wasn't touched) must not reject the environment the project uses.
        Some((PyArg::Request(r), file)) => resolve_with(
            &discovery_candidates(scope),
            &Policy {
                request: Some(&r),
                venvs: &venvs,
                soft_pin: true,
                guard_venv: true,
                origin: Origin::PinFile(&file),
            },
            cached_probe,
        ),
        // Nothing requested: first usable interpreter in discovery order.
        None => resolve_with(
            &discovery_candidates(scope),
            &Policy {
                venvs: &venvs,
                guard_venv: true,
                origin: Origin::Discovery,
                ..Policy::explicit(None)
            },
            cached_probe,
        ),
    }
}

/// A `--python` / `.python-version` path naming a virtualenv directory (as uv
/// accepts, e.g. `--python .venv`) means that venv's interpreter.
fn interpreter_path(p: PathBuf) -> PathBuf {
    if p.is_dir() {
        venv_python(&p).unwrap_or(p)
    } else {
        p
    }
}

/// Where the interpreter request came from; shapes the error text.
#[derive(Clone, Copy)]
enum Origin<'a> {
    /// `--python` on the command line.
    Explicit,
    /// A `.python-version` file (the path, so errors can name it).
    PinFile(&'a Path),
    /// Plain discovery, nothing requested.
    Discovery,
}

/// How [`resolve_with`] treats the candidate list.
struct Policy<'a> {
    request: Option<&'a Request>,
    /// The candidates that are virtualenv interpreters (`$VIRTUAL_ENV`, an
    /// up-tree `.venv`).
    venvs: &'a [PathBuf],
    /// `request` is a soft `.python-version` pin: venv candidates are exempt.
    soft_pin: bool,
    /// Refuse to fall past a venv that lacks rstest to a non-venv interpreter
    /// (see [`resolve_with`]). Off for an explicit `--python`.
    guard_venv: bool,
    origin: Origin<'a>,
}

impl<'a> Policy<'a> {
    fn explicit(request: Option<&'a Request>) -> Self {
        Policy {
            request,
            venvs: &[],
            soft_pin: false,
            guard_venv: false,
            origin: Origin::Explicit,
        }
    }
}

/// The chosen interpreter plus stderr notes about how it was chosen.
#[derive(Debug)]
struct Resolved {
    executable: PathBuf,
    probe: Probe,
    warnings: Vec<String>,
}

/// Walk the candidate list, probing each; return the first usable interpreter's
/// canonical executable that also satisfies the request when one is given (uv's
/// "first-compatible among system interpreters"). `probe_fn` is injected for tests.
///
/// The venv guard (E1): when a virtualenv candidate runs but can't import the
/// worker shim (rstest was never installed into it) and the next usable
/// interpreter is *not* a venv (a PATH or uv-managed Python), stop with an error
/// naming the venv instead of falling through. The project's dependencies live
/// in that venv, so the fall-through run would fail every test that imports
/// them with a bare `ModuleNotFoundError` that never mentions the venv. The
/// cost is the rare user who deliberately runs a global rstest against a
/// project whose `.venv` doesn't need it; the error tells them to pass
/// `--python` for that, which is one flag. Falling from one venv to another
/// (an unrelated `$VIRTUAL_ENV` without rstest, then the project's `.venv`) is
/// allowed with a warning, since the second venv is where the deps live.
fn resolve_with<F>(candidates: &[PathBuf], policy: &Policy, mut probe_fn: F) -> Result<Resolved>
where
    F: FnMut(&Path) -> Option<Probe>,
{
    let mut rejected: Vec<String> = Vec::new();
    // Venv candidates skipped so far, with the reason, and the first one that
    // was skipped only for lacking rstest (the guard's trigger).
    let mut skipped_venvs: Vec<(PathBuf, String)> = Vec::new();
    let mut shimless_venv: Option<&PathBuf> = None;
    for cand in candidates {
        let is_venv = policy.venvs.contains(cand);
        let reason = match probe_fn(cand) {
            None => unrunnable_reason(cand).to_string(),
            Some(p) if (p.version.0, p.version.1) < MIN_VERSION => format!(
                "Python {}.{}.{} is older than the required {}.{}",
                p.version.0, p.version.1, p.version.2, MIN_VERSION.0, MIN_VERSION.1,
            ),
            Some(p) if !p.worker_importable => {
                if is_venv && shimless_venv.is_none() {
                    shimless_venv = Some(cand);
                }
                "cannot import the rstest worker shim (is rstest installed in it?)".to_string()
            }
            Some(p) => match policy.request {
                Some(r) if !matches(&p, r) && !(policy.soft_pin && is_venv) => format!(
                    "Python {}.{}.{} ({}) does not satisfy '{}'",
                    p.version.0, p.version.1, p.version.2, p.implementation, r,
                ),
                _ => return accept(cand, p, is_venv, policy, shimless_venv, skipped_venvs),
            },
        };
        if is_venv {
            skipped_venvs.push((cand.clone(), reason.clone()));
        }
        rejected.push(format!("  {}: {reason}", cand.display()));
    }
    let (hint, trailer) = match (policy.origin, policy.request) {
        (Origin::PinFile(f), Some(r)) => (
            format!(
                "No interpreter satisfied '{r}' (pinned by {}). Tried:",
                f.display()
            ),
            format!(
                "\n\nUpdate or remove {}, or pass --python PATH-OR-VERSION.",
                f.display()
            ),
        ),
        (Origin::PinFile(f), None) => (
            format!(
                "no usable Python interpreter at the path named in {}:",
                f.display()
            ),
            format!(
                "\n\nUpdate or remove {}, or pass --python PATH-OR-VERSION.",
                f.display()
            ),
        ),
        // The user already passed --python: don't tell them to pass it.
        (Origin::Explicit, Some(r)) => (
            format!("No interpreter satisfied '{r}'. Tried:"),
            String::new(),
        ),
        (Origin::Explicit, None) => (
            "no usable Python interpreter at the --python path:".to_string(),
            String::new(),
        ),
        (Origin::Discovery, _) => (
            "no usable Python interpreter found. Tried:".to_string(),
            "\n\nPass one explicitly with --python PATH-OR-VERSION.".to_string(),
        ),
    };
    bail!("{hint}\n{}{trailer}", rejected.join("\n"));
}

/// Commit to a usable candidate, or refuse per the venv guard.
fn accept(
    cand: &Path,
    p: Probe,
    is_venv: bool,
    policy: &Policy,
    shimless_venv: Option<&PathBuf>,
    skipped_venvs: Vec<(PathBuf, String)>,
) -> Result<Resolved> {
    if let (true, false, Some(venv)) = (policy.guard_venv, is_venv, shimless_venv) {
        let py = venv.display();
        bail!(
            "found {py} but rstest is not installed in it (it cannot import the rstest worker \
             shim).\nThat environment holds your project's dependencies, so rstest will not \
             silently run your tests with {} instead.\n\nInstall rstest into it:\n    \
             uv pip install --python {py} rstest\n    \
             {py} -m pip install rstest\n\nTo use a different interpreter on purpose, pass \
             --python (e.g. --python {}).",
            p.executable.display(),
            p.executable.display(),
        );
    }
    let mut warnings: Vec<String> = skipped_venvs
        .iter()
        .map(|(v, why)| {
            format!(
                "skipped {}: {why}; using {}",
                v.display(),
                p.executable.display()
            )
        })
        .collect();
    if let (true, Some(r), Origin::PinFile(f)) =
        (is_venv && policy.soft_pin, policy.request, policy.origin)
    {
        if !matches(&p, r) {
            warnings.push(format!(
                "{} pins '{r}' but {} is Python {}.{}.{}; using the virtualenv \
                 (update the pin, or pass --python {r} to enforce it)",
                f.display(),
                cand.display(),
                p.version.0,
                p.version.1,
                p.version.2,
            ));
        }
    }
    Ok(Resolved {
        executable: p.executable.clone(),
        probe: p,
        warnings,
    })
}

/// Why a candidate the probe couldn't run was rejected: missing vs present
/// but not a working Python.
fn unrunnable_reason(cand: &Path) -> &'static str {
    if cand.is_dir() {
        return "a directory with no bin/python or Scripts/python.exe in it";
    }
    let bare_name = cand.components().count() == 1 && !cand.exists();
    if bare_name {
        if on_path(cand) {
            "not runnable as a Python interpreter"
        } else {
            "not found on PATH"
        }
    } else if !cand.exists() {
        "no such file"
    } else {
        "not runnable as a Python interpreter"
    }
}

/// Whether a bare command name resolves to a file on PATH.
fn on_path(name: &Path) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        let p = dir.join(name);
        p.is_file() || (cfg!(windows) && dir.join(format!("{}.exe", name.display())).is_file())
    })
}

#[cfg(test)]
mod tests;
