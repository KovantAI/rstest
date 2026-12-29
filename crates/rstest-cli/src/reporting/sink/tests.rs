use super::*;

#[test]
fn out_and_err_route_to_separate_streams() {
    let (mut sink, cap) = Sink::captured();
    sink.out_line("result");
    sink.warn("degraded");
    assert_eq!(cap.out(), "result\n");
    assert_eq!(cap.err(), "degraded\n");
}

#[test]
fn out_inline_appends_without_newline() {
    let (mut sink, cap) = Sink::captured();
    sink.out_inline(".");
    sink.out_inline(".");
    assert_eq!(cap.out(), "..");
}

#[test]
fn raw_handles_write_through() {
    let (mut sink, cap) = Sink::captured();
    let mid = 'b';
    write!(sink.out(), "a{mid}c").unwrap();
    write!(sink.err(), "x").unwrap();
    assert_eq!(cap.out(), "abc");
    assert_eq!(cap.err(), "x");
}

fn report(nodeid: &str, when: &str, outcome: &str) -> crate::proto::Report {
    crate::proto::Report {
        start: None,
        stop: None,
        nodeid: nodeid.into(),
        when: when.into(),
        outcome: outcome.into(),
        duration: 0.5,
        longrepr: None,
        wasxfail: false,
        skip_reason: None,
        cpu: None,
        wide_setup: None,
        wide_teardown: None,
        thread_delta: None,
        fd_delta: None,
        sections: vec![],
        lineno: Some(12),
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
fn emit_report_writes_a_testreport_line_matching_output_json() {
    let (mut sink, _cap) = Sink::captured();
    let buf = SharedBuf::default();
    let reader = buf.clone();
    sink.attach_stream(Box::new(buf));
    sink.emit_report(Some(0), &report("t.py::a", "call", "passed"));
    sink.emit_event(serde_json::json!({"event": "sessionfinish", "exitstatus": 1}));

    let text = String::from_utf8_lossy(&reader.0.lock().unwrap()).into_owned();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2);
    let first: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    // Same schema as `--output json`: event "testreport", omitted-when-absent
    // worker/lineno present here.
    assert_eq!(first["event"], "testreport");
    assert_eq!(first["nodeid"], "t.py::a");
    assert_eq!(first["outcome"], "passed");
    assert_eq!(first["worker"], "gw0");
    assert_eq!(first["lineno"], 12);
    let second: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
    assert_eq!(second["event"], "sessionfinish");
}

#[test]
fn emit_collect_error_writes_a_collecterror_line() {
    let (mut sink, _cap) = Sink::captured();
    let buf = SharedBuf::default();
    let reader = buf.clone();
    sink.attach_stream(Box::new(buf));
    sink.emit_collect_error("tests/test_x.py", "ImportError: boom");

    let text = String::from_utf8_lossy(&reader.0.lock().unwrap()).into_owned();
    let obj: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
    assert_eq!(obj["event"], "collecterror");
    assert_eq!(obj["path"], "tests/test_x.py");
    assert_eq!(obj["longrepr"], "ImportError: boom");
}

#[test]
fn testreport_marks_only_failures_the_quarantine_matches() {
    let (mut sink, _cap) = Sink::captured();
    let flagged = |sink: &Sink, nodeid, when, outcome| {
        serde_json::from_str::<serde_json::Value>(
            &sink.testreport_line(None, &report(nodeid, when, outcome)),
        )
        .unwrap()
        .get("quarantined")
        .cloned()
    };
    // No quarantine: never flagged.
    assert_eq!(flagged(&sink, "t.py::flaky", "call", "failed"), None);
    sink.set_quarantine(Some(regex::RegexSet::new(["^t\\.py::flaky$"]).unwrap()));
    assert_eq!(
        flagged(&sink, "t.py::flaky", "call", "failed"),
        Some(true.into())
    );
    // Any phase, as the post-run demotion counts it.
    assert_eq!(
        flagged(&sink, "t.py::flaky", "setup", "failed"),
        Some(true.into())
    );
    assert_eq!(flagged(&sink, "t.py::flaky", "call", "passed"), None);
    assert_eq!(flagged(&sink, "t.py::other", "call", "failed"), None);
}

#[test]
fn emit_report_is_a_noop_without_an_attached_stream() {
    // No --stream-json sink: emit must not touch stdout/stderr.
    let (mut sink, cap) = Sink::captured();
    sink.emit_report(None, &report("t.py::a", "call", "passed"));
    sink.emit_event(serde_json::json!({"event": "done", "exitstatus": 0}));
    assert_eq!(cap.out(), "");
    assert_eq!(cap.err(), "");
}

/// `--stream-json` reports are buffered and flushed at most every
/// `STREAM_FLUSH_EVERY` (or by the idle tick), not one write per report;
/// any other event (`sessionfinish`, `rundone`) goes out at once.
#[test]
fn stream_reports_are_flushed_on_a_timer_and_events_at_once() {
    #[derive(Clone, Default)]
    struct Inner(Arc<Mutex<(usize, Vec<u8>)>>); // (write calls, bytes)
    impl Write for Inner {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            let mut g = self.0.lock().unwrap();
            g.0 += 1;
            g.1.extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let inner = Inner::default();
    let (mut sink, _cap) = Sink::captured();
    sink.attach_stream(Box::new(inner.clone()));
    for i in 0..50 {
        sink.emit_report(None, &report(&format!("t.py::t{i}"), "call", "passed"));
    }
    assert_eq!(
        inner.0.lock().unwrap().0,
        0,
        "buffered, not written per report"
    );

    std::thread::sleep(super::STREAM_FLUSH_EVERY);
    sink.flush_if_due();
    let (writes, lines) = {
        let g = inner.0.lock().unwrap();
        (g.0, String::from_utf8_lossy(&g.1).lines().count())
    };
    assert_eq!((writes, lines), (1, 50));

    sink.emit_event(serde_json::json!({"event": "sessionfinish"}));
    let g = inner.0.lock().unwrap();
    assert!(String::from_utf8_lossy(&g.1).ends_with("{\"event\":\"sessionfinish\"}\n"));
}

/// `--output json` puts stdout behind a buffer: report lines leave on the
/// stream timer (or `flush_now`), not one write each, and a stderr note
/// still lands after the lines printed before it.
#[test]
fn buffered_stdout_flushes_on_timer_and_before_stderr() {
    let (mut sink, cap) = Sink::captured();
    sink.buffer_out();
    sink.out_line("{\"a\":1}");
    sink.flush_if_due();
    assert_eq!(cap.out(), "", "held until the interval passes");

    std::thread::sleep(super::STREAM_FLUSH_EVERY);
    sink.flush_if_due();
    assert_eq!(cap.out(), "{\"a\":1}\n");

    sink.out_line("{\"b\":2}");
    sink.warn("note");
    assert_eq!(
        cap.out(),
        "{\"a\":1}\n{\"b\":2}\n",
        "stdout first, as in warn"
    );
    assert_eq!(cap.err(), "note\n");

    sink.out_line("{\"c\":3}");
    sink.flush_now();
    assert!(cap.out().ends_with("{\"c\":3}\n"));
}
