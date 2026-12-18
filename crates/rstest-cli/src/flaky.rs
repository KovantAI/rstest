//! `rstest flaky`: the suite-wide flake view, read from the per-test run
//! history (`.rstest_cache/history.msgpack`) without running anything. Ranks
//! tests by flips (a `flaky` pass, or a failure right after a pass), shows
//! each one's recent outcome strip and whether it is getting worse, and marks
//! the ones `--auto-quarantine` would catch on the next run.

use anyhow::Result;
use serde::Serialize;

use crate::reporting::history::{failing_now, flip_positions, is_fail, History};
use crate::reporting::sink::Sink;

const SCHEMA: u32 = 1;
/// Outcomes shown in the human strip (the JSON carries the whole series).
const STRIP: usize = 20;

/// Envelope metadata for the flaky document.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
struct Meta {
    /// Constant producer tag: always `"rstest"`.
    runner: &'static str,
    /// Constant discriminator: always `"flaky"`.
    kind: &'static str,
    /// Document schema version.
    schema: u32,
    /// The rstest version that wrote the document.
    rstest_version: &'static str,
}

/// One test that flipped at least once in its recorded history.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub(crate) struct FlakyTest {
    /// The test's nodeid.
    pub(crate) nodeid: String,
    /// Flips in the recorded history: a `flaky` pass, or a failure right
    /// after a pass.
    pub(crate) flips: usize,
    /// `failing` when the last 3 pass/fail results all failed; otherwise
    /// `worse` / `better` when the newer half of the history has at least 2
    /// more / fewer flips than the older half, else `steady`.
    pub(crate) trend: &'static str,
    /// Runs that passed only on rerun.
    pub(crate) flaky: usize,
    /// Runs that failed (`failed`, `errors`, `crashed` or `quarantined`).
    pub(crate) failed: usize,
    /// Recorded runs of this test.
    pub(crate) runs: usize,
    /// Outcome per run, oldest first (same values as `explain`'s history).
    pub(crate) outcomes: Vec<String>,
    /// Epoch seconds of the newest flip.
    pub(crate) last_flip_epoch: u64,
    /// Whether `--auto-quarantine` quarantines it at the current threshold.
    pub(crate) auto_quarantined: bool,
}

/// The ranked flake view. Tests are sorted by flips (most first), then by
/// newest flip.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub(crate) struct FlakyReport {
    /// Envelope metadata.
    meta: Meta,
    /// Flips at which `--auto-quarantine` catches a test (`0` = off), from
    /// `[tool.rstest] auto-quarantine` or the default.
    pub(crate) auto_quarantine: u32,
    /// Tests with any recorded run.
    pub(crate) tests_in_history: usize,
    /// Tests with at least one flip, before `--top` cut the list.
    pub(crate) flaky_tests: usize,
    /// The ranked tests, at most `--top` of them.
    pub(crate) tests: Vec<FlakyTest>,
}

/// `failing` when the last 3 pass/fail results all failed (it broke, it
/// isn't flapping now). Otherwise compares flips in the newer and older half
/// of the series; a difference under 2 is noise (a flip can't land on the
/// first run, so a steady flapper's older half always trails by one).
fn trend(outcomes: &[String], flips: &[usize]) -> &'static str {
    if failing_now(outcomes.iter().map(String::as_str)) {
        return "failing";
    }
    let half = outcomes.len() / 2;
    let older = flips.iter().filter(|&&i| i < half).count();
    let newer = flips.len() - older;
    if newer >= older + 2 {
        "worse"
    } else if older >= newer + 2 {
        "better"
    } else {
        "steady"
    }
}

pub(crate) fn gather(h: &History, auto: u32, top: usize) -> FlakyReport {
    let mut tests: Vec<FlakyTest> = h
        .tests
        .keys()
        .filter_map(|id| {
            let series = h.series(id);
            let pos = flip_positions(series.iter().copied());
            let last = *pos.last()?;
            let outcomes: Vec<String> = series
                .iter()
                .map(|(_, e)| e.outcome_name().to_string())
                .collect();
            let trend = trend(&outcomes, &pos);
            Some(FlakyTest {
                nodeid: id.clone(),
                flips: pos.len(),
                trend,
                flaky: outcomes.iter().filter(|o| *o == "flaky").count(),
                failed: outcomes.iter().filter(|o| is_fail(o)).count(),
                runs: series.len(),
                last_flip_epoch: series[last].0.epoch,
                // As `History::flippers`: a test failing now is released.
                auto_quarantined: auto > 0 && pos.len() >= auto as usize && trend != "failing",
                outcomes,
            })
        })
        .collect();
    tests.sort_by(|a, b| {
        b.flips
            .cmp(&a.flips)
            .then(b.last_flip_epoch.cmp(&a.last_flip_epoch))
            .then(a.nodeid.cmp(&b.nodeid))
    });
    let flaky_tests = tests.len();
    if top > 0 {
        tests.truncate(top);
    }
    FlakyReport {
        meta: Meta {
            runner: "rstest",
            kind: "flaky",
            schema: SCHEMA,
            rstest_version: env!("CARGO_PKG_VERSION"),
        },
        auto_quarantine: auto,
        tests_in_history: h.tests.len(),
        flaky_tests,
        tests,
    }
}

pub fn run_flaky(sink: &mut Sink, top: usize, json: bool) -> Result<i32> {
    let cwd = std::env::current_dir()?;
    let auto = crate::config::rstest_settings(&cwd, sink.err())
        .auto_quarantine
        .unwrap_or(crate::cli::AUTO_QUARANTINE);
    let report = gather(&crate::reporting::history::load(), auto, top);
    if json {
        let mut bytes = serde_json::to_vec_pretty(&report)?;
        bytes.push(b'\n');
        sink.out().write_all(&bytes)?;
    } else {
        render(sink, &report, crate::time::now_epoch_secs());
    }
    Ok(0)
}

fn render(sink: &mut Sink, r: &FlakyReport, now: u64) {
    let pal = sink.palette();
    if r.tests_in_history == 0 {
        sink.out_line(
            &pal.dim("no run history yet: .rstest_cache/history.msgpack is written by every run"),
        );
        return;
    }
    if r.flaky_tests == 0 {
        sink.out_line(&format!(
            "no flaky tests: none of the {} tests in the history flipped between pass and fail",
            r.tests_in_history
        ));
        return;
    }
    let caught = r.tests.iter().filter(|t| t.auto_quarantined).count();
    let policy = if r.auto_quarantine == 0 {
        "auto-quarantine off".to_string()
    } else {
        format!("auto-quarantine at {}+ flips", r.auto_quarantine)
    };
    sink.out_line(&format!(
        "{} flaky test(s) of {} in the history ({policy})",
        r.flaky_tests, r.tests_in_history
    ));
    sink.out_line("");
    sink.out_line(&format!(
        "  {:>5}  {:<7}  {:<STRIP$}  {:>5}  {:>6}  {:<9}  test",
        "flips", "trend", "recent runs", "flaky", "failed", "last flip"
    ));
    for t in &r.tests {
        let strip: String = t
            .outcomes
            .iter()
            .skip(t.outcomes.len().saturating_sub(STRIP))
            .map(|o| crate::explain::glyph(o))
            .collect();
        let trend = match t.trend {
            "worse" => pal.red("worse  "),
            "failing" => pal.red("failing"),
            "better" => pal.green("better "),
            s => format!("{s:<7}"),
        };
        let mark = if t.auto_quarantined {
            format!("  {}", pal.yellow("[auto-quarantined]"))
        } else {
            String::new()
        };
        sink.out_line(&format!(
            "  {:>5}  {trend}  {strip:<STRIP$}  {:>5}  {:>6}  {:<9}  {}{mark}",
            t.flips,
            t.flaky,
            t.failed,
            crate::explain::ago(t.last_flip_epoch, now),
            t.nodeid,
        ));
    }
    let hidden = r.flaky_tests - r.tests.len();
    if hidden > 0 {
        sink.out_line(&pal.dim(&format!("  ... {hidden} more (--top 0 shows all)")));
    }
    if caught > 0 {
        sink.out_line("");
        sink.out_line(&format!(
            "{caught} shown test(s) will be auto-quarantined on the next run; \
             `rstest explain <nodeid>` shows one test's history"
        ));
    }
}

#[cfg(test)]
mod tests;
