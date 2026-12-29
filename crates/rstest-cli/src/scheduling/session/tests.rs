use super::{fold_run_event, mark_session_flaky};
use crate::proto;
use crate::reporting::sink::Sink;
use crate::reporting::{progress, report};

#[cfg(unix)]
#[test]
fn single_worker_interrupts_drop_does_not_wait_out_the_poll_tick() {
    // A 1-test session reports Done a few ms after spawn; dropping the guard
    // used to join a forwarder mid-`sleep(50ms)`, stalling every short run.
    let mut child = std::process::Command::new("sleep")
        .arg("5")
        .spawn()
        .unwrap();
    let guard = crate::scheduling::session::SingleWorkerInterrupts::install(Some(child.id()));
    std::thread::sleep(std::time::Duration::from_millis(5));
    let t = std::time::Instant::now();
    drop(guard);
    let took = t.elapsed();
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        took < std::time::Duration::from_millis(25),
        "drop took {took:?}"
    );
}

fn report(nodeid: &str, outcome: &str) -> proto::Report {
    proto::Report {
        start: None,
        stop: None,
        nodeid: nodeid.into(),
        when: "call".into(),
        outcome: outcome.into(),
        duration: 0.1,
        longrepr: None,
        wasxfail: false,
        skip_reason: None,
        cpu: None,
        wide_setup: None,
        wide_teardown: None,
        sections: Vec::new(),
        lineno: None,
        thread_delta: None,
        fd_delta: None,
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
    }
}

#[test]
fn mark_session_flaky_marks_only_tests_that_recovered() {
    let mut run = report::Run::default();
    run.record(None, report("t.py::recovered", "passed"));
    run.record(None, report("t.py::exhausted", "failed"));
    mark_session_flaky(
        &mut run,
        vec![
            "t.py::recovered".into(),
            "t.py::exhausted".into(),
            "t.py::recovered".into(),
        ],
    );
    assert_eq!(run.flaky, vec![("t.py::recovered".to_string(), 2)]);
    let counts = run.counts();
    assert_eq!(counts["flaky"], 1);
    assert_eq!(counts["failed"], 1);
    assert_eq!(counts.get("passed").copied().unwrap_or(0), 0);
}

#[test]
fn fold_run_event_records_reports_errors_and_terminates_on_done() {
    let mut run = report::Run::default();
    let mut prog = progress::Progress::default();
    let mut fixtures = Vec::new();
    let mut warnings = Vec::new();
    let (mut sink, _cap) = Sink::captured();
    let mut fold = |ev| {
        fold_run_event(
            ev,
            false,
            &mut run,
            &mut prog,
            &mut fixtures,
            &mut warnings,
            &mut sink,
        )
    };

    assert_eq!(
        fold(proto::Event::Report(report("t.py::a", "passed"))),
        None
    );
    assert_eq!(
        fold(proto::Event::CollectError {
            path: "bad.py".into(),
            longrepr: "boom".into(),
        }),
        None
    );
    assert_eq!(
        fold(proto::Event::CollectSkip {
            path: "m.py".into()
        }),
        None
    );
    assert_eq!(
        fold(proto::Event::DoctorFixtures {
            fixtures: vec![proto::FixtureStat {
                name: "db".into(),
                scope: "session".into(),
                count: 1,
                total: 0.5,
                constant: false,
                repeated: false,
                redundant: 0.0,
                fingerprint: None,
            }]
        }),
        None
    );
    assert_eq!(
        fold(proto::Event::Warnings {
            entries: vec![proto::WarningEntry {
                when: "runtest".into(),
                category: "DeprecationWarning".into(),
                message: "old".into(),
                filename: "t.py".into(),
                lineno: 1,
                count: 1,
                location: String::new(),
                text: String::new(),
            }]
        }),
        None
    );
    // A scheduling-only event is a no-op in a single session.
    assert_eq!(
        fold(proto::Event::ItemStart {
            index: 0,
            timeout: None
        }),
        None
    );
    // Done terminates with the exit status.
    assert_eq!(
        fold(proto::Event::Done {
            exitstatus: 1,
            peak_rss: None,
            imported: vec![],
            sys_path: vec![],
            coverage: false,
            rewrite: vec![],
            env: vec![],
        }),
        Some(1)
    );

    assert_eq!(run.collect_skips, 1);
    assert_eq!(warnings.len(), 1);
    assert_eq!(fixtures.len(), 1);
}

#[test]
fn fold_run_event_collection_count_drives_the_percentage() {
    // The single session reports its collected count, so -v lines carry
    // pytest's `[ NN%]` column just like `pytest -v`.
    let mut run = report::Run::default();
    let mut prog = progress::Progress::default();
    prog.set_mode(progress::Mode::Verbose);
    let mut fixtures = Vec::new();
    let mut warnings = Vec::new();
    let (mut sink, cap) = Sink::captured();
    let collected: proto::Event = serde_json::from_value(serde_json::json!({
        "kind": "collection_done",
        "payload": {"count": 2, "hash": ""},
    }))
    .unwrap();
    for ev in [
        collected,
        proto::Event::Report(report("t.py::a", "passed")),
        proto::Event::Report(report("t.py::b", "passed")),
    ] {
        fold_run_event(
            ev,
            false,
            &mut run,
            &mut prog,
            &mut fixtures,
            &mut warnings,
            &mut sink,
        );
    }
    let out = cap.out();
    assert!(out.contains("t.py::a PASSED [ 50%]"), "{out}");
    assert!(out.contains("t.py::b PASSED [100%]"), "{out}");
}

#[test]
fn fold_run_event_suppresses_progress_under_passthrough() {
    // Passthrough owns the tty; a Report must still be recorded but not
    // drive the progress renderer.
    let mut run = report::Run::default();
    let mut prog = progress::Progress::default();
    let mut fixtures = Vec::new();
    let mut warnings = Vec::new();
    let code = fold_run_event(
        proto::Event::Report(report("t.py::a", "passed")),
        true,
        &mut run,
        &mut prog,
        &mut fixtures,
        &mut warnings,
        &mut Sink::captured().0,
    );
    assert_eq!(code, None);
    assert_eq!(run.counts()["passed"], 1);
}

#[test]
fn fold_run_event_streams_reports_and_collect_errors() {
    // With a --stream-json sink attached, a Report and a CollectError each
    // emit one NDJSON line on the side channel (the wiring behind the live
    // Test Explorer feed for the single/passthrough path).
    let mut run = report::Run::default();
    let mut prog = progress::Progress::default();
    let mut fixtures = Vec::new();
    let mut warnings = Vec::new();
    let (mut sink, _cap) = Sink::captured();
    let stream = sink.attach_captured_stream();
    let mut fold = |ev, sink: &mut Sink| {
        fold_run_event(
            ev,
            false,
            &mut run,
            &mut prog,
            &mut fixtures,
            &mut warnings,
            sink,
        )
    };
    fold(proto::Event::Report(report("t.py::a", "passed")), &mut sink);
    fold(
        proto::Event::CollectError {
            path: "bad.py".into(),
            longrepr: "boom".into(),
        },
        &mut sink,
    );

    let text = String::from_utf8(stream.lock().unwrap().clone()).unwrap();
    let events: Vec<serde_json::Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["event"], "testreport");
    assert_eq!(events[0]["nodeid"], "t.py::a");
    assert_eq!(events[1]["event"], "collecterror");
    assert_eq!(events[1]["path"], "bad.py");
    assert_eq!(events[1]["longrepr"], "boom");
}
