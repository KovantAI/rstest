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
/// Kept per selection, so a run of a few files doesn't pass its short
/// collection off as the suite's. Same TTL as [`WALL_FILE`].
pub(crate) const COLLECT_FILE: &str = "collect.json";

/// Records by [`selection_key`](super::selection::selection_key) (the per-mode
/// walls add the worker count, see [`mode_key`]).
type Records<T> = Vec<(String, T)>;

/// A per-selection file as stored: `{"schema": 2, "runs": [[key, ..], ..]}`,
/// most recent first. Schema 1 held a single record that any run overwrote.
#[derive(Serialize, Deserialize)]
struct Keyed<T> {
    schema: u32,
    runs: Records<T>,
}

impl<T: Serialize + serde::de::DeserializeOwned> cache::Versioned for Keyed<T> {
    const SCHEMA: u32 = 2;
    fn schema(&self) -> u32 {
        self.schema
    }
}

fn load_keyed<T: Serialize + serde::de::DeserializeOwned>(path: &Path) -> Records<T> {
    cache::load_versioned::<Keyed<T>>(path)
        .map(|k| k.runs)
        .unwrap_or_default()
}

/// Update `key`'s record at `path` and move it to the front.
fn update_keyed<T: Default + Serialize + serde::de::DeserializeOwned>(
    path: &Path,
    key: &str,
    update: impl FnOnce(&mut T),
) {
    let mut runs = load_keyed::<T>(path);
    let mut record = match runs.iter().position(|(k, _)| k == key) {
        Some(i) => runs.remove(i).1,
        None => T::default(),
    };
    update(&mut record);
    runs.insert(0, (key.to_string(), record));
    runs.truncate(super::selection::SELECTIONS_KEPT);
    let _ = cache::store_versioned(path, &Keyed { schema: 2, runs });
}

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
struct Collect {
    secs: f64,
    epoch: u64,
}

/// Record this run's per-worker whole-suite collection seconds.
pub(crate) fn save_collect(selection: &str, secs: f64) {
    let epoch = crate::time::now_epoch_secs();
    cache::with_lock(|| {
        update_keyed(&cache::file(COLLECT_FILE), selection, |c: &mut Collect| {
            *c = Collect { secs, epoch }
        })
    });
}

/// The selection's last recorded per-worker collection seconds, if still
/// within the TTL.
pub(crate) fn load_collect(selection: &str) -> Option<f64> {
    let (now, ttl) = (crate::time::now_epoch_secs(), wall_ttl_secs());
    load_keyed::<Collect>(&cache::file(COLLECT_FILE))
        .into_iter()
        .find(|(k, _)| k == selection)
        .filter(|(_, c)| !wall_expired(c.epoch, now, ttl))
        .map(|(_, c)| c.secs)
}

/// The last parallel run's wall time per collection mode, so the automatic
/// lazy choice can see where lazy collection measured slower than full and
/// stop picking it. Kept per selection and worker count: one pair for all of
/// them lost the whole suite's record to the next run of a few files. Same TTL
/// as [`WALL_FILE`]: an aged-out record lets auto try lazy again.
pub(crate) const MODE_WALL_FILE: &str = "mode_wall.json";

/// One mode's last recorded run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct ModeWall {
    pub secs: f64,
    /// Tests the run reported: the suite may have changed size since.
    pub tests: usize,
    #[serde(default)]
    pub epoch: u64,
}

/// The last full- and lazy-collection runs, each `None` until recorded (or
/// once aged out).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct ModeWalls {
    pub full: Option<ModeWall>,
    pub lazy: Option<ModeWall>,
}

fn mode_key(selection: &str, workers: usize) -> String {
    format!("{selection}:{workers}")
}

/// Record a parallel run's wall time under its selection, worker count and
/// collection mode.
pub(crate) fn save_mode_wall(selection: &str, workers: usize, lazy: bool, secs: f64, tests: usize) {
    let path = cache::file(MODE_WALL_FILE);
    let wall = Some(ModeWall {
        secs,
        tests,
        epoch: crate::time::now_epoch_secs(),
    });
    cache::with_lock(|| {
        update_keyed(&path, &mode_key(selection, workers), |w: &mut ModeWalls| {
            *(if lazy { &mut w.lazy } else { &mut w.full }) = wall;
        });
    });
}

/// The selection's recorded per-mode walls at `workers`, aged-out ones
/// dropped.
pub(crate) fn load_mode_walls(selection: &str, workers: usize) -> ModeWalls {
    let key = mode_key(selection, workers);
    let mut walls = load_keyed::<ModeWalls>(&cache::file(MODE_WALL_FILE))
        .into_iter()
        .find(|(k, _)| *k == key)
        .map(|(_, w)| w)
        .unwrap_or_default();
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
