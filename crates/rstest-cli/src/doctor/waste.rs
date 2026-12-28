//! Coverage waste: slow tests whose every covered product line another test
//! also covers, from the per-test coverage index.

use std::collections::{HashMap, HashSet};

use serde::Serialize;

use crate::config::ProjectConfig;
use crate::reporting::report::Run;
use crate::select::{CoverageFile, CoverageIndex};

/// Only tests at least this slow are worth flagging as coverage waste: deleting
/// a fast redundant test frees no meaningful time.
const WASTE_MIN_SECONDS: f64 = 0.5;

/// Slow tests that add no unique coverage: every line each one executes is also
/// executed by some other test, so it can be deleted or merged without dropping
/// any covered line. Pure suite bloat on the time axis.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub(super) struct CoverageWaste {
    /// Sum of the durations of every redundant slow test (not just the shown
    /// ones) - the time reclaimable by pruning them.
    pub(super) wasted_seconds: f64,
    /// Count of redundant slow tests found (`tests` shows the slowest of them).
    pub(super) redundant_tests: usize,
    /// The slowest redundant tests, worst first (capped).
    pub(super) tests: Vec<WasteTest>,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub(super) struct WasteTest {
    /// The redundant test.
    pub(super) nodeid: String,
    /// Its whole-protocol time (setup + call + teardown), in seconds.
    pub(super) duration: f64,
    /// Lines this test covered, all shared with at least one other test.
    pub(super) covered_lines: u64,
    /// Distinct OTHER tests that between them also cover those lines.
    pub(super) also_covered_by: u64,
}

/// Coverage waste: slow tests adding no unique coverage.
/// `coverage` is this run's own per-test index (see run_post_gates), so its
/// nodeids and line numbers describe the code as it is now. Only PASSED tests
/// count: a skipped or failed test's call time says nothing about what it
/// covers, and it is no stand-in for a test that did run.
pub(super) fn coverage_waste_of(
    run: &Run,
    durations: &[(&String, f64, Option<f64>)],
    coverage: Option<(&CoverageIndex, &ProjectConfig)>,
) -> Option<CoverageWaste> {
    coverage.and_then(|(index, project)| {
        let passed = run.green_nodeids();
        let duration_of: HashMap<&str, f64> = durations
            .iter()
            .filter(|(id, _, _)| passed.contains(id.as_str()))
            .map(|(id, d, _)| (id.as_str(), *d))
            .collect();
        coverage_waste(&duration_of, index, WASTE_MIN_SECONDS, |file| {
            crate::collect::is_test_file(std::path::Path::new(file), project)
        })
    })
}

/// Slow tests that can be deleted TOGETHER without losing any covered line -
/// pure redundant suite cost. `duration_of` maps nodeid -> protocol time of the
/// tests eligible to count (passed this run); only tests at least `min_seconds`
/// slow qualify, and a nodeid absent from it is not counted as a coverer.
/// `is_test_file` tells test code (excluded) from product code. `None` when the
/// index is empty or nothing qualifies.
///
/// Candidates are picked greedily, slowest first: one is accepted only while
/// every line it covers is still covered by some other test that is kept. Two
/// slow tests with the same coverage give one candidate, not two.
fn coverage_waste(
    duration_of: &HashMap<&str, f64>,
    index: &CoverageIndex,
    min_seconds: f64,
    is_test_file: impl Fn(&str) -> bool,
) -> Option<CoverageWaste> {
    // Measure redundancy over PRODUCT code only. Under `--cov=.` the index also
    // records each test's OWN file, whose body lines only that test executes -
    // counting them would make every test trivially "unique" and hide real
    // waste. Test files are decided by the project's `python_files` patterns,
    // not by "some nodeid lives here": a doctest nodeid (`pkg/mod.py::pkg.mod.f`
    // under `--doctest-modules`) lives in a product module.
    let source: Vec<(&str, &CoverageFile)> = index
        .files
        .iter()
        .filter(|(file, _)| !is_test_file(file))
        .map(|(file, cov)| (file.as_str(), cov))
        .collect();
    let live = |id: &str| duration_of.contains_key(id);

    // Pass 1, O(total coverage entries): per live test, covered PRODUCT lines
    // and whether it ALONE covers any (a line's live coverers are exactly the
    // current-run tests that hit it).
    let mut total: HashMap<&str, u64> = HashMap::new();
    let mut has_unique: HashSet<&str> = HashSet::new();
    for (_, cov) in &source {
        for ids in cov.lines.values() {
            let coverers: Vec<&str> = ids.iter().map(String::as_str).filter(|i| live(i)).collect();
            for id in &coverers {
                *total.entry(id).or_default() += 1;
            }
            if let [solo] = coverers[..] {
                has_unique.insert(solo);
            }
        }
    }
    let dur = |id: &str| duration_of.get(id).copied().unwrap_or(0.0);
    // Individually redundant: covers >= 1 line, none alone, slow enough.
    let mut pool: Vec<&str> = total
        .keys()
        .copied()
        .filter(|id| !has_unique.contains(id))
        .filter(|id| dur(id) >= min_seconds)
        .collect();
    if pool.is_empty() {
        return None;
    }
    // Slowest first (then nodeid for stability): greedy maximizes reclaimed time.
    pool.sort_by(|a, b| dur(b).total_cmp(&dur(a)).then(a.cmp(b)));
    let in_pool: HashSet<&str> = pool.iter().copied().collect();

    // Pass 2: each pool test's lines, the live coverer count per line, and the
    // distinct OTHER tests sharing its lines ("shared with N other tests").
    let mut lines_of: HashMap<&str, Vec<(&str, u32)>> = HashMap::new();
    let mut remaining: HashMap<(&str, u32), usize> = HashMap::new();
    let mut co: HashMap<&str, HashSet<&str>> = HashMap::new();
    for (file, cov) in &source {
        for (line, ids) in &cov.lines {
            let coverers: Vec<&str> = ids.iter().map(String::as_str).filter(|i| live(i)).collect();
            let mut pooled = coverers.iter().filter(|i| in_pool.contains(**i)).peekable();
            if pooled.peek().is_none() {
                continue;
            }
            remaining.insert((file, *line), coverers.len());
            for id in pooled {
                lines_of.entry(id).or_default().push((file, *line));
                co.entry(id)
                    .or_default()
                    .extend(coverers.iter().filter(|o| *o != id));
            }
        }
    }

    // Greedy: accept a test only if every one of its lines keeps another coverer.
    let mut picked: Vec<&str> = Vec::new();
    for id in pool {
        let lines = &lines_of[id];
        if lines.iter().all(|l| remaining[l] >= 2) {
            for l in lines {
                *remaining.get_mut(l).expect("counted in pass 2") -= 1;
            }
            picked.push(id);
        }
    }
    let redundant_tests = picked.len();
    // Headline reclaimable time spans ALL picked tests, not just the shown ones.
    let wasted_seconds: f64 = picked.iter().map(|id| dur(id)).sum();
    // Already slowest first; keep the slowest for the detail table.
    picked.truncate(20);
    let tests = picked
        .iter()
        .map(|id| WasteTest {
            nodeid: (*id).to_string(),
            duration: dur(id),
            covered_lines: total.get(id).copied().unwrap_or(0),
            also_covered_by: co.get(id).map_or(0, |s| s.len() as u64),
        })
        .collect();
    Some(CoverageWaste {
        wasted_seconds,
        redundant_tests,
        tests,
    })
}

#[cfg(test)]
mod tests;
