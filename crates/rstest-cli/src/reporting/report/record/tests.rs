use super::*;
use crate::reporting::report::tests::report;

#[test]
fn teardown_report_carries_leak_deltas_onto_entry() {
    let mut run = Run::default();
    run.record(None, report("a.py::leaker", "setup", "passed"));
    run.record(None, report("a.py::leaker", "call", "passed"));
    // Deltas ride the teardown report (measured after teardown runs).
    let mut td = report("a.py::leaker", "teardown", "passed");
    td.thread_delta = Some(3);
    td.fd_delta = Some(2);
    run.record(None, td);

    let entry = run.tests().get("a.py::leaker").expect("entry recorded");
    assert_eq!(entry.thread_delta, Some(3));
    assert_eq!(entry.fd_delta, Some(2));
}

#[test]
fn collect_error_counts_once_however_many_workers_report_it() {
    let mut run = Run::default();
    assert!(run.collect_error("b.py".into(), "ImportError gw0".into()));
    assert!(!run.collect_error("b.py".into(), "ImportError gw1".into()));
    assert!(run.collect_error("c.py".into(), "SyntaxError".into()));
    // Synthetic paths repeat only on identical text.
    assert!(run.collect_error("<internalerror>".into(), "a".into()));
    assert!(!run.collect_error("<internalerror>".into(), "a".into()));
    assert!(run.collect_error("<internalerror>".into(), "b".into()));
    assert_eq!(run.counts()["collect_errors"], 4);
    let paths: Vec<&str> = run
        .collect_errors()
        .iter()
        .map(|(p, _)| p.as_str())
        .collect();
    assert_eq!(
        paths,
        ["b.py", "c.py", "<internalerror>", "<internalerror>"]
    );
}

#[test]
fn duration_rounding_and_worker_attribution() {
    let mut run = Run::default();
    run.record(Some(3), report("a.py::t", "call", "passed"));
    let entry = &run.tests()["a.py::t"];
    assert_eq!(entry.duration, Some(0.1235));
    assert_eq!(entry.worker.as_deref(), Some("gw3"));
}

#[test]
fn lineno_recorded_from_any_phase() {
    let mut run = Run::default();
    let mut setup = report("a.py::t", "setup", "passed");
    setup.lineno = Some(11);
    run.record(None, setup);
    // A later phase without a lineno must not clobber the recorded one.
    run.record(None, report("a.py::t", "call", "passed"));
    assert_eq!(run.tests()["a.py::t"].lineno, Some(11));
}

#[test]
fn failure_text_is_truncated_at_source() {
    // junit/html embed failure_text(); a multi-MB traceback must be capped
    // there, not just on the report-json (entry.longrepr) path.
    let mut run = Run::default();
    let mut r = report("a.py::big", "call", "failed");
    r.longrepr = Some("x".repeat(50_000));
    run.record(None, r);
    assert_eq!(run.failure_text("a.py::big").unwrap().len(), 20_000);
    // Same cap on the report-json path (entry.longrepr), from the one
    // truncation now shared by both.
    assert_eq!(
        run.tests()["a.py::big"].longrepr.as_deref().unwrap().len(),
        20_000
    );
}

#[test]
fn failed_report_without_longrepr_leaves_entry_none() {
    // Capping shares one string, but an absent pytest longrepr must stay
    // `None` on the entry, not collapse to an empty string.
    let mut run = Run::default();
    let mut r = report("a.py::t", "call", "failed");
    r.longrepr = None;
    run.record(None, r);
    assert_eq!(run.tests()["a.py::t"].longrepr, None);
    assert_eq!(run.failure_text("a.py::t"), Some(""));
}

#[test]
fn collect_error_is_truncated_at_source() {
    // html embeds collect_errors() verbatim, so a giant collection-error
    // traceback must be capped like failure text.
    let mut run = Run::default();
    run.collect_error("a.py".into(), "x".repeat(50_000));
    assert_eq!(run.collect_errors()[0].1.len(), 20_000);
}

#[test]
fn phase_durations_only_tracked_on_request() {
    let mut run = Run::default();
    run.record(
        None,
        proto::Report {
            start: None,
            stop: None,
            nodeid: "a.py::t".into(),
            when: "call".into(),
            outcome: "passed".into(),
            duration: 1.0,
            longrepr: None,
            wasxfail: false,
            skip_reason: None,
            cpu: None,
            wide_setup: None,
            wide_teardown: None,
            thread_delta: None,
            fd_delta: None,
            sections: Vec::new(),
            lineno: None,
            subtest: false,
            crash: None,
            cause: None,
            xfail_reason: None,
            skip_location: None,
            network: Vec::new(),
            inputs: None,
            fixtures: None,
            marker_timeout: None,
            no_rerun: false,
            subtest_desc: None,
            subtest_shown: false,
            xleak: None,
        },
    );
    assert!(run.phase_durations.is_empty());
    run.track_phase_durations = true;
    run.record(
        None,
        proto::Report {
            start: None,
            stop: None,
            nodeid: "a.py::t2".into(),
            when: "setup".into(),
            outcome: "passed".into(),
            duration: 0.5,
            longrepr: None,
            wasxfail: false,
            skip_reason: None,
            cpu: None,
            wide_setup: None,
            wide_teardown: None,
            thread_delta: None,
            fd_delta: None,
            sections: Vec::new(),
            lineno: None,
            subtest: false,
            crash: None,
            cause: None,
            xfail_reason: None,
            skip_location: None,
            network: Vec::new(),
            inputs: None,
            fixtures: None,
            marker_timeout: None,
            no_rerun: false,
            subtest_desc: None,
            subtest_shown: false,
            xleak: None,
        },
    );
    assert_eq!(run.phase_durations.len(), 1);
    assert_eq!(run.phase_durations[0].1, "setup");
}

#[test]
fn record_merges_network_destinations_per_test() {
    let net = |nodeid: &str, dests: &[&str]| proto::Report {
        network: dests.iter().map(|d| d.to_string()).collect(),
        ..report(nodeid, "teardown", "passed")
    };
    let mut run = Run::default();
    run.record(None, report("a.py::quiet", "teardown", "passed"));
    run.record(None, net("a.py::net", &["x:80"]));
    // A rerun reaching the same host again, plus a new one.
    run.record(None, net("a.py::net", &["x:80", "y:443"]));
    assert_eq!(
        run.network.into_iter().collect::<Vec<_>>(),
        [(
            "a.py::net".to_string(),
            vec!["x:80".to_string(), "y:443".into()]
        )]
    );
}
