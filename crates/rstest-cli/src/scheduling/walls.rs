//! Whole-run timing aggregates, each aged out on a TTL: the suite's wall time
//! (`wall.json`, the monorepo planner's project weight), one worker's
//! collection seconds (`collect.json`) and the last wall per collection mode
//! (`mode_wall.json`), both read by auto-lazy.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::cache;

/// Per-project cost cache: `.rstest_cache/wall.json`. Unlike `durations.json`
/// (call phase only), this captures the whole suite's elapsed time and work
/// (fixture setup/teardown included), so the monorepo planner can weight a
/// fixture-bound project by its real cost rather than its near-zero call time.
/// See `mono::project_cost`.
pub(crate) const WALL_FILE: &str = "wall.json";

/// Recorded wall time plus the epoch it was stamped at, for TTL aging. A whole
/// suite aggregate has no per-file source to fingerprint the way durations do,
/// so it ages out on time instead (issue #18).
/// Stored as `{"schema": 1, "secs": .., "epoch": .., "work": ..}`; an
/// unversioned file from an older rstest reads as unrecorded.
#[derive(Clone, Copy, Serialize, Deserialize)]
struct Wall {
    schema: u32,
    secs: f64,
    /// Unix epoch when recorded. A 0 epoch (clock-before-1970) is never aged
    /// out.
    epoch: u64,
    /// `wall.json` only: the suite's work ([`Run::work_seconds`]). Absent in a
    /// file written before it was tracked.
    ///
    /// [`Run::work_seconds`]: crate::reporting::report::Run::work_seconds
    #[serde(default, skip_serializing_if = "Option::is_none")]
    work: Option<f64>,
}

const SCHEMA: u32 = 1;

impl cache::Versioned for Wall {
    const SCHEMA: u32 = SCHEMA;
    fn schema(&self) -> u32 {
        self.schema
    }
}

/// Record this run's total wall time and work for the project.
pub(crate) fn save_wall(secs: f64, work: f64) {
    save_stamped(WALL_FILE, secs, Some(work));
}

/// Seconds one full-collection worker spends collecting the whole suite: what
/// each worker saves under lazy collection, the budget auto-lazy weighs a long
/// pole against: the workers' median collection phase in the last full-
/// collection pool run (under that run's contention). Lazy runs leave it as is.
/// Same shape and TTL as [`WALL_FILE`].
pub(crate) const COLLECT_FILE: &str = "collect.json";

/// Record this run's per-worker whole-suite collection seconds.
pub(crate) fn save_collect(secs: f64) {
    save_stamped(COLLECT_FILE, secs, None);
}

/// The last recorded per-worker collection seconds, if still within the TTL.
pub(crate) fn load_collect() -> Option<f64> {
    load_stamped_in(&cache::dir(), COLLECT_FILE).map(|w| w.secs)
}

/// The last parallel run's wall time per collection mode, so the automatic
/// lazy choice can see where lazy collection measured slower than full and
/// stop picking it. Same TTL as [`WALL_FILE`]: an aged-out record lets auto
/// try lazy again.
pub(crate) const MODE_WALL_FILE: &str = "mode_wall.json";

/// One mode's last recorded run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct ModeWall {
    pub secs: f64,
    pub workers: usize,
    /// Tests the run reported: a narrowed run (paths, `-k`, a shard) is not
    /// comparable with a whole-suite one.
    pub tests: usize,
    #[serde(default)]
    pub epoch: u64,
    /// The run's [`selection_key`](super::selection::selection_key). Empty in
    /// a file written before it was tracked.
    #[serde(default)]
    pub selection: String,
}

/// The last full- and lazy-collection runs, each `None` until recorded (or
/// once aged out).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct ModeWalls {
    pub full: Option<ModeWall>,
    pub lazy: Option<ModeWall>,
}

/// `mode_wall.json` as stored: `{"schema": 1, "full": .., "lazy": ..}`.
#[derive(Serialize, Deserialize)]
struct StoredModeWalls {
    schema: u32,
    #[serde(flatten)]
    walls: ModeWalls,
}

impl cache::Versioned for StoredModeWalls {
    const SCHEMA: u32 = SCHEMA;
    fn schema(&self) -> u32 {
        self.schema
    }
}

fn load_mode_walls_from(path: &Path) -> ModeWalls {
    cache::load_versioned::<StoredModeWalls>(path)
        .map(|s| s.walls)
        .unwrap_or_default()
}

/// Record a parallel run's wall time under its collection mode.
pub(crate) fn save_mode_wall(
    lazy: bool,
    secs: f64,
    workers: usize,
    tests: usize,
    selection: String,
) {
    let path = cache::file(MODE_WALL_FILE);
    cache::with_lock(|| {
        let mut walls = load_mode_walls_from(&path);
        let w = Some(ModeWall {
            secs,
            workers,
            tests,
            epoch: crate::time::now_epoch_secs(),
            selection,
        });
        if lazy {
            walls.lazy = w;
        } else {
            walls.full = w;
        }
        let _ = cache::store_versioned(
            &path,
            &StoredModeWalls {
                schema: SCHEMA,
                walls,
            },
        );
    });
}

/// The recorded per-mode walls, aged-out ones dropped.
pub(crate) fn load_mode_walls() -> ModeWalls {
    let mut walls = load_mode_walls_from(&cache::file(MODE_WALL_FILE));
    let (now, ttl) = (crate::time::now_epoch_secs(), wall_ttl_secs());
    for w in [&mut walls.full, &mut walls.lazy] {
        if w.as_ref().is_some_and(|m| wall_expired(m.epoch, now, ttl)) {
            *w = None;
        }
    }
    walls
}

fn save_stamped(name: &str, secs: f64, work: Option<f64>) {
    let w = Wall {
        schema: SCHEMA,
        secs,
        epoch: crate::time::now_epoch_secs(),
        work,
    };
    let _ = cache::store_versioned(&cache::file(name), &w);
}

/// Seconds a recorded wall time stays usable. Override with
/// `RSTEST_WALL_TTL_DAYS`; `0` disables aging (keep forever).
fn wall_ttl_secs() -> u64 {
    parse_ttl_days(std::env::var("RSTEST_WALL_TTL_DAYS").ok())
}

/// Pure TTL parse: days string -> seconds, defaulting to 30 days when unset or
/// unparseable. Split out so the policy is testable without env.
fn parse_ttl_days(raw: Option<String>) -> u64 {
    const DEFAULT_DAYS: u64 = 30;
    raw.and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(DEFAULT_DAYS)
        .saturating_mul(24 * 60 * 60)
}

/// `max_age == 0` disables aging. A 0 `epoch` is never aged out; the next run
/// restamps it. `saturating_sub` keeps a future-epoch (skew)
/// entry rather than wiping it, matching `flakes::retain`.
fn wall_expired(epoch: u64, now: u64, max_age: u64) -> bool {
    max_age != 0 && epoch != 0 && now.saturating_sub(epoch) > max_age
}

/// Last run's work seconds from a project's cache dir, if recorded and still
/// within the TTL. Never under the wall: startup and collection are in no
/// test's or fixture's time, and a file without `work` has only the wall.
pub(crate) fn load_work_in(cache_dir: &Path) -> Option<f64> {
    load_stamped_in(cache_dir, WALL_FILE).map(|w| w.work.map_or(w.secs, |work| work.max(w.secs)))
}

fn load_stamped_in(cache_dir: &Path, name: &str) -> Option<Wall> {
    let w = cache::load_versioned::<Wall>(&cache_dir.join(name))?;
    (!wall_expired(w.epoch, crate::time::now_epoch_secs(), wall_ttl_secs())).then_some(w)
}

#[cfg(test)]
mod tests;
