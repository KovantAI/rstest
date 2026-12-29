use std::collections::HashMap;

use super::*;
use crate::proto;
use crate::reporting::flakes::FlakeStats;

fn report(nodeid: &str, when: &str, outcome: &str) -> proto::Report {
    proto::Report {
        start: None,
        stop: None,
        nodeid: nodeid.into(),
        when: when.into(),
        outcome: outcome.into(),
        duration: 0.5,
        longrepr: (outcome == "failed").then(|| "boom traceback".into()),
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

fn full(run: &mut Run, nodeid: &str, outcome: &str) {
    run.record(None, report(nodeid, "setup", "passed"));
    run.record(None, report(nodeid, "call", outcome));
    run.record(None, report(nodeid, "teardown", "passed"));
}

// ---- print_flaky ----

#[test]
fn print_flaky_empty_writes_nothing() {
    let run = Run::default();
    let (mut sink, cap) = Sink::captured();
    run.print_flaky(&mut sink, &HashMap::new(), FailureWrap::Plain);
    assert!(cap.out().is_empty(), "no flaky tests -> no section");
}

#[test]
fn print_flaky_plain_lists_each_with_rerun_count() {
    let mut run = Run::default();
    run.flaky = vec![("a.py::one".into(), 1), ("a.py::two".into(), 3)];
    let (mut sink, cap) = Sink::captured();
    run.print_flaky(&mut sink, &HashMap::new(), FailureWrap::Plain);
    let out = cap.out();
    assert!(out.contains("flaky tests (passed after rerun)"));
    // Singular vs plural "rerun(s)".
    assert!(out.contains("a.py::one  (1 rerun)"), "singular:\n{out}");
    assert!(out.contains("a.py::two  (3 reruns)"), "plural:\n{out}");
    // Plain wrap emits no GitLab section markers.
    assert!(!out.contains("section_start"), "plain has no folds:\n{out}");
}

#[test]
fn print_flaky_appends_history_when_present() {
    let mut run = Run::default();
    run.flaky = vec![("a.py::one".into(), 1)];
    let mut history = HashMap::new();
    history.insert(
        "a.py::one".to_string(),
        FlakeStats {
            flaky: 4,
            failed: 2,
            last_epoch: 0,
            last_failed_epoch: 0,
        },
    );
    let (mut sink, cap) = Sink::captured();
    run.print_flaky(&mut sink, &history, FailureWrap::Plain);
    let out = cap.out();
    assert!(
        out.contains("flaked 4x before, failed 2x"),
        "history summary should ride the line:\n{out}"
    );
}

#[test]
fn print_flaky_gitlab_wraps_in_a_collapsed_section() {
    let mut run = Run::default();
    run.flaky = vec![("a.py::one".into(), 1)];
    let (mut sink, cap) = Sink::captured();
    run.print_flaky(&mut sink, &HashMap::new(), FailureWrap::GitlabSection);
    let out = cap.out();
    assert!(
        out.contains("section_start"),
        "gitlab opens a section:\n{out}"
    );
    assert!(out.contains("section_end"), "gitlab closes it:\n{out}");
}

// ---- print_quarantined ----

#[test]
fn print_quarantined_empty_writes_nothing() {
    let mut run = Run::default();
    full(&mut run, "a.py::ok", "passed");
    let (mut sink, cap) = Sink::captured();
    run.print_quarantined(&mut sink, &HashMap::new());
    assert!(cap.out().is_empty(), "no quarantined -> no section");
}

#[test]
fn print_quarantined_shows_traceback_and_history() {
    let mut run = Run::default();
    full(&mut run, "a.py::flake", "failed");
    run.quarantine(|id| id == "a.py::flake");
    let mut history = HashMap::new();
    history.insert(
        "a.py::flake".to_string(),
        FlakeStats {
            flaky: 1,
            failed: 5,
            last_epoch: 0,
            last_failed_epoch: 0,
        },
    );
    let (mut sink, cap) = Sink::captured();
    run.print_quarantined(&mut sink, &history);
    let out = cap.out();
    assert!(out.contains("quarantined failures"), "header:\n{out}");
    assert!(
        out.contains("QUARANTINED a.py::flake"),
        "per-test title:\n{out}"
    );
    assert!(
        out.contains("flaked 1x, failed 5x before"),
        "history:\n{out}"
    );
    assert!(
        out.contains("boom traceback"),
        "still prints the repr:\n{out}"
    );
}

// ---- print_durations ----

#[test]
fn print_durations_untracked_writes_nothing() {
    let mut run = Run::default();
    full(&mut run, "a.py::ok", "passed"); // durations not tracked
    let (mut sink, cap) = Sink::captured();
    run.print_durations(0, 0.0, false, &mut sink);
    assert!(cap.out().is_empty(), "no tracking -> no durations block");
}

#[test]
fn print_durations_sorts_truncates_and_counts_hidden() {
    let mut run = Run::default();
    run.track_phase_durations = true;
    // Two tests; each records setup/call/teardown at 0.5s.
    full(&mut run, "a.py::one", "passed");
    full(&mut run, "a.py::two", "passed");
    // Slowest-2, with a min above 0.5 so everything shown is hidden instead.
    let (mut sink, cap) = Sink::captured();
    run.print_durations(2, 1.0, false, &mut sink);
    let out = cap.out();
    assert!(out.contains("slowest 2 durations"), "n>0 header:\n{out}");
    assert!(
        out.contains("durations < 1s hidden"),
        "sub-min rows report a hidden count:\n{out}"
    );
}

#[test]
fn print_durations_vv_shows_all_and_n_zero_header() {
    let mut run = Run::default();
    run.track_phase_durations = true;
    full(&mut run, "a.py::one", "passed");
    let (mut sink, cap) = Sink::captured();
    // n==0 -> "slowest durations"; vv -> nothing hidden even below min.
    run.print_durations(0, 100.0, true, &mut sink);
    let out = cap.out();
    assert!(out.contains("slowest durations ="), "n==0 header:\n{out}");
    assert!(!out.contains("hidden"), "vv shows everything:\n{out}");
    assert!(out.contains("0.50s"), "prints the row:\n{out}");
}

#[test]
fn print_failure_groups_lists_each_cause_once() {
    let mut run = Run::default();
    for i in 0..7 {
        let mut r = report(&format!("t.py::test_{i}"), "call", "failed");
        r.cause = Some(proto::Cause {
            exc: "ConnectionRefusedError".into(),
            message: "[Errno 111] Connection refused".into(),
            at: Some("app/db.py:12".into()),
        });
        run.record(None, r);
    }
    run.record(None, report("t.py::alone", "call", "failed"));
    let (mut sink, cap) = Sink::captured();
    run.print_failure_groups(&mut sink);
    let out = cap.out();
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines[1], "=========== failures by cause ===========");
    assert_eq!(
        lines[2],
        "7 tests: ConnectionRefusedError: [Errno 111] Connection refused"
    );
    assert_eq!(lines[3], "  at app/db.py:12");
    assert_eq!(lines[4], "    t.py::test_0");
    assert_eq!(lines[9], "    ... and 2 more");
    assert_eq!(lines.len(), 10, "{out}");
    // No shared cause: nothing at all.
    let mut run = Run::default();
    run.record(None, report("t.py::alone", "call", "failed"));
    let (mut sink, cap) = Sink::captured();
    run.print_failure_groups(&mut sink);
    assert_eq!(cap.out(), "");
}

// ---- print_failures ----

#[test]
fn print_failures_plain_prints_repr_and_sections() {
    let mut run = Run::default();
    let mut r = report("a.py::bad", "call", "failed");
    r.sections = vec![("Captured stdout".into(), "hello\n".into())];
    run.record(None, report("a.py::bad", "setup", "passed"));
    run.record(None, r);
    let (mut sink, cap) = Sink::captured();
    run.print_failures(&mut sink, FailureWrap::Plain);
    let out = cap.out();
    assert!(out.contains("--- FAILED a.py::bad ---"), "header:\n{out}");
    assert!(out.contains("boom traceback"), "repr body:\n{out}");
    assert!(out.contains("Captured stdout"), "section header:\n{out}");
    assert!(out.contains("hello"), "section body:\n{out}");
}

#[test]
fn print_failures_header_names_a_failed_subtest_as_pytest_does() {
    // pytest's SubtestReport.head_line: `test_sub (i=1)`, then the parent.
    let mut run = Run::default();
    run.record(Some(0), report("t.py::test_sub", "setup", "passed"));
    let mut sub = report("t.py::test_sub", "call", "failed");
    sub.subtest = true;
    sub.subtest_desc = Some("(i=1)".into());
    run.record(Some(0), sub);
    run.record(Some(0), report("t.py::test_sub", "call", "failed"));
    let (mut sink, cap) = Sink::captured();
    run.print_failures(&mut sink, FailureWrap::Plain);
    let out = cap.out();
    assert!(
        out.contains("--- FAILED [gw0] t.py::test_sub (i=1) ---"),
        "subtest header:\n{out}"
    );
    assert!(
        out.contains("--- FAILED [gw0] t.py::test_sub ---"),
        "parent header:\n{out}"
    );
}

#[test]
fn print_failures_gitlab_folds_each_failure() {
    let mut run = Run::default();
    full(&mut run, "a.py::bad", "failed");
    let (mut sink, cap) = Sink::captured();
    run.print_failures(&mut sink, FailureWrap::GitlabSection);
    let out = cap.out();
    assert!(out.contains("section_start"), "opens a fold:\n{out}");
    assert!(out.contains("section_end"), "closes it:\n{out}");
}

#[test]
fn print_failures_buildkite_uses_group_header() {
    let mut run = Run::default();
    full(&mut run, "a.py::bad", "failed");
    let (mut sink, cap) = Sink::captured();
    run.print_failures(&mut sink, FailureWrap::BuildkiteGroup);
    let out = cap.out();
    assert!(out.contains("+++ "), "buildkite groups with +++:\n{out}");
}

#[test]
fn print_failures_skips_quarantined_and_shows_collect_errors() {
    let mut run = Run::default();
    full(&mut run, "a.py::flake", "failed");
    full(&mut run, "a.py::real", "failed");
    run.quarantine(|id| id == "a.py::flake");
    run.collect_error("c.py".into(), "ImportError: boom".into());
    let (mut sink, cap) = Sink::captured();
    run.print_failures(&mut sink, FailureWrap::Plain);
    let out = cap.out();
    assert!(out.contains("a.py::real"), "real bug shown:\n{out}");
    assert!(
        !out.contains("FAILED a.py::flake"),
        "quarantined prints elsewhere, not here:\n{out}"
    );
    assert!(out.contains("c.py"), "collect error shown:\n{out}");
    assert!(out.contains("ImportError"), "collect repr shown:\n{out}");
}

#[test]
fn print_session_errors_shows_only_escaped_session_errors() {
    // pytest's own reporter already showed module collect errors; only a
    // session-level escape needs rstest to print it.
    let mut run = Run::default();
    run.collect_error("c.py".into(), "ImportError: boom".into());
    run.collect_error(
        "<session: PytestWarning>".into(),
        "PytestWarning: at unconfigure".into(),
    );
    let (mut sink, cap) = Sink::captured();
    run.print_session_errors(&mut sink);
    let out = cap.out();
    assert!(out.contains("ERROR <session: PytestWarning>"), "{out}");
    assert!(out.contains("at unconfigure"), "{out}");
    assert!(!out.contains("ImportError"), "{out}");
}

#[test]
fn print_failures_tb_no_prints_nothing() {
    let mut run = Run::default();
    full(&mut run, "a.py::bad", "failed");
    run.collect_error("c.py".into(), "ImportError: boom".into());
    let (mut sink, cap) = Sink::captured();
    sink.set_tb_style(TbStyle::No);
    run.print_failures(&mut sink, FailureWrap::Plain);
    assert!(cap.out().is_empty(), "--tb=no: {}", cap.out());
}

#[test]
fn print_failures_tb_line_is_headerless_with_crash_line_last() {
    let mut run = Run::default();
    let mut r = report("a.py::bad", "call", "failed");
    r.longrepr = Some("E   AssertionError: no\n/abs/a.py:3: AssertionError: no".into());
    r.sections = vec![("Captured stdout call".into(), "hello\n".into())];
    run.record(None, report("a.py::bad", "setup", "passed"));
    run.record(None, r);
    // A setup error keeps pytest's headed ERRORS form.
    run.record(None, report("a.py::err", "setup", "failed"));
    let (mut sink, cap) = Sink::captured();
    sink.set_tb_style(TbStyle::Line);
    run.print_failures(&mut sink, FailureWrap::Plain);
    let out = cap.out();
    assert!(!out.contains("FAILED a.py::bad"), "no header:\n{out}");
    let e = out.find("E   AssertionError").unwrap();
    let captured = out.find("hello").unwrap();
    let crash = out.find("/abs/a.py:3: AssertionError: no").unwrap();
    assert!(e < captured && captured < crash, "pytest's order:\n{out}");
    assert!(
        out.contains("--- ERROR at setup of a.py::err ---"),
        "error keeps header:\n{out}"
    );
}

#[test]
fn print_failures_heads_errors_by_phase_like_pytest() {
    let mut run = Run::default();
    run.record(Some(0), report("a.py::t", "setup", "passed"));
    run.record(Some(0), report("a.py::t", "call", "failed"));
    run.record(Some(0), report("a.py::t", "teardown", "failed"));
    run.record(Some(1), report("a.py::s", "setup", "failed"));
    run.collect_error("c.py".into(), "ImportError: boom".into());
    run.collect_error("<worker gw1>".into(), "crashed".into());
    let (mut sink, cap) = Sink::captured();
    run.print_failures(&mut sink, FailureWrap::Plain);
    let out = cap.out();
    assert!(out.contains("--- FAILED [gw0] a.py::t ---"), "{out}");
    assert!(
        out.contains("--- ERROR at teardown of [gw0] a.py::t ---"),
        "{out}"
    );
    assert!(
        out.contains("--- ERROR at setup of [gw1] a.py::s ---"),
        "{out}"
    );
    assert!(out.contains("--- ERROR collecting c.py ---"), "{out}");
    assert!(out.contains("--- ERROR <worker gw1> ---"), "{out}");
    let (mut sink, cap) = Sink::captured();
    run.print_failures(&mut sink, FailureWrap::BuildkiteGroup);
    assert!(
        cap.out().contains("+++ ERROR at teardown of [gw0] a.py::t"),
        "{}",
        cap.out()
    );
}

#[test]
fn print_failures_tb_line_keeps_the_teardown_error_header_after_a_call_failure() {
    // The call failed AND teardown errored: only the call report carries
    // the `--tb=line` crash line, so the teardown error stays headed.
    let mut run = Run::default();
    let mut call = report("a.py::t", "call", "failed");
    call.longrepr = Some("E   assert 1 == 2\n/abs/a.py:3: assert 1 == 2".into());
    let mut td = report("a.py::t", "teardown", "failed");
    td.longrepr = Some("E   RuntimeError: teardown boom".into());
    run.record(None, report("a.py::t", "setup", "passed"));
    run.record(None, call);
    run.record(None, td);
    let (mut sink, cap) = Sink::captured();
    sink.set_tb_style(TbStyle::Line);
    run.print_failures(&mut sink, FailureWrap::Plain);
    let out = cap.out();
    assert!(!out.contains("FAILED a.py::t"), "{out}");
    assert!(
        out.contains("--- ERROR at teardown of a.py::t ---\nE   RuntimeError"),
        "{out}"
    );
}

// ---- print_short_summary ----

/// A report carrying the short-summary fields.
fn rep(nodeid: &str, when: &str, outcome: &str, crash: Option<&str>) -> proto::Report {
    let mut r = report(nodeid, when, outcome);
    r.crash = crash.map(Into::into);
    r
}

/// The `-rA` suite from R23: pass + teardown error, fail + teardown
/// error, setup error, pass, skip, xfail, xpass.
fn r23_run() -> Run {
    let mut run = Run::default();
    let lineno = |mut r: proto::Report, l: u64| {
        r.lineno = Some(l);
        r
    };
    // Recorded out of file order, as two workers would.
    run.record(
        Some(1),
        lineno(
            rep(
                "t.py::setup_err",
                "setup",
                "failed",
                Some("ValueError: setup boom"),
            ),
            17,
        ),
    );
    run.record(
        Some(0),
        lineno(rep("t.py::pass_td", "setup", "passed", None), 11),
    );
    run.record(Some(0), rep("t.py::pass_td", "call", "passed", None));
    run.record(
        Some(0),
        rep(
            "t.py::pass_td",
            "teardown",
            "failed",
            Some("RuntimeError: teardown boom"),
        ),
    );
    run.record(
        Some(0),
        lineno(rep("t.py::fail_td", "setup", "passed", None), 14),
    );
    run.record(
        Some(0),
        rep("t.py::fail_td", "call", "failed", Some("assert 1 == 2")),
    );
    run.record(
        Some(0),
        rep(
            "t.py::fail_td",
            "teardown",
            "failed",
            Some("RuntimeError: teardown boom"),
        ),
    );
    run.record(Some(1), lineno(report("t.py::ok", "setup", "passed"), 20));
    run.record(Some(1), report("t.py::ok", "call", "passed"));
    let mut skip = lineno(rep("t.py::skip", "setup", "skipped", None), 23);
    skip.skip_reason = Some("Skipped: nope".into());
    skip.skip_location = Some(("t.py".into(), Some(24)));
    run.record(Some(1), skip);
    for (id, outcome, reason) in [
        ("t.py::xf", "skipped", "known"),
        ("t.py::xp", "passed", "lucky"),
    ] {
        run.record(Some(1), report(id, "setup", "passed"));
        let mut call = report(id, "call", outcome);
        call.wasxfail = true;
        call.xfail_reason = Some(reason.into());
        run.record(Some(1), call);
    }
    run
}

fn summary(run: &Run, chars: &str, width: Option<usize>) -> String {
    let (mut sink, cap) = Sink::captured();
    run.print_short_summary(&mut sink, chars, width);
    cap.out()
}

#[test]
fn short_summary_default_lists_failures_then_errors_in_file_order() {
    let out = summary(&r23_run(), "fE", None);
    assert_eq!(
        out,
        "\n=========== short test summary info ===========\n\
             FAILED t.py::fail_td - assert 1 == 2\n\
             ERROR t.py::pass_td - RuntimeError: teardown boom\n\
             ERROR t.py::fail_td - RuntimeError: teardown boom\n\
             ERROR t.py::setup_err - ValueError: setup boom\n"
    );
}

#[test]
fn short_summary_names_a_failed_subtest_as_pytest_does() {
    let mut run = Run::default();
    run.record(Some(0), report("t.py::test_sub", "setup", "passed"));
    let mut sub = report("t.py::test_sub", "call", "failed");
    sub.subtest = true;
    sub.subtest_desc = Some("(i=1)".into());
    sub.crash = Some("assert 1 != 1".into());
    run.record(Some(0), sub);
    let mut parent = report("t.py::test_sub", "call", "failed");
    parent.crash = Some("contains 1 failed subtest".into());
    run.record(Some(0), parent);
    let out = summary(&run, "fE", None);
    assert!(
        out.contains(
            "SUBFAILED(i=1) t.py::test_sub - assert 1 != 1\n\
                 FAILED t.py::test_sub - contains 1 failed subtest\n"
        ),
        "{out}"
    );
}

#[test]
fn short_summary_all_chars_match_pytest_ra() {
    let out = summary(
        &r23_run(),
        &crate::reporting::report::report_chars(["-rA"]),
        None,
    );
    let lines: Vec<&str> = out.lines().skip(2).collect();
    assert_eq!(
        lines,
        [
            "PASSED t.py::pass_td",
            "PASSED t.py::ok",
            "SKIPPED [1] t.py:24: nope",
            "XFAIL t.py::xf - known",
            "XPASS t.py::xp - lucky",
            "ERROR t.py::pass_td - RuntimeError: teardown boom",
            "ERROR t.py::fail_td - RuntimeError: teardown boom",
            "ERROR t.py::setup_err - ValueError: setup boom",
            "FAILED t.py::fail_td - assert 1 == 2",
        ],
        "{out}"
    );
}

#[test]
fn short_summary_folds_skips_and_skips_quarantined_cached_and_empty() {
    let mut run = Run::default();
    for id in ["a.py::one", "a.py::two"] {
        let mut r = report(id, "setup", "skipped");
        r.skip_reason = Some("Skipped: slow".into());
        r.skip_location = Some(("a.py".into(), None));
        run.record(None, r);
    }
    full(&mut run, "a.py::flake", "failed");
    run.quarantine(|id| id == "a.py::flake");
    run.record_cached("a.py::cached".into());
    run.collect_error("c.py".into(), "ImportError: boom".into());
    let out = summary(&run, "sfEp", None);
    assert_eq!(
        out.lines().skip(2).collect::<Vec<_>>(),
        ["SKIPPED [2] a.py: slow", "ERROR c.py"],
        "{out}"
    );
    assert_eq!(
        summary(&Run::default(), "fE", None),
        "",
        "nothing to list, no header"
    );
    assert_eq!(summary(&r23_run(), "", None), "", "-rN prints nothing");
}

#[test]
fn short_summary_trims_messages_to_the_terminal_like_pytest() {
    let mut run = Run::default();
    run.record(
        None,
        rep(
            "t.py::a",
            "setup",
            "failed",
            Some("RuntimeError: teardown boom\nmore"),
        ),
    );
    // Without a crash message the first text line of the failure stands in.
    let mut crashed = report("t.py::b", "call", "failed");
    crashed.longrepr = Some("\nworker crashed\ndetails".into());
    run.record(None, crashed);
    // pytest's `_format_trimmed`: 36 columns leave 23 after the nodeid,
    // so 17 chars of the message, then the ellipsis.
    let out = summary(&run, "fE", Some(36));
    assert!(
        out.contains("ERROR t.py::a - RuntimeError: tea...\n"),
        "{out}"
    );
    assert!(out.contains("FAILED t.py::b - worker crashed\n"), "{out}");
    // Not even the ellipsis fits: no message at all.
    assert!(summary(&run, "E", Some(18)).contains("ERROR t.py::a\n"));
    // Untrimmed (CI, -vv): the whole message, every line.
    assert!(summary(&run, "E", None).contains("teardown boom\nmore"));
}

#[test]
fn short_summary_trims_wide_messages_by_columns_like_pytest() {
    let mut run = Run::default();
    run.record(
        None,
        rep(
            "t.py::w",
            "call",
            "failed",
            Some(&"日本語のメッセージ".repeat(3)),
        ),
    );
    // 40 columns leave 26 after `FAILED t.py::w`: ` - `, 20 columns
    // (10 wide chars), the ellipsis. Counting chars overran by 20.
    let out = summary(&run, "f", Some(40));
    assert!(
        out.contains("FAILED t.py::w - 日本語のメッセージ日...\n"),
        "{out}"
    );
}

#[test]
fn wcswidth_counts_columns_like_pytest() {
    assert_eq!(wcswidth("abc"), Some(3));
    assert_eq!(wcswidth("日本"), Some(4));
    assert_eq!(wcswidth("🎉"), Some(2));
    assert_eq!(wcswidth("e\u{301}"), Some(1), "combining mark is zero-wide");
    assert_eq!(wcswidth("a\u{200b}"), Some(1), "zero-width space");
    // A control char (an ANSI escape too) has no width: pytest's -1.
    assert_eq!(wcswidth("\x1b[1mt\x1b[0m"), None);
    // ... so a message holding one is never trimmed.
    assert_eq!(trim_message("a\tb", 6).as_deref(), Some("a\tb"));
}

#[test]
fn node_markup_bolds_the_test_part_like_pytest() {
    let on = crate::reporting::color::Palette::detect(&["--color=yes".into()]);
    assert_eq!(
        node_markup(on, "t.py::C::t[a::b]"),
        "t.py::\x1b[1mC::t[a::b]\x1b[0m"
    );
    assert_eq!(node_markup(on, "t.py"), "t.py", "a path alone stays plain");
    let off = crate::reporting::color::Palette::default();
    assert_eq!(node_markup(off, "t.py::t"), "t.py::t");
}
