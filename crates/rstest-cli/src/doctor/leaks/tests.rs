use super::*;

fn teardown_with_leak(run: &mut Run, nodeid: &str, threads: Option<i64>, fds: Option<i64>) {
    leak_after_call(run, nodeid, "passed", None, threads, fds);
}

/// A test whose call ended `call` (xfail-marked when `xfail` is set) and
/// whose teardown reported the given deltas.
fn leak_after_call(
    run: &mut Run,
    nodeid: &str,
    call: &str,
    xfail: Option<&str>,
    threads: Option<i64>,
    fds: Option<i64>,
) {
    record_leak(run, nodeid, call, xfail, None, threads, fds);
}

/// [`leak_after_call`] with the worker's `@pytest.mark.xleak` verdict on the
/// teardown report.
fn record_leak(
    run: &mut Run,
    nodeid: &str,
    call: &str,
    xfail: Option<&str>,
    xleak: Option<&str>,
    threads: Option<i64>,
    fds: Option<i64>,
) {
    let rep = |when: &str, td: Option<i64>, fd: Option<i64>| crate::proto::Report {
        start: None,
        stop: None,
        nodeid: nodeid.into(),
        when: when.into(),
        outcome: if when == "call" { call } else { "passed" }.into(),
        duration: 0.1,
        longrepr: None,
        wasxfail: when == "call" && xfail.is_some(),
        skip_reason: None,
        cpu: None,
        wide_setup: None,
        wide_teardown: None,
        thread_delta: td,
        fd_delta: fd,
        sections: Vec::new(),
        lineno: None,
        subtest: false,
        crash: None,
        cause: None,
        xfail_reason: xfail
            .filter(|r| when == "call" && !r.is_empty())
            .map(Into::into),
        skip_location: None,
        network: Vec::new(),
        inputs: None,
        fixtures: None,
        marker_timeout: None,
        no_rerun: false,
        subtest_desc: None,
        subtest_shown: false,
        xleak: xleak.filter(|_| when == "teardown").map(Into::into),
    };
    run.record(None, rep("setup", None, None));
    run.record(None, rep("call", None, None));
    run.record(None, rep("teardown", threads, fds));
}

#[test]
fn detect_leaks_flags_positive_deltas_worst_first() {
    let mut run = Run::default();
    teardown_with_leak(&mut run, "t.py::clean", None, None);
    teardown_with_leak(&mut run, "t.py::released", Some(0), Some(0)); // opened+closed
    teardown_with_leak(&mut run, "t.py::one_fd", None, Some(1));
    teardown_with_leak(&mut run, "t.py::big", Some(3), Some(2)); // worst
    teardown_with_leak(&mut run, "t.py::negative", Some(-1), None); // freed, not a leak

    let leaks = detect_leaks(&run);
    let ids: Vec<&str> = leaks.iter().map(|l| l.nodeid.as_str()).collect();
    assert_eq!(
        ids,
        vec!["t.py::big", "t.py::one_fd"],
        "only real leaks, worst first"
    );
    assert_eq!((leaks[0].threads, leaks[0].fds), (3, 2));
}

#[test]
fn detect_leaks_expects_an_xfailed_tests_leak_but_not_an_xpassed_ones() {
    // An xfailed test usually raised before its cleanup: its leak is
    // expected (not gated by --fail-on-leak). An xpassed test ran to the end,
    // so its leak is real.
    let mut run = Run::default();
    leak_after_call(
        &mut run,
        "t.py::xfail",
        "skipped",
        Some("bug 12"),
        Some(1),
        None,
    );
    leak_after_call(
        &mut run,
        "t.py::bare_xfail",
        "skipped",
        Some(""),
        None,
        Some(1),
    );
    leak_after_call(
        &mut run,
        "t.py::xpass",
        "passed",
        Some("bug 12"),
        Some(1),
        None,
    );
    teardown_with_leak(&mut run, "t.py::plain", None, Some(1));

    let leaks = detect_leaks(&run);
    let allowed = |id: &str| {
        leaks
            .iter()
            .find(|l| l.nodeid == id)
            .unwrap()
            .allowed
            .as_deref()
    };
    assert_eq!(allowed("t.py::xfail"), Some("xfail: bug 12"));
    assert_eq!(allowed("t.py::bare_xfail"), Some("xfail"));
    assert_eq!(allowed("t.py::xpass"), None);
    assert_eq!(allowed("t.py::plain"), None);
    let labels: Vec<String> = leaks.iter().map(Leak::label).collect();
    assert!(
        labels.contains(&"t.py::xfail  (xleaked, xfail: bug 12)".to_string()),
        "{labels:?}"
    );
    let json = serde_json::to_value(&leaks).unwrap();
    let by_id = |id: &str| {
        json.as_array()
            .unwrap()
            .iter()
            .find(|l| l["nodeid"] == id)
            .unwrap()
            .clone()
    };
    assert_eq!(by_id("t.py::xfail")["allowed"], "xfail: bug 12");
    assert!(
        by_id("t.py::plain").get("allowed").is_none(),
        "absent when unexpected"
    );
}

#[test]
fn detect_leaks_expects_an_xleak_covered_leak_and_finds_stale_markers() {
    // The worker sends the xleak reason only when the marker covers the leak
    // (its caps checked there); a marked test with no delta is stale.
    let mut run = Run::default();
    record_leak(
        &mut run,
        "t.py::tqdm",
        "passed",
        None,
        Some("tqdm"),
        Some(1),
        None,
    );
    record_leak(
        &mut run,
        "t.py::bare",
        "passed",
        None,
        Some(""),
        None,
        Some(2),
    );
    record_leak(
        &mut run,
        "t.py::stale",
        "passed",
        None,
        Some("old"),
        Some(0),
        Some(0),
    );
    teardown_with_leak(&mut run, "t.py::plain", Some(1), None);
    // xfail wins over xleak: the reason names why the test raised.
    record_leak(
        &mut run,
        "t.py::both",
        "skipped",
        Some("bug"),
        Some("tqdm"),
        Some(1),
        None,
    );

    let leaks = detect_leaks(&run);
    let allowed = |id: &str| {
        leaks
            .iter()
            .find(|l| l.nodeid == id)
            .unwrap()
            .allowed
            .clone()
    };
    assert_eq!(allowed("t.py::tqdm").as_deref(), Some("xleak: tqdm"));
    assert_eq!(allowed("t.py::bare").as_deref(), Some("xleak"));
    assert_eq!(allowed("t.py::plain"), None);
    assert_eq!(allowed("t.py::both").as_deref(), Some("xfail: bug"));
    assert!(
        leaks.iter().all(|l| l.nodeid != "t.py::stale"),
        "no delta, no leak"
    );
    assert_eq!(stale_xleaks(&run), ["t.py::stale"]);
}

#[test]
fn xleak_patterns_expect_matching_test_and_fixture_leaks() {
    let mut run = Run::default();
    teardown_with_leak(&mut run, "tests/red_team/test_a.py::t", Some(1), None);
    teardown_with_leak(&mut run, "tests/unit/test_b.py::t", Some(1), None);
    // An xfail reason is kept: the pattern does not overwrite it.
    leak_after_call(
        &mut run,
        "tests/red_team/test_c.py::t",
        "skipped",
        Some("bug"),
        Some(1),
        None,
    );
    run.add_fixture_leaks(vec![crate::proto::FixtureLeak {
        fixture: "tests/red_team::pool".into(),
        scope: "module".into(),
        threads: 1,
        fds: 0,
        instances: 2,
    }]);
    let mut leaks = detect_leaks(&run);
    apply_xleak_patterns(&mut leaks, &["tests/red_team*".into(), "nomatch".into()]);
    let allowed = |id: &str| {
        leaks
            .iter()
            .find(|l| l.nodeid == id)
            .unwrap()
            .allowed
            .clone()
    };
    assert_eq!(
        allowed("tests/red_team/test_a.py::t").as_deref(),
        Some("xleak pattern: tests/red_team*")
    );
    assert_eq!(
        allowed("tests/red_team::pool").as_deref(),
        Some("xleak pattern: tests/red_team*")
    );
    assert_eq!(allowed("tests/unit/test_b.py::t"), None);
    assert_eq!(
        allowed("tests/red_team/test_c.py::t").as_deref(),
        Some("xfail: bug")
    );
}

#[test]
fn detect_leaks_includes_fixture_leaks_summed_over_workers() {
    // R16: a wide fixture that leaked past its scope end is a leak too,
    // labelled as a fixture; workers' reports of it add up.
    let mut run = Run::default();
    teardown_with_leak(&mut run, "t.py::one_fd", None, Some(1));
    let leak = |threads, fds| crate::proto::FixtureLeak {
        fixture: "tests::server".into(),
        scope: "module".into(),
        threads,
        fds,
        instances: 2,
    };
    run.add_fixture_leaks(vec![leak(2, 0)]); // worker 0
    run.add_fixture_leaks(vec![leak(1, 1)]); // worker 1

    let leaks = detect_leaks(&run);
    let labels: Vec<String> = leaks.iter().map(Leak::label).collect();
    assert_eq!(labels, ["[module fixture] tests::server", "t.py::one_fd"]);
    assert_eq!((leaks[0].threads, leaks[0].fds), (3, 1));
    let json = serde_json::to_value(&leaks).unwrap();
    assert_eq!(json[0]["scope"], "module");
    assert!(json[1].get("scope").is_none(), "absent for a test");
}
