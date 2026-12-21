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

/// Per selection, the files that held a test a run of it reported, so
/// auto-lazy judges the files this run will touch, not every file the cache
/// timed: one `-m` opt-in run of an expensive tier would otherwise keep every
/// default run on full collection. Most recent selection first.
pub const SELECTED_FILES_FILE: &str = "selected_files.json";
/// Selections kept; an older one falls back to judging the whole cache.
const SELECTIONS_KEPT: usize = 16;

/// A run's selection: its pytest args and `PYTEST_ADDOPTS`, hashed (args can
/// carry secrets). Ini `addopts` are left out: they rarely change, and a
/// change there that alters the selection is a conftest-level edit either way.
pub fn selection_key(args: &[String]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for a in args {
        h.update(a.as_bytes());
        h.update([0]);
    }
    h.update([1]);
    h.update(
        std::env::var("PYTEST_ADDOPTS")
            .unwrap_or_default()
            .as_bytes(),
    );
    crate::incremental::hex_encode(&h.finalize())
}

type Selections = Vec<(String, Vec<String>)>;

/// Add the files of the tests `run` reported to its selection's set. A union
/// across runs, so a run cut short (Ctrl-C, `-x`) never shrinks the set.
pub fn save_selected_files(key: &str, run: &Run) {
    let path = cache::file(SELECTED_FILES_FILE);
    cache::with_lock(|| {
        let mut all: Selections = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let mut files: HashSet<String> = match all.iter().position(|(k, _)| k == key) {
            Some(i) => all.remove(i).1.into_iter().collect(),
            None => HashSet::new(),
        };
        files.extend(
            run.tests()
                .keys()
                .map(|id| crate::text::nodeid_file(id).to_string()),
        );
        let mut files: Vec<String> = files.into_iter().collect();
        files.sort_unstable();
        all.insert(0, (key.to_string(), files));
        all.truncate(SELECTIONS_KEPT);
        if let Ok(bytes) = serde_json::to_vec(&all) {
            let _ = cache::write_atomic(&path, &bytes);
        }
    });
}

/// The files earlier runs of this selection reported, `None` when none is
/// recorded.
pub fn load_selected_files(key: &str) -> Option<HashSet<String>> {
    let all: Selections = std::fs::read(cache::file(SELECTED_FILES_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())?;
    all.into_iter()
        .find(|(k, _)| k == key)
        .map(|(_, f)| f.into_iter().collect())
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
mod tests;
