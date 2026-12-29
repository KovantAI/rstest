//! Shared-cache backend: segmented merge-on-read.
//!
//! Each run publishes its OWN contribution as an immutable **segment**
//! (`segments/seg-<id>.json`); readers fetch a compacted `base.json` plus every
//! segment and merge them locally into the normal `.rstest_cache` files. No
//! single writer, no compare-and-swap — concurrent shards/PRs each drop a
//! uniquely-named segment and never conflict.
//!
//! Per-artifact merge (from the code map):
//! - **durations**: last value wins per nodeid (segments applied oldest→newest);
//!   good enough for scheduling.
//! - **flakes**: base totals + summed per-run *events* (+1 each), deduped by
//!   segment id via the base's `absorbed` set so a re-pull never double-counts.
//! - **coverage index**: hash-aware union per line.
//! - **run history**: each segment carries its run's [`RunSlice`]; runs are
//!   unioned by run id and replayed oldest first, newest N per test kept.
//! - **fixture scope costs**: last value wins per module/class nodeid, as
//!   durations.
//!
//! This module is pure data + merge logic; transport (Phase 2) and CLI wiring
//! (Phase 3) live above it. Kept unit-testable with no IO.

mod cli;
mod dir;
pub(crate) mod gh;
pub(crate) mod gl;
mod http;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::cache;
use crate::incremental::since_green::{GreenPart, Snapshot};
use crate::reporting::flakes::FlakeStats;
use crate::reporting::history::{self, History, RunSlice};

/// Green shards kept in the base while their run's other shards are missing.
const GREEN_PARTS_KEPT: usize = 256;
use crate::reporting::report::Run;
use crate::reporting::sink::Sink;
use crate::select::{CoverageIndex, COVERAGE_INDEX_FILE, COVERAGE_INDEX_SCHEMA};

use cli::CliTransport;
pub use dir::DirTransport;
use http::http_transport;

pub const SEGMENT_SCHEMA: u32 = 1;
pub const BASE_SCHEMA: u32 = 1;

/// One run's contribution. `id` is unique (also the filename stem) so the same
/// segment folded into a base is recognised and never counted twice.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Segment {
    pub schema: u32,
    pub id: String,
    /// Epoch seconds — orders durations (newest wins) and stamps flake events.
    pub generated_at: u64,
    /// This run's measured per-test durations (nodeid -> seconds).
    #[serde(default)]
    pub durations: HashMap<String, f64>,
    /// This run's flake/failure events (one per affected test, not totals).
    #[serde(default)]
    pub flake_events: Vec<FlakeEvent>,
    /// This run's coverage-index slice (line->test map, hash-stamped per file).
    /// Empty for non-coverage runs; pre-coverage segments deserialize to empty.
    #[serde(default)]
    pub cov_index: CoverageIndex,
    /// This run's per-test history entries. `None` from segments written
    /// before history was shared, or when no test produced a real result.
    #[serde(default)]
    pub history: Option<RunSlice>,
    /// This run's environment snapshot when its tests passed over the whole
    /// suite or one whole shard (see [`GreenPart`]); `None` otherwise.
    #[serde(default)]
    pub green: Option<GreenPart>,
    /// This run's module/class fixture setup seconds per scope nodeid (one
    /// setup's mean), for fixture-cost-aware dispatch.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub scope_costs: HashMap<String, f64>,
    /// This run's own (function fixture) setup seconds per test in
    /// `durations`. A test missing here (a segment from an older build) has
    /// no measured setup.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub setups: HashMap<String, f64>,
    /// The same for own teardown seconds.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub teardowns: HashMap<String, f64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum FlakeKind {
    /// Passed only after rerun(s).
    Flaky,
    /// Hard failure (quarantined failures included).
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FlakeEvent {
    pub nodeid: String,
    pub kind: FlakeKind,
}

/// Compacted accumulation: the merged state as of the last `compact`, plus the
/// set of segment ids already folded in (so pull skips them).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Base {
    #[serde(default)]
    pub schema: u32,
    #[serde(default)]
    pub durations: HashMap<String, f64>,
    #[serde(default)]
    pub flakes: HashMap<String, FlakeStats>,
    /// Merged coverage index folded into this base (hash-aware union).
    #[serde(default)]
    pub cov_index: CoverageIndex,
    /// Per-file `generated_at` of the segment that won each coverage file, so a
    /// later merge can compare a new segment against the base's real age (not 0)
    /// on a hash conflict. Remote-only; never written to the local cache.
    #[serde(default)]
    pub cov_ts: HashMap<String, u64>,
    /// Run history folded into this base (newest N runs per test, aged).
    /// Written as one string, base64 of gzipped msgpack: as plain JSON it
    /// grows to tens of MB on a large suite. Releases that predate the field
    /// ignore it; a damaged value is a corrupt base (see [`pull`]).
    #[serde(
        default,
        with = "packed_history",
        skip_serializing_if = "History::is_empty"
    )]
    pub history: History,
    /// The newest green run the folded segments prove (full, or every shard).
    #[serde(default)]
    pub green: Option<Snapshot>,
    /// Green shards of runs whose other shards haven't arrived yet.
    #[serde(default)]
    pub green_parts: Vec<GreenPart>,
    /// Segment ids already accumulated into this base.
    #[serde(default)]
    pub absorbed: HashSet<String>,
    /// Module/class fixture setup seconds per scope nodeid.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub scope_costs: HashMap<String, f64>,
    /// Own fixture setup seconds per test, as [`Segment::setups`].
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub setups: HashMap<String, f64>,
    /// The same for own teardown seconds.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub teardowns: HashMap<String, f64>,
}

/// The merged result written into the local `.rstest_cache` on pull.
#[derive(Debug, Default, PartialEq)]
pub struct Merged {
    pub durations: HashMap<String, f64>,
    pub flakes: HashMap<String, FlakeStats>,
    pub cov_index: CoverageIndex,
    pub history: History,
    /// The newest proven green run (see [`crate::incremental::since_green::newest_complete`]).
    pub green: Option<Snapshot>,
    /// Green shards still waiting for the rest of their run.
    pub green_parts: Vec<GreenPart>,
    pub scope_costs: HashMap<String, f64>,
    /// Own fixture setup seconds of the tests in `durations` whose newest
    /// timing carried one (a build that predates them sent none).
    pub setups: HashMap<String, f64>,
    /// The same for own teardown seconds.
    pub teardowns: HashMap<String, f64>,
}

/// Merge a base (optional) and a set of segments into the local cache shape.
/// Segments already absorbed into the base are skipped; the rest are applied
/// oldest→newest so the newest duration wins and flake events accumulate over
/// the base totals exactly once. Pure — never writes back to the remote, so
/// repeated pulls of the same inputs are idempotent (the base is fixed; events
/// are re-summed fresh, not compounded, until a `compact` folds them in).
pub fn merge(base: Option<Base>, segments: Vec<Segment>) -> Merged {
    merge_inner(base, segments).0
}

/// Core merge, also returning the per-file coverage winner timestamps so
/// `compact` can persist them in the base (`merge` discards them). Seeds
/// coverage from the base's own `cov_ts` — a base file's real age, not 0 — so a
/// stale, un-absorbed older segment can't overwrite newer base content.
fn merge_inner(base: Option<Base>, segments: Vec<Segment>) -> (Merged, HashMap<String, u64>) {
    let base = base.unwrap_or_default();
    let mut durations = base.durations;
    let mut scope_costs = base.scope_costs;
    let mut setups = base.setups;
    let mut teardowns = base.teardowns;
    let mut flakes = base.flakes;
    let mut cov = base.cov_index;
    let mut cov_ts = base.cov_ts;
    let mut runs = base.history.into_slices();
    let mut green: Vec<GreenPart> = base.green_parts;
    green.extend(base.green.map(|snapshot| GreenPart {
        snapshot,
        shard: None,
    }));
    // Any base file lacking a recorded timestamp defaults to 0 (pre-cov_ts base).
    for k in cov.files.keys() {
        cov_ts.entry(k.clone()).or_insert(0);
    }

    let mut fresh: Vec<Segment> = segments
        .into_iter()
        .filter(|s| !base.absorbed.contains(&s.id))
        .collect();
    // Order by timestamp, then segment id as a deterministic tiebreak — two
    // shards stamped in the same epoch second must merge the same way
    // regardless of the (filesystem-dependent) order they were listed in.
    fresh.sort_by(|a, b| {
        a.generated_at
            .cmp(&b.generated_at)
            .then_with(|| a.id.cmp(&b.id))
    });

    for seg in fresh {
        runs.extend(seg.history);
        green.extend(seg.green);
        for (nodeid, secs) in seg.durations {
            // A newer timing without a setup must not keep an older one's.
            setups.remove(&nodeid);
            teardowns.remove(&nodeid);
            durations.insert(nodeid, secs); // oldest→newest order => newest wins
        }
        setups.extend(seg.setups);
        teardowns.extend(seg.teardowns);
        scope_costs.extend(seg.scope_costs); // newest wins, as durations
        for ev in seg.flake_events {
            let e = flakes.entry(ev.nodeid).or_default();
            match ev.kind {
                FlakeKind::Flaky => e.flaky += 1,
                FlakeKind::Failed => {
                    e.failed += 1;
                    e.last_failed_epoch = e.last_failed_epoch.max(seg.generated_at);
                }
            }
            e.last_epoch = e.last_epoch.max(seg.generated_at);
        }
        merge_cov_slice(&mut cov, &mut cov_ts, seg.cov_index, seg.generated_at);
    }
    let newest = crate::incremental::since_green::newest_complete(green, GREEN_PARTS_KEPT);
    // Stamp the schema so a written merge loads back as a valid index (the base
    // may have carried schema 0 when no coverage segment ever contributed).
    if !cov.files.is_empty() {
        cov.schema = COVERAGE_INDEX_SCHEMA;
    }
    (
        Merged {
            durations,
            flakes,
            cov_index: cov,
            history: History::merged(runs, history::cap()),
            green: newest.0,
            green_parts: newest.1,
            scope_costs,
            setups,
            teardowns,
        },
        cov_ts,
    )
}

/// Fold one segment's coverage slice into the accumulator with the hash-aware
/// rule: a file whose hash matches the current winner **unions** its line→test
/// sets (shards of the same run agree on content); a file with a different hash
/// **replaces** the winner only when newer (a content edit makes old line
/// numbers meaningless). `cov_ts` tracks the winning segment's timestamp per
/// file; base entries enter at ts 0.
fn merge_cov_slice(
    cov: &mut CoverageIndex,
    cov_ts: &mut HashMap<String, u64>,
    slice: CoverageIndex,
    at: u64,
) {
    // Skip empty (pre-coverage / non-coverage) and unrecognized-schema slices.
    if slice.schema != COVERAGE_INDEX_SCHEMA {
        return;
    }
    for (path, incoming) in slice.files {
        if incoming.hash.is_empty() {
            continue; // can't vouch for the lines without a content hash
        }
        match cov.files.get_mut(&path) {
            None => {
                cov.files.insert(path.clone(), incoming);
                cov_ts.insert(path, at);
            }
            Some(cur) => {
                let cur_ts = cov_ts.get(&path).copied().unwrap_or(0);
                if incoming.hash == cur.hash {
                    union_lines(&mut cur.lines, incoming.lines);
                    cov_ts.insert(path, cur_ts.max(at));
                } else if at > cur_ts || (at == cur_ts && incoming.hash > cur.hash) {
                    // Different content, newer (or a deterministic tiebreak for
                    // same-timestamp shards): drop the stale lines entirely.
                    *cur = incoming;
                    cov_ts.insert(path, at);
                }
                // else: older/stale content — dropped.
            }
        }
    }
}

/// Union `src` line→nodeid map into `dst`, keeping each line's nodeids sorted
/// and deduped.
fn union_lines(dst: &mut HashMap<u32, Vec<String>>, src: HashMap<u32, Vec<String>>) {
    for (line, ids) in src {
        let slot = dst.entry(line).or_default();
        let mut set: BTreeSet<String> = slot.drain(..).collect();
        set.extend(ids);
        *slot = set.into_iter().collect();
    }
}

/// Fold a base and all fresh segments into a NEW base (compaction). The result
/// carries every input segment id in `absorbed`, so a lingering copy of a
/// folded segment is skipped by a later `merge`/`compact` — compaction need not
/// be atomic against concurrent pushes.
pub fn compact(base: Option<Base>, segments: Vec<Segment>) -> Base {
    let prior_absorbed = base
        .as_ref()
        .map(|b| b.absorbed.clone())
        .unwrap_or_default();
    let seg_ids: HashSet<String> = segments.iter().map(|s| s.id.clone()).collect();
    let (
        Merged {
            durations,
            flakes,
            cov_index,
            history,
            green,
            green_parts,
            scope_costs,
            setups,
            teardowns,
        },
        cov_ts,
    ) = merge_inner(base, segments);
    let mut absorbed = prior_absorbed;
    absorbed.extend(seg_ids);
    Base {
        schema: BASE_SCHEMA,
        durations,
        flakes,
        cov_index,
        cov_ts,
        history,
        green,
        green_parts,
        absorbed,
        scope_costs,
        setups,
        teardowns,
    }
}

/// `Base::history` as base64(gzip(msgpack)). Structs are msgpack maps keyed
/// by field name, so like JSON a build that adds a field still reads (and an
/// older one ignores) what the other wrote.
mod packed_history {
    use std::io::{Read, Write};

    use base64::Engine;
    use serde::{de, ser, Deserialize, Deserializer, Serializer};

    use crate::remote::History;

    pub fn encode(h: &History) -> anyhow::Result<String> {
        let raw = rmp_serde::to_vec_named(h)?;
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&raw)?;
        Ok(base64::engine::general_purpose::STANDARD.encode(gz.finish()?))
    }

    fn unpack(s: &str) -> anyhow::Result<Vec<u8>> {
        let gz = base64::engine::general_purpose::STANDARD.decode(s)?;
        let mut raw = Vec::new();
        flate2::read::GzDecoder::new(gz.as_slice()).read_to_end(&mut raw)?;
        Ok(raw)
    }

    pub fn decode(s: &str) -> anyhow::Result<History> {
        Ok(crate::reporting::history::from_msgpack(&unpack(s)?)?.unwrap_or_default())
    }

    /// Whether a packed history was written by a newer build (see [`super::compact_remote_with`]).
    pub fn from_newer_build(s: &str) -> bool {
        unpack(s).is_ok_and(|raw| crate::reporting::history::from_newer_build(&raw))
    }

    pub fn serialize<S: Serializer>(h: &History, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&encode(h).map_err(ser::Error::custom)?)
    }

    /// Strict: a damaged value fails the base read like any other corrupt
    /// field, so compaction never rewrites the base with the history dropped.
    /// Another schema's history (an older or newer build's) reads as empty:
    /// failing there would break every pull until the base is deleted by hand.
    /// Compaction refuses a newer build's instead (see [`super::compact_remote_with`]).
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<History, D::Error> {
        decode(&String::deserialize(d)?).map_err(|e| de::Error::custom(format!("history: {e:#}")))
    }
}

// ---- Run <-> segment / local-cache bridges ---------------------------------

/// Build this run's segment from the in-memory `Run` — its OWN measured
/// durations and flake/failure events, NOT the merged local cache (pushing the
/// merged state would re-publish everyone else's data). See the plan's
/// "push publishes THIS run's own contribution" note.
pub fn segment_from_run(
    id: String,
    generated_at: u64,
    run: &Run,
    cov_index: CoverageIndex,
    history: Option<RunSlice>,
    green: Option<GreenPart>,
) -> Segment {
    let mut durations = HashMap::new();
    let mut setups = HashMap::new();
    let mut teardowns = HashMap::new();
    for (k, call, setup, teardown) in run.learned_timings() {
        durations.insert(k.clone(), call);
        setups.insert(k.clone(), setup);
        teardowns.insert(k.clone(), teardown);
    }
    let mut flake_events: Vec<FlakeEvent> = run
        .flaky
        .iter()
        .map(|(nodeid, _)| FlakeEvent {
            nodeid: nodeid.clone(),
            kind: FlakeKind::Flaky,
        })
        .collect();
    for nodeid in run.history_failed_nodeids() {
        flake_events.push(FlakeEvent {
            nodeid: nodeid.clone(),
            kind: FlakeKind::Failed,
        });
    }
    Segment {
        schema: SEGMENT_SCHEMA,
        id,
        generated_at,
        durations,
        flake_events,
        cov_index,
        history,
        green,
        scope_costs: run
            .scope_cost_means()
            .map(|(k, v)| (k.clone(), v))
            .collect(),
        setups,
        teardowns,
    }
}

/// Read this run's coverage-index slice from the local cache (honors
/// `RSTEST_CACHE`), for `--cache-push` to embed in its segment. Any error or a
/// schema mismatch yields an empty index (a non-coverage run pushes no slice).
pub fn load_local_cov_index() -> CoverageIndex {
    let Ok(bytes) = std::fs::read(cache::file(COVERAGE_INDEX_FILE)) else {
        return CoverageIndex::default();
    };
    match serde_json::from_slice::<CoverageIndex>(&bytes) {
        Ok(idx) if idx.schema == COVERAGE_INDEX_SCHEMA => idx,
        _ => CoverageIndex::default(),
    }
}

/// Write a merged result into the local `.rstest_cache` (durations + flakes +
/// coverage index + run history), so the normal `durations::load` / `flakes::load` /
/// `load_coverage_index` paths pick it up. Durations and flakes are OVERLAID
/// onto the existing local files (remote wins on shared keys) so a pull augments
/// rather than discards local-only history that hasn't been pushed yet. Sparse
/// results are skipped, matching the modules' own behavior.
pub fn write_local(merged: &Merged) {
    write_local_in(&cache::dir(), merged)
}

/// `write_local` against an explicit cache dir (the one `RSTEST_CACHE` would
/// name), so the overlay is testable without mutating process env.
fn write_local_in(dir: &Path, merged: &Merged) {
    use crate::reporting::flakes;
    use crate::scheduling::durations;
    // Overlay durations+flakes under the cache lock: this is a load→modify→write
    // like `durations::save`/`flakes::record`, so a concurrent one of those (or a
    // parallel pull) would otherwise clobber the overlay with a stale snapshot.
    cache::with_lock_in(dir, || {
        if !merged.durations.is_empty() {
            // Tags each pulled entry with the local source fingerprint as it
            // lands, overlaying onto (and pruning) the existing local cache.
            durations::overlay_remote_in(
                &dir.join(durations::FILE),
                &merged.durations,
                &merged.setups,
                &merged.teardowns,
            );
        }
        if !merged.scope_costs.is_empty() {
            crate::scheduling::scope_costs::overlay_scope_costs_in(
                &dir.join(crate::scheduling::scope_costs::SCOPE_FILE),
                merged.scope_costs.iter().map(|(k, &v)| (k.clone(), v)),
            );
        }
        if !merged.flakes.is_empty() {
            let path = dir.join(flakes::FILE);
            let mut f = flakes::load_from(&path);
            for (k, v) in &merged.flakes {
                f.insert(k.clone(), *v);
            }
            flakes::store_to(&path, f);
        }
        // Runs already in the local history (this machine's own, pushed
        // earlier) dedupe by run id.
        history::overlay_in(&dir.join(history::FILE), merged.history.clone());
        // The shared green snapshot replaces the local one only when newer:
        // a local full green run since then stays the baseline.
        if let Some(g) = &merged.green {
            let path = dir.join(crate::incremental::since_green::FILE);
            if crate::incremental::since_green::load_from(&path).is_none_or(|l| l.epoch < g.epoch) {
                crate::incremental::since_green::record_to(&path, g);
            }
        }
    });
    // The coverage index is regenerated each run and drives selection off the
    // merged view, so it is replaced (not overlaid) with the pulled union.
    if !merged.cov_index.files.is_empty() {
        if let Ok(bytes) = serde_json::to_vec(&merged.cov_index) {
            let _ = cache::write_atomic(&dir.join(COVERAGE_INDEX_FILE), &bytes);
        }
    }
}

// ---- Transport --------------------------------------------------------------

/// The remote as a flat blob store: a single `base.json` plus uniquely-named
/// immutable segments. Deliberately minimal so filesystem/dir today and
/// object-store/HTTP later share one merge layer above.
pub trait Transport {
    /// List the ids of all segments currently present on the remote.
    fn list_segment_ids(&self) -> Result<Vec<String>>;
    /// Read one segment's raw bytes by id, or `None` if it is absent (e.g. a
    /// concurrent compaction pruned it between the list and this read). A
    /// transport/auth failure is an `Err`, never `None`, so callers can tell a
    /// benign race from a real error instead of silently dropping history.
    fn read_segment(&self, id: &str) -> Result<Option<Vec<u8>>>;
    /// Read the `base.json` blob, or `None` if the remote has no base yet.
    fn read_base(&self) -> Result<Option<Vec<u8>>>;
    /// Write a new immutable segment under `id` (ids are unique per run, so
    /// concurrent writers never conflict).
    fn write_segment(&self, id: &str, bytes: &[u8]) -> Result<()>;
    /// Overwrite `base.json` (compaction only).
    fn write_base(&self, bytes: &[u8]) -> Result<()>;
    /// Delete a segment by id (compaction, after folding it into base).
    fn delete_segment(&self, id: &str) -> Result<()>;
}

// ---- transport selection ----------------------------------------------------

/// Construct a transport from a `--cache-remote` value. A bare path or
/// `file://` is a directory; `s3://` / `gs://` drive the cloud CLI;
/// `http(s)://` uses the HTTP transport (feature `http-cache`); any other
/// `scheme://` is rejected loudly (never silently written to a junk local dir).
pub fn transport_for(remote: &str) -> Result<Box<dyn Transport>> {
    if let Some(path) = remote.strip_prefix("file://") {
        return Ok(Box::new(DirTransport::new(path)));
    }
    match remote.split_once("://") {
        Some(("s3", _)) | Some(("gs", _)) => Ok(Box::new(CliTransport::for_remote(remote)?)),
        Some(("http", _)) | Some(("https", _)) => http_transport(remote),
        Some((scheme, _)) => anyhow::bail!(
            "cache remote scheme `{scheme}://` is not supported \
             (supported: a directory path, `file://`, `s3://`, `gs://`, \
             `http(s)://`); for another object store, materialize a directory \
             first and pass `--cache-remote ./dir`"
        ),
        None => Ok(Box::new(DirTransport::new(remote))),
    }
}

// ---- pull / push / compact (IO orchestration over a Transport) --------------

/// Fetch base + every segment and merge. Unreadable segments are warned and
/// skipped (a corrupt blob must not fail the whole pull); a corrupt base is an
/// error (it would silently drop the whole accumulated history).
pub fn pull(t: &dyn Transport, sink: &mut Sink) -> Result<Merged> {
    let base = match t.read_base()? {
        Some(bytes) => Some(serde_json::from_slice::<Base>(&bytes).context("parsing base.json")?),
        None => None,
    };
    let mut segments = Vec::new();
    for id in t.list_segment_ids()? {
        // A transport/auth error propagates (a flaky remote must fail loudly,
        // not silently yield a partial baseline); `None` (segment pruned by a
        // concurrent compaction mid-pull) and a corrupt blob are skipped.
        if let Some(bytes) = t
            .read_segment(&id)
            .with_context(|| format!("reading segment {id} while pulling shared cache"))?
        {
            match serde_json::from_slice::<Segment>(&bytes) {
                Ok(seg) => segments.push(seg),
                Err(e) => sink.warn(&format!(
                    "rstest: cache: skipping unreadable segment {id}: {e}"
                )),
            }
        }
    }
    Ok(merge(base, segments))
}

/// Whether a `base.json`'s history was written by a newer build: [`pull`]
/// reads it as empty.
pub fn base_from_newer_build(bytes: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()
        .and_then(|v| {
            v.get("history")?
                .as_str()
                .map(packed_history::from_newer_build)
        })
        .unwrap_or(false)
}

/// Publish one segment (immutable, uniquely named — no read-modify-write).
pub fn push(t: &dyn Transport, seg: &Segment) -> Result<()> {
    // The id becomes a filename (`seg-<id>.json`); a separator or `..` would
    // escape the segments dir or break the list round-trip. Reject rather than
    // silently write somewhere that never lists back.
    if seg.id.is_empty() || seg.id.contains('/') || seg.id.contains('\\') || seg.id.contains("..") {
        anyhow::bail!(
            "invalid segment id {:?}: must be non-empty and free of path separators",
            seg.id
        );
    }
    let bytes = serde_json::to_vec(seg).context("serializing segment")?;
    t.write_segment(&seg.id, &bytes)
}

/// Segment retention: which loose segments a compaction keeps *un-folded*.
/// `keep_last`: retain the newest N segments; `max_age`: retain any younger
/// than this many seconds. A segment retained by either rule stays loose;
/// everything else is folded into the base and pruned. Both `None` folds all
/// (the historical behavior).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RetentionPolicy {
    pub keep_last: Option<usize>,
    pub max_age: Option<u64>,
}

/// Pure policy: from `(id, generated_at)` pairs, return the ids to FOLD into
/// the base (everything the policy does NOT retain). Recency ranking sorts by
/// `generated_at` desc, then id desc as a deterministic tiebreak, so two
/// same-second segments fold the same way regardless of listing order. No IO
/// / no clock — testable in isolation.
pub fn select_segments_to_fold(
    segs: &[(String, u64)],
    now: u64,
    policy: &RetentionPolicy,
) -> Vec<String> {
    let mut ranked: Vec<&(String, u64)> = segs.iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
    let keep_n = policy.keep_last.unwrap_or(0);
    let mut fold = Vec::new();
    for (rank, (id, ts)) in ranked.iter().enumerate() {
        let retained_by_count = rank < keep_n;
        // saturating_sub: a future/zeroed timestamp (clock skew) reads as age 0
        // and is retained, never force-folded.
        let retained_by_age = policy
            .max_age
            .is_some_and(|max| now.saturating_sub(*ts) <= max);
        if !(retained_by_count || retained_by_age) {
            fold.push((*id).clone());
        }
    }
    fold
}

/// Fold base + the policy-selected segments into a fresh base, then delete just
/// those folded. Returns `(folded, retained)` counts. `now` stamps the age
/// window (epoch seconds). Delete failures are non-fatal (the absorbed-id set
/// keeps a lingering segment from double-counting anyway).
///
/// Compaction is a non-atomic read-modify-write of `base.json`, so two runners
/// can race (auto-compaction makes this routine). To avoid deleting a segment
/// whose data a concurrent writer dropped, deletes are gated on the *persisted*
/// base: after the write we re-read `base.json` and prune only segments its
/// `absorbed` set actually contains. A segment the winning base didn't absorb
/// stays loose (harmless — `absorbed` prevents double-counting — where deleting
/// it would be data loss).
pub fn compact_remote_with(
    t: &dyn Transport,
    sink: &mut Sink,
    now: u64,
    policy: &RetentionPolicy,
) -> Result<(usize, usize)> {
    let base = match t.read_base()? {
        Some(bytes) => {
            // A newer build's history reads as empty here: writing the base
            // back would destroy it. An older build's is dropped: nothing
            // from here on reads it.
            if base_from_newer_build(&bytes) {
                anyhow::bail!(
                    "base.json history was written by a newer rstest; compact with that version"
                );
            }
            Some(serde_json::from_slice::<Base>(&bytes).context("parsing base.json")?)
        }
        None => None,
    };
    let ids = t.list_segment_ids()?;
    // Only ids we actually parse are candidates — and only folded ones get
    // deleted, so a corrupt / truncated / future-schema segment is left in
    // place rather than destroyed without ever being folded into the base.
    let mut parsed: Vec<(String, Segment)> = Vec::new();
    for id in &ids {
        // A transport error propagates (auto-compaction catches it as non-fatal;
        // manual `cache-compact` exits non-zero). `None` = pruned by a concurrent
        // compaction between the list and this read; a corrupt blob is kept.
        if let Some(bytes) = t
            .read_segment(id)
            .with_context(|| format!("reading segment {id} while compacting"))?
        {
            match serde_json::from_slice::<Segment>(&bytes) {
                Ok(seg) => parsed.push((id.clone(), seg)),
                Err(_) => sink.warn(&format!(
                    "rstest: cache: compact: keeping unparseable segment {id}"
                )),
            }
        }
    }
    let ts_pairs: Vec<(String, u64)> = parsed
        .iter()
        .map(|(id, s)| (id.clone(), s.generated_at))
        .collect();
    let fold_ids: HashSet<String> = select_segments_to_fold(&ts_pairs, now, policy)
        .into_iter()
        .collect();
    let mut segments = Vec::new();
    let mut folded_ids = Vec::new();
    let mut retained = 0usize;
    for (id, seg) in parsed {
        if fold_ids.contains(&id) {
            segments.push(seg);
            folded_ids.push(id);
        } else {
            retained += 1;
        }
    }
    let folded = segments.len();
    let mut new_base = compact(base, segments);
    // Age the history like the local file, so a deleted test's runs don't
    // ride in the base forever.
    new_base
        .history
        .age(now, crate::reporting::flakes::retention_secs());
    t.write_base(&serde_json::to_vec(&new_base).context("serializing base.json")?)?;
    // Re-read the persisted base and prune only segments it absorbed, so a
    // concurrent compaction that overwrote our base with a different fold set
    // can't leave a folded segment both deleted here and absent there. On any
    // read/parse failure, keep everything loose — a lingering segment is safe
    // (absorbed prevents double-counting), a deleted-but-unabsorbed one is not.
    let durable: HashSet<String> = match t.read_base() {
        Ok(Some(bytes)) => serde_json::from_slice::<Base>(&bytes)
            .map(|b| b.absorbed)
            .unwrap_or_default(),
        _ => HashSet::new(),
    };
    for id in &folded_ids {
        if durable.contains(id) {
            let _ = t.delete_segment(id);
        }
    }
    Ok((folded, retained))
}

#[cfg(test)]
mod tests;
