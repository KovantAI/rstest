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

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::reporting::history::History;

use crate::cache;
use crate::reporting::flakes::FlakeStats;
use crate::reporting::report::Run;

pub const FILE: &str = "durations.json";

/// A cached call duration, tagged with its source file and that file's content
/// hash when recorded. Both empty marks an untagged entry (legacy bare float,
/// or a run that could not locate the source), which is never invalidated.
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
    /// the two ([`load_costs`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    setup: Option<f64>,
}

/// Own fixture setup below this is stored as 0: it changes no schedule.
const MIN_SETUP_SECS: f64 = 0.001;

impl Timing {
    fn untagged(secs: f64) -> Timing {
        Timing {
            secs,
            src: String::new(),
            hash: String::new(),
            setup: None,
        }
    }

    fn is_tagged(&self) -> bool {
        !self.src.is_empty() && !self.hash.is_empty()
    }
}

/// Accepts both the tagged on-disk form and the legacy bare-float one, so an
/// upgrade reads old caches instead of discarding them. A JSON number can only
/// be `Bare` (a struct needs a map); an object can only be `Tagged`.
#[derive(Deserialize)]
#[serde(untagged)]
enum StoredTiming {
    Tagged(Timing),
    Bare(f64),
}

impl From<StoredTiming> for Timing {
    fn from(s: StoredTiming) -> Timing {
        match s {
            StoredTiming::Tagged(t) => t,
            StoredTiming::Bare(secs) => Timing::untagged(secs),
        }
    }
}

fn read_map(bytes: &[u8]) -> HashMap<String, Timing> {
    let raw: HashMap<String, StoredTiming> = serde_json::from_slice(bytes).unwrap_or_default();
    raw.into_iter().map(|(k, v)| (k, v.into())).collect()
}

/// Raw on-disk entries at `path` (missing/corrupt = empty), not yet validated.
fn load_raw_from(path: &Path) -> HashMap<String, Timing> {
    std::fs::read(path)
        .map(|b| read_map(&b))
        .unwrap_or_default()
}

/// Content hash of `path`, or None if it can't be read (deleted/renamed).
/// Memoized for the process on `(len, mtime)`: `load` runs several times per
/// run (worker sizing, dispatch, sharding) and collection fingerprints the same
/// files again, so an unchanged file is read once and afterwards only
/// `stat`ed, while an edit (new len or mtime) is re-hashed, which keeps a
/// long-lived watch/serve process current.
fn content_hash(path: &Path) -> Option<String> {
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
    let hash = crate::select::current_sha256(path)?;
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

/// Load→prune→fold `add` (id -> call seconds, own setup seconds; `None` keeps
/// the setup already recorded)→write the cache at `path`. Each added
/// entry is tagged with its source: from `collected` when the run reported its
/// rootdir (hash as collected), else the source a previous run recorded for the
/// same id (hash as it is now), else left untagged. `base` is the rootdir that
/// relative `src` paths hang off. The caller holds the cache lock. Shared by
/// `save` and `overlay_remote_in`.
fn persist_to(
    path: &Path,
    add: impl Iterator<Item = (String, f64, Option<f64>)>,
    collected: &Collected,
    base: &Path,
) {
    // The run already parsed this file to schedule; reuse that unless it
    // changed since (another process saved: new len or mtime).
    let raw = Arc::unwrap_or_clone(parsed(path));
    let known: HashMap<String, String> = raw
        .iter()
        .filter(|(_, t)| !t.src.is_empty())
        .map(|(id, t)| (id.clone(), t.src.clone()))
        .collect();
    let mut cache = fresh(raw, base);
    for (id, secs, setup) in add {
        let setup = match setup {
            Some(s) if s >= MIN_SETUP_SECS => Some((s * 1e4).round() / 1e4),
            Some(_) => Some(0.0),
            None => cache.get(&id).and_then(|t| t.setup),
        };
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
            },
            None => Timing {
                setup,
                ..Timing::untagged(secs)
            },
        };
        cache.insert(id, t);
    }
    if cache.is_empty() {
        return;
    }
    if let Ok(bytes) = serde_json::to_vec(&cache) {
        let _ = cache::write_atomic(path, &bytes);
    }
}

/// Per-project wall-clock cache: `.rstest_cache/wall.json`. Unlike
/// `durations.json` (call phase only), this captures the whole suite's elapsed
/// time — fixture setup/teardown included — so the monorepo planner can weight a
/// fixture-bound project by its real cost rather than its near-zero call time.
/// See `mono::project_cost`.
pub const WALL_FILE: &str = "wall.json";

/// Recorded wall time plus the epoch it was stamped at, for TTL aging. A whole
/// suite aggregate has no per-file source to fingerprint the way durations do,
/// so it ages out on time instead (issue #18).
#[derive(Clone, Copy, Serialize, Deserialize)]
struct Wall {
    secs: f64,
    /// Unix epoch when recorded. `#[serde(default)]` keeps a legacy bare-float
    /// file readable; a 0 epoch (legacy, or clock-before-1970) is never aged out
    /// — the next run restamps it with a real epoch, after which it ages
    /// normally, so an upgrade never drops a still-fresh wall for one run.
    #[serde(default)]
    epoch: u64,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StoredWall {
    Tagged(Wall),
    Bare(f64),
}

/// Record this run's total wall time for the project.
pub fn save_wall(secs: f64) {
    save_stamped(WALL_FILE, secs);
}

/// Seconds one full-collection worker spends collecting the whole suite: what
/// each worker saves under lazy collection, the budget auto-lazy weighs a long
/// pole against: the workers' median collection phase in the last full-
/// collection pool run (under that run's contention). Lazy runs leave it as is.
/// Same shape and TTL as [`WALL_FILE`].
pub const COLLECT_FILE: &str = "collect.json";

/// Record this run's per-worker whole-suite collection seconds.
pub fn save_collect(secs: f64) {
    save_stamped(COLLECT_FILE, secs);
}

/// The last recorded per-worker collection seconds, if still within the TTL.
pub fn load_collect() -> Option<f64> {
    load_stamped_in(&cache::dir(), COLLECT_FILE)
}

/// The last parallel run's wall time per collection mode, so the automatic
/// lazy choice can see where lazy collection measured slower than full and
/// stop picking it. Same TTL as [`WALL_FILE`]: an aged-out record lets auto
/// try lazy again.
pub const MODE_WALL_FILE: &str = "mode_wall.json";

/// One mode's last recorded run.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModeWall {
    pub secs: f64,
    pub workers: usize,
    /// Tests the run reported: a narrowed run (paths, `-k`, a shard) is not
    /// comparable with a whole-suite one.
    pub tests: usize,
    #[serde(default)]
    pub epoch: u64,
}

/// The last full- and lazy-collection runs, each `None` until recorded (or
/// once aged out).
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct ModeWalls {
    pub full: Option<ModeWall>,
    pub lazy: Option<ModeWall>,
}

/// Record a parallel run's wall time under its collection mode.
pub fn save_mode_wall(lazy: bool, secs: f64, workers: usize, tests: usize) {
    let path = cache::file(MODE_WALL_FILE);
    cache::with_lock(|| {
        let mut walls: ModeWalls = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let w = Some(ModeWall {
            secs,
            workers,
            tests,
            epoch: crate::time::now_epoch_secs(),
        });
        if lazy {
            walls.lazy = w;
        } else {
            walls.full = w;
        }
        if let Ok(bytes) = serde_json::to_vec(&walls) {
            let _ = cache::write_atomic(&path, &bytes);
        }
    });
}

/// The recorded per-mode walls, aged-out ones dropped.
pub fn load_mode_walls() -> ModeWalls {
    let mut walls: ModeWalls = std::fs::read(cache::file(MODE_WALL_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let (now, ttl) = (crate::time::now_epoch_secs(), wall_ttl_secs());
    for w in [&mut walls.full, &mut walls.lazy] {
        if w.is_some_and(|m| wall_expired(m.epoch, now, ttl)) {
            *w = None;
        }
    }
    walls
}

fn save_stamped(name: &str, secs: f64) {
    let w = Wall {
        secs,
        epoch: crate::time::now_epoch_secs(),
    };
    if let Ok(bytes) = serde_json::to_vec(&w) {
        let _ = cache::write_atomic(&cache::file(name), &bytes);
    }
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

/// `max_age == 0` disables aging. A 0 `epoch` (legacy/unstamped) is never aged
/// out; the next run restamps it. `saturating_sub` keeps a future-epoch (skew)
/// entry rather than wiping it, matching `flakes::retain`.
fn wall_expired(epoch: u64, now: u64, max_age: u64) -> bool {
    max_age != 0 && epoch != 0 && now.saturating_sub(epoch) > max_age
}

/// Last run's wall seconds from a project's cache dir, if recorded and still
/// within the TTL.
pub fn load_wall_in(cache_dir: &Path) -> Option<f64> {
    load_stamped_in(cache_dir, WALL_FILE)
}

fn load_stamped_in(cache_dir: &Path, name: &str) -> Option<f64> {
    let bytes = std::fs::read(cache_dir.join(name)).ok()?;
    let w: Wall = match serde_json::from_slice::<StoredWall>(&bytes).ok()? {
        StoredWall::Tagged(w) => w,
        StoredWall::Bare(secs) => Wall { secs, epoch: 0 },
    };
    (!wall_expired(w.epoch, crate::time::now_epoch_secs(), wall_ttl_secs())).then_some(w.secs)
}

/// Sum of cached call durations in a project's cache dir, tolerant of both
/// on-disk formats.
/// The monorepo planner's fallback cost for caches written before wall tracking.
/// Not fingerprint-validated: `project` need not be the cwd, so its nodeid-
/// relative paths would not resolve here, and the sum is only a coarse weight.
pub fn sum_secs_in(cache_dir: &Path) -> Option<f64> {
    let bytes = std::fs::read(cache_dir.join(FILE)).ok()?;
    Some(read_map(&bytes).values().map(|t| t.secs).sum())
}

/// Module/class fixture setup seconds per scope nodeid (one setup's mean),
/// for fixture-cost-aware dispatch. See `pool::dispatch::fixture_lead`.
pub const SCOPE_FILE: &str = "scope_costs.json";

/// Merge this run's session/package/module/class fixture setup costs over the
/// previous ones: a scope this run set up takes its new mean, the rest keep
/// theirs (a `-k` run must not forget the suite).
// ponytail: never pruned; a renamed module leaves a dead key that matches nothing.
pub fn save_scope_costs(run: &Run) {
    if run.scope_costs.is_empty() {
        return;
    }
    cache::with_lock(|| {
        overlay_scope_costs_in(
            &cache::file(SCOPE_FILE),
            run.scope_cost_means().map(|(k, v)| (k.clone(), v)),
        )
    });
}

/// Write `costs` over the scope costs saved at `path` (new values win). Also
/// lands a `--cache-pull`'s merged costs. The caller holds the cache lock.
pub fn overlay_scope_costs_in(path: &Path, costs: impl IntoIterator<Item = (String, f64)>) {
    let mut map = load_scope_costs_from(path);
    map.extend(costs);
    if let Ok(bytes) = serde_json::to_vec(&map) {
        let _ = cache::write_atomic(path, &bytes);
    }
}

/// The saved session/package/module/class fixture setup costs (empty when none or unreadable).
pub fn load_scope_costs() -> HashMap<String, f64> {
    load_scope_costs_from(&cache::file(SCOPE_FILE))
}

fn load_scope_costs_from(path: &Path) -> HashMap<String, f64> {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Load the duration cache: nodeid -> call seconds, with stale and vanished
/// entries dropped (see the module and `fresh` docs).
pub fn load() -> HashMap<String, f64> {
    load_from(&cache::file(FILE))
}

/// [`load`] for scheduling: nodeid -> call plus own fixture setup seconds,
/// what the test occupies its worker for. A test whose time goes into its
/// function fixtures is a long pole too.
pub fn load_costs() -> HashMap<String, f64> {
    costs_from(&cache::file(FILE))
}

pub(crate) fn costs_from(path: &Path) -> HashMap<String, f64> {
    validated(path, |t| Some(t.secs + t.setup.unwrap_or(0.0)))
}

/// The tests whose [`load_costs`] figure holds a measured own setup. The rest
/// cost their call alone, so `--budget` adds their setup from the run history.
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
/// [`Run::learned_timings`]: a failed or `--durations-regress`-flagged test
/// keeps its previous timing.
pub fn save(run: &Run, collected: &Collected) {
    // Merge over the previous cache: tests not in this run keep old timings
    // (-k/-m filtered runs must not wipe the rest of the suite's data). `fresh`
    // prunes stale/vanished entries in the same pass, so the file self-heals on
    // disk, not only on read. Hold the cache lock across load→merge→write so a
    // concurrent process/shard sharing this cwd cache can't clobber the merge
    // with a stale snapshot.
    cache::with_lock(|| {
        let path = cache::file(FILE);
        let carried = regressed_baselines(&load_raw_from(&path), run);
        persist_to(
            &path,
            run.learned_timings()
                .map(|(id, call, setup)| (id.clone(), call, Some(setup)))
                .chain(carried),
            collected,
            &project_base(),
        );
    });
}

/// The recorded time of each test `--durations-regress` flagged, to write back
/// re-tagged with the file as collected. Leaving them out of the save is not
/// enough: when the same change edited the test's file, the prune drops the
/// old entry as stale, the next run has no baseline, and the regression passes.
fn regressed_baselines(
    raw: &HashMap<String, Timing>,
    run: &Run,
) -> Vec<(String, f64, Option<f64>)> {
    run.duration_regressed_nodeids()
        .filter_map(|id| raw.get(id).map(|t| (id.clone(), t.secs, t.setup)))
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
) {
    persist_to(
        path,
        // A pulled test with no setup keeps the local one (an older build's
        // segment sent none).
        remote
            .iter()
            .map(|(k, v)| (k.clone(), *v, setups.get(k).copied())),
        &Collected::default(),
        &project_base(),
    );
}

/// Items with a cached duration above this run first, longest first.
pub const SLOW_THRESHOLD_SECS: f64 = 1.0;

/// Passing runs with a call time a test needs in the run history before
/// `--durations-regress` judges it against its distribution instead of its
/// last recorded time.
pub const HISTORY_MIN_RUNS: usize = 5;
/// Noise band: a time within `NOISE_MADS` scaled MADs of the median is normal.
const NOISE_MADS: f64 = 3.0;
/// Scales the MAD to a standard deviation for normally distributed times.
const MAD_SCALE: f64 = 1.4826;

/// One `--durations-regress` row.
#[derive(Debug, Clone, PartialEq)]
pub struct Regression {
    pub nodeid: String,
    /// What the test was compared against (see [`regressions`]).
    pub baseline: f64,
    pub new: f64,
    /// Passing runs `baseline` is the median of, when the history median
    /// was the baseline; `None` when it is the last recorded time.
    pub median_runs: Option<usize>,
    /// Top of the test's noise band, when the history had enough runs.
    pub ceiling: Option<f64>,
}

/// A test's passing (incl. flaky) call times in the history, or `None` under
/// [`HISTORY_MIN_RUNS`].
pub fn passing_calls(h: &History, nodeid: &str) -> Option<Vec<f64>> {
    let calls: Vec<f64> = h
        .series(nodeid)
        .iter()
        .filter(|(_, e)| crate::reporting::history::is_pass(e.outcome_name()))
        .filter_map(|(_, e)| e.call.map(f64::from))
        .collect();
    (calls.len() >= HISTORY_MIN_RUNS).then_some(calls)
}

/// A test's passing call times in the history as `(median, noise ceiling,
/// runs)`, or `None` under [`HISTORY_MIN_RUNS`].
fn history_baseline(h: &History, nodeid: &str) -> Option<(f64, f64, usize)> {
    let mut calls = passing_calls(h, nodeid)?;
    calls.sort_by(f64::total_cmp);
    let med = crate::explain::median(&calls)?;
    let mut dev: Vec<f64> = calls.iter().map(|x| (x - med).abs()).collect();
    dev.sort_by(f64::total_cmp);
    let mad = crate::explain::median(&dev)? * MAD_SCALE;
    Some((med, med + NOISE_MADS * mad, calls.len()))
}

/// --durations-regress rows, worst absolute growth first. A test regresses
/// when new >= ratio*baseline AND baseline >= 50ms AND growth >= 0.5s (jitter
/// floors).
///
/// With [`HISTORY_MIN_RUNS`] passing runs in the history, the baseline is the
/// larger of their median and the last recorded time in `baseline`, and the
/// time must also clear the test's noise band (median + 3 scaled MADs), so a
/// test that is always noisy doesn't flag on a normal slow run. The median
/// shrugs off old outliers; the last recorded time keeps the documented way
/// to accept an intended slowdown working: one run without the gate records
/// the new time, and the next gated run compares against it. With less
/// history the baseline is the last recorded time alone. Tests in neither
/// never flag.
pub fn regressions(
    run: &Run,
    baseline: &HashMap<String, f64>,
    history: &History,
    ratio: f64,
) -> Vec<Regression> {
    let absorbed: std::collections::HashSet<&String> = run.absorbed().map(|(id, _)| id).collect();
    let mut rows: Vec<Regression> = run
        .durations()
        // A wait the test before it left behind is not this test's slowdown.
        .filter(|(id, _)| !absorbed.contains(id))
        .filter_map(|(id, new)| {
            let last = baseline.get(id).copied();
            let (old, median_runs, ceiling) = match history_baseline(history, id) {
                Some((med, ceiling, n)) => match last {
                    Some(l) if l > med => (l, None, Some(ceiling)),
                    _ => (med, Some(n), Some(ceiling)),
                },
                None => (last?, None, None),
            };
            (old >= 0.05
                && new >= old * ratio
                && new - old >= 0.5
                && ceiling.is_none_or(|c| new > c))
            .then(|| Regression {
                nodeid: id.clone(),
                baseline: old,
                new,
                median_runs,
                ceiling,
            })
        })
        .collect();
    rows.sort_by(|a, b| (b.new - b.baseline).total_cmp(&(a.new - a.baseline)));
    rows
}

/// Build the dispatch order: slow long-poles first (individually, longest
/// first, so they spread across workers immediately), then everything else
/// in collection order (contiguous = module locality preserved).
pub fn dispatch_order(ids: &[String], cache: &HashMap<String, f64>) -> Vec<u64> {
    if cache.is_empty() {
        return (0..ids.len() as u64).collect();
    }
    let mut slow: Vec<(u64, f64)> = Vec::new();
    let mut rest: Vec<u64> = Vec::new();
    for (i, id) in ids.iter().enumerate() {
        match cache.get(id) {
            Some(&d) if d >= SLOW_THRESHOLD_SECS => slow.push((i as u64, d)),
            _ => rest.push(i as u64),
        }
    }
    slow.sort_by(|a, b| b.1.total_cmp(&a.1));
    slow.into_iter().map(|(i, _)| i).chain(rest).collect()
}

/// Most suspects fail-fast pulls to the front (and dispatches one at a time).
/// Bounds the damage of a mass failure: after one bad commit fails thousands
/// of tests, every later run would otherwise single-dispatch all of them for
/// the whole retention window. Suspects past the cap rejoin the clean tail.
pub const FAILFAST_SUSPECT_CAP: usize = 128;

/// Past this share of the run's tests, [`crate::select::NEAR_AFFECTED`] stops
/// ranking anything: a change to a core module reaches nearly every test, and
/// pulling them all forward is just the throughput order with worse packing.
pub const NEAR_AFFECTED_MAX_SHARE: f64 = 0.25;

/// What fail-fast ranks on besides durations: failure/flake records
/// (`flakes.json`), proximity to changed code ([`crate::select::near_changes`])
/// and co-failure partners ([`History::cofail`]). Empty = throughput order.
#[derive(Debug, Default)]
pub struct FailFastSignals {
    pub flakes: HashMap<String, FlakeStats>,
    pub near: HashMap<String, u8>,
    pub cofail: crate::reporting::history::CoFail,
}

/// A suspect whose failure follows an earlier suspect's this often is the
/// same failure cluster, so it doesn't lead alongside it.
pub const COFAIL_SHADOW_P: f32 = 0.8;

/// What [`failfast_order`] pulled to the front, per group.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct FailFastLead {
    pub failed: usize,
    pub near: usize,
    pub flaky: usize,
}

impl FailFastLead {
    pub fn len(&self) -> usize {
        self.failed + self.near + self.flaky
    }
}

/// Fail-fast dispatch order: surface a red as early as possible. Suspects go
/// first, in three groups:
/// 1. hard-failed on record, most recent failure first (`failed_epoch` desc,
///    so a test that failed last run beats one that failed often long ago),
///    then failure count;
/// 2. near a code change (`near`, from [`crate::select::near_changes`]), by
///    tier;
/// 3. flaky-only, most recent flake first, then flake count.
///
/// Full ties keep collection order (a same-run cohort stays module-contiguous).
/// A suspect that nearly always fails with one ranked ahead of it
/// ([`COFAIL_SHADOW_P`]) moves behind the other suspects, so the lead covers
/// distinct failures first. At most [`FAILFAST_SUSPECT_CAP`] suspects lead. Everything after is exactly
/// [`dispatch_order`]: long poles longest-first, then collection order, so
/// clean tests keep module locality and workers still pack. Returns the order
/// and what the suspect lead is made of; the caller dispatches that lead and
/// the long poles behind it one test at a time. Only ids passing `include` are
/// returned. Pairs with `--maxfail`/`-x` for true early exit.
pub fn failfast_order(
    ids: &[String],
    cache: &HashMap<String, f64>,
    signals: &FailFastSignals,
    include: impl Fn(u64) -> bool,
) -> (Vec<u64>, FailFastLead) {
    let FailFastSignals {
        flakes,
        near,
        cofail,
    } = signals;
    // Filter (shard / serial) BEFORE ranking and capping, so the cap and the
    // affected share count only tests this run will actually dispatch.
    let included: Vec<u64> = (0..ids.len() as u64).filter(|&i| include(i)).collect();
    let class = suspects(ids, flakes, near, &included);
    let (mut suspects, mut clean): (Vec<u64>, Vec<u64>) = included
        .into_iter()
        .partition(|&i| class[i as usize].is_some());
    // Stable: full ties keep collection order.
    suspects.sort_by_cached_key(|&i| {
        let f = flakes.get(&ids[i as usize]).copied().unwrap_or_default();
        match class[i as usize] {
            Some(Suspect::Near(tier)) => (1, tier, Reverse(0), Reverse(0), Reverse(0)),
            // Recency: last hard failure for failed tests, last flake otherwise.
            g => {
                let recency = if f.failed > 0 {
                    f.failed_epoch()
                } else {
                    f.last_epoch
                };
                (
                    if g == Some(Suspect::Flaky) { 2 } else { 0 },
                    0,
                    Reverse(recency),
                    Reverse(f.failed),
                    Reverse(f.flaky),
                )
            }
        }
    });
    // One test per co-failure cluster first: a suspect that nearly always
    // fails along with one already ahead of it goes behind the rest of the
    // lead (and is the first to fall past the cap).
    let mut shadowed: HashSet<&str> = HashSet::new();
    let (mut first, mut behind) = (Vec::new(), Vec::new());
    for i in suspects {
        let id = ids[i as usize].as_str();
        if shadowed.contains(id) {
            behind.push(i);
            continue;
        }
        let partners = cofail.get(id).into_iter().flatten();
        shadowed.extend(
            partners
                .filter(|(_, p)| *p >= COFAIL_SHADOW_P)
                .map(|(b, _)| b.as_str()),
        );
        first.push(i);
    }
    first.extend(behind);
    let mut suspects = first;
    if suspects.len() > FAILFAST_SUSPECT_CAP {
        clean.extend(suspects.drain(FAILFAST_SUSPECT_CAP..));
        clean.sort_unstable();
    }
    let mut lead = FailFastLead::default();
    for &i in &suspects {
        match class[i as usize] {
            Some(Suspect::Failed) => lead.failed += 1,
            Some(Suspect::Near(_)) => lead.near += 1,
            _ => lead.flaky += 1,
        }
    }
    // Clean tail: reuse throughput ordering over the clean subset.
    let clean_ids: Vec<String> = clean.iter().map(|&i| ids[i as usize].clone()).collect();
    let order = suspects
        .into_iter()
        .chain(
            dispatch_order(&clean_ids, cache)
                .into_iter()
                .map(|j| clean[j as usize]),
        )
        .collect();
    (order, lead)
}

/// Why [`failfast_order`] leads a test, and how [`budget_select`] ranks it.
/// Ordered as they lead: hard-failed, then near a change (closest tier
/// first), then flaky.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Suspect {
    Failed,
    Near(u8),
    Flaky,
}

/// `id`'s [`crate::select::near_changes`] tier: its own nodeid where the
/// coverage map is that precise, else its file's.
fn near_tier(near: &HashMap<String, u8>, id: &str) -> Option<u8> {
    near.get(id)
        .or_else(|| near.get(crate::text::nodeid_file(id)))
        .copied()
}

/// Each test's [`Suspect`] class, indexed like `ids` (`None` = clean, or not in
/// `included`). A hard failure outranks proximity. Past
/// [`NEAR_AFFECTED_MAX_SHARE`] of `included`, the affected tier ranks nothing.
fn suspects(
    ids: &[String],
    flakes: &HashMap<String, FlakeStats>,
    near: &HashMap<String, u8>,
    included: &[u64],
) -> Vec<Option<Suspect>> {
    use crate::select::NEAR_AFFECTED;
    let affected = included
        .iter()
        .filter(|&&i| near_tier(near, &ids[i as usize]) == Some(NEAR_AFFECTED))
        .count();
    let max_tier = if affected as f64 > included.len() as f64 * NEAR_AFFECTED_MAX_SHARE {
        NEAR_AFFECTED - 1
    } else {
        NEAR_AFFECTED
    };
    let mut class = vec![None; ids.len()];
    for &i in included {
        let id = ids[i as usize].as_str();
        let f = flakes.get(id);
        class[i as usize] = match near_tier(near, id).filter(|&t| t <= max_tier) {
            _ if f.is_some_and(|f| f.failed > 0) => Some(Suspect::Failed),
            Some(t) => Some(Suspect::Near(t)),
            None if f.is_some_and(|f| f.flaky > 0) => Some(Suspect::Flaky),
            None => None,
        };
    }
    class
}

/// What [`budget_select`] picked, and why, for the summary line.
#[derive(Debug, Default, PartialEq)]
pub struct BudgetPick {
    /// Indices into `ids` to run.
    pub keep: std::collections::HashSet<u64>,
    /// Estimated wall seconds of the picked tests on the pool, the session
    /// fixtures' per-worker cost included.
    pub est_secs: f64,
    /// Tests the budget chose from (those passing `include`).
    pub candidates: usize,
    /// Picked from a test file changed since the base (always run).
    pub changed: usize,
    pub failed: usize,
    /// Picked for reaching a changed source file.
    pub near: usize,
    pub flaky: usize,
    /// Picked with no signal, shortest first, to use what was left.
    pub fill: usize,
    /// No candidate has a recorded duration, so there is nothing to estimate
    /// from: every candidate is kept.
    pub cold: bool,
}

/// `--budget`: the tests most worth running in `budget_secs` of wall time on
/// `workers` workers. Only ids passing `include` (shard bucket, incremental
/// skips) are candidates.
///
/// - Tests in a test file changed since the base (`near` tiers
///   [`crate::select::NEAR_DIRTY_TEST`] and [`crate::select::NEAR_TEST`])
///   always run, over budget or not.
/// - Then the [`Suspect`] groups, in [`failfast_order`]'s order: hard-failed,
///   reaching a changed source file, flaky. Within a group, cheapest first:
///   the group sets the risk, so the cheapest test is the most risk per second.
/// - Then clean tests, shortest first, while they fit.
///
/// A test costs its `cost` (call + own setup seconds; a test with none costs
/// the candidates' median) plus, the first time a picked test needs them, its
/// module's and classes' fixture setup from `scope_costs`, once, and its
/// packages', once per worker. The session's (key `""`) comes off every
/// worker's budget up front. A test that doesn't fit is passed over, and
/// cheaper ones after it can still be picked.
#[allow(clippy::too_many_arguments)]
pub fn budget_select(
    ids: &[String],
    cost: &HashMap<String, f64>,
    scope_costs: &HashMap<String, f64>,
    flakes: &HashMap<String, FlakeStats>,
    near: &HashMap<String, u8>,
    budget_secs: f64,
    workers: usize,
    include: impl Fn(u64) -> bool,
) -> BudgetPick {
    use crate::select::NEAR_TEST;
    let included: Vec<u64> = (0..ids.len() as u64).filter(|&i| include(i)).collect();
    let mut pick = BudgetPick {
        candidates: included.len(),
        ..Default::default()
    };
    let mut known: Vec<f64> = included
        .iter()
        .filter_map(|&i| cost.get(&ids[i as usize]).copied())
        .collect();
    if known.is_empty() {
        pick.cold = !included.is_empty();
        pick.keep = included.into_iter().collect();
        return pick;
    }
    known.sort_by(f64::total_cmp);
    let median = known[known.len() / 2];
    let own = |i: u64| cost.get(&ids[i as usize]).copied().unwrap_or(median);
    let workers = workers.max(1) as f64;
    let session = scope_costs.get("").copied().unwrap_or(0.0);
    // Worker-seconds still free after the session setup, those spent, and the
    // scopes already paid for.
    struct Spend {
        left: f64,
        used: f64,
        paid: std::collections::HashSet<String>,
    }
    let mut st = Spend {
        left: (budget_secs - session) * workers,
        used: 0.0,
        paid: std::collections::HashSet::new(),
    };
    // The saved scopes `i` sets up besides the session, each with its cost in
    // worker-seconds: a package is set up on every worker that reaches it. A
    // package at the rootdir has the session's nodeid "", so it is costed
    // with the session.
    let scopes_of = |i: u64| -> Vec<(&str, f64)> {
        let id = ids[i as usize].as_str();
        let file = Path::new(crate::text::nodeid_file(id));
        let packages = file
            .ancestors()
            .skip(1)
            .filter_map(|dir| dir.to_str().filter(|d| !d.is_empty()))
            .map(|k| (k, workers));
        let nodes = id.match_indices("::").map(|(pos, _)| (&id[..pos], 1.0));
        packages
            .chain(nodes)
            .filter_map(|(k, per)| {
                scope_costs
                    .get_key_value(k)
                    .map(|(k, &c)| (k.as_str(), c * per))
            })
            .collect()
    };
    let added = |i: u64, paid: &std::collections::HashSet<String>| {
        own(i)
            + scopes_of(i)
                .iter()
                .filter(|(k, _)| !paid.contains(*k))
                .map(|(_, c)| c)
                .sum::<f64>()
    };
    let take = |i: u64, force: bool, st: &mut Spend, pick: &mut BudgetPick| {
        let c = added(i, &st.paid);
        if !force && c > st.left {
            return false;
        }
        st.left -= c;
        st.used += c;
        st.paid
            .extend(scopes_of(i).into_iter().map(|(k, _)| k.to_string()));
        pick.keep.insert(i);
        true
    };
    let class = suspects(ids, flakes, near, &included);
    let (changed, rest): (Vec<u64>, Vec<u64>) = included
        .into_iter()
        .partition(|&i| near_tier(near, &ids[i as usize]).is_some_and(|t| t <= NEAR_TEST));
    for i in changed {
        take(i, true, &mut st, &mut pick);
        pick.changed += 1;
    }
    let (mut ranked, mut clean): (Vec<u64>, Vec<u64>) =
        rest.into_iter().partition(|&i| class[i as usize].is_some());
    // Stable: ties keep collection order.
    ranked.sort_by(|&a, &b| {
        class[a as usize]
            .cmp(&class[b as usize])
            .then(own(a).total_cmp(&own(b)))
    });
    for i in ranked {
        if take(i, false, &mut st, &mut pick) {
            match class[i as usize] {
                Some(Suspect::Failed) => pick.failed += 1,
                Some(Suspect::Near(_)) => pick.near += 1,
                _ => pick.flaky += 1,
            }
        }
    }
    // Shortest first, counting the fixtures not yet paid for.
    let fill_key: HashMap<u64, f64> = clean.iter().map(|&i| (i, added(i, &st.paid))).collect();
    clean.sort_by(|a, b| fill_key[a].total_cmp(&fill_key[b]));
    for i in clean {
        if take(i, false, &mut st, &mut pick) {
            pick.fill += 1;
        }
    }
    pick.est_secs = session + st.used / workers;
    pick
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_cache_keeps_collection_order() {
        let ids: Vec<String> = (0..4).map(|i| format!("t{i}")).collect();
        assert_eq!(dispatch_order(&ids, &HashMap::new()), vec![0, 1, 2, 3]);
    }

    #[test]
    fn regression_rows_respect_floors() {
        let mut run = Run::default();
        for (id, d) in [
            ("t/a.py::slow", 2.0),         // 4x over 0.5s baseline -> flags
            ("t/a.py::micro", 0.02),       // baseline under 50ms floor
            ("t/a.py::brand_new", 3.0),    // absent from baseline
            ("t/a.py::small_growth", 0.9), // growth under 0.5s floor
        ] {
            run.record(
                None,
                crate::scheduling::proto::Report {
                    start: None,
                    stop: None,
                    nodeid: id.into(),
                    when: "call".into(),
                    outcome: "passed".into(),
                    duration: d,
                    longrepr: None,
                    wasxfail: false,
                    skip_reason: None,
                    cpu: None,
                    wide_setup: None,
                    thread_delta: None,
                    fd_delta: None,
                    sections: Vec::new(),
                    lineno: None,
                    subtest: false,
                    crash: None,
                    cause: None,
                    xfail_reason: None,
                    skip_location: None,
                    network: Vec::new(),
                    inputs: None,
                    fixtures: None,
                    marker_timeout: None,
                    no_rerun: false,
                    subtest_desc: None,
                    subtest_shown: false,
                    xleak: None,
                },
            );
        }
        let mut base = HashMap::new();
        base.insert("t/a.py::slow".to_string(), 0.5);
        base.insert("t/a.py::micro".to_string(), 0.005);
        base.insert("t/a.py::small_growth".to_string(), 0.42);
        let rows = regressions(&run, &base, &History::default(), 2.0);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].nodeid, "t/a.py::slow");
        assert_eq!(rows[0].baseline, 0.5);
        assert_eq!((rows[0].median_runs, rows[0].ceiling), (None, None));
    }

    fn call_report(id: &str, outcome: &str, d: f64) -> crate::scheduling::proto::Report {
        crate::scheduling::proto::Report {
            start: None,
            stop: None,
            nodeid: id.into(),
            when: "call".into(),
            outcome: outcome.into(),
            duration: d,
            longrepr: None,
            wasxfail: false,
            skip_reason: None,
            cpu: None,
            wide_setup: None,
            thread_delta: None,
            fd_delta: None,
            sections: Vec::new(),
            lineno: None,
            subtest: false,
            crash: None,
            cause: None,
            xfail_reason: None,
            skip_location: None,
            network: Vec::new(),
            inputs: None,
            fixtures: None,
            marker_timeout: None,
            no_rerun: false,
            subtest_desc: None,
            subtest_shown: false,
            xleak: None,
        }
    }

    /// One recorded run of a test: (outcome, call seconds).
    type Run1<'a> = (&'a str, Option<f32>);

    /// History where each test has the given runs.
    fn history_of(tests: &[(&str, &[Run1])]) -> History {
        use crate::reporting::history::{outcome_code, Entry, RunMeta};
        let mut h = History::default();
        let n = tests.iter().map(|(_, r)| r.len()).max().unwrap_or(0);
        for seq in 0..n as u64 {
            h.runs.push(RunMeta {
                seq,
                id: format!("r{seq}"),
                epoch: seq,
                commit: None,
                env: String::new(),
                fixtures: Vec::new(),
            });
        }
        for (id, runs) in tests {
            let series = runs
                .iter()
                .enumerate()
                .map(|(i, (o, call))| Entry {
                    run: i as u64,
                    outcome: outcome_code(o).unwrap(),
                    call: *call,
                    setup: 0.0,
                })
                .collect();
            h.tests.insert(id.to_string(), series);
        }
        h
    }

    #[test]
    fn regressions_judge_against_the_history_distribution() {
        let p = |c: f32| ("passed", Some(c));
        let noisy: &[Run1] = &[p(1.0), p(1.0), p(1.0), p(3.0), p(3.0), p(3.0), p(2.0)];
        let stable: &[Run1] = &[
            p(0.2),
            p(0.2),
            p(0.2),
            // Failed and regressed runs carry no usable call time.
            ("failed", Some(0.0001)),
            ("passed", None),
            p(0.2),
            p(0.2),
        ];
        let short: &[Run1] = &[p(0.2), p(0.2), p(0.2), p(0.2)];
        let h = history_of(&[
            ("t::noisy", noisy),
            ("t::stable", stable),
            ("t::short", short),
        ]);
        // Last recorded values: noisy's last fast run, stable's usual time,
        // and short's only signal.
        let base = HashMap::from([
            ("t::noisy".to_string(), 1.0),
            ("t::stable".to_string(), 0.2),
            ("t::short".to_string(), 0.2),
        ]);
        let mut run = Run::default();
        // noisy: median 2.0, normal up to 2 + 3 * 1.4826 = 6.45. 4.5s is 2x
        // the median and 4.5x its last run, but inside its usual spread.
        run.record(None, call_report("t::noisy", "passed", 4.5));
        // stable: median 0.2; the failed and time-less runs don't count.
        run.record(None, call_report("t::stable", "passed", 0.9));
        // short: 4 runs, under HISTORY_MIN_RUNS: judged on the last value.
        run.record(None, call_report("t::short", "passed", 0.8));
        let rows = regressions(&run, &base, &h, 2.0);
        let ids: Vec<&str> = rows.iter().map(|r| r.nodeid.as_str()).collect();
        assert_eq!(ids, ["t::stable", "t::short"]);
        assert_eq!(rows[0].baseline, 0.2_f32 as f64);
        assert_eq!(rows[0].median_runs, Some(5));
        assert_eq!(rows[1].median_runs, None);
        assert_eq!(rows[1].baseline, 0.2);

        // Past the noise band, the noisy test flags too.
        let mut run = Run::default();
        run.record(None, call_report("t::noisy", "passed", 7.0));
        let rows = regressions(&run, &base, &h, 2.0);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].baseline, 2.0);
        assert_eq!(rows[0].median_runs, Some(7));
        let ceiling = rows[0].ceiling.unwrap();
        assert!((ceiling - 6.4478).abs() < 1e-3, "{ceiling}");
    }

    #[test]
    fn regressions_accept_a_slowdown_recorded_by_an_ungated_run() {
        // Five fast runs, then one run without --durations-regress at 1.2s:
        // its time is in durations.json (and one slow sample in history).
        let p = |c: f32| ("passed", Some(c));
        let runs: &[Run1] = &[p(0.1), p(0.1), p(0.1), p(0.1), p(0.1), p(1.2)];
        let h = history_of(&[("t::poll", runs)]);
        let base = HashMap::from([("t::poll".to_string(), 1.2)]);
        let mut run = Run::default();
        run.record(None, call_report("t::poll", "passed", 1.25));
        // The documented way to accept an intended slowdown must still work:
        // the next gated run at the new speed passes.
        assert!(regressions(&run, &base, &h, 2.0).is_empty());
        // A further real regression past the accepted time still flags,
        // against the accepted value.
        let mut run = Run::default();
        run.record(None, call_report("t::poll", "passed", 3.0));
        let rows = regressions(&run, &base, &h, 2.0);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].baseline, 1.2);
        assert_eq!(rows[0].median_runs, None);
    }

    #[test]
    fn learned_timings_skip_failed_and_regressed() {
        let mut run = Run::default();
        run.record(None, call_report("t/a.py::ok", "passed", 0.3));
        run.record(None, call_report("t/a.py::red", "failed", 0.0002));
        run.record(None, call_report("t/a.py::slow", "passed", 1.0));
        let mut base = HashMap::new();
        base.insert("t/a.py::slow".to_string(), 0.1);
        base.insert("t/a.py::red".to_string(), 0.3);
        // The gate still sees every measured duration...
        assert_eq!(run.durations().count(), 3);
        let rows = regressions(&run, &base, &History::default(), 2.0);
        assert_eq!(rows.len(), 1);
        for r in &rows {
            run.mark_duration_regressed(&r.nodeid, r.baseline, r.new);
        }
        // ...but only the passing, non-regressed one is learned.
        let learned: Vec<(&String, f64)> =
            run.learned_timings().map(|(id, c, _)| (id, c)).collect();
        assert_eq!(learned, vec![(&"t/a.py::ok".to_string(), 0.3)]);
    }

    #[test]
    fn an_absorbed_wait_is_neither_learned_nor_judged() {
        let mut run = Run::default();
        run.record(None, call_report("t/a.py::next", "passed", 10.0));
        let base = HashMap::from([("t/a.py::next".to_string(), 0.5)]);
        // A 20x slowdown, but it was a wait `timeout` left behind.
        assert_eq!(regressions(&run, &base, &History::default(), 2.0).len(), 1);
        run.mark_absorbed("t/a.py::next", "t/a.py::timeout", 0.5);
        assert_eq!(regressions(&run, &base, &History::default(), 2.0), []);
        let learned: Vec<(&String, f64)> =
            run.learned_timings().map(|(id, c, _)| (id, c)).collect();
        assert_eq!(learned, vec![(&"t/a.py::next".to_string(), 0.5)]);
        // The report keeps what happened.
        assert_eq!(run.durations().next().map(|(_, d)| d), Some(10.0));
    }

    #[test]
    fn failfast_orders_failed_then_flaky_then_throughput_tail() {
        use crate::reporting::flakes::FlakeStats;
        let names: Vec<String> = ["failed", "flaky", "fast", "slow"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let cache = HashMap::from([("fast".to_string(), 0.1), ("slow".to_string(), 9.0)]);
        let flakes = HashMap::from([
            (
                "failed".to_string(),
                FlakeStats {
                    failed: 2,
                    ..Default::default()
                },
            ),
            (
                "flaky".to_string(),
                FlakeStats {
                    flaky: 3,
                    ..Default::default()
                },
            ),
        ]);
        // index 0=failed, 1=flaky, 2=fast, 3=slow
        // hard-failed first, then flaky, then the clean tail in throughput
        // order: the long pole first, then collection order.
        assert_eq!(
            failfast_order(
                &names,
                &cache,
                &FailFastSignals {
                    flakes: flakes.clone(),
                    ..Default::default()
                },
                |_| true
            )
            .0,
            vec![0, 1, 3, 2]
        );
    }

    #[test]
    fn failfast_prefers_recent_failure_over_stale_repeat_failure() {
        use crate::reporting::flakes::FlakeStats;
        let names: Vec<String> = ["stale", "recent", "recent_flaky"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let cache = HashMap::new();
        let flakes = HashMap::from([
            // Failed often, but long ago (and since fixed).
            (
                "stale".to_string(),
                FlakeStats {
                    failed: 5,
                    last_epoch: 100,
                    ..Default::default()
                },
            ),
            // Failed once, last run.
            (
                "recent".to_string(),
                FlakeStats {
                    failed: 1,
                    last_epoch: 900,
                    ..Default::default()
                },
            ),
            // Flaked last run: newer, but a flake still ranks below any failure.
            (
                "recent_flaky".to_string(),
                FlakeStats {
                    flaky: 4,
                    last_epoch: 1000,
                    ..Default::default()
                },
            ),
        ]);
        assert_eq!(
            failfast_order(
                &names,
                &cache,
                &FailFastSignals {
                    flakes: flakes.clone(),
                    ..Default::default()
                },
                |_| true
            )
            .0,
            vec![1, 0, 2]
        );
    }

    #[test]
    fn failfast_caps_suspects_and_keeps_cohort_in_collection_order() {
        use crate::reporting::flakes::FlakeStats;
        // A mass failure: every test failed in the same run (full tie), and a
        // later-collected test failed alone in a newer run.
        let n = FAILFAST_SUSPECT_CAP + 10;
        let names: Vec<String> = (0..n).map(|i| format!("m{}.py::t{i}", i % 3)).collect();
        let mut flakes: HashMap<String, FlakeStats> = names
            .iter()
            .map(|id| {
                (
                    id.clone(),
                    FlakeStats {
                        failed: 1,
                        last_epoch: 100,
                        ..Default::default()
                    },
                )
            })
            .collect();
        flakes.get_mut(&names[n - 1]).unwrap().last_epoch = 200;
        let order = failfast_order(
            &names,
            &HashMap::new(),
            &FailFastSignals {
                flakes: flakes.clone(),
                ..Default::default()
            },
            |_| true,
        )
        .0;
        assert_eq!(order.len(), n, "a permutation, nothing lost");
        // Newest failure leads, then the tied cohort in collection order
        // (no duration shuffling), capped; overflow rejoins in collection order.
        assert_eq!(order[0], (n - 1) as u64);
        let expected: Vec<u64> = std::iter::once((n - 1) as u64)
            .chain(0..(n - 1) as u64)
            .collect();
        assert_eq!(order, expected);
    }

    #[test]
    fn failfast_ranks_hard_failures_by_last_failure_not_last_flake() {
        use crate::reporting::flakes::FlakeStats;
        let names: Vec<String> = ["old_fail_new_flake", "new_fail"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let flakes = HashMap::from([
            // Hard-failed long ago, flaked last run.
            (
                "old_fail_new_flake".to_string(),
                FlakeStats {
                    failed: 1,
                    flaky: 1,
                    last_epoch: 1000,
                    last_failed_epoch: 100,
                },
            ),
            // Hard-failed more recently than the other's failure.
            (
                "new_fail".to_string(),
                FlakeStats {
                    failed: 1,
                    last_epoch: 900,
                    last_failed_epoch: 900,
                    ..Default::default()
                },
            ),
        ]);
        assert_eq!(
            failfast_order(
                &names,
                &HashMap::new(),
                &FailFastSignals {
                    flakes: flakes.clone(),
                    ..Default::default()
                },
                |_| true
            )
            .0,
            vec![1, 0]
        );
    }

    #[test]
    fn failfast_caps_after_filtering() {
        use crate::reporting::flakes::FlakeStats;
        // 2*CAP suspects; the filter keeps only odd indices (a shard). The cap
        // must count kept suspects, so all CAP kept ones lead.
        let n = 2 * FAILFAST_SUSPECT_CAP + 2;
        let names: Vec<String> = (0..n).map(|i| format!("a.py::t{i}")).collect();
        let flakes: HashMap<String, FlakeStats> = names
            .iter()
            .enumerate()
            .map(|(i, id)| {
                (
                    id.clone(),
                    FlakeStats {
                        failed: 1,
                        // Even (filtered-out) ones are newest: a pre-filter
                        // cap would spend every slot on them.
                        last_epoch: if i % 2 == 0 { 200 } else { 100 },
                        ..Default::default()
                    },
                )
            })
            .collect();
        let order = failfast_order(
            &names,
            &HashMap::new(),
            &FailFastSignals {
                flakes: flakes.clone(),
                ..Default::default()
            },
            |i| i % 2 == 1,
        )
        .0;
        assert_eq!(order.len(), n / 2);
        assert!(order.iter().all(|i| i % 2 == 1));
        let expected: Vec<u64> = (0..n as u64).filter(|i| i % 2 == 1).collect();
        assert_eq!(order, expected);
    }

    #[test]
    fn failfast_no_signal_matches_throughput_order() {
        use crate::reporting::flakes::FlakeStats;
        let names: Vec<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
        // Cold flakes.json: nothing to pull forward, so the order is exactly
        // the throughput one (long pole b first, then collection order).
        let cache = HashMap::from([("a".to_string(), 0.5), ("b".to_string(), 3.0)]);
        let flakes: HashMap<String, FlakeStats> = HashMap::new();
        assert_eq!(
            failfast_order(
                &names,
                &cache,
                &FailFastSignals {
                    flakes: flakes.clone(),
                    ..Default::default()
                },
                |_| true
            )
            .0,
            vec![1, 0, 2]
        );
        assert_eq!(
            failfast_order(
                &names,
                &cache,
                &FailFastSignals {
                    flakes: flakes.clone(),
                    ..Default::default()
                },
                |_| true
            )
            .0,
            dispatch_order(&names, &cache)
        );
    }

    #[test]
    fn failfast_ranks_near_changes_between_failed_and_flaky() {
        use crate::reporting::flakes::FlakeStats;
        use crate::select::{NEAR_AFFECTED, NEAR_DIRTY_TEST, NEAR_TEST};
        let names: Vec<String> = [
            "t/a.py::clean",
            "t/a.py::flaky",
            "t/b.py::affected",
            "t/c.py::committed",
            "t/d.py::dirty",
            "t/e.py::failed",
            "t/f.py::clean",
            "t/g.py::clean",
            "t/h.py::clean",
            "t/i.py::clean",
            "t/j.py::clean",
            "t/k.py::clean",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let flakes = HashMap::from([
            (
                "t/a.py::flaky".to_string(),
                FlakeStats {
                    flaky: 3,
                    ..Default::default()
                },
            ),
            (
                "t/e.py::failed".to_string(),
                FlakeStats {
                    failed: 1,
                    ..Default::default()
                },
            ),
        ]);
        // Whole files and a coverage-precise nodeid both match.
        let near = HashMap::from([
            ("t/b.py::affected".to_string(), NEAR_AFFECTED),
            ("t/c.py".to_string(), NEAR_TEST),
            ("t/d.py".to_string(), NEAR_DIRTY_TEST),
            // A hard failure outranks its own proximity.
            ("t/e.py".to_string(), NEAR_DIRTY_TEST),
        ]);
        let (order, lead) = failfast_order(
            &names,
            &HashMap::new(),
            &FailFastSignals {
                flakes,
                near,
                ..Default::default()
            },
            |_| true,
        );
        assert_eq!(&order[..5], &[5, 4, 3, 2, 1]);
        assert_eq!(
            lead,
            FailFastLead {
                failed: 1,
                near: 3,
                flaky: 1
            }
        );
        assert_eq!(&order[5..], &[0, 6, 7, 8, 9, 10, 11]);
    }

    #[test]
    fn failfast_drops_affected_tier_when_it_covers_too_much_of_the_run() {
        use crate::select::{NEAR_AFFECTED, NEAR_TEST};
        // A core-module change reaches 2 of 4 tests (> 25%): only the edited
        // test file still leads.
        let names: Vec<String> = ["a.py::t", "b.py::t", "c.py::t", "d.py::t"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let near = HashMap::from([
            ("b.py".to_string(), NEAR_AFFECTED),
            ("c.py".to_string(), NEAR_AFFECTED),
            ("d.py".to_string(), NEAR_TEST),
        ]);
        let (order, lead) = failfast_order(
            &names,
            &HashMap::new(),
            &FailFastSignals {
                near: near.clone(),
                ..Default::default()
            },
            |_| true,
        );
        assert_eq!((order, lead.len()), (vec![3, 0, 1, 2], 1));
        // The share counts only tests this run dispatches: with a.py filtered
        // out, the edited file alone still leads (2 of 3 affected).
        let (order, lead) = failfast_order(
            &names,
            &HashMap::new(),
            &FailFastSignals {
                near: near.clone(),
                ..Default::default()
            },
            |i| i != 0,
        );
        assert_eq!((order, lead.len()), (vec![3, 1, 2], 1));
    }

    #[test]
    fn failfast_near_changes_share_the_suspect_cap() {
        use crate::select::NEAR_TEST;
        let n = FAILFAST_SUSPECT_CAP + 10;
        let names: Vec<String> = (0..n).map(|i| format!("t{i}.py::t")).collect();
        let near: HashMap<String, u8> = names
            .iter()
            .map(|id| (crate::text::nodeid_file(id).to_string(), NEAR_TEST))
            .collect();
        let (order, lead) = failfast_order(
            &names,
            &HashMap::new(),
            &FailFastSignals {
                near: near.clone(),
                ..Default::default()
            },
            |_| true,
        );
        assert_eq!(lead.near, FAILFAST_SUSPECT_CAP);
        assert_eq!(order, (0..n as u64).collect::<Vec<_>>());
    }

    fn strs(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    fn secs(entries: &[(&str, f64)]) -> HashMap<String, f64> {
        entries.iter().map(|(k, v)| (k.to_string(), *v)).collect()
    }

    fn kept(pick: &BudgetPick) -> Vec<u64> {
        let mut k: Vec<u64> = pick.keep.iter().copied().collect();
        k.sort_unstable();
        k
    }

    #[test]
    fn budget_always_runs_changed_test_files_even_over_budget() {
        use crate::select::{NEAR_DIRTY_TEST, NEAR_TEST};
        let names = strs(&["a.py::t", "b.py::t", "c.py::t"]);
        let cost = secs(&[("a.py::t", 10.0), ("b.py::t", 1.0), ("c.py::t", 1.0)]);
        let near = HashMap::from([
            ("a.py".to_string(), NEAR_TEST),
            ("c.py::t".to_string(), NEAR_DIRTY_TEST),
        ]);
        // 0 workers counts as 1, never a division by zero.
        for workers in [0, 1] {
            let pick = budget_select(
                &names,
                &cost,
                &HashMap::new(),
                &HashMap::new(),
                &near,
                5.0,
                workers,
                |_| true,
            );
            assert_eq!(kept(&pick), vec![0, 2]);
            assert_eq!((pick.changed, pick.fill, pick.candidates), (2, 0, 3));
            assert_eq!(pick.est_secs, 11.0);
        }
    }

    #[test]
    fn budget_ranks_failed_near_flaky_then_fills_shortest_first() {
        use crate::reporting::flakes::FlakeStats;
        use crate::select::NEAR_AFFECTED;
        let names = strs(&[
            "a.py::clean",
            "b.py::flaky",
            "c.py::affected",
            "d.py::failed_dear",
            "e.py::failed_cheap",
            "f.py::clean_short",
        ]);
        let cost = secs(&[
            ("a.py::clean", 1.0),
            ("b.py::flaky", 1.0),
            ("c.py::affected", 1.0),
            ("d.py::failed_dear", 2.0),
            ("e.py::failed_cheap", 1.0),
            ("f.py::clean_short", 0.5),
        ]);
        let stats = |failed, flaky| FlakeStats {
            failed,
            flaky,
            ..Default::default()
        };
        let flakes = HashMap::from([
            ("b.py::flaky".to_string(), stats(0, 2)),
            ("d.py::failed_dear".to_string(), stats(1, 0)),
            ("e.py::failed_cheap".to_string(), stats(1, 0)),
        ]);
        let near = HashMap::from([("c.py".to_string(), NEAR_AFFECTED)]);
        let pick = |budget| {
            budget_select(
                &names,
                &cost,
                &HashMap::new(),
                &flakes,
                &near,
                budget,
                1,
                |_| true,
            )
        };
        // Both failures, and nothing else fits.
        let p = pick(3.0);
        assert_eq!(kept(&p), vec![3, 4]);
        assert_eq!((p.failed, p.near, p.flaky, p.fill), (2, 0, 0, 0));
        // Then the affected test. The flaky one (1s) no longer fits in the
        // 0.5s left, but the shortest clean test after it still does.
        let p = pick(4.5);
        assert_eq!(kept(&p), vec![2, 3, 4, 5]);
        assert_eq!((p.failed, p.near, p.flaky, p.fill), (2, 1, 0, 1));
        assert_eq!(p.est_secs, 4.5);
    }

    #[test]
    fn budget_costs_an_untimed_test_at_the_median() {
        let names = strs(&["a.py::t", "b.py::t", "c.py::t", "d.py::new"]);
        let cost = secs(&[("a.py::t", 1.0), ("b.py::t", 3.0), ("c.py::t", 2.0)]);
        let pick = budget_select(
            &names,
            &cost,
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            3.0,
            1,
            |_| true,
        );
        // Free, d.py::new would have fit; at the 2s median it loses the tie
        // with c.py::t on collection order.
        assert_eq!(kept(&pick), vec![0, 2]);
    }

    #[test]
    fn budget_pays_scope_fixtures_once_and_packages_and_session_per_worker() {
        let names = strs(&["pkg/m.py::t0", "pkg/m.py::t1", "pkg/m.py::TestK::t"]);
        let cost = secs(&[
            ("pkg/m.py::t0", 1.0),
            ("pkg/m.py::t1", 1.0),
            ("pkg/m.py::TestK::t", 1.0),
        ]);
        let scopes = secs(&[
            ("", 1.0),
            ("pkg", 1.0),
            ("pkg/m.py", 2.0),
            ("pkg/m.py::TestK", 1.0),
        ]);
        let pick = |budget| {
            budget_select(
                &names,
                &cost,
                &scopes,
                &HashMap::new(),
                &HashMap::new(),
                budget,
                2,
                |_| true,
            )
        };
        // 2 workers x (5s - 1s session) = 8 worker-seconds: t0 pays its own
        // 1, the module's 2 and the package's 1 on both workers (5); t1 only
        // its own 1; the class test its own 1 and the class's 1.
        let p = pick(5.0);
        assert_eq!(kept(&p), vec![0, 1, 2]);
        assert_eq!(p.est_secs, 5.0);
        // 7 worker-seconds: the class fixture no longer fits.
        assert_eq!(kept(&pick(4.5)), vec![0, 1]);
    }

    #[test]
    fn budget_spent_on_session_setup_runs_only_changed_files() {
        use crate::select::NEAR_TEST;
        let names = strs(&["a.py::t", "b.py::t"]);
        let cost = secs(&[("a.py::t", 1.0), ("b.py::t", 0.25)]);
        let near = HashMap::from([("a.py".to_string(), NEAR_TEST)]);
        let pick = budget_select(
            &names,
            &cost,
            &secs(&[("", 10.0)]),
            &HashMap::new(),
            &near,
            5.0,
            1,
            |_| true,
        );
        assert_eq!(kept(&pick), vec![0]);
        assert_eq!(pick.est_secs, 11.0);
    }

    #[test]
    fn budget_picks_only_from_included_and_keeps_all_when_cold() {
        let names = strs(&["a.py::t", "b.py::t", "c.py::t"]);
        let none = HashMap::new();
        let pick = budget_select(
            &names,
            &none,
            &none,
            &HashMap::new(),
            &HashMap::new(),
            1.0,
            1,
            |i| i != 1,
        );
        assert_eq!(kept(&pick), vec![0, 2]);
        assert!(pick.cold);
        assert_eq!(pick.candidates, 2);
        // Warm: the excluded test is never picked, even when it fits best.
        let cost = secs(&[("a.py::t", 1.0), ("b.py::t", 0.25), ("c.py::t", 1.0)]);
        let pick = budget_select(
            &names,
            &cost,
            &none,
            &HashMap::new(),
            &HashMap::new(),
            1.0,
            1,
            |i| i != 1,
        );
        assert_eq!(kept(&pick), vec![0]);
        assert!(!pick.cold);
        // Nothing to pick from is not a cold cache.
        let pick = budget_select(
            &names,
            &none,
            &none,
            &HashMap::new(),
            &HashMap::new(),
            1.0,
            1,
            |_| false,
        );
        assert_eq!(pick, BudgetPick::default());
    }

    #[test]
    fn failfast_puts_one_test_per_cofailure_cluster_first() {
        use crate::reporting::flakes::FlakeStats;
        let names: Vec<String> = ["a", "a_twin", "b", "a_loose"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let failed = |epoch| FlakeStats {
            failed: 1,
            last_epoch: epoch,
            ..Default::default()
        };
        // Newest failure first: a, a_twin, b, a_loose.
        let flakes = HashMap::from([
            ("a".to_string(), failed(40)),
            ("a_twin".to_string(), failed(30)),
            ("b".to_string(), failed(20)),
            ("a_loose".to_string(), failed(10)),
        ]);
        // a_twin fails nearly every time a does; a_loose only sometimes.
        let cofail = HashMap::from([(
            "a".to_string(),
            vec![("a_twin".to_string(), 0.9), ("a_loose".to_string(), 0.6)],
        )]);
        let signals = FailFastSignals {
            flakes,
            cofail,
            ..Default::default()
        };
        let (order, lead) = failfast_order(&names, &HashMap::new(), &signals, |_| true);
        assert_eq!(order, vec![0, 2, 3, 1]);
        assert_eq!(lead.failed, 4);
    }

    #[test]
    fn long_poles_first_longest_first() {
        let ids: Vec<String> = (0..5).map(|i| format!("t{i}")).collect();
        let mut cache = HashMap::new();
        cache.insert("t1".to_string(), 2.0);
        cache.insert("t3".to_string(), 9.0);
        cache.insert("t0".to_string(), 0.2); // under threshold: stays put
        assert_eq!(dispatch_order(&ids, &cache), vec![3, 1, 0, 2, 4]);
    }

    // --- invalidation --------------------------------------------------------

    #[test]
    fn read_map_accepts_legacy_bare_and_tagged() {
        // Legacy: bare floats -> untagged.
        let legacy = read_map(br#"{"a::t":1.5}"#);
        assert_eq!(legacy["a::t"].secs, 1.5);
        assert!(!legacy["a::t"].is_tagged());
        // Tagged: full object round-trips.
        let tagged = read_map(br#"{"a::t":{"secs":2.0,"src":"a.py","hash":"ab"}}"#);
        assert_eq!(tagged["a::t"].secs, 2.0);
        assert_eq!(
            (tagged["a::t"].src.as_str(), tagged["a::t"].hash.as_str()),
            ("a.py", "ab")
        );
        // Garbage degrades to empty, never a panic.
        assert!(read_map(b"not json").is_empty());
    }

    /// A unique temp dir standing in for the cwd / rootdir, so tests resolve
    /// real files without depending on the process cwd.
    fn temp_root(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "rstest-dur-{}-{}-{tag}",
            std::process::id(),
            crate::time::now_epoch_nanos()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn tagged(secs: f64, src: &str, hash: Option<String>) -> Timing {
        Timing {
            secs,
            src: src.to_string(),
            hash: hash.unwrap_or_default(),
            setup: None,
        }
    }

    fn collected_at(root: &Path, ids: &[&String]) -> Collected {
        let mut c = Collected::default();
        c.set_rootdir(root.to_str().unwrap());
        c.record(ids.iter().copied());
        c
    }

    #[test]
    fn rootdir_mismatch_names_pytests_rootdir_only_when_it_differs() {
        let root = temp_root("mismatch");
        let sub = root.join("tests");
        std::fs::create_dir_all(&sub).unwrap();
        let at = |dir: &Path| {
            let mut c = Collected::default();
            c.set_rootdir(dir.to_str().unwrap());
            c
        };
        assert_eq!(at(&root).rootdir_mismatch(&root), None);
        // pytest rooted below rstest's guess (`PYTEST_ADDOPTS=--rootdir=tests`).
        assert_eq!(at(&sub).rootdir_mismatch(&root), Some(sub.as_path()));
        assert_eq!(at(&root).rootdir_mismatch(&sub), Some(root.as_path()));
        // Same dir spelled through `..` still matches (canonical compare).
        assert_eq!(at(&sub.join("..")).rootdir_mismatch(&root), None);
        // No worker reported one (single-session run): nothing to compare.
        assert_eq!(Collected::default().rootdir_mismatch(&root), None);
    }

    #[test]
    fn fresh_keeps_matching_drops_changed_and_vanished() {
        let root = temp_root("keep");
        let file = root.join("test_a.py");
        std::fs::write(&file, b"def test_a(): pass\n").unwrap();
        let h = content_hash(&file);
        assert!(h.is_some());
        let one = || {
            HashMap::from([(
                "test_a.py::t".to_string(),
                tagged(1.0, "test_a.py", h.clone()),
            )])
        };

        // Matching hash survives.
        assert_eq!(fresh(one(), &root).len(), 1);

        // Same-size edit: only the content hash catches it. Bump the mtime so
        // the (len, mtime) memo sees the edit even where the clock tick is
        // coarser than the gap between the two writes (Windows).
        std::fs::write(&file, b"def test_a(): pas5\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(SystemTime::now() + std::time::Duration::from_secs(60))
            .unwrap();
        assert!(fresh(one(), &root).is_empty());

        // Deleted file -> dropped.
        std::fs::remove_file(&file).unwrap();
        assert!(fresh(one(), &root).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn own_fixture_setup_is_learned_apart_from_the_call_and_scheduled_with_it() {
        let root = temp_root("own-setup");
        let path = root.join("durations.json");
        let setup = |id: &str, d: f64, wide: Option<f64>| crate::scheduling::proto::Report {
            when: "setup".into(),
            wide_setup: wide,
            ..call_report(id, "passed", d)
        };
        // Ids under the crate dir (the tests' cwd), so they stay fresh.
        let (a, tiny) = ("src/lib.rs::a", "src/lib.rs::tiny");
        let mut run = Run::default();
        // First on its worker: 3s of setup, 2s of it the module's fixtures.
        run.record(None, setup(a, 3.0, Some(2.0)));
        run.record(None, call_report(a, "passed", 0.1));
        run.record(None, setup(tiny, 0.0004, None));
        run.record(None, call_report(tiny, "passed", 0.2));
        let save = |add: Vec<(String, f64, Option<f64>)>| {
            persist_to(
                &path,
                add.into_iter(),
                &Collected::default(),
                &project_base(),
            )
        };
        save(
            run.learned_timings()
                .map(|(id, call, setup)| (id.clone(), call, Some(setup)))
                .collect(),
        );
        let raw = load_raw_from(&path);
        assert_eq!(
            raw[a].setup,
            Some(1.0),
            "wide fixtures are not the test's own"
        );
        assert_eq!(
            raw[tiny].setup,
            Some(0.0),
            "a negligible setup is measured as 0"
        );
        // The call alone stays the regress baseline / explain figure;
        // scheduling costs the setup too.
        assert_eq!(load_from(&path)[a], 0.1);
        assert_eq!(costs_from(&path)[a], 1.1);
        assert_eq!(costs_from(&path)[tiny], 0.2);
        // An overlay without a setup (an older build's push) keeps the local one.
        save(vec![(a.to_string(), 0.25, None)]);
        assert_eq!(costs_from(&path)[a], 1.25);
        // One without a local one either leaves it unmeasured, for --budget to
        // fill from the history, as an entry written before setups were.
        let old = "src/lib.rs::old";
        save(vec![(old.to_string(), 0.3, None)]);
        assert_eq!(costs_from(&path)[old], 0.3);
        assert_eq!(
            setup_measured_from(&path),
            HashSet::from([a.to_string(), tiny.to_string()])
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn regressed_baseline_survives_an_edit_to_its_file() {
        // The change both edited test_a.py and slowed test_a.py::slow down: the
        // flagged test's old time must be written back under the new hash, not
        // pruned as stale, or the next --durations-regress run has no baseline.
        let root = temp_root("regressed");
        let file = root.join("test_a.py");
        std::fs::write(&file, b"def test_slow(): pass\n").unwrap();
        let old = content_hash(&file);
        let path = root.join("durations.json");
        let raw = HashMap::from([
            (
                "test_a.py::slow".to_string(),
                tagged(0.1, "test_a.py", old.clone()),
            ),
            ("test_a.py::ok".to_string(), tagged(0.2, "test_a.py", old)),
        ]);
        std::fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
        std::fs::write(&file, b"# edited\ndef test_slow(): pass\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(SystemTime::now() + std::time::Duration::from_secs(60))
            .unwrap();

        let mut run = Run::default();
        run.record(None, call_report("test_a.py::slow", "passed", 1.2));
        run.mark_duration_regressed("test_a.py::slow", 0.1, 1.2);
        let ids = ["test_a.py::slow".to_string()];
        let collected = collected_at(&root, &ids.iter().collect::<Vec<_>>());
        let carried = regressed_baselines(&load_raw_from(&path), &run);
        persist_to(
            &path,
            run.learned_timings()
                .map(|(id, call, setup)| (id.clone(), call, Some(setup)))
                .chain(carried),
            &collected,
            &root,
        );

        let after = fresh(load_raw_from(&path), &root);
        assert_eq!(after.get("test_a.py::slow").map(|t| t.secs), Some(0.1));
        // An unflagged test in the edited file is still pruned, to be re-timed.
        assert!(!after.contains_key("test_a.py::ok"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn fresh_survives_mtime_and_line_ending_changes() {
        // A fresh checkout restamps mtimes; autocrlf rewrites LF as CRLF. Neither
        // changes the (newline-normalized) content hash.
        let root = temp_root("mtime");
        let file = root.join("test_m.py");
        std::fs::write(&file, b"def test_m():\n    pass\n").unwrap();
        let h = content_hash(&file);
        std::fs::write(&file, b"def test_m():\r\n    pass\r\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1))
            .unwrap();
        let m = HashMap::from([("test_m.py::t".to_string(), tagged(1.0, "test_m.py", h))]);
        assert_eq!(fresh(m, &root).len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn fresh_keeps_untagged_entries_only_while_their_file_exists() {
        // No recorded source (legacy, or a run that could not locate it): no
        // hash to check, so kept while the id's file exists under the rootdir.
        // pandas 2026-11-16: 177k untagged ids keyed under another rootdir
        // (`tests/...` where the rootdir holds `venv/.../pandas/tests/...`)
        // were kept forever and made auto-lazy's walk check fail.
        let root = temp_root("untagged");
        std::fs::create_dir_all(root.join("pkg")).unwrap();
        std::fs::write(root.join("pkg/test_a.py"), b"a\n").unwrap();
        let m = HashMap::from([
            ("pkg/test_a.py::t".to_string(), Timing::untagged(1.0)),
            ("pkg/test_a.py::u[1]".to_string(), Timing::untagged(1.0)),
            ("tests/test_a.py::t".to_string(), Timing::untagged(1.0)),
        ]);
        let kept = fresh(m, &root);
        assert_eq!(kept.len(), 2);
        assert!(!kept.contains_key("tests/test_a.py::t"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn entry_keyed_under_another_rootdir_is_dropped() {
        // pandas 2026-11-03: re-rooting the project left 155k ids keyed under
        // the old rootdir (`corpus/work/pandas/venv/...::t`) whose `src`
        // (`venv/...`) still hashed the same, so they were kept forever and
        // parsed on every load. A valid entry's src ends with its id's file.
        let base = temp_root("reroot");
        std::fs::create_dir_all(base.join("pkg")).unwrap();
        std::fs::write(base.join("pkg/test_a.py"), b"a\n").unwrap();
        let hash = crate::select::current_sha256(&base.join("pkg/test_a.py")).unwrap();
        let tagged = |src: &str| Timing {
            secs: 1.0,
            src: src.into(),
            hash: hash.clone(),
            setup: None,
        };
        let map: HashMap<String, Timing> = [
            (
                "old/root/pkg/test_a.py::t".to_string(),
                tagged("pkg/test_a.py"),
            ),
            ("pkg/test_a.py::t".to_string(), tagged("pkg/test_a.py")),
            ("test_a.py::t".to_string(), tagged("pkg/test_a.py")), // rootdir below base
        ]
        .into();
        let kept = fresh(map, &base);
        assert!(!kept.contains_key("old/root/pkg/test_a.py::t"));
        assert!(kept.contains_key("pkg/test_a.py::t") && kept.contains_key("test_a.py::t"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn load_reparses_a_rewritten_file_and_revalidates_edits() {
        // The parse is memoized per process; neither a rewritten cache nor an
        // edited test file (a long-lived watch/serve process) may go stale.
        let base = temp_root("memo");
        std::fs::write(base.join("test_m.py"), b"v1\n").unwrap();
        let id = "test_m.py::t".to_string();
        let path = base.join(FILE);
        let run = collected_at(&base, &[&id]);
        persist_to(&path, [(id.clone(), 1.0, None)].into_iter(), &run, &base);
        assert_eq!(secs_only(fresh(load_raw_from(&path), &base))[&id], 1.0);
        assert_eq!(parsed(&path)[&id].secs, 1.0);
        persist_to(&path, [(id.clone(), 2.5, None)].into_iter(), &run, &base);
        assert_eq!(parsed(&path)[&id].secs, 2.5, "rewrite re-parsed");
        let mut check = Freshness::new(&base);
        assert!(check.keep(&id, &parsed(&path)[&id]));
        std::fs::write(base.join("test_m.py"), b"v2, edited\n").unwrap();
        let mut check = Freshness::new(&base);
        assert!(
            !check.keep(&id, &parsed(&path)[&id]),
            "edited file invalidates"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn entries_from_different_rootdirs_coexist() {
        // Two runs with different rootdirs (no ini, different path args) record
        // the same relative nodeid shape; each entry carries its own source, so
        // the second save must not prune the first.
        let base = temp_root("roots");
        for pkg in ["pkg_a/tests", "pkg_b/tests"] {
            std::fs::create_dir_all(base.join(pkg)).unwrap();
        }
        std::fs::write(base.join("pkg_a/tests/test_x.py"), b"a\n").unwrap();
        std::fs::write(base.join("pkg_b/tests/test_y.py"), b"b\n").unwrap();
        let path = base.join(FILE);
        let (x, y) = ("test_x.py::t".to_string(), "test_y.py::t".to_string());
        let run_a = collected_at(&base.join("pkg_a/tests"), &[&x]);
        persist_to(&path, [(x.clone(), 1.0, None)].into_iter(), &run_a, &base);
        let run_b = collected_at(&base.join("pkg_b/tests"), &[&y]);
        persist_to(&path, [(y.clone(), 2.0, None)].into_iter(), &run_b, &base);

        let raw = load_raw_from(&path);
        assert_eq!(
            raw[&x].src, "pkg_a/tests/test_x.py",
            "stored relative to the cwd"
        );
        let got = secs_only(fresh(raw, &base));
        assert_eq!((got[&x], got[&y]), (1.0, 2.0));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn source_above_cwd_is_stored_with_parent_components() {
        // Run from a subdirectory with the rootdir above it.
        let root = temp_root("above");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("test_r.py"), b"r\n").unwrap();
        let id = "test_r.py::t".to_string();
        let cwd = root.join("sub");
        let path = cwd.join(FILE);
        persist_to(
            &path,
            [(id.clone(), 1.0, None)].into_iter(),
            &collected_at(&root, &[&id]),
            &cwd,
        );
        let raw = load_raw_from(&path);
        assert_eq!(raw[&id].src, "../test_r.py");
        assert_eq!(fresh(raw, &cwd).len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn save_without_rootdir_reuses_known_source_else_untagged() {
        // Single-session / remote overlay: no collection report. A test with a
        // previously recorded source keeps being validated; a new one lands
        // untagged and is kept rather than dropped on the next load.
        let root = temp_root("norootdir");
        std::fs::write(root.join("test_k.py"), b"k\n").unwrap();
        std::fs::write(root.join("test_n.py"), b"n\n").unwrap();
        let (k, n) = ("test_k.py::t".to_string(), "test_n.py::t".to_string());
        let path = root.join(FILE);
        persist_to(
            &path,
            [(k.clone(), 1.0, None)].into_iter(),
            &collected_at(&root, &[&k]),
            &root,
        );
        persist_to(
            &path,
            [(k.clone(), 3.0, None), (n.clone(), 4.0, None)].into_iter(),
            &Collected::default(),
            &root,
        );
        let raw = load_raw_from(&path);
        assert!(raw[&k].is_tagged() && raw[&k].secs == 3.0);
        assert!(!raw[&n].is_tagged());
        assert_eq!(fresh(raw, &root).len(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn save_tags_with_collection_time_hash() {
        // A file edited after collection: its timing is tagged with the
        // pre-edit hash, so the next load drops it. A touched-but-unchanged
        // file keeps its timing.
        let root = temp_root("collected");
        std::fs::write(root.join("test_e.py"), b"def test_e(): pass\n").unwrap();
        std::fs::write(root.join("test_s.py"), b"def test_s(): pass\n").unwrap();
        let (e, s) = ("test_e.py::t".to_string(), "test_s.py::t".to_string());
        let collected = collected_at(&root, &[&e, &s]);

        std::fs::write(root.join("test_e.py"), b"def test_e(): return 1\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(root.join("test_s.py"))
            .unwrap()
            .set_modified(SystemTime::now() + std::time::Duration::from_secs(60))
            .unwrap();

        let path = root.join(FILE);
        persist_to(
            &path,
            [(e, 1.0, None), (s.clone(), 2.0, None)].into_iter(),
            &collected,
            &root,
        );
        let got = secs_only(fresh(load_raw_from(&path), &root));
        assert_eq!(got.len(), 1, "test edited after collection re-times");
        assert_eq!(got[&s], 2.0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn collected_ignores_ids_before_rootdir_is_known() {
        let mut c = Collected::default();
        c.record([&"test_x.py::t".to_string()]);
        assert!(c.hashes.is_empty());
    }

    #[test]
    fn relative_to_walks_up_and_down() {
        let r = |p: &str, b: &str| relative_to(Path::new(p), Path::new(b));
        assert_eq!(r("/a/b/c.py", "/a"), Some(PathBuf::from("b/c.py")));
        assert_eq!(r("/a/c.py", "/a/b"), Some(PathBuf::from("../c.py")));
        assert_eq!(
            r("/a/x/c.py", "/a/b/d"),
            Some(PathBuf::from("../../x/c.py"))
        );
    }

    #[test]
    fn wall_ttl_parse_defaults_and_disables() {
        const DAY: u64 = 24 * 60 * 60;
        assert_eq!(parse_ttl_days(None), 30 * DAY);
        assert_eq!(parse_ttl_days(Some("garbage".into())), 30 * DAY);
        assert_eq!(parse_ttl_days(Some("7".into())), 7 * DAY);
        assert_eq!(parse_ttl_days(Some("0".into())), 0);
    }

    #[test]
    fn wall_expiry_respects_window_zero_and_skew() {
        const DAY: u64 = 24 * 60 * 60;
        let now = 100 * DAY;
        assert!(wall_expired(now - 31 * DAY, now, 30 * DAY)); // older than window
        assert!(!wall_expired(now - 29 * DAY, now, 30 * DAY)); // inside window
        assert!(!wall_expired(now - 31 * DAY, now, 0)); // TTL 0 = keep forever
        assert!(!wall_expired(0, now, 30 * DAY)); // legacy/unstamped epoch kept
        assert!(!wall_expired(now + DAY, now, 30 * DAY)); // future epoch (skew) kept
    }

    #[test]
    fn stored_wall_accepts_legacy_bare_and_tagged() {
        let bare: StoredWall = serde_json::from_slice(b"12.5").unwrap();
        assert!(matches!(bare, StoredWall::Bare(s) if s == 12.5));
        let tag: StoredWall = serde_json::from_slice(br#"{"secs":9.0,"epoch":5}"#).unwrap();
        assert!(matches!(tag, StoredWall::Tagged(w) if w.secs == 9.0 && w.epoch == 5));
    }
}
