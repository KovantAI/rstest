use super::super::tests::v;
use super::*;
use crate::triage::Rec;

#[test]
fn trial_counts_pass_to_skip_as_a_regression() {
    // Regression: a test that passed with pytest-xdist loaded and skipped
    // with it hidden (a fixture skipping on `has_plugin("xdist")`) read
    // as "none regressed", though the uninstall drops it from the run.
    let doc = |t: serde_json::Value| {
        let doc = serde_json::from_value(serde_json::json!({"tests": {"t.py::t": t}})).unwrap();
        crate::triage::parse_outcomes(&doc, false)
    };
    let base = doc(serde_json::json!({"setup": "passed", "call": "passed"}));
    let hidden = doc(serde_json::json!({"setup": "skipped", "teardown": "passed"}));
    let r = trial_report(Some(&base), Some(&hidden), "");
    assert_eq!(r.regressions, ["t.py::t"]);
    // Skipped either way is no regression.
    assert!(trial_report(Some(&hidden), Some(&hidden), "")
        .regressions
        .is_empty());
}

fn outcomes(entries: &[(&str, Phase)]) -> Outcomes {
    entries
        .iter()
        .map(|(id, phase)| {
            (
                id.to_string(),
                Rec {
                    phase: *phase,
                    wall: 0.0,
                    cpu: None,
                    resource: None,
                },
            )
        })
        .collect()
}

#[test]
fn trial_names_regressions_and_dropped_tests() {
    let base = outcomes(&[
        ("a", Phase::Pass),
        ("b", Phase::Pass),
        ("c", Phase::Fail),
        ("d", Phase::Pass),
    ]);
    let hidden = outcomes(&[("a", Phase::Pass), ("b", Phase::Fail), ("c", Phase::Fail)]);
    let t = trial_report(Some(&base), Some(&hidden), "");
    assert!(t.started);
    assert_eq!(
        t.regressions,
        v(&["b", "d"]),
        "b fails, d is no longer collected"
    );
    assert_eq!(t.failed, 2);
    assert_eq!(t.tests, 3);
    assert!(!t.passed());
}

#[test]
fn confirmation_keeps_only_tests_that_fail_again() {
    // a passes on re-run (flaky), b fails again, c skips, d is gone.
    let rerun = outcomes(&[("a", Phase::Pass), ("b", Phase::Fail), ("c", Phase::Skip)]);
    assert_eq!(
        still_failing(&v(&["a", "b", "c", "d"]), &rerun),
        v(&["b", "c", "d"])
    );
}

#[test]
fn trial_empty_run_after_usage_error_is_not_started() {
    let base = outcomes(&[("a", Phase::Pass)]);
    let err = "pytest.main(): error: unrecognized arguments: -n --dist\n";
    let t = trial_report(Some(&base), Some(&Outcomes::new()), err);
    assert!(!t.started);
    assert!(t.error.unwrap().contains("unrecognized arguments"));
    // No baseline, but pytest said so.
    assert!(!trial_report(None, Some(&Outcomes::new()), err).started);
    // pytest's own messages are uppercase or CamelCase.
    for err in [
        "ERROR: Missing required plugins: pytest-xdist\n",
        "PluginValidationError: unknown hook 'pytest_configure_node'\n",
    ] {
        assert!(
            !trial_report(None, Some(&Outcomes::new()), err).started,
            "{err}"
        );
    }
    // A genuinely empty selection with no error is a (vacuous) pass.
    assert!(trial_report(None, Some(&Outcomes::new()), "").passed());
}

#[test]
fn trial_without_baseline_counts_failures_only() {
    let hidden = outcomes(&[("a", Phase::Pass), ("b", Phase::Fail)]);
    let t = trial_report(None, Some(&hidden), "");
    assert!(t.passed(), "no baseline, nothing to call a regression");
    assert!(!t.compared);
    assert_eq!(t.failed, 1);
}

#[test]
fn baseline_that_never_started_is_a_failure() {
    let err = "ERROR: usage: pytest [options]\npytest: error: unrecognized arguments: --foo\n";
    let empty = Outcomes::new();
    let ran = outcomes(&[("a", Phase::Pass)]);
    assert!(baseline_failure(true, None, "").is_some());
    let e = baseline_failure(true, Some(&empty), err).unwrap();
    assert!(e.contains("unrecognized arguments: --foo"));
    // An empty selection with no error, or a run with tests, is a baseline.
    assert!(baseline_failure(true, Some(&empty), "").is_none());
    assert!(baseline_failure(true, Some(&ran), err).is_none());
    // Not installed: there is no baseline to fail.
    assert!(baseline_failure(false, None, err).is_none());
}

#[test]
fn trial_with_failed_baseline_does_not_pass() {
    let hidden = outcomes(&[("a", Phase::Pass), ("b", Phase::Fail)]);
    let mut t = trial_report(None, Some(&hidden), "");
    t.baseline_error = Some("ERROR: unrecognized arguments: --foo".into());
    assert!(t.started && !t.passed());
    let (mut sink, cap) = Sink::captured();
    render_trial(&t, &mut sink);
    let out = cap.out();
    assert!(
        out.contains("did not start with pytest-xdist loaded"),
        "{out}"
    );
    assert!(out.contains("unrecognized arguments: --foo"), "{out}");
    assert!(!out.contains("isn't installed"), "{out}");
}

#[test]
fn trial_session_that_never_started_keeps_stderr_tail() {
    let err =
        "noise\n\nERROR: usage: pytest [options]\npytest: error: unrecognized arguments: -n\n";
    let t = trial_report(None, None, err);
    assert!(!t.started && !t.passed());
    let e = t.error.unwrap();
    assert!(e.contains("unrecognized arguments: -n"));
    assert_eq!(stderr_tail(err, 2).lines().count(), 2);
}
