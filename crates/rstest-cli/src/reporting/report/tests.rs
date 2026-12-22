use super::*;

#[test]
fn report_chars_resolve_like_pytest_getreportopt() {
    let r = |opts: &[&str]| super::report_chars(opts.iter().copied());
    assert_eq!(r(&[]), "fE");
    assert_eq!(r(&["-rA"]), "PpsxXEf");
    assert_eq!(r(&["-r", "a"]), "sxXEf");
    assert_eq!(r(&["-vrA"]), "PpsxXEf", "a cluster ending in -r");
    assert_eq!(r(&["--report-chars=fs"]), "fs");
    assert_eq!(r(&["--report-chars", "FS"]), "fs", "old aliases lowered");
    assert_eq!(r(&["-rN"]), "");
    assert_eq!(r(&["-rNf"]), "f", "N resets what came before");
    assert_eq!(
        r(&["-rffw"]),
        "f",
        "deduped, w left to the warnings summary"
    );
    assert_eq!(r(&["-rA", "-k", "x", "-rs"]), "s", "the last -r wins");
    assert_eq!(r(&["-ksmoke"]), "fE", "-k's value is not -r");
}

#[test]
fn tb_style_last_flag_wins_in_both_forms() {
    assert_eq!(TbStyle::from_opts([]), TbStyle::Full);
    assert_eq!(TbStyle::from_opts(["--tb=line"]), TbStyle::Line);
    assert_eq!(TbStyle::from_opts(["--tb", "no", "-q"]), TbStyle::No);
    assert_eq!(TbStyle::from_opts(["--tb=no", "--tb=short"]), TbStyle::Full);
    // A trailing bare --tb (pytest rejects it) changes nothing.
    assert_eq!(TbStyle::from_opts(["--tb=line", "--tb"]), TbStyle::Line);
}

fn report(nodeid: &str, when: &str, outcome: &str) -> proto::Report {
    proto::Report {
        start: None,
        stop: None,
        nodeid: nodeid.into(),
        when: when.into(),
        outcome: outcome.into(),
        duration: 0.123456,
        longrepr: (outcome == "failed").then(|| "boom".into()),
        wasxfail: false,
        skip_reason: None,
        cpu: None,
        wide_setup: None,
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
fn a_plugin_phase_failure_is_a_failure_not_an_error() {
    // pytest-forked reports a crashed child as one `when="???"` report
    // (no setup/teardown); pytest counts it as failed, so must rstest.
    let mut run = Run::default();
    run.record(None, report("t.py::test_segv", "???", "failed"));
    let c = run.counts();
    assert_eq!((c["failed"], c["errors"]), (1, 0));
}

pub(super) fn full(run: &mut Run, nodeid: &str, outcome: &str) {
    run.record(None, report(nodeid, "setup", "passed"));
    run.record(None, report(nodeid, "call", outcome));
    run.record(None, report(nodeid, "teardown", "passed"));
}

/// A test whose call failed with `exc: message`, raised through `at`.
fn crashed(run: &mut Run, nodeid: &str, exc: &str, message: &str, at: Option<&str>) {
    run.record(None, report(nodeid, "setup", "passed"));
    let mut r = report(nodeid, "call", "failed");
    r.cause = Some(proto::Cause {
        exc: exc.into(),
        message: message.into(),
        at: at.map(String::from),
    });
    run.record(None, r);
    run.record(None, report(nodeid, "teardown", "passed"));
}

#[test]
fn cause_key_masks_numbers_and_addresses() {
    assert_eq!(
        cause_key("[Errno 111] Connection refused: 127.0.0.1:5432"),
        "[Errno N] Connection refused: N.N.N.N:N"
    );
    assert_eq!(
        cause_key("<Session object at 0x7f3a2b1c> is closed"),
        "<Session object at <addr>> is closed"
    );
}

#[test]
fn failure_groups_share_exception_message_and_frame() {
    let mut run = Run::default();
    let refused = |port: u32| format!("[Errno 111] Connection refused: port {port}");
    for (i, id) in ["t/a.py::x", "t/b.py::y", "t/c.py::z"].iter().enumerate() {
        crashed(
            &mut run,
            id,
            "ConnectionRefusedError",
            &refused(5432 + i as u32),
            Some("app/db.py:12"),
        );
    }
    // Same exception, other frame: its own cause.
    crashed(
        &mut run,
        "t/d.py::w",
        "ConnectionRefusedError",
        &refused(1),
        Some("app/cache.py:3"),
    );
    crashed(
        &mut run,
        "t/e.py::v",
        "ConnectionRefusedError",
        &refused(2),
        Some("app/cache.py:3"),
    );
    // Unique assertion in a test body: no group of one.
    crashed(
        &mut run,
        "t/f.py::u",
        "AssertionError",
        "assert 1 == 2",
        Some("t/f.py:7"),
    );
    // Quarantined and flaky members don't count.
    crashed(
        &mut run,
        "t/g.py::q",
        "ConnectionRefusedError",
        &refused(9),
        Some("app/db.py:12"),
    );
    run.quarantine(|id| id == "t/g.py::q");
    // A failure with no crash info (an old worker) is never grouped.
    full(&mut run, "t/h.py::old", "failed");

    let groups = run.failure_groups();
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].count, 3);
    assert_eq!(groups[0].at.as_deref(), Some("app/db.py:12"));
    assert_eq!(groups[0].nodeids, ["t/a.py::x", "t/b.py::y", "t/c.py::z"]);
    assert_eq!(groups[0].message, refused(5432));
    assert_eq!(groups[1].nodeids, ["t/d.py::w", "t/e.py::v"]);

    // report-json carries them, and leaves the key out when there are none.
    let meta = RunMeta {
        exitstatus: 1,
        duration_seconds: 1.0,
        started_at_epoch: 0,
        workers: 2,
        argv: Vec::new(),
        warm: None,
        shard: None,
    };
    let v = run.snapshot_value(&meta);
    assert_eq!(
        v["failure_groups"][0]["exception"],
        "ConnectionRefusedError"
    );
    assert_eq!(v["failure_groups"][0]["count"], 3);
    let mut quiet = Run::default();
    full(&mut quiet, "t/a.py::x", "failed");
    assert!(quiet.snapshot_value(&meta).get("failure_groups").is_none());
}

#[test]
fn report_json_carries_the_warm_template_only_when_one_ran() {
    let mut run = Run::default();
    full(&mut run, "t/a.py::x", "passed");
    let mut meta = RunMeta {
        exitstatus: 0,
        duration_seconds: 1.0,
        started_at_epoch: 0,
        workers: 4,
        argv: Vec::new(),
        warm: None,
        shard: None,
    };
    assert!(run.snapshot_value(&meta)["meta"]
        .get("warm_template")
        .is_none());
    meta.warm = Some(crate::reporting::report::WarmStats {
        modules: 312,
        denied: 4,
        seconds: 1.8349,
    });
    let w = &run.snapshot_value(&meta)["meta"]["warm_template"];
    assert_eq!(w["modules"], 312);
    assert_eq!(w["denied"], 4);
    assert_eq!(w["import_seconds"], 1.83);
}

#[test]
fn failure_group_cause_matches_failure_text() {
    let mut run = Run::default();
    let refused = |r: &mut proto::Report| {
        r.cause = Some(proto::Cause {
            exc: "ConnectionRefusedError".into(),
            message: "[Errno 111] Connection refused".into(),
            at: Some("app/db.py:12".into()),
        });
    };
    for id in ["t/a.py::x", "t/b.py::y"] {
        run.record(None, report(id, "setup", "passed"));
        let mut call = report(id, "call", "failed");
        refused(&mut call);
        run.record(None, call);
    }
    // Its own assertion first, then the shared teardown error: it keeps
    // the assertion as its cause, matching its failure text.
    run.record(None, report("t/c.py::z", "setup", "passed"));
    let mut call = report("t/c.py::z", "call", "failed");
    call.longrepr = Some("assert 1 == 2".into());
    call.cause = Some(proto::Cause {
        exc: "AssertionError".into(),
        message: "assert 1 == 2".into(),
        at: Some("t/c.py:7".into()),
    });
    run.record(None, call);
    let mut teardown = report("t/c.py::z", "teardown", "failed");
    refused(&mut teardown);
    run.record(None, teardown);
    // A first failure without a cause (a crash report) isn't grouped by a
    // later attempt's cause either.
    run.record(None, report("t/d.py::w", "call", "failed"));
    let mut rerun = report("t/d.py::w", "call", "failed");
    refused(&mut rerun);
    run.record(None, rerun);

    let groups = run.failure_groups();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].nodeids, ["t/a.py::x", "t/b.py::y"]);
    assert_eq!(run.failure_text("t/c.py::z"), Some("assert 1 == 2"));
}

#[test]
fn quarantine_demotes_only_matching_failures() {
    let mut run = Run::default();
    full(&mut run, "a.py::known_flake", "failed");
    full(&mut run, "a.py::real_bug", "failed");
    full(&mut run, "a.py::listed_but_green", "passed");
    let demoted = run.quarantine(|id| id == "a.py::known_flake" || id == "a.py::listed_but_green");
    assert_eq!(demoted, vec!["a.py::known_flake"]);
    let counts = run.counts();
    assert_eq!(counts["quarantined"], 1);
    assert_eq!(counts["failed"], 1);
    assert_eq!(counts["passed"], 1); // green listed test stays a pass
    assert!(!run.all_passed()); // the real bug still fails the run
    run.quarantine(|_| true);
    assert!(run.all_passed()); // everything quarantined -> green
    assert!(run.summary_line().contains("2 quarantined"));
    // lastfailed still remembers quarantined failures (--lf must rerun them)
    assert_eq!(run.failed_nodeids().count(), 2);
}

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
fn summary_counts_by_phase() {
    let mut run = Run::default();
    full(&mut run, "a.py::pass1", "passed");
    full(&mut run, "a.py::pass2", "passed");
    full(&mut run, "a.py::fail", "failed");
    full(&mut run, "a.py::skip", "skipped");
    // setup failure counts as error, not failure
    run.record(None, report("a.py::err", "setup", "failed"));
    assert_eq!(run.summary_line(), "1 failed, 2 passed, 1 skipped, 1 error");
    assert!(!run.all_passed());
}

#[test]
fn all_passed_and_lastfailed() {
    let mut run = Run::default();
    full(&mut run, "a.py::ok", "passed");
    assert!(run.all_passed());
    full(&mut run, "a.py::bad", "failed");
    let failed: Vec<&String> = run.failed_nodeids().collect();
    assert_eq!(failed, vec!["a.py::bad"]);
}

#[test]
fn teardown_error_counts_alongside_call_outcome() {
    // pytest counts reports, not tests: a passing (or failing) call plus a
    // teardown error is one passed (failed) AND one error.
    let mut run = Run::default();
    full(&mut run, "a.py::ok", "passed");
    for (id, call) in [("a.py::pass_td", "passed"), ("a.py::fail_td", "failed")] {
        run.record(None, report(id, "setup", "passed"));
        run.record(None, report(id, "call", call));
        run.record(None, report(id, "teardown", "failed"));
    }
    // setup + teardown both erroring is two errors, as in pytest.
    run.record(None, report("a.py::both", "setup", "failed"));
    run.record(None, report("a.py::both", "teardown", "failed"));
    let counts = run.counts();
    assert_eq!(counts["passed"], 2);
    assert_eq!(counts["failed"], 1);
    assert_eq!(counts["errors"], 4);
    assert_eq!(run.summary_line(), "1 failed, 2 passed, 4 errors");
    // One display bucket per test is unchanged: teardown error wins.
    assert_eq!(run.tests()["a.py::pass_td"].outcome(), "errors");
    assert!(!run.green_nodeids().contains("a.py::pass_td"));
}

#[test]
fn xfail_teardown_error_counts_as_xfailed() {
    // pytest's skipping plugin turns an xfail test's teardown exception
    // into an xfailed report, so xfail+td error is 2 xfailed and
    // xpass+td error is 1 xpassed + 1 xfailed.
    let mut run = Run::default();
    for (id, call) in [("a.py::xf", "skipped"), ("a.py::xp", "passed")] {
        run.record(None, report(id, "setup", "passed"));
        let mut c = report(id, "call", call);
        c.wasxfail = true;
        run.record(None, c);
        let mut td = report(id, "teardown", "skipped");
        td.wasxfail = true;
        run.record(None, td);
    }
    assert_eq!(run.summary_line(), "3 xfailed, 1 xpassed");
    assert!(run.all_passed());
}

#[test]
fn quarantined_and_orphan_entries_count_once() {
    let mut run = Run::default();
    run.record(None, report("a.py::q", "call", "failed"));
    run.record(None, report("a.py::q", "teardown", "failed"));
    run.quarantine(|id| id == "a.py::q");
    // Only a passed setup arrived (worker lost the test): still counted.
    run.record(None, report("a.py::lost", "setup", "passed"));
    let counts = run.counts();
    assert_eq!(counts["quarantined"], 1);
    assert_eq!(counts["errors"], 1);
    assert_eq!(counts["failed"], 0);
}

#[test]
fn summary_line_uses_pytest_order_and_wording() {
    let mut run = Run::default();
    full(&mut run, "a.py::ok", "passed");
    full(&mut run, "a.py::bad", "failed");
    full(&mut run, "a.py::bad2", "failed");
    run.record(None, report("a.py::err", "setup", "failed"));
    run.deselected = 3;
    run.collect_error("b.py".into(), "ImportError".into());
    assert_eq!(
        run.summary_line_with(1),
        "2 failed, 1 passed, 3 deselected, 1 warning, 2 errors"
    );
    assert!(run.summary_line_with(2).contains("2 warnings, 2 errors"));
    // Tests --budget left out count as deselected, as pytest would say.
    run.budget_skipped = vec!["c.py::x".into(), "c.py::y".into()];
    assert!(run.summary_line().contains("1 passed, 5 deselected"));
}

#[test]
fn collect_errors_block_all_passed() {
    let mut run = Run::default();
    full(&mut run, "a.py::ok", "passed");
    run.collect_error("b.py".into(), "ImportError".into());
    assert!(!run.all_passed());
    // pytest's summary counts a collection error among its errors.
    assert_eq!(run.summary_line(), "1 passed, 1 error");
    assert_eq!(run.counts()["collect_errors"], 1);
    // Plural from two on, as pytest words it.
    run.collect_error("c.py".into(), "ImportError".into());
    assert_eq!(run.summary_line(), "1 passed, 2 errors");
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
fn summary_shows_deselected_like_pytest() {
    let mut run = Run::default();
    full(&mut run, "a.py::ok", "passed");
    run.deselected = 12;
    assert_eq!(run.summary_line(), "1 passed, 12 deselected");
    // Not an outcome bucket: the report-json counts are unchanged.
    assert!(!run.counts().contains_key("deselected"));
    let none = Run {
        deselected: 2,
        ..Run::default()
    };
    assert_eq!(none.summary_line(), "2 deselected");
}

fn subtest(nodeid: &str, outcome: &str) -> proto::Report {
    proto::Report {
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
        ..report(nodeid, "call", outcome)
    }
}

#[test]
fn failed_unittest_subtest_fails_the_test_and_counts_like_pytest() {
    // unittest subTest: pytest leaves the parent passed and counts the
    // failed subtest on its own ("1 failed, 2 passed").
    let mut run = Run::default();
    run.record(None, report("t.py::T::sub", "setup", "passed"));
    run.record(None, subtest("t.py::T::sub", "passed"));
    run.record(None, subtest("t.py::T::sub", "failed"));
    run.record(None, subtest("t.py::T::sub", "passed"));
    run.record(None, report("t.py::T::sub", "call", "passed"));
    run.record(None, report("t.py::T::sub", "teardown", "passed"));
    full(&mut run, "t.py::ok", "passed");

    let e = &run.tests()["t.py::T::sub"];
    assert_eq!(e.call.as_deref(), Some("failed"));
    assert_eq!(e.subtests_failed, 1);
    assert_eq!(e.longrepr.as_deref(), Some("boom"));
    assert_eq!(e.outcome(), "failed");
    assert!(e.any_phase_failed());
    assert!(!run.all_passed());
    assert_eq!(run.summary_line(), "1 failed, 2 passed");
    assert!(!run.green_nodeids().contains("t.py::T::sub"));
    assert_eq!(run.failed_nodeids().count(), 1);
}

#[test]
fn failed_subtests_fixture_counts_parent_and_subtest() {
    // The `subtests` fixture: pytest fails the parent too ("2 failed").
    let mut run = Run::default();
    run.record(None, subtest("t.py::native", "failed"));
    run.record(None, report("t.py::native", "call", "failed"));
    full(&mut run, "t.py::ok", "passed");
    assert_eq!(run.summary_line(), "2 failed, 1 passed");
}

#[test]
fn passing_subtests_leave_the_test_alone() {
    let mut run = Run::default();
    run.record(None, subtest("t.py::t", "passed"));
    run.record(None, report("t.py::t", "call", "passed"));
    let e = &run.tests()["t.py::t"];
    assert_eq!(e.call.as_deref(), Some("passed"));
    assert_eq!(e.subtests_failed, 0);
    assert_eq!(run.summary_line(), "1 passed");
}

#[test]
fn shown_subtests_join_the_summary_like_pytest_verbose() {
    // At -v pytest counts passed subtests as `subtests passed` and a
    // skipped one as `skipped`; the report-json counts are unchanged.
    let shown = |outcome| proto::Report {
        subtest_shown: true,
        xleak: None,
        ..subtest("t.py::t", outcome)
    };
    let mut run = Run::default();
    run.record(None, shown("passed"));
    run.record(None, shown("passed"));
    run.record(None, shown("skipped"));
    run.record(None, shown("failed"));
    run.record(None, report("t.py::t", "call", "failed"));
    assert_eq!(run.summary_line(), "2 failed, 1 skipped, 2 subtests passed");
    assert_eq!(run.counts()["skipped"], 0);
}

#[test]
fn duration_regression_and_leaks_serialized_only_when_flagged() {
    let meta = RunMeta {
        exitstatus: 1,
        duration_seconds: 0.0,
        started_at_epoch: 0,
        workers: 1,
        argv: vec![],
        warm: None,
        shard: None,
    };
    let leak = |nodeid: &str, scope: Option<&str>, allowed: Option<&str>| Leak {
        nodeid: nodeid.into(),
        scope: scope.map(Into::into),
        threads: 1,
        fds: 2,
        allowed: allowed.map(Into::into),
    };
    let mut run = Run::default();
    for id in ["t.py::slow", "t.py::leaker", "t.py::xleaker", "t.py::plain"] {
        full(&mut run, id, "passed");
    }
    run.mark_duration_regressed("t.py::slow", 0.12, 0.41);
    run.mark_leaks(&[
        leak("t.py::leaker", None, None),
        leak("t.py::xleaker", None, Some("xleak: tqdm")),
        // A fixture leak belongs to no test entry, even one of the same name.
        leak("t.py::plain", Some("module"), None),
    ]);
    let doc = run.snapshot_value(&meta);
    let t = &doc["tests"];
    assert_eq!(
        t["t.py::slow"]["duration_regressed"],
        serde_json::json!({"baseline": 0.12, "new": 0.41})
    );
    assert_eq!(
        t["t.py::leaker"]["leaked"],
        serde_json::json!({"threads": 1, "fds": 2})
    );
    assert_eq!(t["t.py::xleaker"]["leaked"]["allowed"], "xleak: tqdm");
    for absent in ["duration_regressed", "leaked"] {
        assert!(
            t["t.py::plain"].get(absent).is_none(),
            "{absent} on an unflagged test"
        );
    }
}

#[test]
fn subtests_failed_serialized_only_when_nonzero() {
    let meta = RunMeta {
        exitstatus: 1,
        duration_seconds: 0.0,
        started_at_epoch: 0,
        workers: 2,
        argv: vec![],
        warm: None,
        shard: None,
    };
    let mut run = Run::default();
    run.record(None, subtest("t.py::a", "failed"));
    run.record(None, report("t.py::a", "call", "passed"));
    full(&mut run, "t.py::b", "passed");
    let doc = run.snapshot_value(&meta);
    assert_eq!(doc["tests"]["t.py::a"]["subtests_failed"], 1);
    assert_eq!(doc["tests"]["t.py::a"]["call"], "failed");
    assert!(doc["tests"]["t.py::b"].get("subtests_failed").is_none());
    assert_eq!(doc["meta"]["counts"]["failed"], 1);
    assert_eq!(doc["meta"]["counts"]["passed"], 2);
}

#[test]
fn empty_run_summary_reads_no_tests_ran() {
    assert_eq!(Run::default().summary_line(), "no tests ran");
}

#[test]
fn xfail_accounting() {
    let mut run = Run::default();
    run.record(None, report("a.py::xf", "setup", "passed"));
    let mut r = report("a.py::xf", "call", "skipped");
    r.wasxfail = true;
    run.record(None, r);
    run.record(None, report("a.py::xf", "teardown", "passed"));
    assert_eq!(run.summary_line(), "1 xfailed");
    assert!(run.all_passed());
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
fn flaky_marks_entry_and_summary() {
    let mut run = Run::default();
    full(&mut run, "a.py::wobbly", "passed");
    run.mark_flaky("a.py::wobbly".into(), 2);
    assert!(run.tests()["a.py::wobbly"].flaky);
    assert!(run.summary_line().contains("1 flaky"));
}

#[test]
fn flaky_counts_once_not_also_as_passed() {
    let mut run = Run::default();
    full(&mut run, "a.py::wobbly", "passed");
    full(&mut run, "a.py::steady", "passed");
    run.mark_flaky("a.py::wobbly".into(), 1);
    let counts = run.counts();
    assert_eq!(counts["flaky"], 1);
    assert_eq!(counts["passed"], 1);
    assert_eq!(run.summary_line(), "1 passed, 1 flaky");
}

#[test]
fn cpu_serialized_in_snapshot_only_when_measured() {
    let meta = RunMeta {
        exitstatus: 0,
        duration_seconds: 0.0,
        started_at_epoch: 0,
        workers: 1,
        argv: vec![],
        warm: None,
        shard: None,
    };
    // Measured (doctor / stream run): cpu rides the call report and lands in
    // the snapshot entry.
    let mut run = Run::default();
    run.record(None, report("a.py::t", "setup", "passed"));
    let mut call = report("a.py::t", "call", "passed");
    call.cpu = Some(0.01);
    run.record(None, call);
    assert_eq!(run.snapshot_value(&meta)["tests"]["a.py::t"]["cpu"], 0.01);

    // Plain run (cpu None): the key is omitted, so the document stays
    // byte-comparable to the pytest baseline.
    let mut plain = Run::default();
    full(&mut plain, "a.py::t", "passed");
    let doc = plain.snapshot_value(&meta);
    assert!(doc["tests"]["a.py::t"].get("cpu").is_none());
}

#[test]
fn shard_meta_emitted_only_when_present() {
    let run = Run::default();
    let base = RunMeta {
        exitstatus: 0,
        duration_seconds: 0.0,
        started_at_epoch: 0,
        workers: 2,
        argv: vec![],
        warm: None,
        shard: None,
    };
    // Absent on a non-shard run: document shape unchanged.
    assert!(run.snapshot_value(&base)["meta"].get("shard").is_none());
    // Present and correctly shaped under --shard.
    let meta = RunMeta {
        warm: None,
        shard: Some(ShardMeta {
            k: 2,
            n: 4,
            collection_hash: "deadbeef".into(),
            collection_size: 42,
        }),
        ..base
    };
    let s = run.snapshot_value(&meta);
    let s = &s["meta"]["shard"];
    assert_eq!(s["k"], 2);
    assert_eq!(s["n"], 4);
    assert_eq!(s["collection_hash"], "deadbeef");
    assert_eq!(s["collection_size"], 42);
    // No --budget: no list.
    assert!(s.get("budget_skipped").is_none());
    let run = Run {
        budget_skipped: vec!["t.py::slow".into()],
        ..Default::default()
    };
    let s = run.snapshot_value(&meta);
    assert_eq!(
        s["meta"]["shard"]["budget_skipped"],
        serde_json::json!(["t.py::slow"])
    );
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
fn forget_unfinished_drops_only_a_test_with_no_outcome() {
    let mut run = Run::default();
    // pytest.exit() mid-call: setup passed, no call report.
    run.record(None, report("a.py::exits", "setup", "passed"));
    // pytest.exit() in teardown: the call outcome stands.
    run.record(None, report("a.py::exits_late", "setup", "passed"));
    run.record(None, report("a.py::exits_late", "call", "passed"));
    // A failed setup is a real error and stays.
    run.record(None, report("a.py::setup_err", "setup", "failed"));
    for id in [
        "a.py::exits",
        "a.py::exits_late",
        "a.py::setup_err",
        "a.py::absent",
    ] {
        run.forget_unfinished(id);
    }
    assert!(!run.tests().contains_key("a.py::exits"));
    assert!(run.tests().contains_key("a.py::exits_late"));
    assert!(run.tests().contains_key("a.py::setup_err"));
    assert_eq!(run.summary_line(), "1 passed, 1 error");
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

#[test]
fn session_exit_banner_is_pytests() {
    let exit = SessionExit {
        reason: "bye".into(),
        returncode: 2,
    };
    assert_eq!(
        exit.banner(),
        "!!!!!!!!!! _pytest.outcomes.Exit: bye !!!!!!!!!!"
    );
}
