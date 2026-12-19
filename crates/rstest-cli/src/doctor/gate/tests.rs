use super::super::tests::testutil::report;
use super::*;

#[test]
fn gate_parse_rejects_unknown_metric_and_bad_grammar() {
    assert!(parse_conditions(&["parallel_efficiency<30".into()], &mut Sink::captured().0).is_ok());
    // unknown metric
    let e = parse_conditions(&["bogus<30".into()], &mut Sink::captured().0)
        .unwrap_err()
        .to_string();
    assert!(e.contains("unknown metric 'bogus'"), "{e}");
    // no operator
    let e = parse_conditions(&["wait_pct 50".into()], &mut Sink::captured().0)
        .unwrap_err()
        .to_string();
    assert!(e.contains("no comparison operator"), "{e}");
    // non-numeric threshold
    let e = parse_conditions(&["wait_pct>lots".into()], &mut Sink::captured().0)
        .unwrap_err()
        .to_string();
    assert!(e.contains("not a number"), "{e}");
    // non-finite thresholds parse as f64 but are rejected
    for spec in [
        "wait_pct>NaN",
        "tests!=inf",
        "wall_seconds<-inf",
        "tests>infinity",
    ] {
        let e = parse_conditions(&[spec.into()], &mut Sink::captured().0)
            .unwrap_err()
            .to_string();
        assert!(e.contains("not a finite number"), "{spec}: {e}");
    }
}

#[test]
fn gate_parse_handles_two_char_operators() {
    let c = parse_condition("efficiency_pct<=30", &mut Sink::captured().0).unwrap();
    assert_eq!(c.metric, "efficiency_pct");
    assert_eq!(c.op, Op::Le);
    assert!((c.threshold - 30.0).abs() < 1e-9);
}

#[test]
fn gate_breaches_and_passes() {
    let r = report(12); // efficiency_pct 82.5, wait_pct 80.0, wall 9.0
    let conds = parse_conditions(
        &[
            "parallel_efficiency<90".into(), // 82.5 < 90 -> breach
            "wait_pct>50".into(),            // 80 > 50 -> breach
            "wall_seconds>100".into(),       // 9 > 100 -> pass
        ],
        &mut Sink::captured().0,
    )
    .unwrap();
    let out = evaluate(&r, &conds);
    assert_eq!(out.breaches.len(), 2, "{:?}", out.breaches);
    assert!(out.skipped.is_empty());
    assert!(out.breaches[0].contains("parallel_efficiency = 82.50 < 90.00"));
}

#[test]
fn every_known_metric_resolves_on_a_full_report() {
    // Guards METRICS vs metric_value drift: a name added to METRICS but not
    // to metric_value would resolve to None even on a fully-populated
    // report and silently always-skip. `report(12)` has every section.
    let r = report(12);
    for name in METRICS {
        let c = parse_condition(&format!("{name}>=0"), &mut Sink::captured().0).unwrap();
        let out = evaluate(&r, std::slice::from_ref(&c));
        assert!(
            out.skipped.is_empty(),
            "metric '{name}' is in METRICS but did not resolve (metric_value drift)"
        );
    }
}

#[test]
fn gate_skips_absent_section_never_fails() {
    // A run with no parallel_efficiency section and no CPU measurement:
    // gating those metrics must skip, not fail.
    let mut r = report(4);
    r.parallel_efficiency = None;
    r.wait_bound = None;
    r.measured_wait = None;
    let conds = parse_conditions(
        &[
            "parallel_efficiency<30".into(),
            "wait_pct>1".into(),
            "tests>100".into(),
        ],
        &mut Sink::captured().0,
    )
    .unwrap();
    let out = evaluate(&r, &conds);
    assert!(out.breaches.is_empty(), "{:?}", out.breaches);
    assert_eq!(out.skipped.len(), 2);
    assert_eq!(
        out.pass_summary(conds.len()),
        "1 condition(s) passed, 2 skipped (not measured for this run)"
    );
}

#[test]
fn wait_and_long_pole_gate_without_their_sections() {
    // Wait below the WAIT-BOUND display threshold (no section) and a
    // single-worker run (no parallel_efficiency): the measured values
    // still gate.
    let mut r = report(4);
    r.parallel_efficiency = None;
    r.wait_bound = None;
    r.measured_wait = Some((0.8, 44.0));
    r.long_pole_seconds = Some(0.8);
    let conds = parse_conditions(
        &[
            "wait_seconds>0.5".into(),
            "wait_pct>10".into(),
            "long_pole_seconds>0.5".into(),
        ],
        &mut Sink::captured().0,
    )
    .unwrap();
    let out = evaluate(&r, &conds);
    assert!(out.skipped.is_empty(), "{:?}", out.skipped);
    assert_eq!(out.breaches.len(), 3, "{:?}", out.breaches);
    assert_eq!(out.pass_summary(3), "all 3 condition(s) passed");
}
