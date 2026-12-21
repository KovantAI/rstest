//! Absorbed waits: a test that leaves work running when it ends (a request a
//! single-threaded test server keeps serving after the client gave up, a
//! thread still holding a lock) makes a later test on its worker wait it out:
//! the next one, or with fixture data the next one that uses the same session
//! or module fixture. The run history records that wait against the innocent
//! follower. Found by pairing the history's call times with the per-worker
//! order the replay journals keep for the same runs (see [`Sharing`]).

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use super::history::{is_pass, History};

/// A follower's call counts as carrying a lump when it is at least this many
/// seconds above the follower's fastest recorded passing call...
pub const LUMP_MIN_SECONDS: f64 = 1.0;
/// ...and at least this many times that fastest call.
const LUMP_FACTOR: f64 = 3.0;
/// A culprit needs a lumped follower in at least this many runs, and in at
/// least two thirds of the runs where it had a follower: one slow neighbour
/// is noise, the same one again and again is not.
const MIN_RUNS: usize = 2;
/// Followers listed per culprit.
const VICTIMS_SHOWN: usize = 3;
/// How far back a follower looks for the test that left its wait.
const LOOKBACK: usize = 10;

/// Which tests share a fixture wider than function scope (a session test
/// server, a module database). A wait one test leaves on such a fixture lands
/// on the next test that uses it, not on an unrelated test run in between:
/// a single-threaded server still busy with a timed-out request delays the
/// next request to it, however many server-less tests ran meanwhile.
#[derive(Default)]
pub struct Sharing {
    /// nodeid -> its declared fixtures (`fixture_uses.json` shape).
    uses: HashMap<String, Vec<String>>,
    /// Fixture ids the history recorded at a scope wider than `function`.
    wide: HashSet<String>,
}

impl Sharing {
    pub fn new(uses: HashMap<String, Vec<String>>, history: &History) -> Self {
        let wide = history
            .fixture_series()
            .into_keys()
            .filter(|(_, scope)| *scope != "function")
            .map(|(id, _)| id.to_string())
            .collect();
        Self { uses, wide }
    }

    /// Known to have no wide fixture in common while at least one of them
    /// uses one: neither can have left the other a wait on it. False without
    /// the data, and between two tests that use no wide fixture (a wait may
    /// come from anywhere, so the old next-test rule holds).
    fn unrelated(&self, prev: &str, next: &str) -> bool {
        let (Some(p), Some(n)) = (self.uses.get(prev), self.uses.get(next)) else {
            return false;
        };
        let any_wide = p.iter().chain(n).any(|f| self.wide.contains(f));
        any_wide && !self.shares(prev, next)
    }

    /// Both are known to use the same wide fixture, so a wait one leaves on
    /// it can land on the other.
    fn shares(&self, a: &str, b: &str) -> bool {
        let (Some(a), Some(b)) = (self.uses.get(a), self.uses.get(b)) else {
            return false;
        };
        a.iter().any(|f| self.wide.contains(f) && b.contains(f))
    }
}

/// Each test on a worker paired with the test whose wait it would carry: the
/// one before it, stepping back (up to [`LOOKBACK`]) over tests [`Sharing`]
/// knows to be unrelated. `(culprit, next)`.
fn pairs<'a>(
    worker: &'a [String],
    sharing: &'a Sharing,
) -> impl Iterator<Item = (&'a str, &'a str)> + 'a {
    (1..worker.len()).filter_map(move |j| {
        let next = worker[j].as_str();
        worker[j.saturating_sub(LOOKBACK)..j]
            .iter()
            .rev()
            .find(|p| !sharing.unrelated(p, next))
            .map(|p| (p.as_str(), next))
    })
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct AbsorbedWait {
    /// The test that leaves the wait behind.
    pub culprit: String,
    /// Median extra call time of the culprit's follower on its worker (the
    /// next test, or the next one using the same session or module fixture),
    /// in seconds: its call time minus its fastest recorded passing call.
    pub lump_seconds: f64,
    /// Recorded runs where the follower carried the lump.
    pub runs: usize,
    /// Recorded runs where the culprit had a follower on its worker.
    pub of_runs: usize,
    /// Tests that carried it, most recent first (up to 3).
    pub absorbed_by: Vec<String>,
}

/// Culprits found across the history runs that have a replay journal.
/// `orders` maps a run uid to that run's per-worker ordered nodeids. Biggest
/// lump first.
pub fn absorbed_waits(
    history: &History,
    orders: &HashMap<String, Vec<Vec<String>>>,
    sharing: &Sharing,
) -> Vec<AbsorbedWait> {
    let fastest = fastest(history);

    #[derive(Default)]
    struct Seen<'a> {
        lumps: Vec<f64>,
        of_runs: usize,
        victims: Vec<(u64, &'a str)>,
        /// Per follower sharing a wide fixture with the culprit: (runs it
        /// carried the lump, runs it came next).
        per_next: HashMap<&'a str, (usize, usize)>,
    }
    let mut seen: HashMap<&str, Seen> = HashMap::new();
    for run in &history.runs {
        let Some(workers) = orders.get(&run.id) else {
            continue;
        };
        for (culprit, next) in workers.iter().flat_map(|w| pairs(w, sharing)) {
            let call = history
                .tests
                .get(next)
                .and_then(|entries| entries.iter().find(|e| e.run == run.seq))
                .filter(|e| is_pass(e.outcome_name()))
                .and_then(|e| e.call.map(f64::from));
            let (Some(call), Some(&fast)) = (call, fastest.get(next)) else {
                continue;
            };
            let s = seen.entry(culprit).or_default();
            s.of_runs += 1;
            let lump = is_lump(call, fast);
            if sharing.shares(culprit, next) {
                let pair = s.per_next.entry(next).or_default();
                pair.0 += usize::from(lump);
                pair.1 += 1;
            }
            if lump {
                s.lumps.push(call - fast);
                s.victims.push((run.epoch, next));
            }
        }
    }

    let mut out: Vec<AbsorbedWait> = seen
        .into_iter()
        // Consistent over the culprit's runs, or over the runs of one
        // follower that shares its wide fixture: a test that declares the
        // fixture but never calls it (a mocked `send`) follows the culprit
        // without waiting, and must not hide the follower that waits every
        // time it comes next.
        .filter(|(_, s)| {
            let consistent = |lumps: usize, of: usize| lumps >= MIN_RUNS && 3 * lumps >= 2 * of;
            consistent(s.lumps.len(), s.of_runs)
                || s.per_next.values().any(|&(l, of)| consistent(l, of))
        })
        .map(|(culprit, mut s)| {
            s.lumps.sort_by(f64::total_cmp);
            s.victims.sort_by_key(|v| std::cmp::Reverse(v.0));
            let mut absorbed_by: Vec<String> = Vec::new();
            for (_, v) in s.victims {
                if absorbed_by.len() < VICTIMS_SHOWN && !absorbed_by.iter().any(|x| x == v) {
                    absorbed_by.push(v.to_string());
                }
            }
            AbsorbedWait {
                culprit: culprit.to_string(),
                lump_seconds: (median(&s.lumps) * 1e4).round() / 1e4,
                runs: s.lumps.len(),
                of_runs: s.of_runs,
                absorbed_by,
            }
        })
        .collect();
    out.sort_by(|a, b| {
        b.lump_seconds
            .total_cmp(&a.lump_seconds)
            .then_with(|| a.culprit.cmp(&b.culprit))
    });
    out
}

/// This run's tests that sat right after a known culprit on their worker and
/// carried its wait: (test, culprit, the test's fastest recorded passing
/// call). `order` is this run's per-worker order; `calls` its call times.
pub fn absorbed_in_run(
    history: &History,
    culprits: &[AbsorbedWait],
    order: &[Vec<String>],
    calls: &HashMap<&str, f64>,
    sharing: &Sharing,
) -> Vec<(String, String, f64)> {
    if culprits.is_empty() {
        return Vec::new();
    }
    let fastest = fastest(history);
    order
        .iter()
        .flat_map(|w| pairs(w, sharing))
        .filter(|(culprit, _)| culprits.iter().any(|c| c.culprit == *culprit))
        .filter_map(|(culprit, next)| {
            let (&call, &fast) = (calls.get(next)?, fastest.get(next)?);
            is_lump(call, fast).then(|| (next.to_string(), culprit.to_string(), fast))
        })
        .collect()
}

/// A wait `nodeid` carried: it ran right after `culprit` on its worker and
/// was that much slower than its fastest recorded passing call.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct Absorbed {
    /// The test before it that left the wait.
    pub culprit: String,
    /// Median extra call time over those runs, in seconds.
    pub lump_seconds: f64,
    /// Recorded runs where it carried this culprit's wait.
    pub runs: usize,
}

/// Across the journaled history runs: the waits `nodeid` carried from known
/// `culprits`, one row per culprit, most runs first.
pub fn absorbed_by(
    history: &History,
    culprits: &[AbsorbedWait],
    orders: &HashMap<String, Vec<Vec<String>>>,
    sharing: &Sharing,
    nodeid: &str,
) -> Vec<Absorbed> {
    let Some(&fast) = fastest(history).get(nodeid) else {
        return Vec::new();
    };
    let mut lumps: HashMap<&str, Vec<f64>> = HashMap::new();
    for run in &history.runs {
        let Some(workers) = orders.get(&run.id) else {
            continue;
        };
        let call = history
            .tests
            .get(nodeid)
            .and_then(|entries| entries.iter().find(|e| e.run == run.seq))
            .filter(|e| is_pass(e.outcome_name()))
            .and_then(|e| e.call.map(f64::from));
        let Some(call) = call.filter(|&c| is_lump(c, fast)) else {
            continue;
        };
        let before = workers
            .iter()
            .flat_map(|w| pairs(w, sharing))
            .find(|(_, next)| *next == nodeid)
            .map(|(culprit, _)| culprit);
        if let Some(c) = before.and_then(|b| culprits.iter().find(|c| c.culprit == b)) {
            lumps
                .entry(c.culprit.as_str())
                .or_default()
                .push(call - fast);
        }
    }
    let mut out: Vec<Absorbed> = lumps
        .into_iter()
        .map(|(culprit, mut l)| {
            l.sort_by(f64::total_cmp);
            Absorbed {
                culprit: culprit.to_string(),
                lump_seconds: (median(&l) * 1e4).round() / 1e4,
                runs: l.len(),
            }
        })
        .collect();
    out.sort_by(|a, b| b.runs.cmp(&a.runs).then_with(|| a.culprit.cmp(&b.culprit)));
    out
}

/// `.rstest_cache/absorbed.json`: the known culprits, with the tests their
/// wait landed on. Dispatch sends them last, so each ends its worker's run and
/// the wait it leaves goes into session teardown instead of onto a test.
pub const FILE: &str = "absorbed.json";
const SCHEMA: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Known {
    /// Its median lump, in seconds.
    pub lump_seconds: f64,
    /// Tests that carried it.
    pub victims: Vec<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Stored {
    schema: u32,
    culprits: BTreeMap<String, Known>,
}

impl crate::cache::Versioned for Stored {
    const SCHEMA: u32 = SCHEMA;
    fn schema(&self) -> u32 {
        self.schema
    }
}

/// The known culprits; missing or corrupt reads as none.
pub fn load_culprits() -> BTreeMap<String, Known> {
    crate::cache::load_versioned::<Stored>(&crate::cache::file(FILE))
        .map(|s| s.culprits)
        .unwrap_or_default()
}

/// Store [`next_known`] for this run.
pub fn record_culprits(
    history: &History,
    culprits: &[AbsorbedWait],
    order: &[Vec<String>],
    calls: &HashMap<&str, f64>,
    sharing: &Sharing,
) {
    let known = next_known(load_culprits(), history, culprits, order, calls, sharing);
    let doc = Stored {
        schema: SCHEMA,
        culprits: known,
    };
    let _ = crate::cache::store_versioned(&crate::cache::file(FILE), &doc);
}

/// The known culprits after this run: the current `culprits`, plus the ones
/// already known. Once sent last, a culprit has no follower left to lump, so
/// it ages out of the journals; it must stay known anyway, or the next run
/// puts it back in front of a test. It is dropped only on evidence: this run
/// (`order`, `calls`) put one of its victims right after it, and that test
/// did not wait.
fn next_known(
    mut known: BTreeMap<String, Known>,
    history: &History,
    culprits: &[AbsorbedWait],
    order: &[Vec<String>],
    calls: &HashMap<&str, f64>,
    sharing: &Sharing,
) -> BTreeMap<String, Known> {
    for c in culprits {
        let k = known.entry(c.culprit.clone()).or_insert_with(|| Known {
            lump_seconds: 0.0,
            victims: Vec::new(),
        });
        k.lump_seconds = c.lump_seconds;
        for v in &c.absorbed_by {
            if !k.victims.contains(v) {
                k.victims.push(v.clone());
            }
        }
    }
    let fastest = fastest(history);
    for (culprit, next) in order.iter().flat_map(|w| pairs(w, sharing)) {
        let cleared = known
            .get(culprit)
            .is_some_and(|k| k.victims.iter().any(|v| v == next))
            && matches!(
                (calls.get(next), fastest.get(next)),
                (Some(&call), Some(&fast)) if !is_lump(call, fast)
            );
        if cleared {
            known.remove(culprit);
        }
    }
    known
}

/// Each test's fastest recorded passing call.
fn fastest(history: &History) -> HashMap<&str, f64> {
    history
        .tests
        .iter()
        .filter_map(|(id, entries)| {
            entries
                .iter()
                .filter(|e| is_pass(e.outcome_name()))
                .filter_map(|e| e.call.map(f64::from))
                .min_by(f64::total_cmp)
                .map(|m| (id.as_str(), m))
        })
        .collect()
}

/// Whether a call time carries a lump over the test's fastest one.
fn is_lump(call: f64, fast: f64) -> bool {
    call - fast >= LUMP_MIN_SECONDS && call >= LUMP_FACTOR * fast
}

/// Median of an ascending, non-empty slice.
fn median(sorted: &[f64]) -> f64 {
    let n = sorted.len();
    if n % 2 == 1 {
        sorted[n / 2]
    } else {
        (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
    }
}

#[cfg(test)]
mod tests;
