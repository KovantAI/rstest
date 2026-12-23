//! Per-test run history: `.rstest_cache/history.msgpack` in the cwd.
//! Every other cache keeps the latest value per test; this one keeps a bounded
//! series (the last `RSTEST_HISTORY_RUNS` runs, default 50) so `explain` can
//! show an outcome strip, duration spread and the commit a test broke at.
//!
//! Run-level context (epoch, commit, env fingerprint) is stored once per run;
//! each test entry points at its run by `seq`. Aged by the same
//! `RSTEST_FLAKE_RETENTION_DAYS` window as `flakes.json`.
//!
//! `--cache-push` publishes each run as a [`RunSlice`]; pull and compaction
//! fold slices back with [`History::merged`], which dedupes by run id, so the
//! same run arriving from the local file, a segment and the base lands once.

use std::collections::{HashMap, HashSet, VecDeque};

use serde::{Deserialize, Serialize};

use crate::cache;
use crate::reporting::report::{Run, TestEntry};

pub const FILE: &str = "history.msgpack";
/// Bump on any change a released build can't read. 1: one msgpack value per
/// entry field. 2: columns ([`Packed`]); a 1 file converts on read. 3: each
/// run carries its fixture times ([`RunMeta::fixtures`]); a 2 file reads as
/// is (runs without fixture times), but a schema-2 build can't read a 3 one.
/// 4: each run carries its cost ([`RunMeta::cost`]); a 2 or 3 file reads as
/// is (runs without cost).
const SCHEMA: u32 = 4;

/// Outcome names, indexed by [`Entry::outcome`]. Append only: the index is
/// what's on disk.
const OUTCOMES: [&str; 9] = [
    "passed",
    "failed",
    "errors",
    "skipped",
    "xfailed",
    "xpassed",
    "quarantined",
    "flaky",
    "crashed",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunMeta {
    /// Monotonic id within this file; entries reference it. `u64` so it never
    /// wraps into a still-referenced id.
    pub seq: u64,
    /// The run's uid: what [`History::merged`] dedupes on, so one run pulled
    /// from several places lands once.
    pub id: String,
    pub epoch: u64,
    /// `git rev-parse HEAD` at run start, suffixed `-dirty` when the working
    /// tree had uncommitted changes then; `None` outside a git checkout.
    pub commit: Option<String>,
    /// [`crate::incremental::env_fingerprint`] at run start. Last and
    /// defaulted, so a file or segment written before it existed still loads.
    #[serde(default)]
    pub env: String,
    /// Every fixture set up in the run, with its setup and teardown time.
    /// Last and defaulted, like `env`. A segment carries them here; the
    /// history file stores them apart, names once ([`Packed::fixtures`]).
    #[serde(default)]
    pub fixtures: Vec<FixtureTiming>,
    /// What the run cost; `None` for a run recorded before schema 4. Last
    /// and defaulted, like `env`.
    #[serde(default)]
    pub cost: Option<RunCost>,
}

/// One run's runner size and how busy its workers were: what `rstest report
/// --cost` reads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunCost {
    /// Run wall seconds, start to the end of the test protocol.
    pub wall: f32,
    /// Pool size (`-n`); 1 for an in-process run.
    pub workers: u16,
    /// `available_parallelism` on the runner (cgroup quotas included).
    pub cores: u16,
    /// Per worker, in `gw` order: summed test protocol seconds. One entry
    /// per worker, idle ones 0.
    pub busy: Vec<f32>,
    /// Summed test CPU seconds, when any test measured it (`--doctor`, a
    /// live stream); `None` otherwise.
    pub cpu: Option<f32>,
}

/// One fixture's setups in one run (all workers), and their summed setup and
/// teardown seconds. A run that set a fixture up for only some of its tests
/// (a subset run, cached tests) has a smaller count: compare per setup.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FixtureTiming {
    /// `baseid::argname`; a bare argname for a plugin or root-conftest fixture.
    pub id: String,
    pub scope: String,
    pub count: u32,
    pub setup: f32,
    pub teardown: f32,
}

impl FixtureTiming {
    /// Mean seconds per setup, setup and teardown together.
    pub fn per_setup(&self) -> f64 {
        f64::from(self.setup + self.teardown) / f64::from(self.count.max(1))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// [`RunMeta::seq`] of the run that produced this entry.
    pub run: u64,
    /// Index into [`OUTCOMES`]: a [`TestEntry::outcome`] bucket, or `flaky` /
    /// `crashed`. A byte, not the name: this file holds tests x runs entries.
    pub outcome: u8,
    /// Call-phase seconds; `None` when the call phase never ran.
    pub call: Option<f32>,
    pub setup: f32,
}

/// One run's contribution: what `record` adds locally and what a shared-cache
/// segment carries. `tests[..].run` is ignored; the run is `run`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunSlice {
    pub run: RunMeta,
    pub tests: HashMap<String, Entry>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(try_from = "Packed")]
pub struct History {
    schema: u32,
    pub runs: Vec<RunMeta>,
    /// Oldest first.
    pub tests: HashMap<String, VecDeque<Entry>>,
}

impl Default for History {
    fn default() -> Self {
        Self {
            schema: SCHEMA,
            runs: Vec::new(),
            tests: HashMap::new(),
        }
    }
}

/// The [`Entry::outcome`] byte for an outcome name.
pub fn outcome_code(name: &str) -> Option<u8> {
    OUTCOMES.iter().position(|o| *o == name).map(|i| i as u8)
}

impl Entry {
    pub fn outcome_name(&self) -> &'static str {
        OUTCOMES
            .get(usize::from(self.outcome))
            .copied()
            .unwrap_or("unknown")
    }
}

impl History {
    /// No recorded run.
    pub fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }

    /// Each test's median setup seconds over its recorded runs.
    pub fn median_setup(&self) -> HashMap<String, f64> {
        self.tests
            .iter()
            .filter(|(_, e)| !e.is_empty())
            .map(|(id, entries)| {
                let mut s: Vec<f32> = entries.iter().map(|e| e.setup).collect();
                s.sort_by(f32::total_cmp);
                (id.clone(), f64::from(s[s.len() / 2]))
            })
            .collect()
    }

    /// `nodeid`'s entries paired with their run, oldest first.
    /// Every fixture's recorded timings by (`baseid::argname`, scope), oldest
    /// run first; a run that didn't set a fixture up has no entry for it.
    pub fn fixture_series(&self) -> HashMap<(&str, &str), Vec<(&RunMeta, &FixtureTiming)>> {
        let mut out: HashMap<(&str, &str), Vec<(&RunMeta, &FixtureTiming)>> = HashMap::new();
        for r in &self.runs {
            for f in &r.fixtures {
                out.entry((f.id.as_str(), f.scope.as_str()))
                    .or_default()
                    .push((r, f));
            }
        }
        out
    }

    pub fn series(&self, nodeid: &str) -> Vec<(&RunMeta, &Entry)> {
        let runs: HashMap<u64, &RunMeta> = self.runs.iter().map(|r| (r.seq, r)).collect();
        self.tests
            .get(nodeid)
            .into_iter()
            .flatten()
            .filter_map(|e| runs.get(&e.run).map(|r| (*r, e)))
            .collect()
    }

    /// Tests whose recorded series flipped at least `min` times, sorted. A
    /// flip is a run rescued by `--reruns` (`flaky`) or a failure right after
    /// a pass on the same clean commit and env (non-pass/non-fail outcomes like
    /// `skipped` are stepped over). A test that broke and stays broken flips
    /// once, so a real regression is never auto-quarantined at the default
    /// `min`; one broken and fixed across edits doesn't flip at all. A test
    /// [`failing_now`] is left out whatever its past flips: a flapper that
    /// then broke for real must fail the run again.
    pub fn flippers(&self, min: u32) -> Vec<String> {
        let runs: HashMap<u64, &RunMeta> = self.runs.iter().map(|r| (r.seq, r)).collect();
        let mut out: Vec<String> = self
            .tests
            .iter()
            .filter(|(_, s)| {
                // Only a failure or a rerun rescue can flip: skip the
                // all-green majority before the per-entry run lookups.
                s.iter()
                    .any(|e| matches!(e.outcome_name(), "flaky") || is_fail(e.outcome_name()))
                    && !failing_now(s.iter().map(Entry::outcome_name))
                    && flips(s.iter().filter_map(|e| runs.get(&e.run).map(|r| (*r, e)))) >= min
            })
            .map(|(id, _)| id.clone())
            .collect();
        out.sort();
        out
    }

    /// Co-failure partners, for `--order fail-fast`: for each test A, the tests
    /// B that failed in the same runs, scored P(B failed | A failed, B ran).
    /// Only hard failures count (`failed`/`errors`): a `flaky` rescue is noise
    /// and a `crashed` test failed because it shared a dead worker, not a
    /// cause. A mass failure is left out: more than [`COFAIL_MASS_MIN`]
    /// failures that are also more than [`COFAIL_MASS_PCT`]% of the run (one
    /// bad commit would link everything to everything), or more than
    /// [`COFAIL_MAX_RUN_FAILURES`] at all (a big suite's standing breakage;
    /// it also bounds the pair count, which is quadratic). A partner needs
    /// [`COFAIL_MIN_RUNS`] shared failing runs and a score of at least
    /// [`COFAIL_MIN_P`]; each test keeps its best [`COFAIL_MAX_PARTNERS`],
    /// highest score first.
    pub fn cofail(&self) -> CoFail {
        let mut ran: HashMap<u64, usize> = HashMap::new();
        let mut failed: HashMap<u64, Vec<&str>> = HashMap::new();
        for (id, series) in &self.tests {
            for e in series {
                *ran.entry(e.run).or_default() += 1;
                if matches!(e.outcome_name(), "failed" | "errors") {
                    failed.entry(e.run).or_default().push(id);
                }
            }
        }
        failed.retain(|run, f| {
            f.len() <= COFAIL_MAX_RUN_FAILURES
                && f.len() <= COFAIL_MASS_MIN.max(ran[run] * COFAIL_MASS_PCT / 100)
        });
        let mut fail_runs: HashMap<&str, Vec<u64>> = HashMap::new();
        let mut both: HashMap<(&str, &str), u32> = HashMap::new();
        for (&run, f) in &failed {
            for &a in f {
                fail_runs.entry(a).or_default().push(run);
                for &b in f {
                    if a != b {
                        *both.entry((a, b)).or_default() += 1;
                    }
                }
            }
        }
        let mut out = CoFail::new();
        for ((a, b), n) in both {
            if n < COFAIL_MIN_RUNS {
                continue;
            }
            // Runs where A failed and B ran: B absent (deselected, a shard)
            // says nothing about whether it fails with A.
            let b_runs = &self.tests[b];
            let ran_with = fail_runs[a]
                .iter()
                .filter(|r| b_runs.iter().any(|e| e.run == **r))
                .count();
            let p = n as f32 / ran_with as f32;
            if p >= COFAIL_MIN_P {
                out.entry(a.to_string())
                    .or_default()
                    .push((b.to_string(), p));
            }
        }
        for partners in out.values_mut() {
            partners.sort_by(|x, y| y.1.total_cmp(&x.1).then_with(|| x.0.cmp(&y.0)));
            partners.truncate(COFAIL_MAX_PARTNERS);
        }
        out
    }

    /// Every run with its entries: the inverse of `append`.
    pub fn into_slices(self) -> Vec<RunSlice> {
        let mut by_seq: HashMap<u64, RunSlice> = self
            .runs
            .into_iter()
            .map(|r| {
                (
                    r.seq,
                    RunSlice {
                        run: r,
                        tests: HashMap::new(),
                    },
                )
            })
            .collect();
        for (id, series) in self.tests {
            for e in series {
                if let Some(s) = by_seq.get_mut(&e.run) {
                    s.tests.insert(id.clone(), e);
                }
            }
        }
        by_seq.into_values().collect()
    }

    /// Build a history from runs gathered from several places (local file,
    /// shared-cache base, segments): the first copy of each run id wins, runs
    /// are replayed oldest first (`epoch`, then id, so every reader merges the
    /// same way), and each test keeps its newest `cap` entries.
    pub fn merged(slices: impl IntoIterator<Item = RunSlice>, cap: usize) -> History {
        let mut seen = HashSet::new();
        let mut runs: Vec<RunSlice> = slices
            .into_iter()
            .filter(|s| seen.insert(s.run.id.clone()))
            .collect();
        runs.sort_by(|a, b| {
            a.run
                .epoch
                .cmp(&b.run.epoch)
                .then_with(|| a.run.id.cmp(&b.run.id))
        });
        let mut h = History::default();
        for s in runs {
            h.append(s.run, s.tests.into_iter().collect(), cap);
        }
        h
    }

    /// Add one run. Each test's series is trimmed to the newest `cap` entries
    /// and runs no entry points at any more are dropped.
    fn append(&mut self, mut meta: RunMeta, entries: Vec<(String, Entry)>, cap: usize) {
        meta.seq = self.runs.last().map_or(0, |r| r.seq + 1);
        for (id, mut e) in entries {
            e.run = meta.seq;
            let s = self.tests.entry(id).or_default();
            s.push_back(e);
            while s.len() > cap {
                s.pop_front();
            }
        }
        self.runs.push(meta);
        self.gc_runs();
    }

    /// Drop entries from runs older than `max_age` (`0` keeps everything).
    /// `saturating_sub`: a future epoch (clock skew) is kept, never wiped.
    pub fn age(&mut self, now: u64, max_age: u64) {
        if max_age == 0 {
            return;
        }
        let expired: HashSet<u64> = self
            .runs
            .iter()
            .filter(|r| now.saturating_sub(r.epoch) > max_age)
            .map(|r| r.seq)
            .collect();
        if expired.is_empty() {
            return;
        }
        self.tests.retain(|_, s| {
            s.retain(|e| !expired.contains(&e.run));
            !s.is_empty()
        });
        self.gc_runs();
    }

    fn gc_runs(&mut self) {
        let live: HashSet<u64> = self.tests.values().flatten().map(|e| e.run).collect();
        self.runs.retain(|r| live.contains(&r.seq));
    }
}

/// [`History::cofail`]'s result: test -> (partner, score), best first.
pub type CoFail = HashMap<String, Vec<(String, f32)>>;
/// A run is a mass failure past this many failures AND [`COFAIL_MASS_PCT`].
pub const COFAIL_MASS_MIN: usize = 10;
pub const COFAIL_MASS_PCT: usize = 5;
pub const COFAIL_MAX_RUN_FAILURES: usize = 100;
pub const COFAIL_MIN_RUNS: u32 = 2;
pub const COFAIL_MIN_P: f32 = 0.5;
pub const COFAIL_MAX_PARTNERS: usize = 32;

/// One character per run for the human strip.
pub(crate) fn glyph(outcome: &str) -> char {
    if is_pass(outcome) {
        if outcome == "flaky" {
            '~'
        } else {
            '✓'
        }
    } else if is_fail(outcome) {
        '✗'
    } else {
        '-'
    }
}

/// A failing outcome, as flips and [`failing_now`] read it.
pub fn is_fail(outcome: &str) -> bool {
    matches!(outcome, "failed" | "errors" | "crashed" | "quarantined")
}

/// A passing outcome (a flaky pass counts).
pub fn is_pass(outcome: &str) -> bool {
    matches!(outcome, "passed" | "flaky")
}

/// The latest 3 pass/fail results (oldest-first `outcomes`) all failed: it
/// broke and isn't flapping now.
pub fn failing_now<'a>(outcomes: impl DoubleEndedIterator<Item = &'a str>) -> bool {
    let tail: Vec<&str> = outcomes
        .rev()
        .filter(|o| is_fail(o) || is_pass(o))
        .take(3)
        .collect();
    tail.len() == 3 && tail.iter().all(|o| is_fail(o))
}

fn flips<'a>(series: impl IntoIterator<Item = (&'a RunMeta, &'a Entry)>) -> u32 {
    flip_positions(series).len() as u32
}

/// Indices (oldest first) of the flips in one test's `(run, entry)` series:
/// a `flaky` pass, or a fail right after a pass. The pass-then-fail counts
/// only when both runs share a commit with no uncommitted edits and the same
/// env fingerprint: across a code change the fail is the change, and across
/// envs (a tox/CI matrix on one commit) it is that env, not flakiness. Skips,
/// xfails etc. are stepped over.
pub fn flip_positions<'a>(
    series: impl IntoIterator<Item = (&'a RunMeta, &'a Entry)>,
) -> Vec<usize> {
    let mut out = Vec::new();
    // The (commit, env) of the latest run, when that run passed.
    let mut last_pass: Option<(Option<&str>, &str)> = None;
    for (i, (r, e)) in series.into_iter().enumerate() {
        let at = (r.commit.as_deref(), r.env.as_str());
        match e.outcome_name() {
            "flaky" => {
                out.push(i);
                last_pass = Some(at);
            }
            "passed" => last_pass = Some(at),
            "failed" | "errors" | "crashed" | "quarantined" => {
                let clean = at.0.is_some_and(|c| !c.ends_with("-dirty"));
                if clean && last_pass == Some(at) {
                    out.push(i);
                }
                last_pass = None;
            }
            _ => {}
        }
    }
    out
}

/// Entries kept per test. `RSTEST_HISTORY_RUNS`, default 50, minimum 1.
pub fn cap() -> usize {
    parse_cap(std::env::var("RSTEST_HISTORY_RUNS").ok())
}

fn parse_cap(raw: Option<String>) -> usize {
    raw.and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(50)
        .max(1)
}

/// One test's entry for this run, or `None` when the outcome isn't a real
/// result: an interrupt stopped it mid-run, or `--incremental` carried a past
/// pass forward without running it.
fn entry_for(e: &TestEntry) -> Option<Entry> {
    if e.interrupted || e.cached {
        return None;
    }
    let outcome = if e.crashed {
        "crashed"
    } else if e.flaky {
        "flaky"
    } else {
        e.outcome()
    };
    Some(Entry {
        run: 0,
        outcome: outcome_code(outcome)?,
        // A run --durations-regress flagged keeps its time out of the
        // history, as out of durations.json: the gate's baseline must not
        // drift toward the regression and silence it.
        call: e
            .duration
            .filter(|_| e.duration_regressed.is_none())
            .map(|d| d as f32),
        setup: e.setup_seconds as f32,
    })
}

/// Decode a msgpack history, either struct encoding. `Ok(None)` is a
/// well-formed history of another schema: unreadable here, but not damage.
/// An older schema's fields may not decode at all, so on an error only its
/// schema number is peeked at.
pub fn from_msgpack(raw: &[u8]) -> Result<Option<History>, rmp_serde::decode::Error> {
    match rmp_serde::from_slice::<History>(raw) {
        // Schema 2 is 3 without fixture times, 3 is 4 without run cost:
        // both read as is.
        Ok(mut h) if h.schema == 2 || h.schema == 3 => {
            h.schema = SCHEMA;
            Ok(Some(h))
        }
        Ok(h) => Ok((h.schema == SCHEMA).then_some(h)),
        Err(e) => match msgpack_schema(raw) {
            // Converted once: the next record writes it back as schema 2.
            Some(1) => rmp_serde::from_slice::<V1>(raw).map(|v| {
                Some(History {
                    schema: SCHEMA,
                    runs: v.runs,
                    tests: v.tests,
                })
            }),
            Some(s) if s != u64::from(SCHEMA) => Ok(None),
            _ => Err(e),
        },
    }
}

/// Whether a msgpack history was written by a newer build: data this one
/// can't read, but must not overwrite either.
pub fn from_newer_build(raw: &[u8]) -> bool {
    msgpack_schema(raw).is_some_and(|s| s > u64::from(SCHEMA))
}

/// The `schema` of a msgpack history, either struct encoding, of any layout:
/// the first field (`to_vec`) or the `schema` key (`to_vec_named`), every
/// other value skipped unread.
fn msgpack_schema(raw: &[u8]) -> Option<u64> {
    use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};
    struct Schema(Option<u64>);
    impl<'de> Deserialize<'de> for Schema {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = Schema;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("a history")
                }
                fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Schema, A::Error> {
                    let schema = a.next_element::<u64>().ok().flatten();
                    while a.next_element::<IgnoredAny>()?.is_some() {}
                    Ok(Schema(schema))
                }
                fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Schema, A::Error> {
                    let mut schema = None;
                    while let Some(k) = a.next_key::<String>()? {
                        if k == "schema" {
                            schema = a.next_value::<u64>().ok();
                        } else {
                            a.next_value::<IgnoredAny>()?;
                        }
                    }
                    Ok(Schema(schema))
                }
            }
            d.deserialize_any(V)
        }
    }
    rmp_serde::from_slice::<Schema>(raw).ok()?.0
}

pub fn load() -> History {
    load_from(&cache::file(FILE))
}

/// `load` against an explicit path, aged like `flakes.json`. Missing, corrupt
/// or other-schema files read as empty: this is a best-effort cache.
pub fn load_from(path: &std::path::Path) -> History {
    let mut h: History = std::fs::read(path)
        .ok()
        .and_then(|b| from_msgpack(&b).ok().flatten())
        .unwrap_or_default();
    h.age(
        crate::time::now_epoch_secs(),
        crate::reporting::flakes::retention_secs(),
    );
    h
}

/// This run's slice, or `None` when no test produced a real result. Its id is
/// fresh per process, never `RSTEST_RUN_UID`: CI shards, monorepo projects and
/// an exported uid all share that one, and [`History::merged`] would keep only
/// the first of them.
pub fn slice(
    run: &Run,
    id: String,
    epoch: u64,
    commit: Option<&str>,
    env: &str,
    workers: usize,
    wall: f64,
) -> Option<RunSlice> {
    let tests: HashMap<String, Entry> = run
        .tests()
        .iter()
        .filter_map(|(id, e)| entry_for(e).map(|en| (id.clone(), en)))
        .collect();
    if tests.is_empty() {
        return None;
    }
    Some(RunSlice {
        run: RunMeta {
            seq: 0,
            id,
            epoch,
            commit: commit.map(str::to_string),
            env: env.to_string(),
            fixtures: run
                .fixture_times
                .iter()
                .filter(|(_, t)| t.count > 0)
                .map(|((id, scope), t)| FixtureTiming {
                    id: id.clone(),
                    scope: scope.clone(),
                    count: u32::try_from(t.count).unwrap_or(u32::MAX),
                    setup: t.setup as f32,
                    teardown: t.teardown as f32,
                })
                .collect(),
            cost: Some(run_cost(run, workers, wall)),
        },
        tests,
    })
}

fn run_cost(run: &Run, workers: usize, wall: f64) -> RunCost {
    let by_worker = run.busy_by_worker();
    // `gwN` lands at N; `serial` (an in-process run) at 0.
    let slot = |w: &str| {
        w.strip_prefix("gw")
            .and_then(|n| n.parse().ok())
            .unwrap_or(0)
    };
    let len = by_worker
        .keys()
        .map(|w| slot(w) + 1)
        .chain([workers.max(1)])
        .max()
        .unwrap_or(1);
    let mut busy = vec![0f32; len];
    for (w, (secs, _)) in &by_worker {
        busy[slot(w)] += *secs as f32;
    }
    let cpu = run
        .tests()
        .values()
        .filter_map(|e| e.protocol_cpu())
        .fold(None, |sum: Option<f64>, c| Some(sum.unwrap_or(0.0) + c));
    let small = |n: usize| u16::try_from(n).unwrap_or(u16::MAX);
    RunCost {
        wall: wall as f32,
        workers: small(workers.max(1)),
        cores: small(std::thread::available_parallelism().map_or(1, usize::from)),
        busy,
        cpu: cpu.map(|c| c as f32),
    }
}

/// A run's view of the history file: read at most once, and only when
/// something asks (auto-quarantine, the doctor, `--html`, the duration gate,
/// `record`). On a large suite one read is a few hundred milliseconds.
#[derive(Default)]
pub struct RunHistory {
    loaded: Option<(History, Option<Stamp>)>,
}

/// Middle value (mean of the two middles for an even count). `v` sorted.
pub(crate) fn median(v: &[f64]) -> Option<f64> {
    let n = v.len();
    match n {
        0 => None,
        _ if n % 2 == 1 => Some(v[n / 2]),
        _ => Some((v[n / 2 - 1] + v[n / 2]) / 2.0),
    }
}

#[cfg(test)]
impl From<History> for RunHistory {
    /// An already-read history (no stamp: `record` re-reads the file).
    fn from(h: History) -> Self {
        Self {
            loaded: Some((h, None)),
        }
    }
}

/// What `record` compares to tell whether the file changed since the run read
/// it: another session's record or a `--cache-pull` overlay.
type Stamp = (u64, std::time::SystemTime);

fn stamp(path: &std::path::Path) -> Option<Stamp> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.len(), m.modified().ok()?))
}

impl RunHistory {
    /// Whether the file has been read yet.
    #[cfg(test)]
    pub fn is_loaded(&self) -> bool {
        self.loaded.is_some()
    }

    /// The history, read on first use.
    pub fn get(&mut self) -> &History {
        self.get_in(&cache::dir())
    }

    fn get_in(&mut self, dir: &std::path::Path) -> &History {
        let path = dir.join(FILE);
        &self
            .loaded
            .get_or_insert_with(|| (load_from(&path), stamp(&path)))
            .0
    }

    /// Append this run to the stored history, reusing the copy this run
    /// already read when the file is unchanged since. Locked load, append,
    /// write: two concurrent sessions in one cwd would otherwise drop one
    /// run's entries. Best-effort: IO errors are ignored.
    pub fn record(self, slice: RunSlice) {
        self.record_in(&cache::dir(), slice, cap());
    }

    fn record_in(self, dir: &std::path::Path, slice: RunSlice, cap: usize) {
        let path = dir.join(FILE);
        cache::with_lock_in(dir, || {
            // ponytail: (len, mtime) identity; a same-size rewrite within the
            // filesystem's mtime tick goes unseen. Hash the file if that bites.
            let mut h = match self.loaded {
                Some((h, Some(seen))) if stamp(&path) == Some(seen) => h,
                _ => load_from(&path),
            };
            h.append(slice.run, slice.tests.into_iter().collect(), cap);
            save_to(&path, &h);
        });
    }
}

/// The on-disk layout (schema 2, plus fixture times in 3 and run cost in 4):
/// columns, not one msgpack value per entry field. Test ids once, then every
/// entry's fields as flat little-endian byte blobs (msgpack `bin`), each decoded with one copy. On a 193k-test, 50-run
/// history that is ~10M entries: per-value parsing was most of a read.
#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
struct Packed {
    schema: u32,
    runs: Vec<RunMeta>,
    ids: Vec<String>,
    /// Per test: how many entries it has (u32).
    lens: Blob,
    /// Per entry: the index of its run in `runs` (u32).
    run: Blob,
    /// Per entry: the [`Entry::outcome`] byte.
    outcome: Blob,
    /// Per entry: call seconds (f32), NaN when the call phase never ran.
    call: Blob,
    /// Per entry: setup seconds (f32).
    setup: Blob,
    /// Schema 3: every fixture id and scope in [`Packed::fixtures`], once.
    #[serde(default)]
    fixture_names: Vec<String>,
    /// Schema 3: per run, its [`RunMeta::fixtures`] as (id index, scope
    /// index into `fixture_names`, count, setup, teardown). A history of
    /// thousands of fixtures over 50 runs would otherwise repeat every name
    /// per run.
    #[serde(default)]
    fixtures: Vec<Vec<PackedFixture>>,
}

type PackedFixture = (u32, u32, u32, f32, f32);

/// A [`RunMeta`] as the history file writes it: its fixtures go in
/// [`Packed::fixtures`], so `fixtures` here is always empty. Same fields,
/// same order, so it reads back as a `RunMeta` with no fixtures.
#[derive(Serialize)]
struct RunOut<'a> {
    seq: u64,
    id: &'a str,
    epoch: u64,
    commit: Option<&'a str>,
    env: &'a str,
    fixtures: [(); 0],
    cost: Option<&'a RunCost>,
}

/// Bytes as a msgpack `bin`, not an array of numbers.
#[derive(Default)]
struct Blob(Vec<u8>);

impl Serialize for Blob {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(&self.0)
    }
}

impl<'de> Deserialize<'de> for Blob {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl serde::de::Visitor<'_> for V {
            type Value = Blob;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("bytes")
            }
            fn visit_bytes<E>(self, v: &[u8]) -> Result<Blob, E> {
                Ok(Blob(v.to_vec()))
            }
            fn visit_byte_buf<E>(self, v: Vec<u8>) -> Result<Blob, E> {
                Ok(Blob(v))
            }
        }
        d.deserialize_byte_buf(V)
    }
}

/// [`Packed`] as written: borrows the history's ids and runs.
#[derive(Serialize)]
struct PackedOut<'a> {
    schema: u32,
    runs: Vec<RunOut<'a>>,
    ids: Vec<&'a str>,
    lens: Blob,
    run: Blob,
    outcome: Blob,
    call: Blob,
    setup: Blob,
    fixture_names: Vec<&'a str>,
    fixtures: Vec<Vec<PackedFixture>>,
}

impl Serialize for History {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        // `append` and `merged` keep runs in `seq` order, so a binary search
        // finds an entry's run: ~10M hash lookups were most of an encode.
        let sorted = self.runs.windows(2).all(|w| w[0].seq < w[1].seq);
        let by_seq: HashMap<u64, usize> = if sorted {
            HashMap::new()
        } else {
            self.runs
                .iter()
                .enumerate()
                .map(|(i, r)| (r.seq, i))
                .collect()
        };
        let index = |seq: u64| -> Option<u32> {
            let i = if sorted {
                self.runs.binary_search_by_key(&seq, |r| r.seq).ok()
            } else {
                by_seq.get(&seq).copied()
            };
            i.map(|i| i as u32)
        };
        let n: usize = self.tests.values().map(VecDeque::len).sum();
        let mut names: Vec<&str> = Vec::new();
        let mut name_ix: HashMap<&str, u32> = HashMap::new();
        let mut fixtures: Vec<Vec<PackedFixture>> = Vec::with_capacity(self.runs.len());
        for r in &self.runs {
            let mut row = Vec::with_capacity(r.fixtures.len());
            for f in &r.fixtures {
                let [id, scope] = [f.id.as_str(), f.scope.as_str()].map(|name| {
                    *name_ix.entry(name).or_insert_with(|| {
                        names.push(name);
                        (names.len() - 1) as u32
                    })
                });
                row.push((id, scope, f.count, f.setup, f.teardown));
            }
            fixtures.push(row);
        }
        let mut p = PackedOut {
            schema: self.schema,
            runs: self
                .runs
                .iter()
                .map(|r| RunOut {
                    seq: r.seq,
                    id: &r.id,
                    epoch: r.epoch,
                    commit: r.commit.as_deref(),
                    env: &r.env,
                    fixtures: [],
                    cost: r.cost.as_ref(),
                })
                .collect(),
            ids: Vec::with_capacity(self.tests.len()),
            lens: Blob(Vec::with_capacity(self.tests.len() * 4)),
            run: Blob(Vec::with_capacity(n * 4)),
            outcome: Blob(Vec::with_capacity(n)),
            call: Blob(Vec::with_capacity(n * 4)),
            setup: Blob(Vec::with_capacity(n * 4)),
            fixture_names: names,
            fixtures,
        };
        for (id, series) in &self.tests {
            let mut len = 0u32;
            // An entry whose run is gone has no context to show; drop it
            // (append and age keep runs and entries in step, so none are).
            for (e, i) in series.iter().filter_map(|e| index(e.run).map(|i| (e, i))) {
                p.run.0.extend(i.to_le_bytes());
                p.outcome.0.push(e.outcome);
                p.call.0.extend(e.call.unwrap_or(f32::NAN).to_le_bytes());
                p.setup.0.extend(e.setup.to_le_bytes());
                len += 1;
            }
            p.ids.push(id);
            p.lens.0.extend(len.to_le_bytes());
        }
        p.serialize(s)
    }
}

impl TryFrom<Packed> for History {
    type Error = String;

    fn try_from(mut p: Packed) -> Result<Self, String> {
        if !p.fixtures.is_empty() {
            if p.fixtures.len() != p.runs.len() {
                return Err("history fixtures disagree with its runs".into());
            }
            let names = std::mem::take(&mut p.fixture_names);
            let name = |i: u32| {
                names
                    .get(i as usize)
                    .cloned()
                    .ok_or("history fixture points past its names")
            };
            for (meta, fx) in p.runs.iter_mut().zip(std::mem::take(&mut p.fixtures)) {
                meta.fixtures = fx
                    .into_iter()
                    .map(|(id, scope, count, setup, teardown)| {
                        Ok(FixtureTiming {
                            id: name(id)?,
                            scope: name(scope)?,
                            count,
                            setup,
                            teardown,
                        })
                    })
                    .collect::<Result<_, &str>>()?;
            }
        }
        let words = |b: &Blob| -> Vec<[u8; 4]> {
            b.0.chunks_exact(4).map(|c| c.try_into().unwrap()).collect()
        };
        let (lens, run, call, setup) = (
            words(&p.lens),
            words(&p.run),
            words(&p.call),
            words(&p.setup),
        );
        let n = p.outcome.0.len();
        let total: usize = lens.iter().map(|l| u32::from_le_bytes(*l) as usize).sum();
        if lens.len() != p.ids.len()
            || p.lens.0.len() != 4 * p.ids.len()
            || total != n
            || [&p.run, &p.call, &p.setup]
                .iter()
                .any(|b| b.0.len() != 4 * n)
        {
            return Err("history columns disagree in length".into());
        }
        let mut tests = HashMap::with_capacity(p.ids.len());
        let mut at = 0;
        for (id, len) in p.ids.into_iter().zip(&lens) {
            let len = u32::from_le_bytes(*len) as usize;
            let mut series = VecDeque::with_capacity(len);
            for k in at..at + len {
                let r = u32::from_le_bytes(run[k]) as usize;
                let meta = p.runs.get(r).ok_or("history entry points past its runs")?;
                let c = f32::from_le_bytes(call[k]);
                series.push_back(Entry {
                    run: meta.seq,
                    outcome: p.outcome.0[k],
                    call: (!c.is_nan()).then_some(c),
                    setup: f32::from_le_bytes(setup[k]),
                });
            }
            at += len;
            tests.insert(id, series);
        }
        Ok(History {
            schema: p.schema,
            runs: p.runs,
            tests,
        })
    }
}

/// Schema 1: what released builds up to 0.10 wrote.
#[derive(Deserialize)]
struct V1 {
    // Read for its position: arrays (`to_vec`) are positional.
    #[allow(dead_code)]
    schema: u32,
    runs: Vec<RunMeta>,
    tests: HashMap<String, VecDeque<Entry>>,
}

/// Fold runs pulled from the shared cache into the history file at `path`
/// (the caller holds the cache lock). Runs the file already has are kept
/// as they are.
pub fn overlay_in(path: &std::path::Path, pulled: History) {
    if pulled.runs.is_empty() {
        return;
    }
    let local = load_from(path).into_slices();
    save_to(
        path,
        &History::merged(local.into_iter().chain(pulled.into_slices()), cap()),
    );
}

fn save_to(path: &std::path::Path, h: &History) {
    if let Ok(bytes) = rmp_serde::to_vec(h) {
        let _ = cache::write_atomic(path, &bytes);
    }
}

#[cfg(test)]
mod tests;
