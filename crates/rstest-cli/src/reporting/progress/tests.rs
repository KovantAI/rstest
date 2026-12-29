use super::*;

/// A `testreport` object as JSON, to assert on fields.
fn testreport_json(worker: Option<usize>, r: &Report) -> serde_json::Value {
    serde_json::to_value(TestReportJson::new(worker, r, false)).unwrap()
}

fn report(when: &str, outcome: &str) -> Report {
    Report {
        start: None,
        stop: None,
        nodeid: "tests/test_a.py::test_x".into(),
        when: when.into(),
        outcome: outcome.into(),
        duration: 1.234,
        longrepr: (outcome == "failed").then(|| "assert 1 == 2\nline two".into()),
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
    }
}

#[test]
fn a_plugin_phase_shows_as_the_test_outcome() {
    // pytest-forked's crash report has `when="???"`: a failure, as pytest shows it.
    assert!(matches!(
        outcome_kind(&report("???", "failed")),
        Some(OutcomeKind::Fail)
    ));
}

#[test]
fn only_failed_subtests_show_in_progress() {
    let sub = |outcome| Report {
        subtest: true,
        crash: None,
        network: Vec::new(),
        inputs: None,
        fixtures: None,
        marker_timeout: None,
        no_rerun: false,
        subtest_desc: None,
        subtest_shown: false,
        xleak: None,
        ..report("call", outcome)
    };
    assert!(outcome_kind(&sub("passed")).is_none());
    assert!(outcome_kind(&sub("skipped")).is_none());
    assert!(matches!(
        outcome_kind(&sub("failed")),
        Some(OutcomeKind::SubFail)
    ));
}

#[test]
fn a_failed_subtest_draws_u_and_counts_its_test_once_like_pytest() {
    let sub = |desc: &str| Report {
        subtest: true,
        subtest_desc: Some(desc.into()),
        ..report("call", "failed")
    };
    let (mut sink, buf) = Sink::captured();
    let mut p = Progress::default();
    p.set_total(2);
    p.on_report(&mut sink, None, &sub("(i=1)"));
    p.on_report(&mut sink, None, &sub("(i=2)"));
    p.on_report(&mut sink, None, &report("call", "failed"));
    assert_eq!(buf.out(), "uuF");
    assert_eq!(p.done, 1, "one test, counted once");

    // -v: the subtest's line is named and sits at the test's percentage.
    let (mut sink, buf) = Sink::captured();
    let mut p = Progress::default();
    p.set_mode(Mode::Verbose);
    p.set_total(2);
    p.on_report(&mut sink, None, &sub("(i=1)"));
    p.on_report(&mut sink, None, &report("call", "failed"));
    assert_eq!(
        buf.out(),
        "tests/test_a.py::test_x SUBFAILED(i=1) [ 50%]\n\
             tests/test_a.py::test_x FAILED [ 50%]\n"
    );
}

#[test]
fn shown_subtests_draw_like_pytest_at_verbose() {
    // verbosity_subtests > 0 (-v): pytest prints passed and skipped
    // subtests too, at the test's percentage; the test counts once.
    let sub = |outcome, desc: &str| Report {
        subtest: true,
        subtest_shown: true,
        xleak: None,
        subtest_desc: Some(desc.into()),
        ..report("call", outcome)
    };
    let (mut sink, buf) = Sink::captured();
    let mut p = Progress::default();
    p.set_mode(Mode::Verbose);
    p.set_total(2);
    p.on_report(&mut sink, None, &sub("passed", "(i=0)"));
    p.on_report(&mut sink, None, &sub("skipped", "[sk]"));
    p.on_report(&mut sink, None, &report("call", "passed"));
    assert_eq!(
        buf.out(),
        "tests/test_a.py::test_x SUBPASSED(i=0) [ 50%]\n\
             tests/test_a.py::test_x SUBSKIPPED[sk] [ 50%]\n\
             tests/test_a.py::test_x PASSED [ 50%]\n"
    );
    assert_eq!(p.done, 1);
    // Dots: pytest's `u` and `-`. TAP: not test points of their own.
    let (mut sink, buf) = Sink::captured();
    let mut p = Progress::default();
    p.on_report(&mut sink, None, &sub("passed", ""));
    p.on_report(&mut sink, None, &sub("skipped", ""));
    assert_eq!(buf.out(), "u-");
    assert!(tap_result_line(1, &sub("passed", "")).is_none());
    assert!(teamcity_messages(&sub("passed", "")).is_none());
}

#[test]
fn pct_suffix_clamps_and_reports_no_total() {
    let mut p = Progress::default();
    // No total: no percentage (caller supplies its own fallback).
    assert_eq!(p.pct_suffix(), None);
    p.set_total(4);
    p.done = 2;
    assert_eq!(p.pct_suffix().as_deref(), Some(" [ 50%]"));
    // Reruns can push done past total; every renderer must clamp to 100,
    // never print [150%] (the dots mid-run tail used to skip this clamp).
    p.done = 6;
    assert_eq!(p.pct_suffix().as_deref(), Some(" [100%]"));
}

#[test]
fn dots_tail_clamps_at_line_wrap() {
    // Drive the dots stream past a wrap with done > total (reruns) and
    // assert the wrapped `[NN%]` tail never exceeds 100%.
    let mut p = Progress::default();
    p.set_total(1);
    let (mut sink, buf) = Sink::captured();
    for _ in 0..WIDTH {
        p.on_report(&mut sink, None, &report("call", "passed"));
    }
    let out = buf.out();
    assert!(out.contains(" [100%]"), "{out}");
    // No three-digit-over-100 percentage leaked (unclamped would be 7200%).
    for bad in [" [101%]", " [102%]", " [150%]", " [7200%]"] {
        assert!(!out.contains(bad), "leaked {bad}: {out}");
    }
}

#[test]
fn testreport_json_carries_phase_start_and_stop_only_when_sent() {
    let plain = testreport_json(None, &report("call", "passed"));
    assert!(plain.get("start").is_none() && plain.get("stop").is_none());
    let timed = Report {
        start: Some(1797001344.512),
        stop: Some(1797001344.531),
        ..report("call", "passed")
    };
    let obj = testreport_json(Some(1), &timed);
    assert_eq!(obj["start"], 1797001344.512);
    assert_eq!(obj["stop"], 1797001344.531);
}

#[test]
fn testreport_json_includes_sections_when_present_and_omits_when_empty() {
    // Empty sections → no `sections` key (quiet tests stay compact).
    let quiet = testreport_json(Some(0), &report("call", "passed"));
    assert!(quiet.get("sections").is_none());

    // Populated sections (a stream consumer asked for output) → array of
    // {name, text}.
    let mut r = report("call", "passed");
    r.sections = vec![("Captured stdout call".into(), "hi\n".into())];
    let obj = testreport_json(Some(0), &r);
    assert_eq!(obj["sections"][0]["name"], "Captured stdout call");
    assert_eq!(obj["sections"][0]["text"], "hi\n");
}

#[test]
fn on_report_in_json_mode_writes_a_testreport_to_stdout() {
    // The Mode::Json dispatch renders one NDJSON testreport line on stdout
    // (the --output json live stream), via the shared serializer.
    let mut p = Progress::default();
    p.set_mode(Mode::Json);
    let (mut sink, buf) = Sink::captured();
    p.on_report(&mut sink, Some(2), &report("call", "passed"));
    let obj: serde_json::Value = serde_json::from_str(buf.out().trim()).unwrap();
    assert_eq!(obj["event"], "testreport");
    assert_eq!(obj["outcome"], "passed");
    assert_eq!(obj["worker"], "gw2");
}

#[test]
fn testreport_json_includes_cpu_only_when_measured() {
    // Not measured (plain run) → no `cpu` key.
    assert!(testreport_json(None, &report("call", "passed"))
        .get("cpu")
        .is_none());
    // Measured → cpu present (wall ≫ cpu is the wait-bound signal).
    let mut r = report("call", "passed");
    r.cpu = Some(0.0001);
    assert_eq!(testreport_json(None, &r)["cpu"], 0.0001);
}

#[test]
fn on_collect_error_streams_json_only_in_json_mode() {
    // Json mode: a collecterror line lands on stdout.
    let mut p = Progress::default();
    p.set_mode(Mode::Json);
    let (mut sink, buf) = Sink::captured();
    p.on_collect_error(&mut sink, "tests/test_x.py", "ImportError: boom");
    let obj: serde_json::Value = serde_json::from_str(buf.out().trim()).unwrap();
    assert_eq!(obj["event"], "collecterror");
    assert_eq!(obj["path"], "tests/test_x.py");

    // Any other mode: nothing on stdout (the summary renders it at the end).
    let mut p = Progress::default();
    p.set_mode(Mode::Dots);
    let (mut sink, buf) = Sink::captured();
    p.on_collect_error(&mut sink, "tests/test_x.py", "boom");
    assert_eq!(buf.out(), "");
}

#[test]
fn tap_plan_counts_collect_errors_as_failed_points() {
    let mut p = Progress::default();
    p.set_mode(Mode::Tap);
    let (mut sink, buf) = Sink::captured();
    p.on_report(&mut sink, None, &report("call", "passed"));
    let errs = vec![(
        "tests/test_c.py".to_string(),
        "Traceback:\nE   ModuleNotFoundError: No module named 'nope'\n".to_string(),
    )];
    p.tap_plan(&mut sink, &errs);
    assert_eq!(
        buf.out(),
        "ok 1 - tests/test_a.py::test_x\n\
             not ok 2 - tests/test_c.py # collection error\n\
             # Traceback:\n\
             # E   ModuleNotFoundError: No module named 'nope'\n\
             1..2\n"
    );
    // Clean collection: just the plan.
    let mut p = Progress::default();
    let (mut sink, buf) = Sink::captured();
    p.tap_plan(&mut sink, &[]);
    assert_eq!(buf.out(), "1..0\n");
}

#[test]
fn teamcity_collect_errors_fail_a_pseudo_test() {
    assert_eq!(teamcity_collect_error_messages(&[]), "");
    let msgs = teamcity_collect_error_messages(&[("t/x.py".into(), "E   boom\n[x]".into())]);
    assert_eq!(
            msgs,
            "##teamcity[testStarted name='t/x.py']\n\
             ##teamcity[testFailed name='t/x.py' message='collection error' details='E   boom|n|[x|]']\n\
             ##teamcity[testFinished name='t/x.py' duration='0']"
        );
}

#[test]
fn tap_lines() {
    let ok = tap_result_line(1, &report("call", "passed")).unwrap();
    assert_eq!(ok, "ok 1 - tests/test_a.py::test_x");
    let fail = tap_result_line(2, &report("call", "failed")).unwrap();
    assert_eq!(fail, "not ok 2 - tests/test_a.py::test_x");
    let mut skip = report("call", "skipped");
    skip.skip_reason = Some("not on linux".into());
    assert_eq!(
        tap_result_line(3, &skip).unwrap(),
        "ok 3 - tests/test_a.py::test_x # SKIP not on linux"
    );
    let mut xfail = report("call", "skipped");
    xfail.wasxfail = true;
    assert_eq!(
        tap_result_line(4, &xfail).unwrap(),
        "not ok 4 - tests/test_a.py::test_x # TODO expected failure"
    );
    let mut xpass = report("call", "passed");
    xpass.wasxfail = true;
    assert_eq!(
        tap_result_line(5, &xpass).unwrap(),
        "ok 5 - tests/test_a.py::test_x # TODO unexpectedly passed"
    );
    assert!(tap_result_line(6, &report("setup", "passed")).is_none());
    assert!(tap_result_line(6, &report("teardown", "passed")).is_none());
}

#[test]
fn teamcity_triplet_and_escaping() {
    let mut fail = report("call", "failed");
    fail.nodeid = "tests/test_a.py::test_x[a'b]".into();
    let msgs = teamcity_messages(&fail).unwrap();
    let lines: Vec<&str> = msgs.lines().collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(
        lines[0],
        "##teamcity[testStarted name='tests/test_a.py::test_x|[a|'b|]']"
    );
    assert!(lines[1].starts_with("##teamcity[testFailed "));
    assert!(lines[1].contains("details='assert 1 == 2|nline two'"));
    assert_eq!(
        lines[2],
        "##teamcity[testFinished name='tests/test_a.py::test_x|[a|'b|]' duration='1234']"
    );
    let pass = teamcity_messages(&report("call", "passed")).unwrap();
    assert_eq!(pass.lines().count(), 2);
    assert!(teamcity_messages(&report("setup", "passed")).is_none());
}

#[test]
fn json_report_emits_sections_on_any_outcome() {
    // Passing report with captured output: sections ride as {name, text}
    // objects even though the outcome isn't a failure.
    let mut r = report("call", "passed");
    r.sections = vec![
        ("Captured stdout".into(), "hello\nworld".into()),
        ("Captured stderr".into(), "boom".into()),
    ];
    let (mut sink, buf) = Sink::captured();
    Progress::on_report_json(&mut sink, Some(1), &r);
    let obj: serde_json::Value = serde_json::from_str(buf.out().trim()).expect("valid json line");
    assert_eq!(obj["outcome"], "passed");
    assert_eq!(obj["worker"], "gw1");
    assert_eq!(
        obj["sections"],
        serde_json::json!([
            {"name": "Captured stdout", "text": "hello\nworld"},
            {"name": "Captured stderr", "text": "boom"},
        ])
    );
}

#[test]
fn json_report_omits_sections_when_empty() {
    let (mut sink, buf) = Sink::captured();
    Progress::on_report_json(&mut sink, None, &report("call", "passed"));
    let obj: serde_json::Value = serde_json::from_str(buf.out().trim()).expect("valid json line");
    assert!(obj.get("sections").is_none(), "{obj}");
    // Non-failure keeps longrepr off the wire too.
    assert!(obj.get("longrepr").is_none(), "{obj}");
}

fn xfailed(mut r: Report) -> Report {
    r.wasxfail = true;
    r
}

/// One report per outcome kind, plus the phases that draw nothing.
fn every_kind() -> Vec<Report> {
    vec![
        report("setup", "passed"),
        report("call", "passed"),
        xfailed(report("call", "passed")),
        report("call", "failed"),
        report("call", "skipped"),
        xfailed(report("setup", "skipped")),
        report("setup", "failed"),
        report("teardown", "failed"),
        report("teardown", "passed"),
    ]
}

#[test]
fn dots_draw_one_char_per_outcome_and_close_with_the_percentage() {
    let mut p = Progress::default();
    p.set_total(6);
    assert_eq!(p.total(), Some(6));
    let (mut sink, buf) = Sink::captured();
    for r in every_kind() {
        p.on_report(&mut sink, None, &r);
    }
    // A failed teardown draws 'E' but its test was already counted.
    assert_eq!(p.done, 6);
    p.finish(&mut sink);
    assert_eq!(buf.out(), ".XFsxEE [100%]\n");

    // No total: the line just ends.
    let mut p = Progress::default();
    let (mut sink, buf) = Sink::captured();
    p.on_report(&mut sink, None, &report("call", "passed"));
    p.finish(&mut sink);
    assert_eq!(buf.out(), ".\n");
    // Nothing drawn: finish adds nothing.
    let (mut sink, buf) = Sink::captured();
    Progress::default().finish(&mut sink);
    assert_eq!(buf.out(), "");
}

#[test]
fn dots_wrap_with_a_raw_count_when_the_total_is_unknown() {
    let mut p = Progress::default();
    let (mut sink, buf) = Sink::captured();
    for _ in 0..WIDTH + 1 {
        p.on_report(&mut sink, None, &report("call", "passed"));
    }
    p.finish(&mut sink);
    assert_eq!(buf.out(), format!("{} [{WIDTH}]\n.\n", ".".repeat(WIDTH)));
}

#[test]
fn verbose_lines_name_the_worker_and_outcome_word() {
    let mut p = Progress::default();
    p.set_mode(Mode::Verbose);
    let (mut sink, buf) = Sink::captured();
    for r in every_kind() {
        p.on_report(&mut sink, Some(1), &r);
    }
    p.finish(&mut sink);
    let id = "tests/test_a.py::test_x";
    let want: String = [
        "PASSED", "XPASS", "FAILED", "SKIPPED", "XFAIL", "ERROR", "ERROR",
    ]
    .iter()
    .map(|w| format!("[gw1] {id} {w}\n"))
    .collect();
    assert_eq!(buf.out(), want, "no total: no percentage, no closing line");
}

#[test]
fn verbose_lines_show_skip_and_xfail_reasons_as_pytest() {
    let skipped = |reason: &str| Report {
        skip_reason: Some(reason.into()),
        ..report("call", "skipped")
    };
    let xfail = |outcome, reason: &str| Report {
        xfail_reason: Some(reason.into()),
        ..xfailed(report("call", outcome))
    };
    let long = "x".repeat(50);
    let reports = [
        skipped("Skipped: no db"),
        skipped("Skipped"), // bare pytest.skip(): no reason shown
        xfail("skipped", "reason: upstream bug"),
        xfail("passed", "fixed?"),
        skipped(&format!("Skipped: {long}")),
        skipped("Skipped: first\nsecond"),
    ];
    let render = |very_verbose| {
        let mut p = Progress::default();
        p.set_mode(Mode::Verbose);
        let (mut sink, buf) = Sink::captured(); // 80 columns
        sink.set_very_verbose(very_verbose);
        for r in &reports {
            p.on_report(&mut sink, Some(1), r);
        }
        buf.out()
    };
    let id = "[gw1] tests/test_a.py::test_x";
    // -v: 80 - len("<nodeid> SKIPPED") - len(" [100%]") - 1 = 41 columns,
    // the `[gw1] ` prefix left out as pytest has none.
    let trimmed = format!("{}...", "x".repeat(35));
    assert_eq!(
        render(false),
        format!(
            "{id} SKIPPED (no db)\n\
                 {id} SKIPPED\n\
                 {id} XFAIL (upstream bug)\n\
                 {id} XPASS (fixed?)\n\
                 {id} SKIPPED ({trimmed})\n\
                 {id} SKIPPED (first)\n"
        )
    );
    // -vv: whole reasons.
    assert_eq!(
        render(true),
        format!(
            "{id} SKIPPED (no db)\n\
                 {id} SKIPPED\n\
                 {id} XFAIL (upstream bug)\n\
                 {id} XPASS (fixed?)\n\
                 {id} SKIPPED ({long})\n\
                 {id} SKIPPED (first\nsecond)\n"
        )
    );
}

#[test]
fn bar_lines_carry_symbol_duration_percentage_and_inline_failure() {
    let mut p = Progress::default();
    p.set_mode(Mode::Bar);
    p.set_total(7);
    let (mut sink, buf) = Sink::captured();
    for r in every_kind() {
        p.on_report(&mut sink, None, &r);
    }
    p.finish(&mut sink);
    let id = "tests/test_a.py::test_x";
    let fail_body = format!("  ── {id} ──\n  assert 1 == 2\n  line two\n");
    assert_eq!(
        buf.out(),
        format!(
            "✓ {id}  1.23s [ 14%]\n\
                 X {id}  1.23s [ 28%]\n\
                 ✗ {id}  1.23s [ 42%]\n{fail_body}\
                 s {id}  1.23s [ 57%]\n\
                 x {id}  1.23s [ 71%]\n\
                 E {id}  1.23s [ 85%]\n{fail_body}\
                 E {id}  1.23s [ 85%]\n{fail_body}"
        )
    );

    // No total, no measurable duration, `--tb=no`: bare line, no repr.
    let mut p = Progress::default();
    p.set_mode(Mode::Bar);
    let (mut sink, buf) = Sink::captured();
    sink.set_tb_style(TbStyle::No);
    let mut r = report("call", "failed");
    r.duration = 0.0001;
    p.on_report(&mut sink, Some(3), &r);
    assert_eq!(buf.out(), format!("[gw3] ✗ {id}\n"));
}

#[test]
fn teamcity_mode_streams_one_group_per_test() {
    let mut p = Progress::default();
    p.set_mode(Mode::Teamcity);
    let (mut sink, buf) = Sink::captured();
    p.on_report(&mut sink, None, &report("setup", "passed"));
    p.on_report(&mut sink, None, &report("call", "passed"));
    p.on_report(&mut sink, None, &report("teardown", "failed"));
    let mut skip = report("call", "skipped");
    skip.skip_reason = Some("no db".into());
    p.on_report(&mut sink, None, &skip);
    p.on_report(&mut sink, None, &xfailed(report("call", "skipped")));
    p.on_report(&mut sink, None, &report("call", "skipped"));
    p.finish(&mut sink);
    // The teardown failure is reported but not counted as a test.
    assert_eq!(p.done, 4);
    let n = "tests/test_a.py::test_x";
    let start = format!("##teamcity[testStarted name='{n}']");
    let end = format!("##teamcity[testFinished name='{n}' duration='1234']");
    let ignored = |m: &str| format!("##teamcity[testIgnored name='{n}' message='{m}']");
    assert_eq!(
        buf.out(),
        [
            format!("{start}\n{end}"),
            format!(
                "{start}\n##teamcity[testFailed name='{n}' message='teardown failed' \
                     details='assert 1 == 2|nline two']\n{end}"
            ),
            format!("{start}\n{}\n{end}", ignored("no db")),
            format!("{start}\n{}\n{end}", ignored("expected failure (xfail)")),
            format!("{start}\n{}\n{end}", ignored("skipped")),
        ]
        .map(|g| g + "\n")
        .concat()
    );
}

#[test]
fn tap_failure_text_becomes_diagnostics() {
    let mut p = Progress::default();
    p.set_mode(Mode::Tap);
    let (mut sink, buf) = Sink::captured();
    p.on_report(&mut sink, None, &report("setup", "passed"));
    p.on_report(&mut sink, None, &report("call", "failed"));
    p.on_report(&mut sink, None, &report("teardown", "failed"));
    let mut skip = report("call", "skipped");
    skip.skip_reason = Some("a\nb".into());
    p.on_report(&mut sink, None, &skip);
    p.finish(&mut sink);
    p.tap_plan(&mut sink, &[]);
    assert_eq!(
        buf.out(),
        "not ok 1 - tests/test_a.py::test_x\n\
             # assert 1 == 2\n\
             # line two\n\
             not ok 2 - tests/test_a.py::test_x # teardown error\n\
             # assert 1 == 2\n\
             # line two\n\
             ok 3 - tests/test_a.py::test_x # SKIP a b\n\
             1..3\n"
    );
    let mut setup_err = report("setup", "failed");
    setup_err.longrepr = None;
    assert_eq!(
        tap_result_line(9, &setup_err).unwrap(),
        "not ok 9 - tests/test_a.py::test_x # setup error"
    );
    let mut empty_reason = report("call", "skipped");
    empty_reason.skip_reason = Some(String::new());
    assert_eq!(
        tap_result_line(1, &empty_reason).unwrap(),
        "ok 1 - tests/test_a.py::test_x # SKIP"
    );
}

#[test]
fn pytest_mode_renders_nothing() {
    let mut p = Progress::default();
    p.set_mode(Mode::Pytest);
    p.set_total(1);
    let (mut sink, buf) = Sink::captured();
    p.on_report(&mut sink, None, &report("call", "failed"));
    p.finish(&mut sink);
    assert_eq!(buf.out(), "");
    assert_eq!(p.done, 0);
}

#[test]
fn json_failure_carries_longrepr_and_lineno() {
    let mut r = report("call", "failed");
    r.lineno = Some(7);
    r.duration = 0.123456;
    let obj = testreport_json(None, &r);
    assert_eq!(obj["longrepr"], "assert 1 == 2\nline two");
    assert_eq!(obj["lineno"], 7);
    assert_eq!(obj["duration"], 0.1235);
    assert!(obj.get("worker").is_none());
    // cpu rides the call phase only.
    let mut setup = report("setup", "passed");
    setup.cpu = Some(0.5);
    assert!(testreport_json(None, &setup).get("cpu").is_none());
}

#[test]
fn footer_routes_output_and_tracks_workers() {
    // A non-live footer is transparent: the dots stream is unchanged.
    let mut p = Progress::default();
    p.enable_footer(2, false);
    p.set_total(2);
    let (mut sink, buf) = Sink::captured();
    p.item_started(&mut sink, 0, "tests/test_a.py::test_x".into());
    p.on_report(&mut sink, Some(0), &report("call", "passed"));
    p.item_finished(&mut sink, 0);
    p.tick(&mut sink);
    p.finish(&mut sink);
    assert_eq!(buf.out(), ". [ 50%]\n");

    // A live footer paints the running test and the bar header (the mode
    // set after enabling reaches the footer), and is wiped by finish().
    let mut p = Progress::default();
    p.enable_footer(1, true);
    p.set_mode(Mode::Bar);
    p.set_total(4);
    let (mut sink, buf) = Sink::captured();
    p.item_started(&mut sink, 0, "tests/test_live.py::t".into());
    let painted = buf.out();
    assert!(painted.contains("tests/test_live.py::t"), "{painted:?}");
    assert!(painted.contains("   0% (0/4)"), "{painted:?}");
    p.on_report(&mut sink, Some(0), &report("call", "passed"));
    std::thread::sleep(crate::reporting::status::REPAINT_EVERY); // past the repaint throttle
    p.item_finished(&mut sink, 0);
    p.tick(&mut sink);
    p.finish(&mut sink);
    let out = buf.out();
    assert!(
        out.contains("\x1b[0J[gw0] ✓ tests/test_a.py::test_x  1.23s [ 25%]\n"),
        "{out:?}"
    );
    assert!(out.contains("  25% (1/4)"), "{out:?}");
    assert!(
        out.ends_with("\x1b[0J"),
        "finish erases the footer: {out:?}"
    );

    // Dots mode with a live footer: a plain counter header, and dots are
    // reprinted after each repaint.
    let mut p = Progress::default();
    p.enable_footer(1, true);
    p.set_total(2);
    let (mut sink, buf) = Sink::captured();
    p.on_report(&mut sink, None, &report("call", "passed"));
    let out = buf.out();
    assert!(out.starts_with(".\n\x1b[2m[0/2]\x1b[0m\n"), "{out:?}");
    assert!(out.ends_with("\x1b[3A\r."), "{out:?}");
}

#[test]
fn teamcity_flaky_warns_per_test() {
    assert_eq!(teamcity_flaky_messages(&[]), "");
    let flaky = vec![
        ("tests/test_a.py::test_x[a]".to_string(), 1u32),
        ("tests/test_b.py::test_y".to_string(), 3u32),
    ];
    let msgs = teamcity_flaky_messages(&flaky);
    let lines: Vec<&str> = msgs.lines().collect();
    assert_eq!(
            lines[0],
            "##teamcity[message text='flaky: tests/test_a.py::test_x|[a|] passed only after 1 rerun' status='WARNING']"
        );
    assert!(lines[1].contains("passed only after 3 reruns' status='WARNING'"));
}

/// The exact bytes of a `testreport` line, every optional field set and
/// none: `--output json` and `--stream-json` consumers (editors) parse this,
/// and both channels must stay byte-identical. Keys are in sorted order.
#[test]
fn testreport_line_bytes_are_stable() {
    let mut r = report("call", "failed");
    r.nodeid = "t.py::test_\"q\"".into();
    r.duration = 0.123456;
    r.wasxfail = false;
    r.lineno = Some(7);
    r.start = Some(1700000000.5);
    r.stop = Some(1700000001.25);
    r.cpu = Some(0.01);
    r.longrepr = Some("E  boom\n".into());
    r.sections = vec![("Captured stdout call".into(), "hi\n".into())];
    let (mut sink, _) = Sink::captured();
    sink.set_quarantine(Some(regex::RegexSet::new(["test_"]).unwrap()));
    assert_eq!(
        sink.testreport_line(Some(3), &r),
        r#"{"cpu":0.01,"duration":0.1235,"event":"testreport","lineno":7,"longrepr":"E  boom\n","nodeid":"t.py::test_\"q\"","outcome":"failed","quarantined":true,"sections":[{"name":"Captured stdout call","text":"hi\n"}],"start":1700000000.5,"stop":1700000001.25,"wasxfail":false,"when":"call","worker":"gw3"}"#
    );
    let plain = report("setup", "passed");
    assert_eq!(
        sink.testreport_line(None, &plain),
        format!(
            r#"{{"duration":{},"event":"testreport","nodeid":{},"outcome":"passed","wasxfail":false,"when":"setup"}}"#,
            serde_json::to_string(&((plain.duration * 10_000.0).round() / 10_000.0)).unwrap(),
            serde_json::to_string(&plain.nodeid).unwrap()
        )
    );
}
