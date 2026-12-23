//! Cross-run flake history: `.rstest_cache/flakes.json` in the cwd.
//! `--reruns` forgets a flake when the run ends; this log is the memory.
//! Sparse (only tests that flaked/failed), feeds history + `--quarantine`.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::cache;
use crate::reporting::report::Run;

pub const FILE: &str = "flakes.json";
const SCHEMA: u32 = 1;

/// The flake log as stored.
#[derive(Default, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct FlakeLog {
    /// File format version, currently 1. A file of another version (or an
    /// unversioned one from an older rstest) is ignored and read as empty.
    pub schema: u32,
    /// Each test's flake and failure counts, keyed by node id. Sparse: only
    /// tests that flaked or failed inside the retention window.
    pub tests: HashMap<String, FlakeStats>,
}

impl cache::Versioned for FlakeLog {
    const SCHEMA: u32 = SCHEMA;
    fn schema(&self) -> u32 {
        self.schema
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct FlakeStats {
    /// Runs where the test passed only after rerun(s).
    #[serde(default)]
    pub flaky: u32,
    /// Runs where the test hard-failed (quarantined failures included).
    #[serde(default)]
    pub failed: u32,
    /// Unix epoch of the last recorded event (flake or failure).
    #[serde(default)]
    pub last_epoch: u64,
    /// Unix epoch of the last hard failure. 0 = none, or a cache written
    /// before this field existed (readers then fall back to
    /// `last_epoch` when `failed` is non-zero).
    #[serde(default)]
    pub last_failed_epoch: u64,
}

impl FlakeStats {
    /// When the test last hard-failed. Older caches lack `last_failed_epoch`,
    /// so a recorded failure falls back to `last_epoch` (best available).
    pub fn failed_epoch(&self) -> u64 {
        match (self.failed, self.last_failed_epoch) {
            (0, _) => 0,
            (_, 0) => self.last_epoch,
            (_, t) => t,
        }
    }
}

/// Seconds a flake/failure record stays relevant. A test with no event inside
/// this window reads as fixed and its entry is dropped, so long-green tests
/// stop carrying "flaked Nx before" annotations. Override with
/// `RSTEST_FLAKE_RETENTION_DAYS`; `0` disables aging (keep forever).
pub(crate) fn retention_secs() -> u64 {
    parse_retention(std::env::var("RSTEST_FLAKE_RETENTION_DAYS").ok())
}

/// Pure retention parse: days string -> seconds, defaulting to 90 days when
/// unset or unparseable. Split out so the policy is testable without env.
fn parse_retention(raw: Option<String>) -> u64 {
    const DEFAULT_DAYS: u64 = 90;
    let days = raw
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(DEFAULT_DAYS);
    days.saturating_mul(24 * 60 * 60)
}

/// Drop entries whose last event predates the retention window. Pure so the
/// aging policy is testable without a clock. `max_age == 0` disables aging.
/// `saturating_sub` means a zeroed/future `last_epoch` (bad clock, skew) is
/// retained, never wiped.
fn retain_recent(log: &mut HashMap<String, FlakeStats>, now: u64, max_age: u64) {
    if max_age == 0 {
        return;
    }
    log.retain(|_, e| now.saturating_sub(e.last_epoch) <= max_age);
}

pub fn load() -> HashMap<String, FlakeStats> {
    load_from(&cache::file(FILE))
}

/// `load` against an explicit `flakes.json` path, with the same retention aging.
pub fn load_from(path: &std::path::Path) -> HashMap<String, FlakeStats> {
    let mut log = cache::load_versioned::<FlakeLog>(path)
        .map(|l| l.tests)
        .unwrap_or_default();
    retain_recent(&mut log, crate::time::now_epoch_secs(), retention_secs());
    log
}

/// Store `tests` as the flake log at `path` (best effort, atomic).
pub fn store_to(path: &std::path::Path, tests: HashMap<String, FlakeStats>) {
    let _ = cache::store_versioned(
        path,
        &FlakeLog {
            schema: SCHEMA,
            tests,
        },
    );
}

/// Node ids with a recorded *flaky* history (`flaky > 0`) — tests that have
/// passed-after-rerun on some past run. This is the candidate set for
/// `--reruns-only-known-flaky`: a hard-failure-only history (`failed > 0`,
/// `flaky == 0`) is deliberately excluded, so a deterministic mass-failure
/// (one root cause failing many tests identically, recorded as `failed`) is
/// never treated as known-flaky and does not consume the rerun budget.
pub fn known_flaky() -> HashSet<String> {
    filter_known_flaky(load())
}

fn filter_known_flaky(log: HashMap<String, FlakeStats>) -> HashSet<String> {
    log.into_iter()
        .filter(|(_, s)| s.flaky > 0)
        .map(|(id, _)| id)
        .collect()
}

/// Merge this run's flake/failure events over the stored history.
/// Best-effort like the duration cache: IO errors are ignored.
pub fn record(run: &Run) {
    let mut events: Vec<(&String, bool)> = Vec::new();
    for (nodeid, _) in &run.flaky {
        events.push((nodeid, true));
    }
    for nodeid in run.history_failed_nodeids() {
        events.push((nodeid, false));
    }
    if events.is_empty() {
        return;
    }
    let now = crate::time::now_epoch_secs();
    // Hold the cache lock across load→merge→write: flake counts ACCUMULATE, so a
    // lost update here doesn't just stale a value, it drops a run's +1 events
    // entirely. load() has already dropped entries past the retention window, so
    // writing the merged map back garbage-collects the file on any event run.
    cache::with_lock(|| {
        let mut log = load();
        for (nodeid, was_flaky) in events {
            let e = log.entry(nodeid.clone()).or_default();
            if was_flaky {
                e.flaky += 1;
            } else {
                e.failed += 1;
                e.last_failed_epoch = now;
            }
            e.last_epoch = now;
        }
        store_to(&cache::file(FILE), log);
    });
}

#[cfg(test)]
mod tests;
