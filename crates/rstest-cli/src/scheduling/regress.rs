//! `--durations-regress`: judge this run's call times against the recorded
//! baseline and the run history's distribution.

use std::collections::HashMap;

use crate::reporting::history::History;
use crate::reporting::report::Run;

/// Passing runs with a call time a test needs in the run history before
/// `--durations-regress` judges it against its distribution instead of its
/// last recorded time.
const HISTORY_MIN_RUNS: usize = 5;
/// Noise band: a time within `NOISE_MADS` scaled MADs of the median is normal.
const NOISE_MADS: f64 = 3.0;
/// Scales the MAD to a standard deviation for normally distributed times.
const MAD_SCALE: f64 = 1.4826;

/// One `--durations-regress` row.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Regression {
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
pub(crate) fn passing_calls(h: &History, nodeid: &str) -> Option<Vec<f64>> {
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
    let med = crate::reporting::history::median(&calls)?;
    let mut dev: Vec<f64> = calls.iter().map(|x| (x - med).abs()).collect();
    dev.sort_by(f64::total_cmp);
    let mad = crate::reporting::history::median(&dev)? * MAD_SCALE;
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
pub(crate) fn regressions(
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
#[cfg(test)]
mod tests;
