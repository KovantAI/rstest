//! Absorbed waits: a test that leaves work running when it ends (a request a
//! single-threaded test server keeps serving after the client gave up, a
//! thread still holding a lock) makes whichever test runs next on its worker
//! wait it out. The run history records that wait against the innocent
//! follower. Found by pairing the history's call times with the per-worker
//! order the replay journals keep for the same runs.

use std::collections::HashMap;

use serde::Serialize;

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

#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct AbsorbedWait {
    /// The test that leaves the wait behind.
    pub culprit: String,
    /// Median extra call time of the test that ran next on its worker, in
    /// seconds (its call time minus its fastest recorded passing call).
    pub lump_seconds: f64,
    /// Recorded runs where the next test carried the lump.
    pub runs: usize,
    /// Recorded runs where the culprit had a next test on its worker.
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
) -> Vec<AbsorbedWait> {
    let fastest = fastest(history);

    #[derive(Default)]
    struct Seen<'a> {
        lumps: Vec<f64>,
        of_runs: usize,
        victims: Vec<(u64, &'a str)>,
    }
    let mut seen: HashMap<&str, Seen> = HashMap::new();
    for run in &history.runs {
        let Some(workers) = orders.get(&run.id) else {
            continue;
        };
        for pair in workers.iter().flat_map(|w| w.windows(2)) {
            let (culprit, next) = (pair[0].as_str(), pair[1].as_str());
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
            if is_lump(call, fast) {
                s.lumps.push(call - fast);
                s.victims.push((run.epoch, next));
            }
        }
    }

    let mut out: Vec<AbsorbedWait> = seen
        .into_iter()
        .filter(|(_, s)| s.lumps.len() >= MIN_RUNS && 3 * s.lumps.len() >= 2 * s.of_runs)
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
) -> Vec<(String, String, f64)> {
    if culprits.is_empty() {
        return Vec::new();
    }
    let fastest = fastest(history);
    order
        .iter()
        .flat_map(|w| w.windows(2))
        .filter(|pair| culprits.iter().any(|c| c.culprit == pair[0]))
        .filter_map(|pair| {
            let next = pair[1].as_str();
            let (&call, &fast) = (calls.get(next)?, fastest.get(next)?);
            is_lump(call, fast).then(|| (next.to_string(), pair[0].clone(), fast))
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
            .flat_map(|w| w.windows(2))
            .find(|pair| pair[1] == nodeid)
            .map(|pair| pair[0].as_str());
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
