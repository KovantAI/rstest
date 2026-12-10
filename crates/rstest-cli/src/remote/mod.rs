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
mod http;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::cache;
use crate::reporting::flakes::FlakeStats;
use crate::reporting::history::{self, History, RunSlice};
use crate::since_green::{GreenPart, Snapshot};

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
}

/// The merged result written into the local `.rstest_cache` on pull.
#[derive(Debug, Default, PartialEq)]
pub struct Merged {
    pub durations: HashMap<String, f64>,
    pub flakes: HashMap<String, FlakeStats>,
    pub cov_index: CoverageIndex,
    pub history: History,
    /// The newest proven green run (see [`crate::since_green::newest_complete`]).
    pub green: Option<Snapshot>,
    /// Green shards still waiting for the rest of their run.
    pub green_parts: Vec<GreenPart>,
    pub scope_costs: HashMap<String, f64>,
    /// Own fixture setup seconds of the tests in `durations` whose newest
    /// timing carried one (a build that predates them sent none).
    pub setups: HashMap<String, f64>,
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
            durations.insert(nodeid, secs); // oldest→newest order => newest wins
        }
        setups.extend(seg.setups);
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
    let newest = crate::since_green::newest_complete(green, GREEN_PARTS_KEPT);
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
    }
}

/// `Base::history` as base64(gzip(msgpack)). Structs are msgpack maps keyed
/// by field name, so like JSON a build that adds a field still reads (and an
/// older one ignores) what the other wrote.
mod packed_history {
    use std::io::{Read, Write};

    use base64::Engine;
    use serde::{de, ser, Deserialize, Deserializer, Serializer};

    use super::History;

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
    for (k, call, setup) in run.learned_timings() {
        durations.insert(k.clone(), call);
        setups.insert(k.clone(), setup);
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
            );
        }
        if !merged.scope_costs.is_empty() {
            durations::overlay_scope_costs_in(
                &dir.join(durations::SCOPE_FILE),
                merged.scope_costs.iter().map(|(k, &v)| (k.clone(), v)),
            );
        }
        if !merged.flakes.is_empty() {
            let path = dir.join(flakes::FILE);
            let mut f = flakes::load_from(&path);
            for (k, v) in &merged.flakes {
                f.insert(k.clone(), *v);
            }
            if let Ok(bytes) = serde_json::to_vec(&f) {
                let _ = cache::write_atomic(&path, &bytes);
            }
        }
        // Runs already in the local history (this machine's own, pushed
        // earlier) dedupe by run id.
        history::overlay_in(&dir.join(history::FILE), merged.history.clone());
        // The shared green snapshot replaces the local one only when newer:
        // a local full green run since then stays the baseline.
        if let Some(g) = &merged.green {
            let path = dir.join(crate::since_green::FILE);
            if crate::since_green::load_from(&path).is_none_or(|l| l.epoch < g.epoch) {
                crate::since_green::record_to(&path, g);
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
            let newer = serde_json::from_slice::<serde_json::Value>(&bytes)
                .ok()
                .and_then(|v| {
                    v.get("history")?
                        .as_str()
                        .map(packed_history::from_newer_build)
                })
                .unwrap_or(false);
            if newer {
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
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::select::CoverageFile;

    /// Fold-all compaction (no retention window) — the common case in tests.
    fn compact_all(t: &dyn Transport, sink: &mut Sink) -> Result<usize> {
        compact_remote_with(t, sink, 0, &RetentionPolicy::default()).map(|(folded, _)| folded)
    }

    fn seg(id: &str, at: u64, durs: &[(&str, f64)], events: &[(&str, FlakeKind)]) -> Segment {
        Segment {
            scope_costs: Default::default(),
            setups: Default::default(),
            schema: SEGMENT_SCHEMA,
            id: id.into(),
            generated_at: at,
            durations: durs.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
            flake_events: events
                .iter()
                .map(|(n, k)| FlakeEvent {
                    nodeid: n.to_string(),
                    kind: *k,
                })
                .collect(),
            cov_index: CoverageIndex::default(),
            history: None,
            green: None,
        }
    }

    /// One file's coverage in a test: (path, hash, &[(line, &[nodeid])]).
    type CovFileSpec<'a> = (&'a str, &'a str, &'a [(u32, &'a [&'a str])]);

    /// Build a coverage-carrying segment from per-file specs.
    fn cov_seg(id: &str, at: u64, files: &[CovFileSpec]) -> Segment {
        let mut idx = CoverageIndex {
            schema: COVERAGE_INDEX_SCHEMA,
            files: HashMap::new(),
            shared_lines: HashMap::new(),
        };
        for (path, hash, lines) in files {
            let lm = lines
                .iter()
                .map(|(ln, ids)| (*ln, ids.iter().map(|s| s.to_string()).collect()))
                .collect();
            idx.files.insert(
                path.to_string(),
                CoverageFile {
                    module: None,
                    hash: hash.to_string(),
                    lines: lm,
                },
            );
        }
        Segment {
            scope_costs: Default::default(),
            setups: Default::default(),
            schema: SEGMENT_SCHEMA,
            id: id.into(),
            generated_at: at,
            durations: HashMap::new(),
            flake_events: Vec::new(),
            cov_index: idx,
            history: None,
            green: None,
        }
    }

    #[test]
    fn write_local_overlays_durations_and_flakes_onto_local_cache() {
        use crate::reporting::flakes;
        use crate::scheduling::durations;
        let dir = std::env::temp_dir().join(format!("rstest-write-local-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = crate::time::now_epoch_secs();
        let stats = |flaky, failed| FlakeStats {
            flaky,
            failed,
            last_epoch: now,
            last_failed_epoch: 0,
        };
        // Local-only history the pull must keep, plus a shared key it overrides,
        // plus a tagged entry whose source vanished, which the overlay prunes
        // (fingerprint self-heal). Untagged bare floats are kept while their
        // test file exists (ids hang off the crate dir, cargo test's cwd).
        let gone_src = dir.join("test_gone.py");
        std::fs::write(
            dir.join(durations::FILE),
            serde_json::to_vec(&serde_json::json!({
                "src/lib.rs::local": 1.0,
                "src/lib.rs::shared": 2.0,
                "gone::t": { "secs": 4.0, "src": gone_src, "hash": "h" },
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            dir.join(flakes::FILE),
            serde_json::to_vec(&HashMap::from([
                ("local".to_string(), stats(1, 0)),
                ("shared".to_string(), stats(1, 1)),
            ]))
            .unwrap(),
        )
        .unwrap();

        let merged = Merged {
            scope_costs: Default::default(),
            setups: Default::default(),
            durations: HashMap::from([
                ("src/lib.rs::shared".to_string(), 9.0),
                ("src/lib.rs::remote".to_string(), 3.0),
            ]),
            flakes: HashMap::from([
                ("shared".to_string(), stats(5, 5)),
                ("remote".to_string(), stats(2, 0)),
            ]),
            cov_index: CoverageIndex::default(),
            history: History::default(),
            green: None,
            green_parts: Vec::new(),
        };
        write_local_in(&dir, &merged);

        let d = durations::load_from(&dir.join(durations::FILE));
        assert_eq!(d.len(), 3, "vanished test pruned");
        assert_eq!(d["src/lib.rs::local"], 1.0, "local-only duration kept");
        assert_eq!(d["src/lib.rs::shared"], 9.0, "remote wins on shared key");
        assert_eq!(d["src/lib.rs::remote"], 3.0);
        let f = flakes::load_from(&dir.join(flakes::FILE));
        assert_eq!(f.len(), 3);
        assert_eq!(f["local"], stats(1, 0), "local-only flake kept");
        assert_eq!(f["shared"], stats(5, 5), "remote wins on shared key");
        assert_eq!(f["remote"], stats(2, 0));
        // No coverage in the pull: the index file is not written.
        assert!(!dir.join(COVERAGE_INDEX_FILE).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_local_replaces_cov_index_and_skips_empty_sections() {
        use crate::reporting::flakes;
        use crate::scheduling::durations;
        let dir =
            std::env::temp_dir().join(format!("rstest-write-local-cov-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cov = cov_seg("s", 1, &[("a.py", "h", &[(3, &["t::x"])])]).cov_index;
        let merged = Merged {
            scope_costs: Default::default(),
            setups: Default::default(),
            durations: HashMap::new(),
            flakes: HashMap::new(),
            cov_index: cov.clone(),
            history: History::default(),
            green: None,
            green_parts: Vec::new(),
        };
        write_local_in(&dir, &merged);
        assert!(
            !dir.join(durations::FILE).exists(),
            "empty durations not written"
        );
        assert!(!dir.join(flakes::FILE).exists(), "empty flakes not written");
        assert!(
            !dir.join(history::FILE).exists(),
            "empty history not written"
        );
        let got: CoverageIndex =
            serde_json::from_slice(&std::fs::read(dir.join(COVERAGE_INDEX_FILE)).unwrap()).unwrap();
        assert_eq!(got.files.len(), 1);
        assert_eq!(got.files["a.py"].hash, "h");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn durations_newest_wins_across_segments() {
        // Two shards time the same test; the newer generated_at should win.
        let a = seg("s1", 100, &[("t::x", 1.0)], &[]);
        let b = seg("s2", 200, &[("t::x", 3.0), ("t::y", 2.0)], &[]);
        // Pass out of order to prove ordering is by generated_at, not arg order.
        let m = merge(None, vec![b, a]);
        assert_eq!(m.durations.get("t::x"), Some(&3.0));
        assert_eq!(m.durations.get("t::y"), Some(&2.0));
    }

    #[test]
    fn flake_events_accumulate_over_segments() {
        let a = seg("s1", 10, &[], &[("t::f", FlakeKind::Flaky)]);
        let b = seg(
            "s2",
            20,
            &[],
            &[("t::f", FlakeKind::Flaky), ("t::g", FlakeKind::Failed)],
        );
        let m = merge(None, vec![a, b]);
        let f = m.flakes.get("t::f").unwrap();
        assert_eq!((f.flaky, f.failed), (2, 0));
        assert_eq!(f.last_epoch, 20);
        // Flakes never stamp the failure time.
        assert_eq!(f.last_failed_epoch, 0);
        let g = m.flakes.get("t::g").unwrap();
        assert_eq!((g.flaky, g.failed), (0, 1));
        assert_eq!(g.last_failed_epoch, 20);
    }

    #[test]
    fn absorbed_segments_are_not_double_counted() {
        // s1 already folded into base; presenting it again must not re-add.
        let base = compact(
            None,
            vec![seg(
                "s1",
                10,
                &[("t::x", 1.0)],
                &[("t::f", FlakeKind::Flaky)],
            )],
        );
        assert!(base.absorbed.contains("s1"));
        let m = merge(
            Some(base.clone()),
            vec![
                seg("s1", 10, &[("t::x", 1.0)], &[("t::f", FlakeKind::Flaky)]), // re-presented
                seg("s2", 20, &[], &[("t::f", FlakeKind::Flaky)]),              // new
            ],
        );
        // f counted once from base (s1) + once from s2 = 2, NOT 3.
        assert_eq!(m.flakes.get("t::f").unwrap().flaky, 2);
    }

    #[test]
    fn pull_is_idempotent_across_repeated_merges() {
        let segs = vec![
            seg("s1", 10, &[("t::x", 1.0)], &[("t::f", FlakeKind::Flaky)]),
            seg("s2", 20, &[("t::x", 2.0)], &[("t::f", FlakeKind::Failed)]),
        ];
        let m1 = merge(None, segs.clone());
        let m2 = merge(None, segs);
        assert_eq!(m1, m2); // same inputs -> same output, no compounding
        assert_eq!(m1.durations.get("t::x"), Some(&2.0));
        let f = m1.flakes.get("t::f").unwrap();
        assert_eq!((f.flaky, f.failed), (1, 1));
    }

    #[test]
    fn compact_folds_base_plus_segments_and_marks_absorbed() {
        let base = compact(None, vec![seg("s1", 10, &[("t::x", 1.0)], &[])]);
        let base2 = compact(
            Some(base),
            vec![seg(
                "s2",
                20,
                &[("t::x", 5.0)],
                &[("t::f", FlakeKind::Flaky)],
            )],
        );
        assert_eq!(base2.durations.get("t::x"), Some(&5.0));
        assert_eq!(base2.flakes.get("t::f").unwrap().flaky, 1);
        assert!(base2.absorbed.contains("s1") && base2.absorbed.contains("s2"));
    }

    // ---- coverage-index merge ----------------------------------------------

    fn cov_lines(m: &Merged, path: &str, line: u32) -> Vec<String> {
        m.cov_index
            .files
            .get(path)
            .and_then(|f| f.lines.get(&line))
            .cloned()
            .unwrap_or_default()
    }

    #[test]
    fn cov_same_hash_unions_lines_across_shards() {
        // Two shards of ONE run (same hash H1) each cover different lines/tests
        // of the same file; their line->test maps must union.
        let a = cov_seg("shard1", 10, &[("mod.py", "H1", &[(1, &["t::a"])])]);
        let b = cov_seg(
            "shard2",
            10,
            &[("mod.py", "H1", &[(1, &["t::b"]), (2, &["t::c"])])],
        );
        let m = merge(None, vec![a, b]);
        assert_eq!(cov_lines(&m, "mod.py", 1), vec!["t::a", "t::b"]); // sorted+deduped
        assert_eq!(cov_lines(&m, "mod.py", 2), vec!["t::c"]);
        assert_eq!(m.cov_index.schema, COVERAGE_INDEX_SCHEMA);
    }

    #[test]
    fn cov_different_hash_newest_wins_dropping_stale() {
        // File edited between runs: H1@10 then H2@20 for the same path. Only the
        // newer content's lines survive; the stale H1 lines are dropped.
        let old = cov_seg("s1", 10, &[("mod.py", "H1", &[(1, &["t::old"])])]);
        let new = cov_seg("s2", 20, &[("mod.py", "H2", &[(5, &["t::new"])])]);
        let m = merge(None, vec![new, old]); // out of order: ordering is by generated_at
        assert_eq!(m.cov_index.files.get("mod.py").unwrap().hash, "H2");
        assert!(cov_lines(&m, "mod.py", 1).is_empty()); // stale gone
        assert_eq!(cov_lines(&m, "mod.py", 5), vec!["t::new"]);
    }

    #[test]
    fn cov_pull_is_idempotent() {
        let segs = vec![
            cov_seg("s1", 10, &[("mod.py", "H1", &[(1, &["t::a"])])]),
            cov_seg("s2", 20, &[("mod.py", "H2", &[(2, &["t::b"])])]),
        ];
        assert_eq!(merge(None, segs.clone()), merge(None, segs));
    }

    #[test]
    fn cov_absorbed_segment_not_reapplied_after_compact() {
        // Fold s1 (H2) into a base, then re-present s1 alongside an older s0 (H1).
        // The base already holds H2@10; the re-presented s1 is skipped (absorbed)
        // and the older H1 must NOT overwrite the newer base content.
        let base = compact(
            None,
            vec![cov_seg("s1", 10, &[("mod.py", "H2", &[(2, &["t::b"])])])],
        );
        assert!(base.cov_index.files.contains_key("mod.py"));
        let m = merge(
            Some(base),
            vec![
                cov_seg("s1", 10, &[("mod.py", "H2", &[(2, &["t::b"])])]), // re-presented
                cov_seg("s0", 5, &[("mod.py", "H1", &[(1, &["t::a"])])]),  // older, different hash
            ],
        );
        // Base (H2) wins over the older H1 segment; H1 line dropped, absorbed s1 not doubled.
        assert_eq!(m.cov_index.files.get("mod.py").unwrap().hash, "H2");
        assert_eq!(cov_lines(&m, "mod.py", 2), vec!["t::b"]);
        assert!(cov_lines(&m, "mod.py", 1).is_empty());
    }

    #[test]
    fn cov_base_baseline_unions_same_hash_segment() {
        // A compacted base carries mod.py@H1; a later segment with the SAME hash
        // adds a new line -> the base's lines accumulate rather than reset.
        let base = compact(
            None,
            vec![cov_seg("s1", 10, &[("mod.py", "H1", &[(1, &["t::a"])])])],
        );
        let m = merge(
            Some(base),
            vec![cov_seg("s2", 20, &[("mod.py", "H1", &[(2, &["t::b"])])])],
        );
        assert_eq!(cov_lines(&m, "mod.py", 1), vec!["t::a"]);
        assert_eq!(cov_lines(&m, "mod.py", 2), vec!["t::b"]);
    }

    #[test]
    fn cov_empty_and_pre_coverage_segments_contribute_nothing() {
        // A pre-coverage segment (no cov_index / schema 0) and an empty-hash file
        // are both ignored; a plain durations/flakes segment carries no coverage.
        let pre = seg("s1", 10, &[("t::x", 1.0)], &[]); // cov_index default (schema 0)
        let empty_hash = cov_seg("s2", 20, &[("mod.py", "", &[(1, &["t::a"])])]);
        let m = merge(None, vec![pre, empty_hash]);
        assert!(m.cov_index.files.is_empty());
    }

    #[test]
    fn cov_pre_coverage_segment_json_deserializes() {
        // A segment serialized before the cov_index field existed still parses,
        // defaulting to an empty index (backward compatibility, no schema bump).
        let json = r#"{"schema":1,"id":"old","generated_at":1,"durations":{"t::x":1.0},"flake_events":[]}"#;
        let s: Segment = serde_json::from_str(json).unwrap();
        assert_eq!(s.cov_index, CoverageIndex::default());
        assert_eq!(s.durations.get("t::x"), Some(&1.0));
    }

    fn tmp_dir(label: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rstest-remote-{}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn dir_transport_push_list_pull_roundtrip() {
        let root = tmp_dir("roundtrip");
        let t = DirTransport::new(&root);
        // Empty remote -> empty merge.
        assert_eq!(
            pull(&t, &mut Sink::captured().0).unwrap(),
            Merged::default()
        );
        // Two "shards" each push their own segment.
        push(
            &t,
            &seg(
                "shard1",
                10,
                &[("t::a", 1.0)],
                &[("t::f", FlakeKind::Flaky)],
            ),
        )
        .unwrap();
        push(
            &t,
            &seg(
                "shard2",
                20,
                &[("t::b", 2.0)],
                &[("t::f", FlakeKind::Failed)],
            ),
        )
        .unwrap();
        let mut ids = t.list_segment_ids().unwrap();
        ids.sort();
        assert_eq!(ids, vec!["shard1".to_string(), "shard2".to_string()]);
        // A third job pulls the merged union.
        let m = pull(&t, &mut Sink::captured().0).unwrap();
        assert_eq!(m.durations.get("t::a"), Some(&1.0));
        assert_eq!(m.durations.get("t::b"), Some(&2.0));
        let f = m.flakes.get("t::f").unwrap();
        assert_eq!((f.flaky, f.failed), (1, 1));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A segment carrying one run's history: `t::a` with `outcome`.
    fn hist_seg(id: &str, at: u64, outcome: &str) -> Segment {
        use crate::reporting::history::{outcome_code, Entry, RunMeta};
        Segment {
            history: Some(RunSlice {
                run: RunMeta {
                    seq: 0,
                    id: id.into(),
                    epoch: at,
                    commit: Some(format!("c-{id}")),
                    env: String::new(),
                    fixtures: Vec::new(),
                },
                tests: HashMap::from([(
                    "t::a".to_string(),
                    Entry {
                        run: 0,
                        outcome: outcome_code(outcome).unwrap(),
                        call: Some(0.5),
                        setup: 0.0,
                    },
                )]),
            }),
            ..seg(id, at, &[], &[])
        }
    }

    fn strip(h: &History) -> Vec<String> {
        h.series("t::a")
            .iter()
            .map(|(_, e)| e.outcome_name().to_string())
            .collect()
    }

    fn green_seg(id: &str, at: u64, shard: Option<(usize, usize)>) -> Segment {
        let snapshot: crate::since_green::Snapshot = serde_json::from_value(serde_json::json!({
            "schema": 1, "commit": "c1", "epoch": at, "python": "3.12.4",
            "packages": {"httpx": "0.28.1"}, "env": {}
        }))
        .unwrap();
        Segment {
            green: Some(GreenPart { snapshot, shard }),
            ..seg(id, at, &[], &[])
        }
    }

    #[test]
    fn a_sharded_green_run_completes_across_compaction() {
        let root = tmp_dir("green-shards");
        let t = DirTransport::new(&root);
        push(&t, &green_seg("run-a-1of2", 100, Some((1, 2)))).unwrap();
        assert_eq!(pull(&t, &mut Sink::captured().0).unwrap().green, None);
        // Compacted while its sibling is missing: the shard waits in the base.
        compact_all(&t, &mut Sink::captured().0).unwrap();
        let base: Base = serde_json::from_slice(&t.read_base().unwrap().unwrap()).unwrap();
        assert_eq!((base.green.is_none(), base.green_parts.len()), (true, 1));
        // The other shard arrives in a later CI job: the run is green.
        push(&t, &green_seg("run-b-2of2", 105, Some((2, 2)))).unwrap();
        let m = pull(&t, &mut Sink::captured().0).unwrap();
        assert_eq!(m.green.as_ref().map(|g| g.epoch), Some(105));
        assert!(m.green_parts.is_empty());

        // Pulled into a cache: written when newer than the local snapshot,
        // left alone when the local one is newer.
        let dir = tmp_dir("green-local");
        std::fs::create_dir_all(&dir).unwrap();
        let local = dir.join(crate::since_green::FILE);
        write_local_in(&dir, &m);
        assert_eq!(
            crate::since_green::load_from(&local).map(|g| g.epoch),
            Some(105)
        );
        let mut newer = m.green.clone().unwrap();
        newer.epoch = 200;
        crate::since_green::record_to(&local, &newer);
        write_local_in(&dir, &m);
        assert_eq!(
            crate::since_green::load_from(&local).map(|g| g.epoch),
            Some(200)
        );
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn base_history_is_packed_small_keyed_and_strict() {
        // 200 tests x 50 runs, the shape a real base holds.
        let slices = (0..50u64).map(|r| RunSlice {
            run: crate::reporting::history::RunMeta {
                seq: 0,
                id: format!("run-{r}"),
                epoch: 1_000 + r,
                commit: Some(format!("{r:040x}")),
                env: "f".repeat(64),
                fixtures: Vec::new(),
            },
            tests: (0..200)
                .map(|t| {
                    (
                        format!("tests/pkg/test_mod{}.py::test_case_{t}[p]", t % 20),
                        crate::reporting::history::Entry {
                            run: 0,
                            outcome: crate::reporting::history::outcome_code(
                                if (r + t) % 17 == 0 {
                                    "failed"
                                } else {
                                    "passed"
                                },
                            )
                            .unwrap(),
                            call: Some(0.01 * (t % 9) as f32),
                            setup: 0.001,
                        },
                    )
                })
                .collect(),
        });
        let history = History::merged(slices, 50);
        let base = Base {
            schema: BASE_SCHEMA,
            history: history.clone(),
            ..Base::default()
        };
        let json = serde_json::to_string(&base).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(v["history"].is_string(), "packed as one string");
        let plain = serde_json::to_string(&history).unwrap();
        assert!(
            json.len() * 4 < plain.len(),
            "packed {} bytes vs plain JSON {} bytes",
            json.len(),
            plain.len()
        );
        let back: Base = serde_json::from_str(&json).unwrap();
        assert_eq!(back.history, history);
        // Keyed by field name, not position: a build that adds a field still
        // reads what an older one wrote, and the other way round.
        let gz = base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            v["history"].as_str().unwrap(),
        )
        .unwrap();
        let mut raw = Vec::new();
        std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(gz.as_slice()), &mut raw)
            .unwrap();
        // Read by name, the other (binary column) fields skipped: a
        // positional array would hand `runs` the schema number and fail.
        #[derive(serde::Deserialize)]
        struct Keyed {
            runs: Vec<serde_json::Value>,
        }
        let tree: Keyed = rmp_serde::from_slice(&raw).unwrap();
        assert!(tree.runs[0]["commit"].is_string(), "{:?}", tree.runs[0]);

        // No history: the field is left out.
        let empty = serde_json::to_value(Base::default()).unwrap();
        assert!(empty.get("history").is_none(), "{empty}");

        // A damaged or foreign value is a corrupt base: reading it fails
        // rather than yielding an empty history compaction would write back.
        for bad in [
            r#""not base64!""#,
            r#""aGVsbG8=""#,
            r#""""#,
            r#"{"runs": []}"#,
            "42",
        ] {
            let doc = format!(r#"{{"schema":1,"durations":{{"t::a":1.5}},"history":{bad}}}"#);
            assert!(serde_json::from_str::<Base>(&doc).is_err(), "{bad}");
        }
    }

    /// A base whose history is a hand-built msgpack `doc` (positional, like
    /// schema 1 wrote), with one duration beside it.
    fn base_with_history(doc: serde_json::Value) -> Vec<u8> {
        let raw = rmp_serde::to_vec(&doc).unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut gz, &raw).unwrap();
        let packed = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            gz.finish().unwrap(),
        );
        format!(r#"{{"schema":1,"durations":{{"t::a":1.5}},"history":"{packed}"}}"#).into_bytes()
    }

    /// Schema `n` in a shape this build can't decode (string outcomes,
    /// `workers`), so only its schema number is peeked at.
    fn history_of_schema(n: u64) -> serde_json::Value {
        serde_json::json!([
            n,
            [[0, "run-0", 1000, null, "env", 4]],
            {"t::a": [[0, "passed", 0.1, 0.0]]}
        ])
    }

    #[test]
    fn base_history_of_another_schema_reads_as_empty_not_corrupt() {
        for n in [0, 99] {
            let root = tmp_dir(&format!("pull-other-history-{n}"));
            let t = DirTransport::new(&root);
            t.write_base(&base_with_history(history_of_schema(n)))
                .unwrap();
            let m = pull(&t, &mut Sink::captured().0).unwrap();
            assert!(m.history.is_empty(), "schema {n}");
            assert_eq!(m.durations.get("t::a"), Some(&1.5), "schema {n}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn compaction_keeps_a_newer_builds_history_and_drops_an_older_ones() {
        let policy = RetentionPolicy {
            keep_last: Some(0),
            max_age: None,
        };
        // Newer: unreadable here, so compacting would write it back empty.
        let root = tmp_dir("compact-newer-history");
        let t = DirTransport::new(&root);
        let doc = base_with_history(history_of_schema(99));
        t.write_base(&doc).unwrap();
        push(&t, &seg("s1", 10, &[("t::a", 2.0)], &[])).unwrap();
        assert!(compact_remote_with(&t, &mut Sink::captured().0, 100, &policy).is_err());
        assert_eq!(t.read_base().unwrap().unwrap(), doc);
        assert_eq!(t.list_segment_ids().unwrap(), vec!["s1".to_string()]);
        let _ = std::fs::remove_dir_all(&root);
        // Older: no build from here on reads it, so it may go.
        let root = tmp_dir("compact-older-history");
        let t = DirTransport::new(&root);
        t.write_base(&base_with_history(history_of_schema(0)))
            .unwrap();
        push(&t, &seg("s1", 10, &[("t::a", 2.0)], &[])).unwrap();
        assert!(compact_remote_with(&t, &mut Sink::captured().0, 100, &policy).is_ok());
        assert!(t.list_segment_ids().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn compaction_never_rewrites_a_base_with_unreadable_history() {
        let root = tmp_dir("compact-bad-history");
        let t = DirTransport::new(&root);
        let doc = br#"{"schema":1,"durations":{"t::a":1.5},"history":"not base64!"}"#;
        t.write_base(doc).unwrap();
        push(&t, &seg("s1", 10, &[("t::a", 2.0)], &[])).unwrap();
        let policy = RetentionPolicy {
            keep_last: Some(0),
            max_age: None,
        };
        assert!(compact_remote_with(&t, &mut Sink::captured().0, 100, &policy).is_err());
        assert_eq!(t.read_base().unwrap().unwrap(), doc.to_vec());
        assert_eq!(t.list_segment_ids().unwrap(), vec!["s1".to_string()]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn history_rides_segments_through_pull_compact_and_local_overlay() {
        let now = crate::time::now_epoch_secs();
        let root = tmp_dir("history");
        let t = DirTransport::new(&root);
        // Past the default 90-day retention: compaction ages it out.
        push(&t, &hist_seg("ancient", now - 200 * 86_400, "failed")).unwrap();
        push(&t, &hist_seg("r1", now - 20, "passed")).unwrap();
        push(&t, &hist_seg("r2", now - 10, "failed")).unwrap();
        // A segment from before history was shared: no `history` key at all.
        t.write_segment(
            "legacy",
            br#"{"schema":1,"id":"legacy","generated_at":5,"durations":{"t::a":1.0}}"#,
        )
        .unwrap();

        let (mut sink, cap) = Sink::captured();
        let m = pull(&t, &mut sink).unwrap();
        assert_eq!(cap.err(), "", "legacy segment parses");
        assert_eq!(strip(&m.history), ["failed", "passed", "failed"]);
        assert_eq!(
            m.history.series("t::a")[2].0.commit.as_deref(),
            Some("c-r2")
        );

        compact_remote_with(
            &t,
            &mut Sink::captured().0,
            now,
            &RetentionPolicy::default(),
        )
        .unwrap();
        let base: Base = serde_json::from_slice(&t.read_base().unwrap().unwrap()).unwrap();
        assert_eq!(
            strip(&base.history),
            ["passed", "failed"],
            "aged in the base"
        );
        // A lingering copy of a folded run never lands twice.
        push(&t, &hist_seg("r2", now - 10, "failed")).unwrap();
        let m = pull(&t, &mut Sink::captured().0).unwrap();
        assert_eq!(strip(&m.history), ["passed", "failed"]);

        // Pull into a cache that already holds r1 (this machine pushed it)
        // plus a local-only run: r1 once, local run kept, epoch order.
        let dir = tmp_dir("history-local");
        std::fs::create_dir_all(&dir).unwrap();
        let local = History::merged(
            [
                hist_seg("r1", now - 20, "passed").history.unwrap(),
                hist_seg("local", now - 15, "passed").history.unwrap(),
            ],
            50,
        );
        std::fs::write(dir.join(history::FILE), rmp_serde::to_vec(&local).unwrap()).unwrap();
        write_local_in(&dir, &m);
        let got = history::load_from(&dir.join(history::FILE));
        let ids: Vec<&str> = got.runs.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["r1", "local", "r2"]);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_remote_writes_base_deletes_segments_no_double_count() {
        let root = tmp_dir("compact");
        let t = DirTransport::new(&root);
        push(
            &t,
            &seg("s1", 10, &[("t::a", 1.0)], &[("t::f", FlakeKind::Flaky)]),
        )
        .unwrap();
        push(
            &t,
            &seg("s2", 20, &[("t::a", 3.0)], &[("t::f", FlakeKind::Flaky)]),
        )
        .unwrap();
        assert_eq!(compact_all(&t, &mut Sink::captured().0).unwrap(), 2);
        // Segments gone, base present.
        assert!(t.list_segment_ids().unwrap().is_empty());
        assert!(t.read_base().unwrap().is_some());
        // Pull off the base alone reproduces the merged state.
        let m = pull(&t, &mut Sink::captured().0).unwrap();
        assert_eq!(m.durations.get("t::a"), Some(&3.0));
        assert_eq!(m.flakes.get("t::f").unwrap().flaky, 2);
        // A lingering copy of an already-folded segment must not double-count.
        push(
            &t,
            &seg("s1", 10, &[("t::a", 1.0)], &[("t::f", FlakeKind::Flaky)]),
        )
        .unwrap();
        assert_eq!(
            pull(&t, &mut Sink::captured().0)
                .unwrap()
                .flakes
                .get("t::f")
                .unwrap()
                .flaky,
            2
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dir_transport_coverage_slices_union_on_pull() {
        // Two shards push partial coverage slices (same file+hash, disjoint
        // lines); a pull merges them into the full line->test index — the whole
        // point of folding coverage into the shared cache.
        let root = tmp_dir("cov-roundtrip");
        let t = DirTransport::new(&root);
        push(
            &t,
            &cov_seg("shard1", 10, &[("mod.py", "H1", &[(1, &["t::a"])])]),
        )
        .unwrap();
        push(
            &t,
            &cov_seg("shard2", 10, &[("mod.py", "H1", &[(2, &["t::b"])])]),
        )
        .unwrap();
        let m = pull(&t, &mut Sink::captured().0).unwrap();
        assert_eq!(cov_lines(&m, "mod.py", 1), vec!["t::a"]);
        assert_eq!(cov_lines(&m, "mod.py", 2), vec!["t::b"]);
        // Compaction folds the slices into the base and survives a re-pull.
        assert_eq!(compact_all(&t, &mut Sink::captured().0).unwrap(), 2);
        let m2 = pull(&t, &mut Sink::captured().0).unwrap();
        assert_eq!(cov_lines(&m2, "mod.py", 1), vec!["t::a"]);
        assert_eq!(cov_lines(&m2, "mod.py", 2), vec!["t::b"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn compact_remote_keeps_unparseable_segments() {
        // A corrupt segment must not be folded-then-deleted (that would destroy
        // data never folded into the base). It survives; valid ones fold + prune.
        let root = tmp_dir("compact-corrupt");
        let t = DirTransport::new(&root);
        push(&t, &seg("good", 10, &[("t::a", 1.0)], &[])).unwrap();
        let corrupt = root.join("segments").join("seg-bad.json");
        std::fs::create_dir_all(corrupt.parent().unwrap()).unwrap();
        std::fs::write(&corrupt, b"{ not json").unwrap();
        assert_eq!(compact_all(&t, &mut Sink::captured().0).unwrap(), 1); // only "good" folded
        assert!(corrupt.exists(), "unparseable segment must be kept");
        assert_eq!(t.list_segment_ids().unwrap(), vec!["bad".to_string()]);
        assert_eq!(
            pull(&t, &mut Sink::captured().0)
                .unwrap()
                .durations
                .get("t::a"),
            Some(&1.0)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn durations_equal_timestamp_deterministic_by_id() {
        // Same nodeid + same generated_at, different value/id: higher id applies
        // last and wins, independent of input (filesystem-list) order.
        let a = seg("id-a", 100, &[("t::x", 1.0)], &[]);
        let b = seg("id-b", 100, &[("t::x", 2.0)], &[]);
        let m1 = merge(None, vec![a.clone(), b.clone()]);
        let m2 = merge(None, vec![b, a]);
        assert_eq!(m1.durations.get("t::x"), Some(&2.0));
        assert_eq!(m1, m2);
    }

    #[test]
    fn push_rejects_unsafe_segment_id() {
        let root = tmp_dir("bad-id");
        let t = DirTransport::new(&root);
        assert!(push(&t, &seg("../escape", 1, &[], &[])).is_err());
        assert!(push(&t, &seg("a/b", 1, &[], &[])).is_err());
        assert!(push(&t, &seg("a\\b", 1, &[], &[])).is_err());
        assert!(push(&t, &seg("", 1, &[], &[])).is_err());
        assert!(push(&t, &seg("run1-1of2", 1, &[("t::a", 1.0)], &[])).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A DirTransport that fails one write op, to prove write failures surface
    /// as `Err` (not a silently-swallowed no-op).
    enum FailAt {
        Base,
        Segment,
    }
    struct FailingTransport {
        inner: DirTransport,
        fail: FailAt,
    }
    impl Transport for FailingTransport {
        fn list_segment_ids(&self) -> Result<Vec<String>> {
            self.inner.list_segment_ids()
        }
        fn read_segment(&self, id: &str) -> Result<Option<Vec<u8>>> {
            self.inner.read_segment(id)
        }
        fn read_base(&self) -> Result<Option<Vec<u8>>> {
            self.inner.read_base()
        }
        fn write_segment(&self, id: &str, b: &[u8]) -> Result<()> {
            if matches!(self.fail, FailAt::Segment) {
                anyhow::bail!("simulated segment write failure");
            }
            self.inner.write_segment(id, b)
        }
        fn write_base(&self, b: &[u8]) -> Result<()> {
            if matches!(self.fail, FailAt::Base) {
                anyhow::bail!("simulated base write failure");
            }
            self.inner.write_base(b)
        }
        fn delete_segment(&self, id: &str) -> Result<()> {
            self.inner.delete_segment(id)
        }
    }

    #[test]
    fn push_surfaces_write_failure() {
        // A failed segment write must be reported, not swallowed as success.
        let root = tmp_dir("push-write-fail");
        let t = FailingTransport {
            inner: DirTransport::new(&root),
            fail: FailAt::Segment,
        };
        assert!(push(&t, &seg("s1", 10, &[("t::a", 1.0)], &[])).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    // ---- retention policy ---------------------------------------------------

    fn pairs(v: &[(&str, u64)]) -> Vec<(String, u64)> {
        v.iter().map(|(id, ts)| (id.to_string(), *ts)).collect()
    }

    #[test]
    fn retention_fold_all_when_unset() {
        let segs = pairs(&[("a", 10), ("b", 20), ("c", 30)]);
        let mut fold = select_segments_to_fold(&segs, 100, &RetentionPolicy::default());
        fold.sort();
        assert_eq!(fold, vec!["a", "b", "c"]);
    }

    #[test]
    fn retention_keep_last_retains_newest_n() {
        let segs = pairs(&[("a", 10), ("b", 20), ("c", 30), ("d", 40)]);
        let fold = select_segments_to_fold(
            &segs,
            100,
            &RetentionPolicy {
                keep_last: Some(2),
                max_age: None,
            },
        );
        // Newest two (d@40, c@30) retained; older folded.
        let mut fold = fold;
        fold.sort();
        assert_eq!(fold, vec!["a", "b"]);
    }

    #[test]
    fn retention_max_age_retains_young() {
        let segs = pairs(&[("old", 10), ("mid", 50), ("new", 90)]);
        // now=100, max_age=60 -> retain age<=60 (mid@50 age50, new@90 age10);
        // old@10 age90 folded.
        let fold = select_segments_to_fold(
            &segs,
            100,
            &RetentionPolicy {
                keep_last: None,
                max_age: Some(60),
            },
        );
        assert_eq!(fold, vec!["old"]);
    }

    #[test]
    fn retention_count_or_age_union_retains() {
        // keep_last=1 retains new@90; max_age=15 also retains new; old+mid folded.
        let segs = pairs(&[("old", 10), ("mid", 50), ("new", 90)]);
        let mut fold = select_segments_to_fold(
            &segs,
            100,
            &RetentionPolicy {
                keep_last: Some(1),
                max_age: Some(15),
            },
        );
        fold.sort();
        assert_eq!(fold, vec!["mid", "old"]);
    }

    #[test]
    fn retention_future_timestamp_is_retained() {
        // Clock skew: ts>now -> saturating_sub age 0 -> retained by any age rule.
        let segs = pairs(&[("future", 200)]);
        let fold = select_segments_to_fold(
            &segs,
            100,
            &RetentionPolicy {
                keep_last: None,
                max_age: Some(1),
            },
        );
        assert!(fold.is_empty());
    }

    #[test]
    fn compact_remote_with_keeps_recent_folds_old() {
        // Two old + one new segment; keep_last=1 folds the two old into base and
        // deletes them, leaving the newest loose. A pull still reproduces all.
        let root = tmp_dir("compact-retain");
        let t = DirTransport::new(&root);
        push(&t, &seg("old1", 10, &[("t::a", 1.0)], &[])).unwrap();
        push(&t, &seg("old2", 20, &[("t::a", 2.0)], &[])).unwrap();
        push(&t, &seg("new", 30, &[("t::a", 3.0)], &[])).unwrap();
        let (folded, retained) = compact_remote_with(
            &t,
            &mut Sink::captured().0,
            100,
            &RetentionPolicy {
                keep_last: Some(1),
                max_age: None,
            },
        )
        .unwrap();
        assert_eq!((folded, retained), (2, 1));
        assert_eq!(t.list_segment_ids().unwrap(), vec!["new".to_string()]);
        // Base (old1+old2) + loose "new" merge back to the newest duration.
        let m = pull(&t, &mut Sink::captured().0).unwrap();
        assert_eq!(m.durations.get("t::a"), Some(&3.0));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn compact_delete_gated_on_persisted_absorbed_set() {
        // Simulate a concurrent compaction winning the base write: the base
        // that ends up persisted does NOT list our folded ids in `absorbed`.
        // Deletes must be withheld so the folded segments stay loose (no data
        // loss) rather than being pruned into oblivion.
        struct RewriteBaseTransport {
            inner: DirTransport,
        }
        impl Transport for RewriteBaseTransport {
            fn list_segment_ids(&self) -> Result<Vec<String>> {
                self.inner.list_segment_ids()
            }
            fn read_segment(&self, id: &str) -> Result<Option<Vec<u8>>> {
                self.inner.read_segment(id)
            }
            fn read_base(&self) -> Result<Option<Vec<u8>>> {
                self.inner.read_base()
            }
            fn write_segment(&self, id: &str, b: &[u8]) -> Result<()> {
                self.inner.write_segment(id, b)
            }
            fn write_base(&self, _b: &[u8]) -> Result<()> {
                // A concurrent winner overwrote the base with an empty absorbed
                // set (it folded a different segment set than we did).
                let empty = compact(None, Vec::new());
                self.inner.write_base(&serde_json::to_vec(&empty).unwrap())
            }
            fn delete_segment(&self, id: &str) -> Result<()> {
                self.inner.delete_segment(id)
            }
        }
        let root = tmp_dir("compact-race-guard");
        let t = RewriteBaseTransport {
            inner: DirTransport::new(&root),
        };
        push(&t, &seg("s1", 10, &[("t::a", 1.0)], &[])).unwrap();
        push(&t, &seg("s2", 20, &[("t::b", 2.0)], &[])).unwrap();
        let (folded, _) =
            compact_remote_with(&t, &mut Sink::captured().0, 0, &RetentionPolicy::default())
                .unwrap();
        assert_eq!(folded, 2);
        // Persisted base didn't absorb s1/s2 -> deletes withheld -> both kept.
        let mut ids = t.list_segment_ids().unwrap();
        ids.sort();
        assert_eq!(ids, vec!["s1".to_string(), "s2".to_string()]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn transport_for_dispatches_on_scheme() {
        // Bare path and file:// are directories; unknown schemes bail; http://
        // is rejected until the HTTP transport lands.
        assert!(transport_for("/tmp/x").is_ok());
        assert!(transport_for("file:///tmp/x").is_ok());
        // Unknown schemes bail loudly rather than silently making a junk dir.
        let err = match transport_for("azblob://c/x") {
            Ok(_) => panic!("azblob:// should be rejected"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("not supported"), "got {err}");
    }

    #[test]
    fn compact_remote_keeps_segments_when_base_write_fails() {
        // If the base write fails, segments must NOT be deleted — no data loss.
        let root = tmp_dir("compact-basefail");
        let seed = DirTransport::new(&root);
        push(&seed, &seg("s1", 10, &[("t::a", 1.0)], &[])).unwrap();
        push(&seed, &seg("s2", 20, &[("t::a", 2.0)], &[])).unwrap();
        let t = FailingTransport {
            inner: DirTransport::new(&root),
            fail: FailAt::Base,
        };
        assert!(
            compact_all(&t, &mut Sink::captured().0).is_err(),
            "base write failure must fail compaction"
        );
        let mut ids = t.list_segment_ids().unwrap();
        ids.sort();
        assert_eq!(
            ids,
            vec!["s1".to_string(), "s2".to_string()],
            "segments must survive"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn scope_costs_ride_segments_and_the_base_newest_wins() {
        let mut a = seg("a", 1, &[], &[]);
        a.scope_costs = HashMap::from([("db.py".into(), 2.0), ("old.py".into(), 1.0)]);
        let mut b = seg("b", 2, &[], &[]);
        b.scope_costs = HashMap::from([("db.py".into(), 3.0)]);
        let merged = merge(None, vec![b.clone(), a.clone()]);
        assert_eq!(merged.scope_costs["db.py"], 3.0, "newest segment wins");
        assert_eq!(merged.scope_costs["old.py"], 1.0);
        // Folded into a base and pulled again: still there.
        let base = compact(None, vec![a, b]);
        assert_eq!(merge(Some(base), vec![]).scope_costs["db.py"], 3.0);
        // A segment with none writes no field, and an older one without it reads.
        let json = serde_json::to_string(&seg("c", 3, &[], &[])).unwrap();
        assert!(!json.contains("scope_costs"), "{json}");
        let read: Segment = serde_json::from_str(&json).unwrap();
        assert!(read.scope_costs.is_empty());
    }

    #[test]
    fn segment_from_run_carries_scope_cost_means() {
        let mut run = Run::default();
        run.add_scope_costs(vec![
            crate::scheduling::proto::ScopeCost {
                key: "db.py".into(),
                total: 3.0,
                count: 2,
            },
            crate::scheduling::proto::ScopeCost {
                key: "db.py".into(),
                total: 1.0,
                count: 2,
            },
        ]);
        let s = segment_from_run("x".into(), 1, &run, CoverageIndex::default(), None, None);
        assert_eq!(s.scope_costs, HashMap::from([("db.py".to_string(), 1.0)]));
    }

    #[test]
    fn own_setup_rides_push_and_pull_into_the_scheduling_cost() {
        use crate::scheduling::durations;
        let report = |when: &str, d: f64| -> crate::scheduling::proto::Report {
            serde_json::from_value(serde_json::json!({
                "nodeid": "src/lib.rs::t", "when": when, "outcome": "passed", "duration": d,
            }))
            .unwrap()
        };
        // Under the crate dir (the tests' cwd), so the pulled entry stays fresh.
        let id = "src/lib.rs::t";
        let mut run = Run::default();
        run.record(None, report("setup", 3.0));
        run.record(None, report("call", 0.1));
        let pushed = segment_from_run("a".into(), 1, &run, CoverageIndex::default(), None, None);
        assert_eq!(pushed.setups, HashMap::from([(id.to_string(), 3.0)]));
        // Folded into a base, then pulled on a machine with no local cache:
        // --budget and LPT cost the test its setup too, not the call alone.
        let base = compact(None, vec![pushed.clone()]);
        let dir = std::env::temp_dir().join(format!("rstest-pull-setup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        write_local_in(&dir, &merge(Some(base), vec![]));
        let cost = durations::costs_from(&dir.join(durations::FILE))[id];
        assert!((cost - 3.1).abs() < 1e-9, "{cost}");
        // A newer timing from a build that sends no setup drops the older one.
        let newer = seg("b", 2, &[(id, 0.2)], &[]);
        assert!(merge(None, vec![pushed, newer]).setups.is_empty());
        // The fixture got fast: the newer push's negligible setup replaces the
        // local 3s instead of reading as "no setup sent".
        let mut fast = Run::default();
        fast.record(None, report("setup", 0.0002));
        fast.record(None, report("call", 0.1));
        let fast = segment_from_run("c".into(), 3, &fast, CoverageIndex::default(), None, None);
        write_local_in(&dir, &merge(None, vec![fast]));
        let cost = durations::costs_from(&dir.join(durations::FILE))[id];
        assert!((cost - 0.1).abs() < 1e-9, "{cost}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_local_overlays_pulled_scope_costs() {
        use crate::scheduling::durations;
        let dir =
            std::env::temp_dir().join(format!("rstest-write-local-scope-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(durations::SCOPE_FILE);
        std::fs::write(&path, r#"{"local.py": 1.0, "db.py": 0.1}"#).unwrap();
        let merged = Merged {
            scope_costs: HashMap::from([("db.py".to_string(), 4.0)]),
            ..Merged::default()
        };
        write_local_in(&dir, &merged);
        let got: HashMap<String, f64> =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            got,
            HashMap::from([("local.py".into(), 1.0), ("db.py".into(), 4.0)])
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
