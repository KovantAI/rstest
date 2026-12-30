//! Deterministic parallel replay: journal a run's exact per-worker schedule, and
//! re-run that same assignment on demand.
//!
//! rstest owns dispatch (worker assignment + order), so a parallel-only failure
//! that pytest/xdist would call irreproducible is, here, recordable. Every pool
//! run (`-n >= 2`) writes a journal to `.rstest_cache/replay/`: which worker ran
//! which tests, in what order. `rstest replay` re-pins that assignment.
//!
//! Primary flow is CI -> local: the failing CI run journals without foresight;
//! CI uploads `.rstest_cache/replay/latest.json` as an artifact; a developer runs
//! `rstest replay --journal latest.json` locally. Because indices are
//! machine-local (positions in pytest's collection order), the journal keys on
//! NODEID and the replay re-resolves nodeid -> local index after collecting, so
//! it survives the machine hop. The recorded collection hash lets replay warn
//! when the suite drifted since the journal was written.
//!
//! Determinism is per-worker: each worker runs exactly its recorded nodeids in
//! the recorded order, with work-stealing and reruns off. That reproduces
//! worker-local order and assignment (state-ordering flakes). Exact cross-worker
//! interleaving stays timing-dependent, as the design intends: best-effort for
//! genuinely time-dependent races, exact for state-ordering ones.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::cache;

/// Schema version of the on-disk journal. Bump on any incompatible change; an
/// older/newer journal is rejected with a clear message rather than misread.
const SCHEMA: u32 = 1;

/// Subdirectory of `.rstest_cache` holding replay journals.
pub const DIR: &str = "replay";

/// The pointer file always overwritten with the latest run's journal, so CI can
/// upload a stable path (`.rstest_cache/replay/latest.json`) without knowing the
/// run uid.
pub const LATEST: &str = "latest.json";

/// The first failing `--stress-new` round of the latest run, at a stable path for
/// the same reason. Absent when no round failed.
pub const STRESS: &str = "stress.json";

/// How many per-uid journals to keep; older ones are pruned on each write so the
/// directory stays bounded. `latest.json` and `stress.json` never count or prune.
const KEEP: usize = 10;

/// A recorded run's schedule: enough to re-pin the exact per-worker assignment
/// on any machine. Portable by construction (nodeids, not indices; no absolute
/// paths).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Journal {
    pub schema: u32,
    pub rstest_version: String,
    /// The recording run's uid (xdist `testrun_uid`); also the file stem.
    pub run_uid: String,
    /// Unix epoch seconds when the journal was written.
    pub created_epoch: u64,
    /// Worker count of the recording run; replay forces `-n` to this.
    pub workers: usize,
    /// `--dist` mode of the recording run (informational; replay pins the exact
    /// per-worker lists, so the dist heuristic is not re-run).
    pub dist: String,
    /// `--shuffle` seed of the recording run, if any (informational; the pinned
    /// order already encodes the effect of the shuffle).
    pub shuffle_seed: Option<u64>,
    /// The pytest session args forwarded to the workers, so replay collects the
    /// identical suite (same `-k`/`-m`/paths/plugins).
    pub args: Vec<String>,
    /// sha256 of the ordered nodeid list the recording run agreed on, for a
    /// drift check at replay time. `None` if the run never surfaced one.
    pub collection_hash: Option<String>,
    /// Number of collected tests on the recording run.
    pub collection_size: u64,
    /// Per-worker ordered nodeids, outer index = worker slot (gw0, gw1, ...).
    /// This is the emergent assignment, captured from each `item_start`.
    pub assignment: Vec<Vec<String>>,
    /// When each assigned test ran, for `rstest report --timeline`. Absent
    /// on journals written before 0.16; replay ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeline: Option<Timeline>,
    /// `K/N` when the recording run was one `--shard` of the suite, so
    /// `assignment` holds only that shard's tests. Informational.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shard: Option<String>,
}

/// Busy spans of one pool run, in ms since the pool spawned.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Timeline {
    /// Pool wall time: spawn to journal write.
    pub pool_ms: u32,
    /// Per worker: its first event (imported and collecting).
    pub ready_ms: Vec<u32>,
    /// Per worker: `[start, stop]` of each test, 1:1 with `assignment`.
    pub spans: Vec<Vec<[u32; 2]>>,
    /// Item starts not drawn: rerun attempts and tests redistributed after a
    /// crash (the journal keeps the first attempt only).
    #[serde(default, skip_serializing_if = "crate::text::is_zero")]
    pub untracked: u32,
}

/// What `run_pool` needs to re-pin a schedule: the per-worker nodeid lists plus
/// the recorded collection identity for the drift check.
#[derive(Debug, Clone)]
pub struct PinnedSchedule {
    pub assignment: Vec<Vec<String>>,
    pub collection_hash: Option<String>,
    pub collection_size: u64,
}

impl Journal {
    /// Build a journal from a recording run's facts, stamping the current schema
    /// and rstest version. The heavy `assignment`/`args` are moved in.
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        run_uid: String,
        workers: usize,
        dist: String,
        shuffle_seed: Option<u64>,
        args: Vec<String>,
        collection_hash: Option<String>,
        collection_size: u64,
        assignment: Vec<Vec<String>>,
    ) -> Self {
        Journal {
            schema: SCHEMA,
            rstest_version: env!("CARGO_PKG_VERSION").to_string(),
            run_uid,
            created_epoch: crate::time::now_epoch_secs(),
            workers,
            dist,
            shuffle_seed,
            args: std::env::current_dir()
                .map(|cwd| portable_args(args.clone(), &cwd))
                .unwrap_or(args),
            collection_hash,
            collection_size,
            assignment,
            timeline: None,
            shard: None,
        }
    }

    /// Tests the recording run started: a shard's own, not the whole suite's.
    pub(crate) fn assigned(&self) -> usize {
        self.assignment.iter().map(Vec::len).sum()
    }

    pub(crate) fn pinned(&self) -> PinnedSchedule {
        PinnedSchedule {
            assignment: self.assignment.clone(),
            collection_hash: self.collection_hash.clone(),
            collection_size: self.collection_size,
        }
    }
}

/// True unless journaling is explicitly disabled. The journal is on by default
/// so a CI failure is replayable without having enabled anything first; opt out
/// with `RSTEST_NO_REPLAY_JOURNAL=1`. Empty, `0` and `false` leave it on, so
/// `RSTEST_NO_REPLAY_JOURNAL=0` means what it reads as.
pub fn journaling_enabled() -> bool {
    std::env::var("RSTEST_NO_REPLAY_JOURNAL")
        .map(|v| opt_out_off(&v))
        .unwrap_or(true)
}

/// True when an opt-out value does NOT opt out (empty / `0` / `false`).
fn opt_out_off(v: &str) -> bool {
    let v = v.trim();
    v.is_empty() || v == "0" || v.eq_ignore_ascii_case("false")
}

/// Write `journal` to `<cache>/replay/<uid>.json`, refresh `latest.json`, and
/// prune older per-uid files to [`KEEP`]. Best-effort: journaling never fails a
/// run, so all IO errors are swallowed. An empty assignment (nothing dispatched)
/// is not journaled.
pub fn write(journal: &Journal) {
    clear_stress();
    if journal.assignment.iter().all(|w| w.is_empty()) {
        return;
    }
    let Ok(bytes) = serde_json::to_vec_pretty(journal) else {
        return;
    };
    let dir = cache::dir().join(DIR);
    let file = dir.join(format!("{}.json", sanitize(&journal.run_uid)));
    if cache::write_atomic(&file, &bytes).is_err() {
        return;
    }
    let _ = cache::write_atomic(&dir.join(LATEST), &bytes);
    prune(&dir);
}

/// Drop an earlier run's `stress.json`, so CI never uploads it as this run's.
pub(crate) fn clear_stress() {
    let _ = std::fs::remove_file(cache::dir().join(DIR).join(STRESS));
}

/// Keep the journal a `--stress-new` round left at `file` beside the main
/// run's, so `rstest replay <uid>` finds it, and as `stress.json` for CI. `args` replace the recorded ones,
/// which name the round's temp files. `latest.json` stays the main run's.
/// Returns whether it was kept.
pub(crate) fn adopt(file: &Path, args: Vec<String>) -> bool {
    let Ok(mut journal) = load(None, Some(file)) else {
        return false;
    };
    journal.args = match std::env::current_dir() {
        Ok(cwd) => portable_args(args, &cwd),
        Err(_) => args,
    };
    let dir = cache::dir().join(DIR);
    let kept = dir.join(format!("{}.json", sanitize(&journal.run_uid)));
    let written = serde_json::to_vec_pretty(&journal).is_ok_and(|b| {
        let _ = cache::write_atomic(&dir.join(STRESS), &b);
        cache::write_atomic(&kept, &b).is_ok()
    });
    prune(&dir);
    written
}

/// Each kept per-uid journal's per-worker order, keyed by run uid (the
/// doctor's absorbed-wait check). Best-effort: unreadable files are skipped.
pub fn recent_orders() -> HashMap<String, Vec<Vec<String>>> {
    let Ok(rd) = std::fs::read_dir(cache::dir().join(DIR)) else {
        return HashMap::new();
    };
    rd.flatten()
        .filter(|e| e.file_name() != LATEST && e.file_name() != STRESS)
        .filter_map(|e| serde_json::from_slice::<Journal>(&std::fs::read(e.path()).ok()?).ok())
        .map(|j| (j.run_uid, j.assignment))
        .collect()
}

/// Keep only the newest [`KEEP`] per-uid journals (by modified time), deleting
/// older ones. `latest.json` and `stress.json` are skipped (stable pointers, not
/// per-uid files). Best-effort.
fn prune(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            let name = path.file_name()?.to_string_lossy().into_owned();
            if name == LATEST || name == STRESS || !name.ends_with(".json") {
                return None;
            }
            let mtime = e.metadata().ok()?.modified().ok()?;
            Some((mtime, path))
        })
        .collect();
    if files.len() <= KEEP {
        return;
    }
    // Newest first, then drop everything past the retention window.
    files.sort_by_key(|(mtime, _)| std::cmp::Reverse(*mtime));
    for (_, path) in files.into_iter().skip(KEEP) {
        let _ = std::fs::remove_file(path);
    }
}

/// Resolve which journal to replay, from the subcommand inputs:
/// - `path` (from `--journal`): read that file verbatim (the CI-artifact case);
/// - else `run_id`: `<cache>/replay/<run_id>.json`;
/// - else the latest: `<cache>/replay/latest.json`.
///
/// A hard error (missing file / bad JSON / schema mismatch) is returned so the
/// user learns why replay can't proceed, with a hint at the fix.
pub fn load(run_id: Option<&str>, path: Option<&Path>) -> Result<Journal> {
    let file = match (path, run_id) {
        (Some(p), _) => p.to_path_buf(),
        (None, Some(id)) => cache::dir()
            .join(DIR)
            .join(format!("{}.json", sanitize(id))),
        (None, None) => cache::dir().join(DIR).join(LATEST),
    };
    if !file.exists() {
        anyhow::bail!(
            "no replay journal at {}. Only parallel runs record one (-n >= 2, not \
             --dist each); run the suite that way once, or \
             pass --journal <file> for a downloaded CI artifact",
            file.display()
        );
    }
    let bytes = std::fs::read(&file)
        .with_context(|| format!("reading replay journal {}", file.display()))?;
    let journal: Journal = serde_json::from_slice(&bytes)
        .with_context(|| format!("parsing {} as a replay journal", file.display()))?;
    if journal.schema != SCHEMA {
        anyhow::bail!(
            "replay journal {} has schema {} but this rstest expects {SCHEMA}; \
             re-record it with this version",
            file.display(),
            journal.schema
        );
    }
    validate(&journal).with_context(|| format!("invalid replay journal {}", file.display()))?;
    Ok(journal)
}

/// Shape checks `serde` can't express. Each worker slot must have exactly one
/// list: extra lists would never run (and nothing would say so), missing ones
/// would silently idle a worker.
fn validate(journal: &Journal) -> Result<()> {
    if journal.workers < 2 {
        anyhow::bail!(
            "records {} worker(s); replay needs a parallel recording (-n >= 2)",
            journal.workers
        );
    }
    if journal.assignment.len() != journal.workers {
        anyhow::bail!(
            "records {} worker(s) but {} per-worker test list(s)",
            journal.workers,
            journal.assignment.len()
        );
    }
    // Printed as is, and a journal may be a downloaded artifact: accept only
    // digits and the slash.
    if let Some(s) = &journal.shard {
        if !s.bytes().all(|b| b.is_ascii_digit() || b == b'/') {
            anyhow::bail!("records a malformed shard {s:?}");
        }
    }
    Ok(())
}

/// Rewrite absolute paths under `cwd` in the session args to cwd-relative ones,
/// so a journal recorded on CI (`rstest -n auto $GITHUB_WORKSPACE/tests`)
/// replays from the same project directory on another machine. Covers bare
/// paths, nodeids (`/abs/test_x.py::test`) and `--flag=/abs/path`. Paths
/// outside `cwd`, and everything that isn't an absolute path, pass through.
fn portable_args(args: Vec<String>, cwd: &Path) -> Vec<String> {
    let cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    args.into_iter()
        .map(|a| match a.split_once('=') {
            Some((flag, val)) if flag.starts_with("--") => {
                format!("{flag}={}", relativize(val, &cwd))
            }
            _ if a.starts_with('-') => a,
            _ => relativize(&a, &cwd),
        })
        .collect()
}

/// `token` made relative to `cwd` if its path part (before any `::`) is
/// absolute and under `cwd`; else unchanged. Joined with `/`, which pytest
/// accepts on every platform, so a Windows-recorded journal replays on unix.
fn relativize(token: &str, cwd: &Path) -> String {
    let (path, rest) = token.find("::").map_or((token, ""), |i| token.split_at(i));
    let p = Path::new(path);
    if !p.is_absolute() {
        return token.to_string();
    }
    let p = canonical_lenient(p);
    let Ok(rel) = p.strip_prefix(cwd) else {
        return token.to_string();
    };
    let rel: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let rel = if rel.is_empty() {
        ".".to_string()
    } else {
        rel.join("/")
    };
    format!("{rel}{rest}")
}

/// Canonicalize so a symlinked spelling (macOS `/tmp` -> `/private/tmp`) still
/// matches the canonical cwd. A path that doesn't exist (yet) canonicalizes its
/// longest existing ancestor and keeps the rest verbatim.
fn canonical_lenient(p: &Path) -> PathBuf {
    for anc in p.ancestors() {
        if let Ok(c) = std::fs::canonicalize(anc) {
            return match p.strip_prefix(anc) {
                Ok(rest) if !rest.as_os_str().is_empty() => c.join(rest),
                _ => c,
            };
        }
    }
    p.to_path_buf()
}

/// Sanitize a run uid / user-supplied id into a safe single-path-component file
/// stem: keep `[A-Za-z0-9._-]`, replace the rest with `_`. Guards against a
/// `--journal ../../etc` style id turning into a path traversal, and against a
/// uid that ever grows exotic characters.
fn sanitize(id: &str) -> String {
    let s: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    // A leading run of dots (`.`, `..`) would still be a traversal component.
    if s.chars().all(|c| c == '.') {
        "_".to_string()
    } else {
        s
    }
}

#[cfg(test)]
pub(crate) mod tests;
