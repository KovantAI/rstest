use super::{
    quarantine_set, quarantined_exit, read_quarantine, unmatched_entries,
    warn_quarantine_passthrough,
};
use crate::reporting::sink::Sink;

fn write_quarantine(suffix: &str, body: &str) -> std::path::PathBuf {
    // Unique per-test name (pid + suffix) so parallel tests never collide.
    let path = std::env::temp_dir().join(format!(
        "rstest-quarantine-test-{}-{suffix}.txt",
        std::process::id()
    ));
    std::fs::write(&path, body).unwrap();
    path
}

fn quarantine_matcher(path: &std::path::Path, sink: &mut Sink) -> anyhow::Result<regex::RegexSet> {
    let none = crate::reporting::history::History::default();
    quarantine_set(Some(path), 0, 5, &mut none.into(), sink).map(|s| s.unwrap().all)
}

/// History where `id` has outcomes `outcomes`, one run each.
fn history_of(tests: &[(&str, &[&str])]) -> crate::reporting::history::History {
    use crate::reporting::history::{outcome_code, Entry, History, RunMeta};
    let mut h = History::default();
    let runs = tests.iter().map(|(_, o)| o.len()).max().unwrap_or(0);
    for seq in 0..runs as u64 {
        h.runs.push(RunMeta {
            seq,
            id: format!("r{seq}"),
            epoch: 0,
            // One clean commit: pass->fail flips only count within one.
            commit: Some("c".into()),
            env: String::new(),
            fixtures: Vec::new(),
            cost: None,
        });
    }
    for (id, outcomes) in tests {
        h.tests.insert(
            id.to_string(),
            outcomes
                .iter()
                .enumerate()
                .map(|(i, o)| Entry {
                    run: i as u64,
                    outcome: outcome_code(o).unwrap(),
                    call: None,
                    setup: 0.0,
                })
                .collect(),
        );
    }
    h
}

#[test]
fn quarantine_set_unions_file_with_auto_flippers() {
    let flap: &[&str] = &["passed", "failed", "passed", "failed", "passed", "failed"];
    let broke: &[&str] = &["passed", "failed", "failed", "failed"];
    // `[1]` would be a regex class if the nodeid were not escaped.
    let h = history_of(&[("a.py::flap[1]", flap), ("a.py::broke", broke)]);
    let path = write_quarantine("auto", "b.py::*\n");

    let (mut sink, cap) = Sink::captured();
    let set = quarantine_set(Some(&path), 3, 100, &mut h.clone().into(), &mut sink)
        .unwrap()
        .unwrap()
        .all;
    assert!(set.is_match("a.py::flap[1]"));
    assert!(!set.is_match("a.py::flap1"));
    assert!(!set.is_match("a.py::broke")); // steady regression still fails
    assert!(set.is_match("b.py::test_x")); // file patterns kept
    let err = cap.err();
    assert!(err.contains("--auto-quarantine: 1 test(s)"), "{err}");
    assert!(err.contains("a.py::flap[1]"), "{err}");

    // Auto alone, below threshold or off: nothing to match, no banner.
    for auto in [4, 0] {
        let (mut sink, cap) = Sink::captured();
        assert!(
            quarantine_set(None, auto, 100, &mut h.clone().into(), &mut sink)
                .unwrap()
                .is_none()
        );
        assert_eq!(cap.err(), "");
    }
    // Off: the history file is never read (a large suite's costs a few
    // hundred milliseconds per run).
    let mut unread = crate::reporting::history::RunHistory::default();
    assert!(
        quarantine_set(None, 0, 100, &mut unread, &mut Sink::captured().0)
            .unwrap()
            .is_none()
    );
    assert!(!unread.is_loaded());
    std::fs::remove_file(&path).ok();
}

#[test]
fn auto_quarantine_cap_counts_this_runs_failures() {
    use crate::proto::Report;
    use crate::reporting::report::Run;
    let rep = |nodeid: &str, when: &str, outcome: &str| Report {
        start: None,
        stop: None,
        nodeid: nodeid.into(),
        when: when.into(),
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
    };
    let flap: &[&str] = &["passed", "failed", "passed", "failed", "passed", "failed"];
    let h = history_of(&[("t.py::f1", flap), ("t.py::f2", flap), ("t.py::f3", flap)]);
    let path = write_quarantine("capfile", "t.py::f1\n");
    let q = quarantine_set(
        Some(&path),
        3,
        5,
        &mut h.clone().into(),
        &mut Sink::captured().0,
    )
    .unwrap()
    .unwrap();
    let run_of = |failing: &[&str], passing: usize| {
        let mut run = Run::default();
        for id in failing {
            run.record(None, rep(id, "call", "failed"));
        }
        for i in 0..passing {
            run.record(None, rep(&format!("t.py::ok{i}"), "call", "passed"));
        }
        run
    };

    // 40 tests, 5% cap = 2: f2 + f3 failing is at the cap -> all demoted.
    // f1 is in the file and never counts toward the cap.
    let run = run_of(&["t.py::f1", "t.py::f2", "t.py::f3"], 37);
    let (mut sink, cap) = Sink::captured();
    let (m, auto) = q.demotion_matcher(&run, &mut sink);
    assert!(auto && m.is_match("t.py::f2") && m.is_match("t.py::f3"));
    assert_eq!(cap.err(), "");

    // Same failures in a 20-test run: cap = 1, over it -> none of the auto
    // set is demoted, the file's test still is.
    let run = run_of(&["t.py::f1", "t.py::f2", "t.py::f3"], 17);
    let (mut sink, cap) = Sink::captured();
    let (m, auto) = q.demotion_matcher(&run, &mut sink);
    assert!(!auto && m.is_match("t.py::f1"));
    assert!(!m.is_match("t.py::f2") && !m.is_match("t.py::f3"));
    let err = cap.err();
    assert!(
        err.contains("2 auto-quarantined test(s) failed, over the cap of 1 (5% of 20"),
        "{err}"
    );

    // Passing auto-set tests don't count: a tiny run with one failure is
    // under the floor of one test.
    let run = run_of(&["t.py::f2"], 1);
    assert!(q
        .demotion_matcher(&run, &mut Sink::captured().0)
        .0
        .is_match("t.py::f2"));
    std::fs::remove_file(&path).ok();
}

/// `-x` cut the run short: the in-run count held the auto failures against
/// a cap from the collected total, so the post-run demotion must use that
/// same total, not the handful of tests that got to report.
#[test]
fn auto_quarantine_cap_uses_the_in_run_total_after_an_early_stop() {
    use crate::proto::Report;
    use crate::reporting::report::Run;
    let rep = |nodeid: String, outcome: &str| Report {
        start: None,
        stop: None,
        nodeid,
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
        cause: None,
    };
    let flap: &[&str] = &["passed", "failed", "passed", "failed", "passed", "failed"];
    let ids = ["t.py::f1", "t.py::f2", "t.py::f3", "t.py::f4"];
    let h = history_of(&ids.map(|id| (id, flap)));
    let q = quarantine_set(None, 3, 5, &mut h.clone().into(), &mut Sink::captured().0)
        .unwrap()
        .unwrap();
    // 1000 collected, stopped after 41 reported: in-run cap 50, not 3.
    let mut run = Run::default();
    for id in ids {
        run.record(None, rep(id.into(), "failed"));
    }
    for i in 0..37 {
        run.record(None, rep(format!("t.py::ok{i}"), "passed"));
    }
    run.cap_total = Some(1000);
    let (mut sink, cap) = Sink::captured();
    let (m, _) = q.demotion_matcher(&run, &mut sink);
    assert!(ids.iter().all(|id| m.is_match(id)));
    assert_eq!(cap.err(), "");
}

#[test]
fn quarantine_matcher_handles_exact_globs_comments_blanks() {
    let path = write_quarantine(
        "mixed",
        "# a comment\n\ntest_foo.py::test_a\ntest_bar.py::*\n",
    );
    let set = quarantine_matcher(&path, &mut Sink::captured().0).unwrap();
    assert_eq!(set.len(), 2); // comment + blank line skipped
    assert!(set.is_match("test_foo.py::test_a")); // exact
    assert!(!set.is_match("test_foo.py::test_ab")); // anchored: no substring match
    assert!(set.is_match("test_bar.py::test_z")); // glob
    assert!(!set.is_match("other.py::test_a"));
    std::fs::remove_file(&path).ok();
}

#[test]
fn quarantine_matcher_strips_trailing_comments() {
    let path = write_quarantine(
        "trailing",
        "test_foo.py::test_a  # JIRA-1\ntest_bar.py::*\t# flaky on CI\ntest_p.py::test_b[#1]\n",
    );
    let set = quarantine_matcher(&path, &mut Sink::captured().0).unwrap();
    assert_eq!(set.len(), 3);
    assert!(set.is_match("test_foo.py::test_a"));
    assert!(set.is_match("test_bar.py::test_z"));
    assert!(set.is_match("test_p.py::test_b[#1]")); // glued `#` is not a comment
    std::fs::remove_file(&path).ok();
}

#[test]
fn quarantine_matcher_empty_when_only_comments() {
    let path = write_quarantine("empty", "# nothing here\n\n");
    let set = quarantine_matcher(&path, &mut Sink::captured().0).unwrap();
    assert_eq!(set.len(), 0);
    assert!(!set.is_match("test_foo.py::test_a"));
    std::fs::remove_file(&path).ok();
}

#[test]
fn quarantine_matcher_errors_on_missing_file() {
    let path = std::env::temp_dir().join("rstest-quarantine-does-not-exist-xyz.txt");
    assert!(quarantine_matcher(&path, &mut Sink::captured().0).is_err());
}

#[test]
fn quarantined_exit_never_passes_kept_failures() {
    // Session said 0 but the auto set went over its cap, so its failures
    // survived the demotion: red.
    assert_eq!(quarantined_exit(0, false, false, false, true), 1);
    assert_eq!(quarantined_exit(0, true, false, false, true), 1);
    // Under the cap, a 0 over a kept failure is the session's own call
    // (pytest.exit(returncode=0), a plugin): kept, as with no quarantine.
    assert_eq!(quarantined_exit(0, false, false, false, false), 0);
    assert_eq!(quarantined_exit(0, true, false, false, false), 0);
    // Every failure demoted: green, unless -x / --maxfail stopped it.
    assert_eq!(quarantined_exit(1, true, true, false, false), 0);
    assert_eq!(quarantined_exit(1, true, true, true, false), 1);
    // Nothing demoted, or a severe code: untouched.
    assert_eq!(quarantined_exit(1, false, false, false, false), 1);
    assert_eq!(quarantined_exit(2, true, true, false, false), 2);
    assert_eq!(quarantined_exit(0, false, true, false, false), 0);
}

#[test]
fn warn_quarantine_passthrough_writes_the_note() {
    let mut buf = Vec::new();
    warn_quarantine_passthrough(&mut buf);
    assert!(String::from_utf8(buf)
        .unwrap()
        .contains("--quarantine has no effect in passthrough mode"));
}

#[test]
fn until_applies_through_its_day_then_expires() {
    let path = write_quarantine(
        "until",
        "a.py::t1 until=2027-01-31  # JIRA-1\na.py::t2\na.py::t3[wait until=5]\n",
    );
    let day = crate::time::epoch_day(2027, 1, 31);
    let (mut sink, cap) = Sink::captured();
    let e = read_quarantine(&path, day, &mut sink).unwrap();
    // A param id's own `until=` is part of the nodeid.
    assert_eq!(e.active, ["a.py::t1", "a.py::t2", "a.py::t3[wait until=5]"]);
    assert!(e.expired.is_empty());
    assert_eq!(cap.err(), "");

    let (mut sink, cap) = Sink::captured();
    let e = read_quarantine(&path, day + 1, &mut sink).unwrap();
    assert_eq!(e.active, ["a.py::t2", "a.py::t3[wait until=5]"]);
    assert_eq!(e.expired, ["a.py::t1"]);
    let err = cap.err();
    assert!(err.contains("1 expired entry"), "{err}");
    assert!(err.contains("a.py::t1 until=2027-01-31"), "{err}");
    std::fs::remove_file(&path).ok();
}

#[test]
fn until_rejects_anything_but_a_real_date() {
    for bad in [
        "",
        "soon",
        "2027-02-30",
        "2027-1-5",
        "2027-01-31T10:00:00",
        "10:00:00",
    ] {
        let path = write_quarantine("baddate", &format!("# c\na.py::t until={bad}\n"));
        let err = quarantine_matcher(&path, &mut Sink::captured().0)
            .expect_err(bad)
            .to_string();
        assert!(err.contains(".txt:2: invalid date"), "{bad}: {err}");
        std::fs::remove_file(&path).ok();
    }
}

/// The auto set is on by default: without this an expired entry for a
/// flapping test would stay quarantined through the history.
#[test]
fn expired_entry_is_not_auto_quarantined() {
    let flap: &[&str] = &["passed", "failed", "passed", "failed", "passed", "failed"];
    let h = history_of(&[("a.py::t1", flap), ("a.py::t2", flap)]);
    let path = write_quarantine("expauto", "a.py::t1 until=2001-01-01\n");
    let (mut sink, cap) = Sink::captured();
    let q = quarantine_set(Some(&path), 3, 100, &mut h.into(), &mut sink)
        .unwrap()
        .unwrap();
    assert!(!q.all.is_match("a.py::t1"));
    assert!(q.all.is_match("a.py::t2"));
    assert!(!cap.err().contains("lists no patterns"), "{}", cap.err());
    std::fs::remove_file(&path).ok();
}

#[test]
fn unmatched_entries_lists_only_entries_without_a_test() {
    let path = write_quarantine("unmatched", "a.py::gone\na.py::t*\nb.py::*\n");
    let none = crate::reporting::history::History::default();
    let q = quarantine_set(Some(&path), 0, 5, &mut none.into(), &mut Sink::captured().0)
        .unwrap()
        .unwrap();
    let ids = ["a.py::t1".to_string(), "a.py::t2".to_string()];
    assert_eq!(unmatched_entries(&q, ids.iter()), ["a.py::gone", "b.py::*"]);
    std::fs::remove_file(&path).ok();
}
