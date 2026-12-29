use super::*;
use crate::triage::Rec;

fn outcomes(entries: &[(&str, Phase)]) -> Outcomes {
    entries
        .iter()
        .map(|(id, phase)| {
            let rec = Rec {
                phase: *phase,
                wall: 0.0,
                cpu: None,
                resource: None,
            };
            (id.to_string(), rec)
        })
        .collect()
}

fn timed(out: Option<Outcomes>, wall: f64, code: i32) -> TimedRun {
    TimedRun {
        outcomes: out,
        collect_errors: vec![],
        workers: Some(8),
        versions: Some("Python 3.12.1, pytest 9.2.0".into()),
        plugins: vec![],
        wall,
        code,
    }
}

fn ab() -> Outcomes {
    outcomes(&[("a", Phase::Pass), ("b", Phase::Pass)])
}

#[test]
fn all_identical_is_exit_0_with_every_row() {
    let base = timed(Some(ab()), 100.0, 0);
    let x = timed(Some(ab()), 40.0, 0);
    let cold = timed(Some(ab()), 50.0, 0);
    let warm = timed(Some(ab()), 25.0, 0);
    let legs = Legs {
        base: &base,
        base_out: base.outcomes.as_ref().unwrap(),
        xdist: Some(&x),
        cold: &cold,
        warm: &warm,
    };
    let (md, code) = render(&legs, &[], Some(30));
    assert_eq!(code, 0, "{md}");
    assert!(
        md.contains("| pytest (serial) | 1m40s | 1.0× | baseline: 2 tests |"),
        "{md}"
    );
    assert!(
        md.contains("| pytest-xdist -n auto | 40.0s | 2.5× | identical |"),
        "{md}"
    );
    assert!(
        md.contains("| rstest -n auto = -n 8, cold (no cache) | 50.0s | 2.0× | identical |"),
        "{md}"
    );
    assert!(
        md.contains("| rstest -n auto = -n 8, warm | 25.0s | 4.0× | identical |"),
        "{md}"
    );
    assert!(
        md.contains("Warm saves 1m15s per run against pytest"),
        "{md}"
    );
    assert!(md.contains("37m30s over the last 30 days"), "{md}");
    assert!(md.contains("and 15.0s against pytest-xdist"), "{md}");
    assert!(md.contains("pytest 9.2.0"), "{md}");
}

#[test]
fn a_warm_divergence_is_exit_1_and_xdist_never_decides() {
    let base = timed(Some(ab()), 10.0, 0);
    // xdist differs, rstest cold matches: still 0.
    let x = timed(Some(outcomes(&[("a", Phase::Pass)])), 5.0, 0);
    let ok = timed(Some(ab()), 5.0, 0);
    let legs = Legs {
        base: &base,
        base_out: base.outcomes.as_ref().unwrap(),
        xdist: Some(&x),
        cold: &ok,
        warm: &ok,
    };
    let (md, code) = render(&legs, &[], None);
    assert_eq!(code, 0, "{md}");
    assert!(
        md.contains("⚠ 1 of 2 differ (0 different outcome, 1 only in pytest"),
        "{md}"
    );

    let bad = timed(
        Some(outcomes(&[("a", Phase::Pass), ("b", Phase::Fail)])),
        5.0,
        1,
    );
    let legs = Legs { warm: &bad, ..legs };
    let (md, code) = render(&legs, &[], None);
    assert_eq!(code, 1, "{md}");
    assert!(md.contains("migrate-check"), "{md}");
}

#[test]
fn an_rstest_leg_without_a_record_is_exit_2_and_no_xdist_row_says_so() {
    let base = timed(Some(ab()), 10.0, 0);
    let ok = timed(Some(ab()), 5.0, 0);
    let none = timed(None, 1.0, 3);
    let legs = Legs {
        base: &base,
        base_out: base.outcomes.as_ref().unwrap(),
        xdist: None,
        cold: &none,
        warm: &ok,
    };
    let (md, code) = render(&legs, &[], None);
    assert_eq!(code, 2, "{md}");
    assert!(md.contains("✗ no result (exit 3)"), "{md}");
    assert!(
        md.contains("| pytest-xdist -n auto | – | – | not installed |"),
        "{md}"
    );
    // Saved < 1s against a 10s baseline? No: 5s saved, but no commits.
    assert!(
        md.contains("Warm saves 5.0s per run against pytest.\n"),
        "{md}"
    );
}

#[test]
fn each_rstest_row_names_its_own_worker_count() {
    // Regression: both rows took the cold run's count, but a cold
    // `-n auto` can resolve to -n 1 (no durations yet) and warm to -n 8.
    let base = timed(Some(ab()), 10.0, 0);
    let cold = TimedRun {
        workers: Some(0),
        ..timed(Some(ab()), 10.0, 0)
    };
    let warm = timed(Some(ab()), 2.0, 0);
    let legs = Legs {
        base: &base,
        base_out: base.outcomes.as_ref().unwrap(),
        xdist: None,
        cold: &cold,
        warm: &warm,
    };
    let (md, _) = render(&legs, &[], None);
    assert!(
        md.contains("| rstest -n auto = -n 1, cold (no cache) |"),
        "{md}"
    );
    assert!(md.contains("| rstest -n auto = -n 8, warm |"), "{md}");
}

#[test]
fn a_red_baseline_is_called_pre_existing() {
    let base = timed(Some(outcomes(&[("a", Phase::Fail)])), 1.0, 1);
    let same = timed(Some(outcomes(&[("a", Phase::Fail)])), 1.0, 1);
    let legs = Legs {
        base: &base,
        base_out: base.outcomes.as_ref().unwrap(),
        xdist: None,
        cold: &same,
        warm: &same,
    };
    let (md, code) = render(
        &legs,
        &["rstest: warning: pytest-foo ... xdist controller"],
        None,
    );
    assert_eq!(code, 0, "{md}");
    assert!(md.contains("already red (1 failing)"), "{md}");
    assert!(md.contains("- rstest: warning: pytest-foo"), "{md}");
    assert!(!md.contains("Warm saves"), "{md}");
}
