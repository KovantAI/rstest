//! Incremental testing: run only what changed since the last GREEN run.
//!
//! `--since-green` reuses `--changed`'s coverage-aware selection, but supplies
//! the base rev itself: the git commit of the last fully-passing run, stored in
//! the cache. The working tree is diffed against that commit, so only tests
//! affected by changes since then are selected; everything else is provably
//! unaffected and skipped. The baseline advances ONLY on a green run, so a
//! failing test keeps being selected until it passes, and only from a clean
//! working tree: a green run over uncommitted edits says nothing about HEAD.
//!
//! Soundness: like `--changed`, this reasons over FIRST-PARTY source tracked by
//! git. An environment change invisible to git is caught by [`env_fingerprint`],
//! which folds the dependency manifests AND every installed distribution's
//! identity (dist-info / egg-info name + RECORD / PKG-INFO size) — so an in-place `pip install -U`
//! that never touches a lockfile still busts the baseline instead of a sticky
//! false green. A change under an interpreter outside a recognizable venv layout
//! (no discoverable site-packages), or a same-version in-place reinstall, remains
//! the residual gap: bust the baseline (delete the cache file, or do one explicit
//! `--changed`/full run).
//!
//! Submodules: [`coverage_skip`] (the coverage-skip index and its baseline),
//! [`cov_scope`] (the `--cov` scope of a run) and [`since_green`] (the
//! `green_env.json` snapshot behind `rstest since-green`).

pub(crate) mod cov_scope;
pub(crate) mod coverage_skip;
pub(crate) mod since_green;

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::cache;

/// Filename of the last-green baseline within the cache dir.
pub const FILE: &str = "since_green_baseline.json";

const SCHEMA: u32 = 2;

/// Dependency manifests whose content is folded into the environment
/// fingerprint. A change to any of these (a `uv lock`, an edited
/// `requirements.txt`) shifts the fingerprint and busts the baseline.
const LOCKFILES: [&str; 4] = ["uv.lock", "poetry.lock", "pdm.lock", "requirements.txt"];

#[derive(Serialize, Deserialize)]
struct Baseline {
    schema: u32,
    /// Commit the last fully-green run was at.
    sha: String,
    /// Environment fingerprint at that run (see [`env_fingerprint`]); a change
    /// busts the baseline, since unchanged first-party source can behave
    /// differently under a new interpreter / dependency set.
    fingerprint: String,
    /// Tests that failed in that run and passed only by quarantine. The diff
    /// from `sha` no longer reaches them, so `--since-green` reselects them
    /// until they pass.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    quarantined: Vec<String>,
}

/// The commit to diff against for `--since-green`, or `None` when the caller
/// should run everything: no green run recorded yet, a schema bump, or — the
/// point of `fingerprint` — an environment change since the baseline was set.
pub fn baseline(scope: &Path, fingerprint: &str) -> Option<String> {
    load_baseline(scope, fingerprint).map(|b| b.sha)
}

/// The nodeids quarantined as failures when the baseline was recorded.
pub fn baseline_quarantined(scope: &Path, fingerprint: &str) -> Vec<String> {
    load_baseline(scope, fingerprint).map_or_else(Vec::new, |b| b.quarantined)
}

fn load_baseline(scope: &Path, fingerprint: &str) -> Option<Baseline> {
    let b: Baseline = cache::load_versioned(&cache::file_in(scope, FILE))?;
    (!b.sha.is_empty() && b.fingerprint == fingerprint).then_some(b)
}

impl cache::Versioned for Baseline {
    const SCHEMA: u32 = SCHEMA;
    fn schema(&self) -> u32 {
        self.schema
    }
}

/// Record `sha` as the new green baseline, stamped with the current
/// `fingerprint` and the run's `quarantined` failures. Best-effort: a
/// cache-write failure never fails the run (worst case, the next run
/// re-selects more than needed).
pub fn record_green(scope: &Path, sha: &str, fingerprint: &str, quarantined: &[String]) {
    let doc = Baseline {
        schema: SCHEMA,
        sha: sha.to_string(),
        fingerprint: fingerprint.to_string(),
        quarantined: quarantined.to_vec(),
    };
    let _ = cache::store_versioned(&cache::file_in(scope, FILE), &doc);
}

/// Advance the green baseline to `head`, but only when the working tree is
/// clean as `--changed` sees it (no diff against HEAD, no untracked files;
/// runner artifacts ignored). A green run over uncommitted edits proves the
/// WORKING TREE green, not HEAD: recording HEAD there would let a revert of
/// those edits diff as "0 changed" against a red commit. A dirty tree keeps the
/// old baseline, so the next run re-diffs from it (edits included). Returns
/// whether the baseline was recorded; a git failure counts as dirty. The tree
/// checked is the project rootdir found from `scope`, the same one `--changed`
/// diffs; `outputs` are this run's own report files (see [`tree_dirty`]).
pub fn record_green_if_clean(
    scope: &Path,
    outputs: &[&Path],
    head: &str,
    fingerprint: &str,
    quarantined: &[String],
) -> bool {
    let clean = !tree_dirty(scope, outputs);
    if clean {
        record_green(scope, head, fingerprint, quarantined);
    }
    clean
}

/// Whether the project's tree has uncommitted (or untracked) changes, runner
/// artifacts aside. `outputs` (relative to `scope`, or absolute) are the files
/// the run writes itself (--junitxml, --html, ...): left untracked in the
/// checkout they'd otherwise mark every later run dirty. A git failure reads as
/// dirty: never claim a clean commit.
pub fn tree_dirty(scope: &Path, outputs: &[&Path]) -> bool {
    let rootdir = crate::config::discover(scope, &mut std::io::sink()).rootdir;
    dirty_under(&rootdir, scope, outputs)
}

/// [`tree_dirty`] over the whole git checkout, for the flip history's `-dirty`
/// stamp: an uncommitted edit outside the rootdir (`../src` next to a
/// `tests/` config, a sibling monorepo package) changes what the tests run
/// too, and missing it turns edit-and-rerun cycles into flips on a "clean"
/// commit. Outside git it reads as dirty.
pub fn checkout_dirty(scope: &Path, outputs: &[&Path]) -> bool {
    crate::select::git_toplevel(scope).is_none_or(|top| dirty_under(&top, scope, outputs))
}

fn dirty_under(rootdir: &Path, scope: &Path, outputs: &[&Path]) -> bool {
    // Canonical on both sides: `scope` may be a symlinked path (macOS /var vs
    // /private/var) the rootdir isn't. An output not on disk can't be listed.
    let outputs: Vec<PathBuf> = outputs
        .iter()
        .filter_map(|o| scope.join(o).canonicalize().ok())
        .collect();
    // rstest's own cache: only `.rstest_cache` is known by name (see
    // `is_untracked_artifact`); an `RSTEST_CACHE` elsewhere in the checkout
    // would otherwise stamp every run after the first `-dirty`. Only strictly
    // inside it: a cache at (or above) the checkout would hide every edit.
    let root = rootdir.canonicalize().ok();
    let cache = cache::dir()
        .canonicalize()
        .ok()
        .filter(|c| root.as_ref().is_some_and(|r| !r.starts_with(c)));
    crate::select::changed_files_from_git(rootdir, None).map_or(true, |f| {
        f.iter().any(|f| {
            rootdir.join(f).canonicalize().map_or(true, |p| {
                !outputs.contains(&p) && cache.as_ref().is_none_or(|c| !p.starts_with(c))
            })
        })
    })
}

/// The one-line notice for a green run that could not advance the baseline.
pub const DIRTY_TREE_NOTICE: &str = "rstest: --since-green: working tree has uncommitted \
     changes; the green baseline stays put until a green run on a clean tree";

/// A hash of the test environment that git can't see: the resolved interpreter
/// (size only), the content of any dependency manifests under `scope`, and every
/// installed distribution's identity (see [`hash_installed_dists`]).
/// `--changed`-style source selection is blind to an in-place dependency
/// upgrade; folding this into the baseline makes such a change bust it (a full
/// run re-establishes), instead of a sticky false green. Interpreter mtime is
/// deliberately NOT hashed: a benign venv rebuild bumps mtime without changing
/// the environment, and the lockfile content below is the real dependency
/// signal — keying on mtime only produced spurious full runs. The interpreter
/// PATH is likewise NOT hashed: an absolute venv path varies across machines,
/// checkouts, and CI-vs-local for the SAME environment, so keying on it busted
/// the baseline on every relocation — a spurious full run. Its size stands in
/// as the cheap content proxy the lockfiles and installed-dist set then refine.
pub fn env_fingerprint(scope: &Path, python: &Path) -> String {
    let mut h = Sha256::new();
    if let Ok(md) = std::fs::metadata(python) {
        h.update(md.len().to_le_bytes());
    }
    for name in LOCKFILES {
        if let Ok(bytes) = std::fs::read(scope.join(name)) {
            h.update(name.as_bytes());
            h.update((bytes.len() as u64).to_le_bytes());
            h.update(&bytes);
        }
    }
    hash_installed_dists(&mut h, scope, python);
    crate::text::hex_encode(&h.finalize())
}

/// The site-packages directories for `python`, derived from the venv layout
/// (`<venv>/bin/python` -> `<venv>/lib/pythonX.Y/site-packages`, plus the Windows
/// `<venv>/Lib/site-packages`). Best-effort: a system interpreter with no venv
/// layout yields nothing (the RECORD signal is simply unavailable there).
fn site_packages_dirs(python: &Path) -> Vec<PathBuf> {
    let Some(venv) = python.parent().and_then(Path::parent) else {
        return Vec::new();
    };
    let mut dirs = Vec::new();
    // POSIX: <venv>/lib/python3.X/site-packages (the minor version varies).
    if let Ok(rd) = std::fs::read_dir(venv.join("lib")) {
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().starts_with("python") {
                let sp = e.path().join("site-packages");
                if sp.is_dir() {
                    dirs.push(sp);
                }
            }
        }
    }
    // Windows: <venv>/Lib/site-packages.
    let win = venv.join("Lib").join("site-packages");
    if win.is_dir() {
        dirs.push(win);
    }
    dirs.sort();
    dirs
}

/// The file whose size stands in for a site-packages entry's content, if the
/// entry is an installed distribution: a wheel's `*.dist-info/RECORD`, a legacy
/// setuptools `*.egg-info/PKG-INFO` (or the `*.egg-info` itself when it is a
/// single file), or a `setup.py develop` `*.egg-link`. `None` = not a dist.
fn dist_size_path(name: &str, path: &Path) -> Option<PathBuf> {
    if name.ends_with(".dist-info") {
        Some(path.join("RECORD"))
    } else if name.ends_with(".egg-info") {
        Some(if path.is_dir() {
            path.join("PKG-INFO")
        } else {
            path.to_path_buf()
        })
    } else if name.ends_with(".egg-link") {
        Some(path.to_path_buf())
    } else {
        None
    }
}

/// Whether the `*.dist-info` at `dist_info` was installed from the project
/// itself, per its PEP 610 `direct_url.json`: an editable install, or a local
/// `file://` directory inside `scope`. Absent / unreadable -> third-party.
fn is_first_party_dist(scope: &Path, dist_info: &Path) -> bool {
    let Ok(bytes) = std::fs::read(dist_info.join("direct_url.json")) else {
        return false;
    };
    let Ok(doc) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    let editable = doc
        .pointer("/dir_info/editable")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let local_in_scope = doc
        .get("url")
        .and_then(serde_json::Value::as_str)
        .and_then(file_url_path)
        .is_some_and(|p| {
            let canon = |q: &Path| q.canonicalize().unwrap_or_else(|_| q.to_path_buf());
            canon(&p).starts_with(canon(scope))
        });
    editable || local_in_scope
}

/// The local path a PEP 610 `file://` URL names. pip percent-encodes the path
/// (`%20` for a space) and writes a Windows path as `file:///C:/dir`, so the
/// slash before the drive letter is dropped there. `None` for any other scheme
/// or a remote host.
fn file_url_path(url: &str) -> Option<PathBuf> {
    let rest = url.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    if !rest.starts_with('/') {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        match (bytes[i], bytes.get(i + 1), bytes.get(i + 2)) {
            (b'%', Some(&h), Some(&l)) if hex(h).is_some() && hex(l).is_some() => {
                out.push((hex(h)? * 16 + hex(l)?) as u8);
                i += 3;
            }
            (b, _, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    let path = String::from_utf8(out).ok()?;
    let d = path.as_bytes();
    let path = if cfg!(windows)
        && d.len() >= 3
        && d[0] == b'/'
        && d[1].is_ascii_alphabetic()
        && d[2] == b':'
    {
        &path[1..]
    } else {
        &path[..]
    };
    Some(PathBuf::from(path))
}

/// Installed third-party distributions for `python`, as normalized name ->
/// version, read from the `*.dist-info` (and legacy `*.egg-info`) directory
/// names, so no interpreter is started. First-party dists (the project's own
/// editable install, see [`is_first_party_dist`]) are left out: their version
/// often moves with every commit. Empty when `python` has no venv layout.
pub fn installed_packages(
    scope: &Path,
    python: &Path,
) -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
    for sp in site_packages_dirs(python) {
        let Ok(rd) = std::fs::read_dir(&sp) else {
            continue;
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(stem) = name
                .strip_suffix(".dist-info")
                .or_else(|| name.strip_suffix(".egg-info"))
            else {
                continue;
            };
            if name.ends_with(".dist-info") && is_first_party_dist(scope, &e.path()) {
                continue;
            }
            // `name-version` (wheel) or `name-version-pyX.Y` (egg-info).
            let mut parts = stem.splitn(3, '-');
            let (Some(pkg), Some(version)) = (parts.next(), parts.next()) else {
                continue;
            };
            out.insert(normalize_dist_name(pkg), version.to_string());
        }
    }
    out
}

/// PEP 503 name normalization: lowercase, runs of `-`, `_`, `.` become `-`.
fn normalize_dist_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if matches!(c, '-' | '_' | '.') {
            if !out.ends_with('-') {
                out.push('-');
            }
        } else {
            out.push(c.to_ascii_lowercase());
        }
    }
    out
}

/// The interpreter version from the venv's `pyvenv.cfg` (`version_info` or
/// `version`), or `None` without a venv.
pub fn python_version(python: &Path) -> Option<String> {
    let venv = python.parent()?.parent()?;
    let cfg = std::fs::read_to_string(venv.join("pyvenv.cfg")).ok()?;
    let get = |key: &str| {
        cfg.lines().find_map(|l| {
            let (k, v) = l.split_once('=')?;
            (k.trim() == key).then(|| v.trim().to_string())
        })
    };
    get("version_info").or_else(|| get("version"))
}

/// Fold every installed distribution's identity into `h`, order-stable: the
/// `*.dist-info` dir NAME (which encodes package + version) plus its RECORD file
/// SIZE (legacy `*.egg-info` / `*.egg-link` entries likewise, see
/// [`dist_size_path`]). An in-place `pip install -U` bumps the version, renaming the dist-info
/// dir; a reinstall that adds/removes files changes RECORD's length — either
/// shifts the fingerprint and busts the baseline, WITHOUT reading a single RECORD
/// body (only a cheap `stat` per distribution, so a venv of hundreds of packages
/// stays fast). Keyed by dir NAME, not absolute path, for the same reason the
/// interpreter path is not hashed: the site-packages location varies across
/// machines/checkouts for the SAME environment. Residual gap: a same-version
/// reinstall that rewrites file CONTENTS without changing the file list — rare,
/// and shares the manual-bust escape with the no-venv case. A FIRST-PARTY dist
/// ([`is_first_party_dist`]) folds by package name only: an editable install
/// whose version is derived from git (setuptools-scm, hatch-vcs) is renamed on
/// every commit's re-sync, which would otherwise bust the baseline every time;
/// its code is first-party source that git already tracks.
fn hash_installed_dists(h: &mut Sha256, scope: &Path, python: &Path) {
    let mut dists: Vec<(String, u64)> = Vec::new();
    for sp in site_packages_dirs(python) {
        let Ok(rd) = std::fs::read_dir(&sp) else {
            continue;
        };
        for e in rd.flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            let Some(sized) = dist_size_path(&name, &e.path()) else {
                continue;
            };
            if name.ends_with(".dist-info") && is_first_party_dist(scope, &e.path()) {
                let pkg = name.split('-').next().unwrap_or(&name);
                dists.push((format!("first-party:{pkg}"), 0));
                continue;
            }
            let size = std::fs::metadata(sized).map(|m| m.len()).unwrap_or(0);
            dists.push((name.into_owned(), size));
        }
    }
    // Sort by (name, size) so multiple site-packages dirs fold deterministically.
    dists.sort();
    for (name, size) in &dists {
        h.update(name.as_bytes());
        h.update(size.to_le_bytes());
    }
}

/// The current `HEAD` commit sha, or `None` outside a git repo (or on an
/// unborn branch). `--since-green` needs a namable commit to record; without
/// one it degrades to a full run and records nothing.
pub fn head_sha() -> Option<String> {
    let out = crate::select::git_stdout(&["rev-parse", "HEAD"]).ok()?;
    let sha = out.trim().to_string();
    (!sha.is_empty()).then_some(sha)
}

#[cfg(test)]
mod tests;
