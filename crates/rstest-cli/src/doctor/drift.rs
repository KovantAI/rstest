//! Duration drift: tests and fixtures whose typical time crept up across the
//! recorded runs.

use serde::Serialize;

use crate::reporting::report::Run;

/// Slow creep: a test whose median call time rose from the older third of
/// its recorded passing runs to the middle third to the newest, by at least
/// 1.5x and 0.2s overall.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub(super) struct Drift {
    /// Tests in this run that drift.
    pub(super) drifting_tests: usize,
    /// The largest rises, worst first (top 10).
    pub(super) tests: Vec<DriftTest>,
    /// Fixtures set up in this run that drift, per setup.
    pub(super) drifting_fixtures: usize,
    /// The largest fixture rises, worst first (top 10).
    pub(super) fixtures: Vec<DriftFixture>,
}

/// A fixture whose time per setup (setup and teardown) rose across the runs
/// that set it up, like [`DriftTest`].
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub(super) struct DriftFixture {
    /// The fixture: `baseid::argname`, or the bare argname for a plugin or
    /// root-conftest fixture.
    pub(super) fixture: String,
    /// Its scope.
    pub(super) scope: String,
    /// Median seconds per setup (setup and teardown) over the oldest third of
    /// the runs that set it up.
    pub(super) older_median: f64,
    /// Median over the middle third.
    pub(super) middle_median: f64,
    /// Median over the newest third.
    pub(super) newer_median: f64,
    /// Runs the medians come from.
    pub(super) runs: usize,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub(super) struct DriftTest {
    /// The test.
    pub(super) nodeid: String,
    /// Median call-phase seconds over the oldest third of its passing runs.
    pub(super) older_median: f64,
    /// Median over the middle third.
    pub(super) middle_median: f64,
    /// Median over the newest third.
    pub(super) newer_median: f64,
    /// Passing runs the medians come from.
    pub(super) runs: usize,
}

/// Passing runs a test needs before its trend is judged (three per window).
const DRIFT_MIN_RUNS: usize = 9;
const DRIFT_SHOWN: usize = 10;

/// Older/middle/newer medians of `calls` (oldest first) when they rise step
/// by step, at least 1.5x and 0.2s overall.
pub(crate) fn drift_of(calls: &[f64]) -> Option<(f64, f64, f64)> {
    if calls.len() < DRIFT_MIN_RUNS {
        return None;
    }
    let third = calls.len() / 3;
    let med = |w: &[f64]| {
        let mut w = w.to_vec();
        w.sort_by(f64::total_cmp);
        crate::reporting::history::median(&w)
    };
    let (a, b, c) = (
        med(&calls[..third])?,
        med(&calls[third..2 * third])?,
        med(&calls[2 * third..])?,
    );
    (a < b && b < c && c >= a * 1.5 && c - a >= 0.2).then_some((a, b, c))
}

pub(super) fn drift(run: &Run, history: &crate::reporting::history::History) -> Option<Drift> {
    let round = |x: f64| (x * 1e4).round() / 1e4;
    let mut tests: Vec<DriftTest> = run
        .tests()
        .keys()
        .filter_map(|id| {
            let calls: Vec<f64> = history
                .series(id)
                .iter()
                .filter(|(_, e)| crate::reporting::history::is_pass(e.outcome_name()))
                .filter_map(|(_, e)| e.call.map(f64::from))
                .collect();
            let (a, b, c) = drift_of(&calls)?;
            Some(DriftTest {
                nodeid: id.clone(),
                older_median: round(a),
                middle_median: round(b),
                newer_median: round(c),
                runs: calls.len(),
            })
        })
        .collect();
    let series = history.fixture_series();
    let mut fixtures: Vec<DriftFixture> = run
        .fixture_times
        .keys()
        .filter_map(|(id, scope)| {
            let per_setup: Vec<f64> = series
                .get(&(id.as_str(), scope.as_str()))?
                .iter()
                .map(|(_, f)| f.per_setup())
                .collect();
            let (a, b, c) = drift_of(&per_setup)?;
            Some(DriftFixture {
                fixture: id.clone(),
                scope: scope.clone(),
                older_median: round(a),
                middle_median: round(b),
                newer_median: round(c),
                runs: per_setup.len(),
            })
        })
        .collect();
    if tests.is_empty() && fixtures.is_empty() {
        return None;
    }
    tests.sort_by(|x, y| {
        (y.newer_median - y.older_median)
            .total_cmp(&(x.newer_median - x.older_median))
            .then_with(|| x.nodeid.cmp(&y.nodeid))
    });
    fixtures.sort_by(|x, y| {
        (y.newer_median - y.older_median)
            .total_cmp(&(x.newer_median - x.older_median))
            .then_with(|| x.fixture.cmp(&y.fixture))
    });
    let drifting_tests = tests.len();
    let drifting_fixtures = fixtures.len();
    tests.truncate(DRIFT_SHOWN);
    fixtures.truncate(DRIFT_SHOWN);
    Some(Drift {
        drifting_tests,
        tests,
        drifting_fixtures,
        fixtures,
    })
}

#[cfg(test)]
mod tests;
