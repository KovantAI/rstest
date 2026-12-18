//! "What changed since green?": every full run that exits 0 on a clean tree
//! snapshots what git can't see about it (interpreter version, installed packages, a few
//! environment variables) plus its commit, in `.rstest_cache/green_env.json`.
//! A red run diffs the current state against that snapshot, so a CI break
//! caused by a transitive dependency bump or an interpreter change names
//! itself; `rstest since-green` shows the same diff without running tests.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::cache;
use crate::explain::SuspectCommit;
use crate::reporting::sink::Sink;

pub const FILE: &str = "green_env.json";
const SCHEMA: u32 = 1;

/// Environment variables that change how tests behave and carry no secrets.
const ENV_VARS: [&str; 8] = [
    "PYTEST_ADDOPTS",
    "PYTHONPATH",
    "PYTHONHASHSEED",
    "PYTHONWARNINGS",
    "PYTHONUTF8",
    "TZ",
    "LANG",
    "LC_ALL",
];

/// Commits listed in the human block (`--json` carries all).
const COMMITS_SHOWN: usize = 10;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    schema: u32,
    /// `HEAD` when the snapshot was taken; `None` outside a git checkout.
    pub commit: Option<String>,
    /// The checkout had uncommitted changes. Never set on a recorded green
    /// snapshot: a green dirty tree proves nothing about `commit`.
    #[serde(default)]
    pub dirty: bool,
    pub epoch: u64,
    /// Interpreter version from the venv's `pyvenv.cfg`.
    pub python: Option<String>,
    /// Installed third-party packages, normalized name -> version.
    pub packages: BTreeMap<String, String>,
    /// The [`ENV_VARS`] that were set, name -> value.
    pub env: BTreeMap<String, String>,
}

/// The current state, for `scope`'s interpreter `python`.
pub fn capture(
    scope: &Path,
    python: &Path,
    commit: Option<&str>,
    dirty: bool,
    epoch: u64,
) -> Snapshot {
    Snapshot {
        schema: SCHEMA,
        commit: commit.map(str::to_string),
        dirty,
        epoch,
        python: crate::incremental::python_version(python),
        packages: crate::incremental::installed_packages(scope, python),
        env: ENV_VARS
            .iter()
            .filter_map(|k| std::env::var(k).ok().map(|v| (k.to_string(), v)))
            .collect(),
    }
}

/// Save `snap` as the last green state. Best-effort.
pub fn record(snap: &Snapshot) {
    record_to(&cache::file(FILE), snap);
}

/// [`record`] to an explicit path.
pub fn record_to(path: &Path, snap: &Snapshot) {
    if let Ok(bytes) = serde_json::to_vec(snap) {
        let _ = cache::write_atomic(path, &bytes);
    }
}

/// The last green state, or `None` when no run has been green yet (or the
/// file is from another schema).
pub fn load() -> Option<Snapshot> {
    load_from(&cache::file(FILE))
}

/// [`load`] from an explicit path.
pub fn load_from(path: &Path) -> Option<Snapshot> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice::<Snapshot>(&bytes)
        .ok()
        .filter(|s| s.schema == SCHEMA)
}

/// A green run's snapshot as it travels through the shared cache: a full
/// green run (`shard: None`), or one green shard `(k, n)` of a sharded run.
/// A sharded run counts as green once every shard `1..=n` of the same commit
/// has a part (see [`newest_complete`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GreenPart {
    pub snapshot: Snapshot,
    pub shard: Option<(usize, usize)>,
}

/// The newest green snapshot the parts prove: a full green run, or a sharded
/// run whose every shard (same commit, same shard count) went green, which
/// counts at its last shard's time. Returns it with the parts still waiting
/// for the rest of their run (the caller keeps those for a later merge):
/// shards of a newer run than the snapshot returned, at most `keep` of them.
/// A dirty part proves nothing about its commit and is dropped.
pub fn newest_complete(parts: Vec<GreenPart>, keep: usize) -> (Option<Snapshot>, Vec<GreenPart>) {
    let mut best: Option<Snapshot> = None;
    let mut sets: BTreeMap<(String, usize), Vec<GreenPart>> = BTreeMap::new();
    for p in parts.into_iter().filter(|p| !p.snapshot.dirty) {
        match (p.shard, &p.snapshot.commit) {
            (None, _) => {
                if best.as_ref().is_none_or(|b| p.snapshot.epoch > b.epoch) {
                    best = Some(p.snapshot);
                }
            }
            // A shard without a commit can't be matched with its siblings.
            (Some(_), None) => {}
            (Some((_, n)), Some(c)) => sets.entry((c.clone(), n)).or_default().push(p),
        }
    }
    let mut pending: Vec<GreenPart> = Vec::new();
    for ((_, n), mut set) in sets {
        set.sort_by_key(|p| p.shard.map(|(k, _)| k));
        set.dedup_by_key(|p| p.shard);
        let complete = (1..=n).all(|k| set.iter().any(|p| p.shard == Some((k, n))));
        if complete {
            let last = set
                .into_iter()
                .max_by_key(|p| p.snapshot.epoch)
                .map(|p| p.snapshot);
            if let Some(l) = last {
                if best.as_ref().is_none_or(|b| l.epoch > b.epoch) {
                    best = Some(l);
                }
            }
        } else {
            pending.extend(set);
        }
    }
    // Shards older than the green we have can't improve on it.
    let since = best.as_ref().map_or(0, |b| b.epoch);
    pending.retain(|p| p.snapshot.epoch > since);
    pending.sort_by_key(|p| std::cmp::Reverse(p.snapshot.epoch));
    pending.truncate(keep);
    (best, pending)
}

/// One value that differs: `None` on a side means absent there.
#[derive(Debug, PartialEq, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
struct Change {
    /// Package name, environment variable, or `python`.
    name: String,
    /// Value at the last green run; `null` when it was absent (added since).
    green: Option<String>,
    /// Value now; `null` when it is gone (removed since).
    now: Option<String>,
}

/// Envelope metadata for the since-green document.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
struct Meta {
    /// Constant producer tag: always `"rstest"`.
    runner: &'static str,
    /// Constant discriminator: always `"since-green"`.
    kind: &'static str,
    /// Document schema version.
    schema: u32,
    /// The rstest version that wrote the document.
    rstest_version: &'static str,
}

/// What differs between the last green run and now.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub(crate) struct SinceGreen {
    /// Envelope metadata.
    meta: Meta,
    /// Whether a green run was ever recorded here. When it wasn't, only
    /// `meta`, `commit` and `dirty` are filled; the rest are empty or null.
    found: bool,
    /// Commit of the last green run.
    green_commit: Option<String>,
    /// Epoch seconds of the last green run.
    green_epoch: Option<u64>,
    /// Current `HEAD`.
    commit: Option<String>,
    /// The checkout has uncommitted changes now.
    dirty: bool,
    /// Commits after the green commit up to `HEAD` (`git log green..HEAD`),
    /// newest first. Null when there is no commit on either side or git
    /// can't resolve the range here.
    commits: Option<Vec<SuspectCommit>>,
    /// Interpreter version change, if any.
    python: Option<Change>,
    /// Packages added, removed or at another version, by name.
    packages: Vec<Change>,
    /// Watched environment variables set, unset or changed.
    env: Vec<Change>,
}

impl SinceGreen {
    /// Nothing but (maybe) uncommitted edits differs. The commit counts as
    /// unchanged only when it is the same sha: an empty `green..HEAD` range
    /// also means HEAD moved back behind the green commit.
    fn is_empty(&self) -> bool {
        self.green_commit == self.commit
            && self.python.is_none()
            && self.packages.is_empty()
            && self.env.is_empty()
    }
}

fn diff_maps(green: &BTreeMap<String, String>, now: &BTreeMap<String, String>) -> Vec<Change> {
    let mut names: Vec<&String> = green.keys().chain(now.keys()).collect();
    names.sort();
    names.dedup();
    names
        .into_iter()
        .filter(|n| green.get(*n) != now.get(*n))
        .map(|n| Change {
            name: n.clone(),
            green: green.get(n).cloned(),
            now: now.get(n).cloned(),
        })
        .collect()
}

/// Diff `now` against the last green snapshot. `git` runs `git <args>` (the
/// commit range); injectable for tests.
fn compare(
    green: Option<&Snapshot>,
    now: &Snapshot,
    git: impl Fn(&[&str]) -> Result<String>,
) -> SinceGreen {
    let meta = Meta {
        runner: "rstest",
        kind: "since-green",
        schema: SCHEMA,
        rstest_version: env!("CARGO_PKG_VERSION"),
    };
    let Some(g) = green else {
        return SinceGreen {
            meta,
            found: false,
            green_commit: None,
            green_epoch: None,
            commit: now.commit.clone(),
            dirty: now.dirty,
            commits: None,
            python: None,
            packages: Vec::new(),
            env: Vec::new(),
        };
    };
    let commits = match (&g.commit, &now.commit) {
        (Some(a), Some(b)) => crate::explain::suspects(a, b, git),
        _ => None,
    };
    SinceGreen {
        meta,
        found: true,
        green_commit: g.commit.clone(),
        green_epoch: Some(g.epoch),
        commit: now.commit.clone(),
        dirty: now.dirty,
        commits,
        python: (g.python != now.python).then(|| Change {
            name: "python".into(),
            green: g.python.clone(),
            now: now.python.clone(),
        }),
        packages: diff_maps(&g.packages, &now.packages),
        env: diff_maps(&g.env, &now.env),
    }
}

fn change_line(c: &Change) -> String {
    match (&c.green, &c.now) {
        (Some(a), Some(b)) => format!("{} {a} -> {b}", c.name),
        (None, Some(b)) => format!("{} {b} (added)", c.name),
        (Some(a), None) => format!("{} {a} (removed)", c.name),
        (None, None) => c.name.clone(),
    }
}

/// The human block. `red` words it for a failing run.
fn render(sink: &mut Sink, d: &SinceGreen, now_epoch: u64, red: bool) {
    let out = |sink: &mut Sink, s: &str| {
        if red {
            sink.warn(s)
        } else {
            sink.out_line(s)
        }
    };
    if !d.found {
        out(
            sink,
            "rstest: since green: no green run recorded here yet (a whole-suite run that exits 0 on a clean tree records one)",
        );
        return;
    }
    let short = |c: &Option<String>| {
        c.as_deref()
            .map_or("no commit".to_string(), |c| c.chars().take(10).collect())
    };
    out(
        sink,
        &format!(
            "rstest: changed since the last green run ({}, {}):",
            short(&d.green_commit),
            crate::explain::ago(d.green_epoch.unwrap_or(0), now_epoch)
        ),
    );
    if d.dirty {
        out(
            sink,
            "  uncommitted changes in the working tree (`git diff`)",
        );
    }
    if d.is_empty() {
        if !d.dirty {
            out(
                sink,
                "  nothing: same commit, interpreter, packages and environment. \
                 Suspect the tests themselves (`rstest flaky`, `rstest explain <nodeid>`).",
            );
        }
        return;
    }
    match &d.commits {
        Some(cs) if !cs.is_empty() => {
            out(sink, &format!("  {} commit(s):", cs.len()));
            for c in cs.iter().take(COMMITS_SHOWN) {
                out(sink, &format!("    {} {} ({})", c.sha, c.subject, c.author));
            }
            if cs.len() > COMMITS_SHOWN {
                out(sink, &format!("    ... {} more", cs.len() - COMMITS_SHOWN));
            }
        }
        // Empty range but another sha: HEAD is behind the green commit.
        Some(_) if d.green_commit != d.commit => out(
            sink,
            &format!(
                "  HEAD {} is behind the green commit (checked out or reset back; \
                 `git log HEAD..{}` lists what it lacks)",
                short(&d.commit),
                short(&d.green_commit)
            ),
        ),
        Some(_) => {}
        None if d.green_commit.is_some() && d.commit.is_some() => out(
            sink,
            "  commits: unknown here (not a git checkout, or the green commit isn't fetched)",
        ),
        None => {}
    }
    if let Some(p) = &d.python {
        out(sink, &format!("  interpreter: {}", change_line(p)));
    }
    if !d.packages.is_empty() {
        out(sink, &format!("  {} package(s):", d.packages.len()));
        for c in &d.packages {
            out(sink, &format!("    {}", change_line(c)));
        }
    }
    if !d.env.is_empty() {
        out(sink, "  environment:");
        for c in &d.env {
            out(sink, &format!("    {}", change_line(c)));
        }
    }
}

/// pytest long flags that select a subset of the suite (with their `=`
/// forms): a run using one says nothing about the whole suite being green.
/// `-k`/`-m` are matched as short switches, clustered or attached. Setup and
/// fixture listings exit 0 without running a test body; `--pyargs` names
/// modules, not paths, so it is taken as a subset.
const SELECTION_FLAGS: [&str; 19] = [
    "--lf",
    "--last-failed",
    "--deselect",
    "--ignore",
    "--ignore-glob",
    "--sw",
    "--stepwise",
    "--sw-skip",
    "--stepwise-skip",
    "--co",
    "--collect-only",
    "--collectonly",
    "--setup-plan",
    "--setup-only",
    "--fixtures",
    "--fixtures-per-test",
    "--funcargs",
    "--markers",
    "--pyargs",
];

/// Whether the session args, run from `cwd`, select only part of the suite:
/// a nodeid, a selection flag, or paths that don't cover the suite. Paths
/// cover it when one is the rootdir (or above it) or together they contain
/// every `testpaths` match (globbed like pytest, else the rootdir), so CI's
/// `rstest tests/` still counts as a full run. No path below the rootdir
/// selects `cwd`, as pytest reads `testpaths` only from the rootdir itself.
/// Only positionals are nodeids: `-W error::DeprecationWarning` is no
/// selection.
pub fn narrows_selection(
    args: &[String],
    project: &crate::config::ProjectConfig,
    cwd: &Path,
) -> bool {
    let flag_or_nodeid = args
        .iter()
        .zip(crate::cli::positional_mask(args))
        .any(|(a, pos)| {
            (pos && a.contains("::"))
                || SELECTION_FLAGS
                    .iter()
                    .any(|f| a == f || a.strip_prefix(f).is_some_and(|r| r.starts_with('=')))
                || crate::cli::has_short(a, 'k')
                || crate::cli::has_short(a, 'm')
        });
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let root = canon(&project.rootdir);
    let mut paths: Vec<std::path::PathBuf> = crate::cli::path_args(args)
        .iter()
        .map(|p| canon(&cwd.join(p)))
        .collect();
    let cwd = canon(cwd);
    if paths.is_empty() && cwd != root {
        paths.push(cwd);
    }
    let mut roots: Vec<std::path::PathBuf> = project
        .testpaths
        .iter()
        .flat_map(|t| crate::collect::expand_glob(&project.rootdir, t))
        .map(|r| canon(&r))
        .collect();
    if roots.is_empty() {
        roots.push(root.clone());
    }
    let covered = paths.iter().any(|p| root.starts_with(p))
        || roots.iter().all(|r| paths.iter().any(|p| r.starts_with(p)));
    flag_or_nodeid || (!paths.is_empty() && !covered)
}

/// After a run: a green run (exit 0) over the whole suite (`full_suite`) on
/// a clean tree records the snapshot; a subset (`-k`, `--co`, a shard, ...)
/// passing says nothing about the suite. A run with failed tests (exit 1)
/// prints what changed since the last green one, when anything did.
pub fn after_run(sink: &mut Sink, exitstatus: i32, full_suite: bool, now: &Snapshot) {
    match exitstatus {
        0 if full_suite && !now.dirty => record(now),
        1 => {
            if let Some(g) = load() {
                let d = compare(Some(&g), now, crate::select::git_stdout);
                // Silent when nothing but local edits differs: a red cycle in
                // a local edit loop (or `--watch`) shouldn't repeat itself.
                if !d.is_empty() {
                    render(sink, &d, now.epoch, true);
                }
            }
        }
        _ => {}
    }
}

/// Does this run select part of the suite, from its argv or
/// `PYTEST_ADDOPTS` (which pytest puts before the argv)? The suite is that of
/// pytest's rootdir for these args, with `testpaths` only from a config file
/// in that dir. See [`narrows_selection`].
pub(crate) fn run_narrows_suite(args: &[String], cwd: &Path) -> bool {
    let all = crate::config::session_args(cwd, args);
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let root = crate::config::rootdir(cwd, &all);
    // ponytail: `-c other.ini` still reads testpaths from the rootdir's own
    // config; parse the named file if anyone runs since-green that way.
    let found = crate::config::discover(&root, &mut std::io::sink());
    let project = if canon(&found.rootdir) == canon(&root) {
        found
    } else {
        crate::config::ProjectConfig {
            rootdir: root,
            ..Default::default()
        }
    };
    narrows_selection(&all, &project, cwd)
}

/// Uncommitted edits to tracked files anywhere in the checkout. Untracked
/// files don't count: this command can't know which report files
/// (`--junitxml`, ...) the runs here write, and a leftover one would read as
/// a local edit. A git failure reads as dirty.
fn tracked_dirty(dir: &Path) -> bool {
    crate::select::git_stdout_in(dir, &["status", "--porcelain", "--untracked-files=no"])
        .map_or(true, |o| !o.trim().is_empty())
}

/// `rstest since-green [--json]`: the diff against the last green run, no
/// tests run.
pub fn run_since_green(sink: &mut Sink, python: &Path, json: bool) -> Result<i32> {
    let scope = std::env::current_dir()?;
    let epoch = crate::time::now_epoch_secs();
    let head = crate::incremental::head_sha();
    let dirty = head.is_some() && tracked_dirty(Path::new("."));
    let now = capture(&scope, python, head.as_deref(), dirty, epoch);
    let d = compare(load().as_ref(), &now, crate::select::git_stdout);
    if json {
        let mut bytes = serde_json::to_vec_pretty(&d)?;
        bytes.push(b'\n');
        std::io::Write::write_all(sink.out(), &bytes)?;
    } else {
        render(sink, &d, epoch, false);
    }
    Ok(0)
}

#[cfg(test)]
mod tests;
