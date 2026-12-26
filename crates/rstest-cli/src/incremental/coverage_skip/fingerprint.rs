//! What the skip decision reads before a run ([`config_state`]): the config
//! fingerprint, the unmeasured test-named files, and the tracked docs and repo
//! files, each content-hashed through git when it can be.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::ConfigState;
use crate::incremental::cov_scope::CovScope;
use crate::select::current_sha256;

/// Config files whose change invalidates the whole skip decision: markers,
/// addopts, and coverage config aren't reflected in per-test coverage, so a
/// change to any of them disables skipping for that run.
/// The pytest 9 names are appended (not merged into probe order) so an existing
/// project's fingerprint is unchanged by their addition.
const CONFIG_FILES: [&str; 8] = [
    "pyproject.toml",
    "pytest.ini",
    "setup.cfg",
    "tox.ini",
    ".coveragerc",
    "pytest.toml",
    ".pytest.toml",
    ".pytest.ini",
];

/// Directories never worth descending into when hunting for `conftest.py`:
/// virtualenvs, VCS, caches. Keeps the walk bounded on real projects.
const PRUNE_DIRS: [&str; 7] = [
    ".git",
    ".venv",
    "venv",
    "node_modules",
    "__pycache__",
    ".rstest_cache",
    ".tox",
];

/// Documentation and repository metadata: the tracked non-Python files that
/// are rarely test inputs, and that most commits touch (a changelog entry, a
/// CI workflow). Lockfiles and requirements stay out: they are dependencies.
fn is_docs_or_meta(rel: &str) -> bool {
    let p = Path::new(rel);
    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let first = p
        .components()
        .next()
        .and_then(|c| c.as_os_str().to_str())
        .unwrap_or("");
    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
    if name.starts_with("requirements") {
        return false;
    }
    matches!(first, ".github" | ".gitlab" | ".circleci")
        || matches!(
            name,
            ".pre-commit-config.yaml"
                | ".readthedocs.yaml"
                | ".readthedocs.yml"
                | "codecov.yml"
                | ".codecov.yml"
                | ".gitignore"
                | ".gitattributes"
                | ".git-blame-ignore-revs"
                | ".mailmap"
        )
        || matches!(ext, "md" | "rst" | "txt" | "adoc")
        || matches!(
            first,
            "docs" | "doc" | "changelog.d" | "changes" | "newsfragments"
        ) && p.components().count() > 1
}

/// Hash the current content of the project's config files (order-stable), so a
/// change to any of them can bust the skip decision. `conftest.py` files are
/// folded in the same way: they carry fixtures/hooks/addopts that change test
/// behavior but frequently live OUTSIDE the coverage scope (e.g. `--cov=<pkg>`
/// with `tests/conftest.py`), so per-file coverage hashing can't see a conftest
/// edit. Folding every conftest under `scope` here means adding, editing, or
/// removing one busts skipping wholesale — the same guard the config files get.
/// When coverage measures only part of the tree ([`CovScope::is_partial`]),
/// every unmeasured non-test first-party `.py` is folded too (module note), and
/// the unmeasured test-named ones are returned in [`ConfigState::test_named`].
pub fn config_state(scope: &Path, cov: &CovScope) -> ConfigState {
    let started = Some(std::time::SystemTime::now());
    let mut h = Sha256::new();
    for name in CONFIG_FILES {
        if let Some(sha) = current_sha256(&scope.join(name)) {
            h.update(name.as_bytes());
            h.update(sha.as_bytes());
        }
    }
    // The walk decides WHICH files count (the same set with or without git);
    // git, when available, only makes hashing them cheap (see the module note).
    let walk_cov = cov.is_partial().then_some(cov);
    let mut walk = FingerprintInputs::default();
    collect_fingerprint_inputs(scope, scope, walk_cov, &mut walk);
    walk.conftests.sort();
    for path in &walk.conftests {
        if let Some(sha) = current_sha256(path) {
            let rel = path.strip_prefix(scope).unwrap_or(path);
            h.update(rel.to_string_lossy().as_bytes());
            h.update(sha.as_bytes());
        }
    }
    let ids = content_ids(scope, &walk.unmeasured, &walk.linked);
    // Unmeasured source folds (editing one busts skipping); unmeasured test-named
    // files are returned separately (see ConfigState::test_named).
    let mut test_named = HashMap::new();
    let mut folded: Vec<(String, String)> = Vec::new();
    for (rel, id) in ids {
        let name = Path::new(&rel)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if is_test_file(&name) {
            test_named.insert(rel, id);
        } else {
            folded.push((rel, id));
        }
    }
    folded.sort();
    for (rel, id) in &folded {
        h.update(b"py:");
        h.update(rel.as_bytes());
        h.update(id.as_bytes());
    }
    // Docs and repo files are checked one by one instead (ConfigState::meta).
    // A symlink is resolved in the worker's record, so its own path never
    // shows up as read: it always folds.
    let mut meta = HashMap::new();
    for (rel, id, linked) in tracked_data_ids(scope) {
        if !linked && is_docs_or_meta(&rel) {
            meta.insert(rel, id);
            continue;
        }
        h.update(b"data:");
        h.update(rel.as_bytes());
        h.update(id.as_bytes());
    }
    ConfigState {
        meta,
        fp: crate::incremental::hex_encode(&h.finalize()),
        test_named,
        index_cov_args: None,
        index_cov_cwd: None,
        started,
    }
}

/// `(relpath, content id)` of every git-tracked non-Python file under `scope`,
/// sorted. Coverage never measures a data file (a JSON fixture, a template, a
/// golden output), so a test that reads one would stay cached after it changed;
/// folding them into the fingerprint makes such an edit bust skipping
/// wholesale. Tracked files only: untracked and ignored files are where test
/// and report outputs land, and folding those would bust every run. Cheap: a
/// clean tracked file reuses its index blob id ([`git_blob_ids`]). Empty outside
/// a git checkout (the documented gap) or on any git failure.
fn tracked_data_ids(scope: &Path) -> Vec<(String, String, bool)> {
    let Some(out) = git_in(scope, &["ls-files", "-z"], None) else {
        return Vec::new();
    };
    let Some(recs) = nul_records(&out) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut linked: HashSet<PathBuf> = HashSet::new();
    for rel in recs {
        let p = Path::new(rel);
        if p.extension().is_some_and(|e| e == "py") || !is_data_input(p) {
            continue;
        }
        let abs = scope.join(p);
        // Deleted (drops out of the fold, which moves it), or a submodule dir.
        if !abs.is_file() {
            continue;
        }
        if std::fs::symlink_metadata(&abs).is_ok_and(|m| m.file_type().is_symlink()) {
            linked.insert(abs.clone());
        }
        paths.push(abs);
    }
    let mut ids: Vec<(String, String, bool)> = content_ids(scope, &paths, &linked)
        .into_iter()
        .map(|(rel, id)| {
            let is_link = linked.contains(&scope.join(&rel));
            (rel, id, is_link)
        })
        .collect();
    ids.sort();
    ids
}

/// Whether a tracked non-Python path can be a test input: runner artifacts
/// (coverage data, caches) churn every run and are never read by a test.
fn is_data_input(rel: &Path) -> bool {
    !rel.components().any(|c| {
        matches!(
            c.as_os_str().to_str().unwrap_or(""),
            ".pytest_cache" | ".rstest_cache" | "__pycache__" | "htmlcov"
        )
    }) && !rel
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with(".coverage") || n == "coverage.xml" || n.ends_with(".pyc"))
}

/// Just the fingerprint of [`config_state`].
#[cfg(test)]
fn config_fingerprint(scope: &Path, cov: &CovScope) -> String {
    config_state(scope, cov).fp
}

/// Run `git -C <scope> <args>` (optionally feeding `stdin`), returning stdout on
/// success. `None` on any failure — not a repo, no git — so the caller falls
/// back to the tree walk. Stdin is written from its own thread while stdout
/// drains here: writing it all first would deadlock once both pipes fill.
fn git_in(scope: &Path, args: &[&str], stdin: Option<Vec<u8>>) -> Option<Vec<u8>> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new("git")
        .arg("-C")
        .arg(scope)
        .args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let writer = match stdin {
        Some(bytes) => {
            let mut pipe = child.stdin.take()?;
            Some(std::thread::spawn(move || pipe.write_all(&bytes).is_ok()))
        }
        None => None,
    };
    let out = child.wait_with_output().ok()?;
    let wrote = writer.is_none_or(|w| w.join().unwrap_or(false));
    (wrote && out.status.success()).then_some(out.stdout)
}

/// NUL-separated git output as UTF-8 records (a non-UTF-8 path fails the whole
/// git path: `None`, walk fallback).
fn nul_records(bytes: &[u8]) -> Option<Vec<&str>> {
    bytes
        .split(|b| *b == 0)
        .filter(|r| !r.is_empty())
        .map(|r| std::str::from_utf8(r).ok())
        .collect()
}

/// `(relpath, content id)` for each walked file. Git blob ids when git can
/// supply them all ([`git_blob_ids`]); otherwise SHA-256 of the content, with a
/// `sha256:` prefix so the two id kinds never collide. An unreadable file is
/// dropped (its removal from the fold still moves the fingerprint).
///
/// Paths in `linked` (a symlink, or reached through a symlinked directory) are
/// always SHA-256 hashed through the link: git's id for a tracked symlink is a
/// hash of the link TEXT, so editing its target would never move it, and
/// `hash-object` refuses paths beyond a symlink.
fn content_ids(
    scope: &Path,
    paths: &[PathBuf],
    linked: &HashSet<PathBuf>,
) -> Vec<(String, String)> {
    let rel_of = |p: &Path| {
        p.strip_prefix(scope)
            .unwrap_or(p)
            .to_string_lossy()
            .replace('\\', "/")
    };
    let sha = |p: &PathBuf| Some((rel_of(p), format!("sha256:{}", current_sha256(p)?)));
    let (via_link, plain): (Vec<PathBuf>, Vec<PathBuf>) =
        paths.iter().cloned().partition(|p| linked.contains(p));
    let mut ids: Vec<(String, String)> = via_link.iter().filter_map(sha).collect();
    match (!plain.is_empty())
        .then(|| git_blob_ids(scope, &plain))
        .flatten()
    {
        Some(git) => ids.extend(plain.iter().map(|p| rel_of(p)).zip(git)),
        None => ids.extend(plain.iter().filter_map(sha)),
    }
    ids
}

/// Git blob ids for `paths` (absolute, under `scope`), in order. A tracked file
/// unmodified since the index was written reuses its index blob id (no read);
/// every other file — modified, untracked, ignored, in a submodule or nested
/// repo — goes through `git hash-object`, which yields the id it would have
/// once staged, so staging alone never moves the fingerprint. Absolute paths
/// throughout: `ls-files` reports paths relative to `-C`, but `hash-object
/// --stdin-paths` resolves them from the repo root. `None` (SHA-256 fallback)
/// outside a git checkout or on any git failure.
fn git_blob_ids(scope: &Path, paths: &[PathBuf]) -> Option<Vec<String>> {
    let staged = git_in(scope, &["ls-files", "-z", "-s"], None)?;
    let modified = git_in(scope, &["ls-files", "-z", "-m"], None)?;
    let modified: HashSet<&str> = nul_records(&modified)?.into_iter().collect();
    // `-s` records are `<mode> <blob> <stage>\t<path>`.
    let mut clean: HashMap<PathBuf, &str> = HashMap::new();
    for rec in nul_records(&staged)? {
        let (meta, rel) = rec.split_once('\t')?;
        if !modified.contains(rel) {
            clean.insert(scope.join(rel), meta.split(' ').nth(1)?);
        }
    }
    let to_hash: Vec<&Path> = paths
        .iter()
        .filter(|p| !clean.contains_key(*p))
        .map(PathBuf::as_path)
        .collect();
    let mut hashed: HashMap<&Path, String> = HashMap::new();
    if !to_hash.is_empty() {
        let lines: Vec<String> = to_hash
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        // `--stdin-paths` is newline-delimited: a path holding one can't be fed.
        if lines.iter().any(|l| l.contains('\n')) {
            return None;
        }
        let input = lines.join("\n") + "\n";
        let out = git_in(
            scope,
            &["hash-object", "--stdin-paths"],
            Some(input.into_bytes()),
        )?;
        let out = String::from_utf8(out).ok()?;
        let ids: Vec<&str> = out.lines().collect();
        if ids.len() != to_hash.len() {
            return None;
        }
        hashed = to_hash
            .into_iter()
            .zip(ids.into_iter().map(String::from))
            .collect();
    }
    paths
        .iter()
        .map(|p| match clean.get(p) {
            Some(blob) => Some((*blob).to_string()),
            None => hashed.get(p.as_path()).cloned(),
        })
        .collect()
}

/// The two path sets [`config_state`] gathers in one tree walk.
#[derive(Default)]
struct FingerprintInputs {
    /// Every `conftest.py` under `scope` (folded regardless of coverage).
    conftests: Vec<PathBuf>,
    /// Unmeasured first-party `.py` (test-named included; the caller splits
    /// them); empty unless the walk was given a partial [`CovScope`].
    unmeasured: Vec<PathBuf>,
    /// The subset of `unmeasured` that is a symlink or lies under a symlinked
    /// directory (hashed through the link: see [`content_ids`]).
    linked: HashSet<PathBuf>,
    /// Canonical targets of the symlinked directories already walked (loop
    /// and duplicate guard).
    visited_links: HashSet<PathBuf>,
}

/// Whether `name` is a test file by pytest/unittest convention (`test_*.py` /
/// `*_test.py`).
fn is_test_file(name: &str) -> bool {
    name.starts_with("test_") || name.ends_with("_test.py")
}

/// One recursive pass over `scope` populating [`FingerprintInputs`]: collects
/// every `conftest.py`, and — when `cov` is `Some` (partial coverage) — every
/// unmeasured first-party `.py`. Prunes VCS / cache / virtualenv directories:
/// dot-dirs, [`PRUNE_DIRS`], and any directory holding a `pyvenv.cfg` (a venv of
/// ANY name — its site-packages is third-party, not first-party). Descends into
/// measured dirs too, since they may hold conftests; their `.py` are filtered
/// out per-file. Follows symlinked directories (a first-party package linked in
/// from elsewhere in a monorepo is still importable), each target once, and
/// never into its own ancestor.
fn collect_fingerprint_inputs(
    scope: &Path,
    dir: &Path,
    cov: Option<&CovScope>,
    out: &mut FingerprintInputs,
) {
    walk_dir(scope, dir, cov, false, out);
}

/// [`collect_fingerprint_inputs`]'s recursion; `via_link` = `dir` was reached
/// through a symlinked directory.
fn walk_dir(
    scope: &Path,
    dir: &Path,
    cov: Option<&CovScope>,
    via_link: bool,
    out: &mut FingerprintInputs,
) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let path = entry.path();
        // Resolve a symlink to what it points at (a dangling one is skipped).
        let (is_dir, is_link) = if ft.is_symlink() {
            match std::fs::metadata(&path) {
                Ok(md) => (md.is_dir(), true),
                Err(_) => continue,
            }
        } else {
            (ft.is_dir(), false)
        };
        if is_dir {
            if name.starts_with('.') || PRUNE_DIRS.contains(&name.as_ref()) {
                continue;
            }
            // A virtualenv of any name (PEP 405 marker) is not first-party.
            if path.join("pyvenv.cfg").is_file() {
                continue;
            }
            if is_link {
                let Ok(target) = path.canonicalize() else {
                    continue;
                };
                let here = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
                if here.starts_with(&target) || !out.visited_links.insert(target) {
                    continue;
                }
            }
            walk_dir(scope, &path, cov, via_link || is_link, out);
        } else if name == "conftest.py" {
            out.conftests.push(path);
        } else if let Some(cov) = cov.filter(|_| name.ends_with(".py")) {
            let rel = path.strip_prefix(scope).unwrap_or(&path);
            if !cov.measures(rel) {
                if via_link || is_link {
                    out.linked.insert(path.clone());
                }
                out.unmeasured.push(path);
            }
        }
    }
}

#[cfg(test)]
mod tests;
