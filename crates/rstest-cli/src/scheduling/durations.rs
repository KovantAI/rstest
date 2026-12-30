//! Per-test duration cache: `.rstest_cache/durations.json` at the rootdir.
//! Drives long-pole-first scheduling; absent or stale entries are harmless,
//! unknown tests just keep collection order.
//!
//! Each entry records its test's source file (`src`) and the sha256 of that
//! file's contents (`hash`) when it was timed (issue #18). That is how the cache
//! self-heals: on load an entry whose file no longer hashes the same (edited
//! body) or can't be read (deleted/renamed) is dropped, so a changed test
//! re-times on fresh numbers instead of scheduling on stale ones, and vanished
//! nodeids stop accumulating (the merge-on-write below only ever *added*). The
//! fingerprint is content, not mtime, so it survives a fresh `git clone` / CI
//! checkout and a branch switch that leaves the file's bytes alone. The
//! validation is a pure function of the working tree, which is stable for the
//! duration of a run, so every shard worker restoring the cache derives the
//! same snapshot — the determinism the sharder in `shard.rs` relies on.
//!
//! `src` is stored per entry because nodeids are relative to pytest's rootdir,
//! which only the run that timed a test knows (it varies with `--rootdir`,
//! `-c` and the path arguments); a later load never has to guess it. It is kept
//! relative to the rootdir (the project the cache belongs to) so a cache restored
//! into a checkout at another path still resolves. An entry whose source the
//! run could not locate is stored untagged, like the pre-#18 bare timings: it
//! has no hash to check, so it is kept while its test file exists under the
//! rootdir.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::cache;
use crate::reporting::report::Run;

// Re-exported for `run/gates.rs`, which still names them through this module.
pub const FILE: &str = "durations.json";

/// A cached call duration, tagged with its source file and that file's content
/// hash when recorded. Both empty marks an untagged entry (a run that could not
/// locate the source), kept while its test file exists.
#[derive(Clone, Serialize, Deserialize)]
struct Timing {
    secs: f64,
    /// Source path, relative to the rootdir when it lies under the same root
    /// (possibly with `..`), else absolute.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    src: String,
    /// sha256 of the newline-normalized bytes, as `select::current_sha256`, so
    /// an LF checkout and an autocrlf CRLF one hash the same.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    hash: String,
    /// Seconds of the test's own (function-scoped) fixture setup, 0 when
    /// under [`MIN_SETUP_SECS`]; absent when never measured (an entry from an
    /// older build, or pulled from one). Kept apart from `secs` so the
    /// `--durations-regress` baseline stays the call alone; scheduling adds
    /// them ([`load_costs`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    setup: Option<f64>,
    /// The same for the test's own teardown. Absent when under
    /// [`MIN_SETUP_SECS`] too: unlike a setup, nothing else would fill it in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    teardown: Option<f64>,
}

/// Own fixture setup or teardown below this is stored as none: it changes no
/// schedule.
const MIN_SETUP_SECS: f64 = 0.001;

/// One timing to store: `(nodeid, call, own setup, own teardown)` seconds. A
/// `None` keeps what is already recorded.
type Learned = (String, f64, Option<f64>, Option<f64>);

impl Timing {
    fn untagged(secs: f64) -> Timing {
        Timing {
            secs,
            src: String::new(),
            hash: String::new(),
            setup: None,
            teardown: None,
        }
    }

    fn is_tagged(&self) -> bool {
        !self.src.is_empty() && !self.hash.is_empty()
    }
}

const SCHEMA: u32 = 1;

/// `durations.json` as stored: `{"schema": 1, "tests": {nodeid: Timing}}`.
/// An unversioned file from an older rstest reads as empty (start cold).
#[derive(Serialize, Deserialize)]
struct Stored {
    schema: u32,
    tests: HashMap<String, Timing>,
}

impl cache::Versioned for Stored {
    const SCHEMA: u32 = SCHEMA;
    fn schema(&self) -> u32 {
        self.schema
    }
}

/// Raw on-disk entries at `path` (missing/corrupt/other schema = empty), not
/// yet validated.
fn load_raw_from(path: &Path) -> HashMap<String, Timing> {
    cache::load_versioned::<Stored>(path)
        .map(|s| s.tests)
        .unwrap_or_default()
}

fn store_to(path: &Path, tests: HashMap<String, Timing>) {
    let _ = cache::store_versioned(
        path,
        &Stored {
            schema: SCHEMA,
            tests,
        },
    );
}

/// Content hash of `path`, or None if it can't be read (deleted/renamed).
/// Memoized for the process on `(len, mtime)`: `load` runs several times per
/// run (worker sizing, dispatch, sharding) and collection fingerprints the same
/// files again, so an unchanged file is read once and afterwards only
/// `stat`ed, while an edit (new len or mtime) is re-hashed, which keeps a
/// long-lived watch/serve process current.
pub(crate) fn content_hash(path: &Path) -> Option<String> {
    type Memo = HashMap<PathBuf, (u64, Option<SystemTime>, String)>;
    static MEMO: OnceLock<Mutex<Memo>> = OnceLock::new();
    let md = std::fs::metadata(path).ok()?;
    let key = (md.len(), md.modified().ok());
    let memo = MEMO.get_or_init(Default::default);
    if let Some((len, mtime, hash)) = memo.lock().ok()?.get(path) {
        if (*len, *mtime) == key {
            return Some(hash.clone());
        }
    }
    let hash = crate::cache::current_sha256(path)?;
    if let Ok(mut m) = memo.lock() {
        m.insert(path.to_path_buf(), (key.0, key.1, hash.clone()));
    }
    Some(hash)
}

/// `path` expressed relative to `base` (both absolute), walking up with `..`
/// past their common prefix. None when they share no root (another Windows
/// drive), in which case callers keep the absolute path.
pub(crate) fn relative_to(path: &Path, base: &Path) -> Option<PathBuf> {
    let (p, b): (Vec<Component>, Vec<Component>) =
        (path.components().collect(), base.components().collect());
    let common = p.iter().zip(&b).take_while(|(x, y)| x == y).count();
    if common == 0 {
        return None;
    }
    let mut rel: PathBuf = b[common..].iter().map(|_| Component::ParentDir).collect();
    rel.extend(&p[common..]);
    Some(rel)
}

/// A relative path with `/` separators on every platform, so a cache written
/// on Windows still resolves when restored on a POSIX runner (and vice versa;
/// Windows accepts `/` when joining).
fn slash_joined(rel: &Path) -> String {
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// `file` (absolute, or relative to `cwd`) relative to `root` when under it,
/// with `/` separators, so it matches the file part of the cached nodeids on
/// Windows too. Cached nodeids hang off pytest's rootdir, which need not be
/// the cwd: pass [`cache::base_dir`] as `root` for a cache lookup.
///
/// The walk yields canonical paths (it starts at the canonical rootdir) while
/// the cwd may be another spelling of the same dir: on Windows a `\\?\` long
/// path against GitHub's 8.3 `RUNNER~1` temp cwd. A plain prefix strip then
/// fails and lazy workers get an absolute path outside pytest's rootdir, whose
/// nodeids lose their file part (`::test_x[0]`) and collide across files.
pub(crate) fn file_key(file: &Path, cwd: &Path, root: &Path) -> String {
    crate::cache::relative_to(&cwd.join(file), root)
        .as_deref()
        .unwrap_or(file)
        .to_string_lossy()
        .replace('\\', "/")
}

/// What the run saw at collection time: pytest's own rootdir and the content
/// hash of each collected test file, taken as the file was collected. `save`
/// tags this run's timings with these rather than re-reading the files
/// afterwards, so a file edited mid-run leaves its timings tagged with the
/// pre-edit hash, and the next load drops them as stale. Empty on paths whose
/// worker reports no collection (the single-session run); `save` then reuses
/// the source a previous run recorded for the test, else stores it untagged.
#[derive(Default)]
pub struct Collected {
    rootdir: Option<PathBuf>,
    hashes: HashMap<PathBuf, Option<String>>,
}

impl Collected {
    /// Record pytest's rootdir (`config.rootpath`); the first report wins,
    /// since every worker runs the same session.
    pub fn set_rootdir(&mut self, rootdir: &str) {
        self.rootdir.get_or_insert_with(|| PathBuf::from(rootdir));
    }

    /// pytest's rootdir, when it differs from `anchored` (the rootdir rstest
    /// resolved itself and keyed the cache on). Cached nodeids are relative
    /// to pytest's, file lookups to rstest's: on a mismatch none match, and
    /// duration scheduling silently falls back to path order.
    pub fn rootdir_mismatch(&self, anchored: &Path) -> Option<&Path> {
        let real = self.rootdir.as_deref()?;
        let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        (canon(real) != canon(anchored)).then_some(real)
    }

    /// Hash the source file of each collected nodeid not seen yet. A no-op
    /// until the rootdir is known, since the ids are relative to it.
    pub fn record<'a>(&mut self, ids: impl IntoIterator<Item = &'a String>) {
        let Some(root) = &self.rootdir else {
            return;
        };
        for id in ids {
            let file = root.join(crate::text::nodeid_file(id));
            if let std::collections::hash_map::Entry::Vacant(slot) = self.hashes.entry(file) {
                let hash = content_hash(slot.key());
                slot.insert(hash);
            }
        }
    }

    /// Absolute source path of `id`, when the rootdir is known.
    fn source(&self, id: &str) -> Option<PathBuf> {
        Some(self.rootdir.as_ref()?.join(crate::text::nodeid_file(id)))
    }
}

/// The directory relative `src` paths in the cache hang off: the project
/// rootdir the cache belongs to (the cwd when none was resolved).
fn project_base() -> PathBuf {
    cache::base_dir()
}

/// Keep tagged entries whose source still hashes as recorded and untagged
/// ones whose test file still exists; drop edited bodies and vanished files.
/// `base` resolves a relative `src` and an id's file (the rootdir).
fn fresh(map: HashMap<String, Timing>, base: &Path) -> HashMap<String, Timing> {
    let mut check = Freshness::new(base);
    map.into_iter()
        .filter(|(id, t)| check.keep(id, t))
        .collect()
}

/// The validation `fresh` applies, per entry. Each source's current hash is
/// looked up once per pass, not once per entry: a parametrized suite holds
/// hundreds of thousands of entries over a few thousand files (pandas: 348k
/// over ~1.5k), and a stat + memo lookup per entry cost ~1s per load.
struct Freshness<'a> {
    base: &'a Path,
    current: HashMap<String, Option<String>>,
    exists: HashMap<String, bool>,
}

impl<'a> Freshness<'a> {
    fn new(base: &'a Path) -> Self {
        Freshness {
            base,
            current: HashMap::new(),
            exists: HashMap::new(),
        }
    }

    fn keep(&mut self, id: &str, t: &Timing) -> bool {
        if !t.is_tagged() {
            // No hash to check, but a live test's file exists under the
            // rootdir. One that doesn't was keyed under another rootdir (or
            // deleted): it never recurs, and kept forever it fails auto-lazy's
            // walk check (pandas' cache carried 177k such ids).
            let base = self.base;
            let file = crate::text::nodeid_file(id);
            return *self
                .exists
                .entry(file.to_string())
                .or_insert_with(|| base.join(file).exists());
        }
        // `src` is recorded as `rootdir/<the id's own file>`, relative to the
        // cache base when under it, so it always ends with the id's file. One
        // that doesn't was keyed under a different rootdir (a config change
        // re-rooted the project): that id never recurs, and its source still
        // hashing the same would keep it forever (pandas' cache carried 155k
        // such dead ids).
        if !Path::new(&t.src).ends_with(crate::text::nodeid_file(id)) {
            return false;
        }
        let hash = match self.current.get(&t.src) {
            Some(h) => h,
            None => {
                let h = content_hash(&self.base.join(&t.src));
                self.current.entry(t.src.clone()).or_insert(h)
            }
        };
        hash.as_deref() == Some(t.hash.as_str())
    }
}

/// A test's own setup or teardown seconds as the cache stores them: nothing
/// under [`MIN_SETUP_SECS`].
pub(crate) fn recorded_setup(secs: f64) -> f64 {
    match secs >= MIN_SETUP_SECS {
        true => (secs * 1e4).round() / 1e4,
        false => 0.0,
    }
}

/// Load→prune→fold `add`→write the cache at `path`. Each added
/// entry is tagged with its source: from `collected` when the run reported its
/// rootdir (hash as collected), else the source a previous run recorded for the
/// same id (hash as it is now), else left untagged. `base` is the rootdir that
/// relative `src` paths hang off. The caller holds the cache lock. Shared by
/// `save` and `overlay_remote_in`.
fn persist_to(path: &Path, add: impl Iterator<Item = Learned>, collected: &Collected, base: &Path) {
    // The run already parsed this file to schedule; reuse that unless it
    // changed since (another process saved: new len or mtime).
    let raw = Arc::unwrap_or_clone(parsed(path));
    let known: HashMap<String, String> = raw
        .iter()
        .filter(|(_, t)| !t.src.is_empty())
        .map(|(id, t)| (id.clone(), t.src.clone()))
        .collect();
    let mut cache = fresh(raw, base);
    for (id, secs, setup, teardown) in add {
        let prev = cache.get(&id);
        let setup = setup.map(recorded_setup).or_else(|| prev?.setup);
        let teardown = teardown
            .map(recorded_setup)
            .or_else(|| prev?.teardown)
            .filter(|&s| s > 0.0);
        let tagged = match collected.source(&id) {
            Some(abs) => {
                let hash = match collected.hashes.get(&abs) {
                    Some(h) => h.clone(),
                    None => content_hash(&abs),
                };
                let src = match relative_to(&abs, base) {
                    Some(rel) => slash_joined(&rel),
                    None => abs.to_string_lossy().into_owned(),
                };
                hash.map(|hash| (src, hash))
            }
            None => known.get(&id).and_then(|src| {
                let hash = content_hash(&base.join(src))?;
                Some((src.clone(), hash))
            }),
        };
        let t = match tagged {
            Some((src, hash)) => Timing {
                secs,
                src,
                hash,
                setup,
                teardown,
            },
            None => Timing {
                setup,
                teardown,
                ..Timing::untagged(secs)
            },
        };
        cache.insert(id, t);
    }
    if cache.is_empty() {
        return;
    }
    store_to(path, cache);
}
/// Sum of cached call durations in a project's cache dir.
/// The monorepo planner's fallback cost for caches written before wall tracking.
/// Not fingerprint-validated: `project` need not be the cwd, so its nodeid-
/// relative paths would not resolve here, and the sum is only a coarse weight.
pub fn sum_secs_in(cache_dir: &Path) -> Option<f64> {
    let s = cache::load_versioned::<Stored>(&cache_dir.join(FILE))?;
    Some(s.tests.values().map(|t| t.secs).sum())
}

/// Load the duration cache: nodeid -> call seconds, with stale and vanished
/// entries dropped (see the module and `fresh` docs).
pub fn load() -> HashMap<String, f64> {
    load_from(&cache::file(FILE))
}

/// [`load`] for scheduling: nodeid -> call plus own fixture setup and teardown
/// seconds, what the test occupies its worker for. A test whose time goes into
/// its function fixtures is a long pole too.
pub fn load_costs() -> HashMap<String, f64> {
    costs_from(&cache::file(FILE))
}

pub(crate) fn costs_from(path: &Path) -> HashMap<String, f64> {
    validated(path, |t| {
        Some(t.secs + t.setup.unwrap_or(0.0) + t.teardown.unwrap_or(0.0))
    })
}

/// The tests whose [`load_costs`] figure holds a measured own setup. The rest
/// cost no setup, so `--budget` adds their setup from the run history.
pub fn setup_measured() -> HashSet<String> {
    setup_measured_from(&cache::file(FILE))
}

fn setup_measured_from(path: &Path) -> HashSet<String> {
    validated(path, |t| t.setup).into_keys().collect()
}

/// `load` against an explicit `durations.json` path (missing/corrupt = empty).
pub fn load_from(path: &Path) -> HashMap<String, f64> {
    validated(path, |t| Some(t.secs))
}

fn validated(path: &Path, value: impl Fn(&Timing) -> Option<f64>) -> HashMap<String, f64> {
    let raw = parsed(path);
    let base = project_base();
    let mut check = Freshness::new(&base);
    raw.iter()
        .filter(|(id, t)| check.keep(id, t))
        .filter_map(|(id, t)| Some((id.clone(), value(t)?)))
        .collect()
}

/// The parsed file at `path`, memoized for the process on its `(len, mtime)`.
/// A run loads the cache 3-4 times (worker sizing, dispatch, sharding) and a
/// large suite's file is big (pandas: 112 MB, ~1s to parse), so the parse is
/// paid once; a rewrite (new len or mtime) parses again. Validation is NOT
/// memoized: `load_from` re-checks every load, so a long-lived watch/serve
/// process still drops the timings of a test file edited since.
fn parsed(path: &Path) -> Arc<HashMap<String, Timing>> {
    type Memo = HashMap<PathBuf, (u64, Option<SystemTime>, Arc<HashMap<String, Timing>>)>;
    static MEMO: OnceLock<Mutex<Memo>> = OnceLock::new();
    let Ok(md) = std::fs::metadata(path) else {
        return Arc::default();
    };
    let key = (md.len(), md.modified().ok());
    let memo = MEMO.get_or_init(Default::default);
    if let Some((len, mtime, map)) = memo.lock().ok().and_then(|m| m.get(path).cloned()) {
        if (len, mtime) == key {
            return map;
        }
    }
    let map = Arc::new(load_raw_from(path));
    if let Ok(mut m) = memo.lock() {
        m.insert(path.to_path_buf(), (key.0, key.1, map.clone()));
    }
    map
}

/// The cache as recorded, without fingerprint validation. The
/// `--durations-regress` baseline: a test in a file this change edited is
/// exactly the one whose old timing the gate must compare against, and a
/// vanished test cannot match any id in the current run anyway.
pub fn load_baseline() -> HashMap<String, f64> {
    secs_only(load_raw_from(&cache::file(FILE)))
}

fn secs_only(map: HashMap<String, Timing>) -> HashMap<String, f64> {
    map.into_iter().map(|(k, t)| (k, t.secs)).collect()
}

/// Record this run's call durations, tagged with the sources and hashes
/// `collected` took at collection time (see `Collected`). Only
/// [`Run::learned_timings`] and [`skipped_costs`]: a failed or
/// `--durations-regress`-flagged test keeps its previous timing.
pub fn save(run: &Run, collected: &Collected) {
    // Merge over the previous cache: tests not in this run keep old timings
    // (-k/-m filtered runs must not wipe the rest of the suite's data). `fresh`
    // prunes stale/vanished entries in the same pass, so the file self-heals on
    // disk, not only on read. Hold the cache lock across load→merge→write so a
    // concurrent process/shard sharing this cwd cache can't clobber the merge
    // with a stale snapshot.
    cache::with_lock(|| {
        let path = cache::file(FILE);
        let raw = load_raw_from(&path);
        let carried = regressed_baselines(&raw, run);
        persist_to(
            &path,
            run.learned_timings()
                .map(|(id, call, setup, td)| (id.clone(), call, Some(setup), Some(td)))
                .chain(carried)
                .chain(skipped_costs(&raw, run)),
            collected,
            &project_base(),
        );
    });
}

/// The recorded time of each test `--durations-regress` flagged, to write back
/// re-tagged with the file as collected. Leaving them out of the save is not
/// enough: when the same change edited the test's file, the prune drops the
/// old entry as stale, the next run has no baseline, and the regression passes.
fn regressed_baselines(raw: &HashMap<String, Timing>, run: &Run) -> Vec<Learned> {
    run.duration_regressed_nodeids()
        .filter_map(|id| {
            raw.get(id)
                .map(|t| (id.clone(), t.secs, t.setup, t.teardown))
        })
        .collect()
}

/// What this run's setup skips cost, for scheduling. The recorded call time
/// stays (a skip measured none), 0 for a test that never ran. An instant skip
/// is left out: it would only add to the known-test count the automatic lazy
/// choice reads, and drop the setup recorded when the test last ran. It does
/// replace an entry a slow skip left.
fn skipped_costs(raw: &HashMap<String, Timing>, run: &Run) -> Vec<Learned> {
    run.skipped_timings()
        .filter_map(|(id, setup, teardown)| {
            let call = raw.get(id).map(|t| t.secs);
            (setup.max(teardown) >= MIN_SETUP_SECS || call == Some(0.0))
                .then(|| (id.clone(), call.unwrap_or(0.0), Some(setup), Some(teardown)))
        })
        .collect()
}

/// Land remote-pulled durations into the cache at `path`. The remote stores
/// bare seconds (fingerprints are local-fs facts, meaningless across machines),
/// so a pulled entry takes the source the local cache already recorded for
/// that test, hashed as the file is now, and then self-heals locally like a
/// natively recorded one; a test the local cache has never timed lands
/// untagged. Remote wins on shared keys; stale locals are pruned in the same
/// pass. The caller holds the cache lock.
pub fn overlay_remote_in(
    path: &Path,
    remote: &HashMap<String, f64>,
    setups: &HashMap<String, f64>,
    teardowns: &HashMap<String, f64>,
) {
    persist_to(
        path,
        // A pulled test with no setup or teardown keeps the local one (an
        // older build's segment sent none).
        remote.iter().map(|(k, v)| {
            let (setup, teardown) = (setups.get(k).copied(), teardowns.get(k).copied());
            (k.clone(), *v, setup, teardown)
        }),
        &Collected::default(),
        &project_base(),
    );
}
#[cfg(test)]
mod tests;
