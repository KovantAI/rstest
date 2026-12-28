//! The `--xdist-trial` run: the suite with xdist hidden, compared with a run
//! that has it loaded.

use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::Serialize;

use crate::reporting::sink::Sink;
use crate::triage::bisect::{child_pins, run_selection, MAXFAIL_LIFT};
use crate::triage::{collect_session, run_session_capture, Outcomes, Phase};

/// Result of the `--xdist-trial` run with `-p no:xdist`.
#[derive(Serialize, Debug, Default)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct TrialReport {
    /// The tail of the child's stderr when the session never started.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The tail of the child's stderr when pytest-xdist is installed but the
    /// run with it loaded never started, so nothing could be compared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_error: Option<String>,
    /// Whether a run with pytest-xdist loaded was compared against (`false`
    /// when it isn't installed, so nothing can be called a regression).
    pub compared: bool,
    /// Tests that failed with xdist hidden.
    pub failed: usize,
    /// Tests that pass with pytest-xdist loaded but fail, skip, or are no
    /// longer collected with it hidden, every time they were re-run.
    pub regressions: Vec<String>,
    /// Tests that failed without pytest-xdist in the trial but passed when
    /// re-run without it: flaky, not a dependency on it. Not blocking.
    pub flaky: Vec<String>,
    /// Whether the session with xdist hidden started and reported outcomes.
    pub started: bool,
    /// Tests that ran with xdist hidden.
    pub tests: usize,
}

impl TrialReport {
    /// A trial blocks the removal when either session didn't start or a test
    /// regressed.
    pub(super) fn passed(&self) -> bool {
        self.started && self.baseline_error.is_none() && self.regressions.is_empty()
    }
}

/// Run the suite with xdist hidden (`-p no:xdist`, which drops its options and
/// hook specs as an uninstall does, though `import xdist` still succeeds) and,
/// when xdist is (or may be) installed, once
/// more with it loaded, to name the tests that only pass with it.
pub(super) fn run_trial(
    python: &Path,
    args: &[String],
    xdist_installed: bool,
    sink: &mut Sink,
) -> Result<TrialReport> {
    let base: Vec<String> = args
        .iter()
        .cloned()
        .chain([MAXFAIL_LIFT.to_string()])
        .collect();
    let (mut baseline, baseline_stderr) = if xdist_installed {
        sink.warn("rstest xdist-removal-check: running the suite with pytest-xdist loaded…");
        run_session_capture(python, &[], &base)?
    } else {
        (None, String::new())
    };
    let baseline_error = baseline_failure(xdist_installed, baseline.as_ref(), &baseline_stderr);
    if baseline_error.is_some() {
        // Nothing to compare against: don't treat an empty report as a baseline.
        baseline = None;
    }
    sink.warn(
        "rstest xdist-removal-check: running the suite with pytest-xdist hidden (-p no:xdist)…",
    );
    let hidden_args: Vec<String> = base
        .iter()
        .cloned()
        .chain(["-p".to_string(), "no:xdist".to_string()])
        .collect();
    let (hidden, stderr) = run_session_capture(python, &[], &hidden_args)?;
    let mut report = trial_report(baseline.as_ref(), hidden.as_ref(), &stderr);
    report.baseline_error = baseline_error;
    if !report.regressions.is_empty() {
        sink.warn(&format!(
            "rstest xdist-removal-check: re-running {} test(s) that regressed, pytest-xdist hidden…",
            report.regressions.len()
        ));
        let candidates = std::mem::take(&mut report.regressions);
        report.regressions = confirm_regressions(python, &hidden_args, &candidates)?;
        report.flaky = candidates
            .into_iter()
            .filter(|id| !report.regressions.contains(id))
            .collect();
        // `failed` is reported as "fail with pytest-xdist loaded too": the
        // flaky ones passed with it, so they don't belong in that count.
        let flaky_failed = report
            .flaky
            .iter()
            .filter(|id| {
                hidden
                    .as_ref()
                    .and_then(|h| h.get(*id))
                    .is_some_and(|r| r.phase == Phase::Fail)
            })
            .count();
        report.failed -= flaky_failed;
    }
    render_trial(&report, sink);
    Ok(report)
}

/// Re-runs of a test that regressed in the trial before it counts against the
/// uninstall: one full run can't tell a flaky test from one that needs
/// pytest-xdist.
const CONFIRM_RUNS: usize = 2;

/// The `candidates` that still fail, skip or go missing with pytest-xdist
/// hidden in every one of [`CONFIRM_RUNS`] re-runs of just them (serial, the
/// trial's options, paths dropped). One that passes in any re-run is flaky:
/// it failed in the trial for some other reason (an order or a parallel
/// race), while a real dependency on pytest-xdist fails every time.
fn confirm_regressions(
    python: &Path,
    hidden_args: &[String],
    candidates: &[String],
) -> Result<Vec<String>> {
    let options: Vec<String> = hidden_args
        .iter()
        .zip(crate::session_args::positional_mask(hidden_args))
        .filter(|(_, positional)| !positional)
        .map(|(a, _)| a.clone())
        .collect();
    // Pin the re-runs to the collection's rootdir and config, as bisect does:
    // they select by absolute path, which can resolve another config.
    let collected = collect_session(python, &options)?;
    let Some(rootdir) = collected.rootdir.map(PathBuf::from) else {
        return Ok(candidates.to_vec());
    };
    let mut args = match &collected.inifile {
        Some(ini) => {
            let cut = collected.confcutdir.map_or(rootdir.clone(), PathBuf::from);
            child_pins(&rootdir, Path::new(ini), &cut)
        }
        None => vec!["--rootdir".into(), rootdir.display().to_string()],
    };
    args.extend(options);
    let mut failing = candidates.to_vec();
    for _ in 0..CONFIRM_RUNS {
        if failing.is_empty() {
            break;
        }
        let out = run_selection(python, &rootdir, &args, &failing)?;
        failing = still_failing(&failing, &out);
    }
    Ok(failing)
}

/// The `ids` that didn't pass in `out` (failed, skipped or not collected).
fn still_failing(ids: &[String], out: &Outcomes) -> Vec<String> {
    ids.iter()
        .filter(|id| out.get(*id).is_none_or(|r| r.phase != Phase::Pass))
        .cloned()
        .collect()
}

/// The stderr tail when pytest-xdist is installed but the run with it loaded
/// didn't start: no report at all, or an empty one next to an error (a usage
/// error or INTERNALERROR still writes a report, with no tests).
fn baseline_failure(
    xdist_installed: bool,
    baseline: Option<&Outcomes>,
    stderr: &str,
) -> Option<String> {
    let failed =
        baseline.is_none_or(|b| b.is_empty() && stderr.to_ascii_lowercase().contains("error"));
    (xdist_installed && failed).then(|| stderr_tail(stderr, 12))
}

/// Compare the two trial runs. `baseline` is `None` when xdist isn't
/// installed (or that run didn't start): then only the hidden run's own
/// failures are counted, with nothing to call a regression.
fn trial_report(
    baseline: Option<&Outcomes>,
    hidden: Option<&Outcomes>,
    stderr: &str,
) -> TrialReport {
    // A pytest usage error still writes a report, with no tests: treat an
    // empty run as not started when the baseline had tests or pytest errored.
    let hidden = hidden.filter(|h| {
        !h.is_empty()
            || !(baseline.is_some_and(|b| !b.is_empty())
                || stderr.to_ascii_lowercase().contains("error"))
    });
    let Some(hidden) = hidden else {
        return TrialReport {
            error: Some(stderr_tail(stderr, 12)),
            ..TrialReport::default()
        };
    };
    let regressions = baseline
        .into_iter()
        .flatten()
        .filter(|(id, rec)| {
            // Failing or skipping without it: either way the uninstall loses it.
            rec.phase == Phase::Pass && hidden.get(*id).is_none_or(|h| h.phase != Phase::Pass)
        })
        .map(|(id, _)| id.clone())
        .collect();
    TrialReport {
        baseline_error: None,
        compared: baseline.is_some(),
        error: None,
        failed: hidden.values().filter(|r| r.phase == Phase::Fail).count(),
        flaky: Vec::new(),
        regressions,
        started: true,
        tests: hidden.len(),
    }
}

fn render_trial(t: &TrialReport, sink: &mut Sink) {
    if let Some(err) = &t.baseline_error {
        sink.out_line(
            "TRIAL: the session did not start with pytest-xdist loaded, so nothing was compared:",
        );
        for line in err.lines() {
            sink.out_line(&format!("    {line}"));
        }
    }
    if !t.started {
        sink.out_line("TRIAL: the session did not start with pytest-xdist hidden:");
        for line in t.error.as_deref().unwrap_or("").lines() {
            sink.out_line(&format!("    {line}"));
        }
        return;
    }
    if !t.flaky.is_empty() {
        sink.out_line(&format!(
            "TRIAL: {} test(s) failed without pytest-xdist but passed when re-run without it \
             (flaky, not a dependency on it; not blocking):",
            t.flaky.len()
        ));
        for id in t.flaky.iter().take(10) {
            sink.out_line(&format!("    {id}"));
        }
        if t.flaky.len() > 10 {
            sink.out_line(&format!("    … and {} more", t.flaky.len() - 10));
        }
    }
    if t.regressions.is_empty() {
        let note = match (t.failed, t.compared) {
            (0, _) => String::new(),
            (n, true) => format!(" ({n} failed, and fail with pytest-xdist loaded too)"),
            (n, false) if t.baseline_error.is_some() => format!(" ({n} failed)"),
            (n, false) => {
                format!(" ({n} failed; pytest-xdist isn't installed, nothing to compare)")
            }
        };
        sink.out_line(&format!(
            "TRIAL: {} test(s) ran with pytest-xdist hidden, none regressed{note}.",
            t.tests
        ));
        return;
    }
    sink.out_line(&format!(
        "TRIAL: {} test(s) pass with pytest-xdist loaded but fail or skip without it:",
        t.regressions.len()
    ));
    for id in t.regressions.iter().take(10) {
        sink.out_line(&format!("    {id}"));
    }
    if t.regressions.len() > 10 {
        sink.out_line(&format!("    … and {} more", t.regressions.len() - 10));
    }
}

/// The last `n` non-blank lines of a child's stderr.
fn stderr_tail(stderr: &str, n: usize) -> String {
    let lines: Vec<&str> = stderr.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

#[cfg(test)]
mod tests;
