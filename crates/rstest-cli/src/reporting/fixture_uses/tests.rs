use super::*;

fn report(nodeid: &str) -> crate::proto::Report {
    crate::proto::Report {
        start: None,
        stop: None,
        nodeid: nodeid.into(),
        when: "call".into(),
        outcome: "passed".into(),
        duration: 0.1,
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
    }
}

/// A run whose workers sent each `(nodeid, fixtures)` setup report.
fn run(uses: &[(&str, &[&str])]) -> Run {
    let mut run = Run::default();
    for (id, fx) in uses {
        let mut r = report(id);
        r.when = "setup".into();
        r.fixtures = Some(fx.iter().map(|s| s.to_string()).collect());
        run.record(None, r);
    }
    run
}

#[test]
fn merges_runs_and_drops_tests_whose_file_is_gone() {
    let dir = std::env::temp_dir().join(format!("rstest-fixture-uses-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(FILE);
    let all = |_: &str| true;
    record_in(
        &path,
        &run(&[("t.py::a", &["db", "tmp_path"]), ("u.py::b", &["db"])]),
        all,
    );
    let got = load_from(&path);
    assert_eq!(got["t.py::a"], vec!["db", "tmp_path"]);
    assert_eq!(got["u.py::b"], vec!["db"]);
    // t.py::a ran again with no fixtures: its entry goes; u.py::b, not
    // run, keeps its own; then u.py is deleted.
    record_in(&path, &run(&[("t.py::a", &[])]), all);
    let got = load_from(&path);
    assert!(!got.contains_key("t.py::a"));
    assert_eq!(got["u.py::b"], vec!["db"]);
    record_in(&path, &run(&[("t.py::a", &[])]), |f| f != "u.py");
    assert!(load_from(&path).is_empty());
}

#[test]
fn a_test_whose_worker_crashed_keeps_its_fixtures() {
    let dir = std::env::temp_dir().join(format!("rstest-fixture-crash-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(FILE);
    let all = |_: &str| true;
    record_in(&path, &run(&[("t.py::a", &["db"])]), all);
    // Next run: the worker dies in t.py::a, and t.py::b runs fine.
    let mut next = run(&[("t.py::b", &["db"])]);
    let crash = crate::scheduling::orchestrator::fabricate_crash_report(
        "t.py::a".into(),
        None,
        0,
        &anyhow::anyhow!("boom"),
    );
    next.record(Some(0), crash);
    next.record(
        None,
        crate::scheduling::orchestrator::fabricate_lost_report("t.py::a".into(), "no worker"),
    );
    record_in(&path, &next, all);
    let got = load_from(&path);
    assert_eq!(got["t.py::a"], vec!["db"]);
    assert_eq!(got["t.py::b"], vec!["db"]);
}
