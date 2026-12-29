use super::*;

#[test]
fn escapes_xml_metacharacters() {
    assert_eq!(esc(r#"a<b & "c">"#), "a&lt;b &amp; &quot;c&quot;&gt;");
}

#[test]
fn strips_illegal_control_bytes() {
    // NUL, \x0B, \x1B (ANSI ESC) are illegal in XML 1.0 even as char refs;
    // rendered as pytest's visible #xNN token. \t \n \r pass through.
    assert_eq!(esc("a\x00b\x0Bc\x1Bd"), "a#x00b#x0Bc#x1Bd");
    assert_eq!(esc("a\tb\nc\rd"), "a\tb\nc\rd");
}

#[test]
fn strips_c1_controls_and_noncharacters() {
    // C1 controls (DEL 0x7F, 0x9F) are illegal too; 0x85 (NEL) is legal.
    assert_eq!(esc("a\x7fb\u{9f}c"), "a#x7Fb#x9Fc");
    assert_eq!(esc("a\u{85}b"), "a\u{85}b");
    // Unicode noncharacters are illegal in XML 1.0 and, being > 0xFF, use
    // the 4-hex form — a bare `#x02` here would still be rejected.
    assert_eq!(esc("a\u{fffe}b\u{ffff}c"), "a#xFFFEb#xFFFFc");
    assert_eq!(esc("a\u{fdd0}b"), "a#xFDD0b");
    assert_eq!(esc("a\u{1fffe}b"), "a#x1FFFEb");
    // Legal astral chars (e.g. emoji) are untouched.
    assert_eq!(esc("a\u{1f600}b"), "a\u{1f600}b");
}

fn write_xml(run: &Run, tag: &str) -> String {
    let path = std::env::temp_dir().join(format!("rstest-junit-{tag}-{}.xml", std::process::id()));
    write(&path, run, 1.0).unwrap();
    let xml = std::fs::read_to_string(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    xml
}

#[test]
fn streamed_elements_are_written_verbatim_in_pytest_order_and_shape() {
    let mut run = Run::default();
    run.record(None, rep("b.py::t", "call", "passed", None));
    run.record(None, rep("a.py::t", "call", "failed", None));
    // Arrival order (b before a) is pytest's own order in one session.
    run.junit.record_case(
        "b.py::t".into(),
        vec![r#"<testcase classname="b" name="t" time="0.001" />"#.into()],
    );
    run.junit.record_case(
            "a.py::t".into(),
            vec![r#"<testcase classname="a" name="t" time="0.002"><failure message="assert 1 == 2">E</failure></testcase>"#.into()],
        );
    run.junit.record_suite(
            "mysuite".into(),
            "2026-09-27T12:00:00+03:00".into(),
            "host".into(),
            vec![r#"<property name="k" value="v" />"#.into()],
            vec![r#"<testcase classname="" name="c" time="0.000"><error message="collection failure">x</error></testcase>"#.into()],
        );
    let xml = write_xml(&run, "streamed");
    assert!(
            xml.starts_with(r#"<?xml version="1.0" encoding="utf-8"?><testsuites name="pytest tests"><testsuite name="mysuite" errors="1" failures="1" skipped="0" tests="3" time="1.000" timestamp="2026-09-27T12:00:00+03:00" hostname="host"><properties><property name="k" value="v" /></properties><testcase classname="" name="c""#),
            "{xml}"
        );
    let b = xml.find(r#"classname="b""#).unwrap();
    let a = xml.find(r#"classname="a""#).unwrap();
    assert!(b < a, "arrival order kept: {xml}");
    assert!(xml.ends_with("</testsuite></testsuites>"), "{xml}");
}

#[test]
fn collection_order_wins_over_arrival_in_a_pool() {
    let mut run = Run::default();
    for id in ["b.py::t", "a.py::t"] {
        run.record(None, rep(id, "call", "passed", None));
        let (c, n) = split_nodeid(id);
        run.junit.record_case(
            id.into(),
            vec![format!(
                r#"<testcase classname="{c}" name="{n}" time="0.000" />"#
            )],
        );
    }
    run.junit
        .set_collection_order(&["a.py::t".into(), "b.py::t".into()]);
    let xml = write_xml(&run, "collorder");
    assert!(xml.find(r#"classname="a""#).unwrap() < xml.find(r#"classname="b""#).unwrap());
}

#[test]
fn quarantine_strips_failure_and_flaky_adds_property() {
    let failed = r#"<testcase classname="a" name="q" time="0.1"><properties><property name="user" value="1" /></properties><failure message="m">E</failure></testcase>"#;
    let mut e = TestEntry {
        quarantined: true,
        ..TestEntry::default()
    };
    assert_eq!(
        decorate(failed, &e),
        r#"<testcase classname="a" name="q" time="0.1"><properties><property name="user" value="1" /><property name="quarantined" value="true" /></properties></testcase>"#
    );
    e.quarantined = false;
    e.flaky = true;
    assert_eq!(
        decorate(r#"<testcase classname="a" name="f" time="0.1" />"#, &e),
        r#"<testcase classname="a" name="f" time="0.1"><properties><property name="flaky" value="true" /></properties></testcase>"#
    );
}

#[test]
fn empty_run_is_a_self_closed_suite() {
    let xml = write_xml(&Run::default(), "empty");
    assert!(
        xml.ends_with(r#"tests="0" time="1.000" /></testsuites>"#),
        "{xml}"
    );
}

#[test]
fn counts_only_real_element_starts() {
    assert_eq!(
        count_tag(r#"<failure message="&lt;failure">x</failure>"#, "failure"),
        1
    );
    assert_eq!(count_tag("<errors/><error />", "error"), 1);
}

#[test]
fn nodeid_to_classname() {
    assert_eq!(
        split_nodeid("tests/sub/test_a.py::TestX::test_one[p1]"),
        (
            "tests.sub.test_a.TestX".to_string(),
            "test_one[p1]".to_string()
        )
    );
    assert_eq!(
        split_nodeid("test_a.py::test_plain"),
        ("test_a".to_string(), "test_plain".to_string())
    );
    // Params stay whole even with `::` or `/` inside (pytest partitions at `[`).
    assert_eq!(
        split_nodeid("t.py::test_x[a::b/c]"),
        ("t".to_string(), "test_x[a::b/c]".to_string())
    );
    assert_eq!(split_nodeid("t.py"), (String::new(), "t".to_string()));
}

#[test]
fn renders_counts_and_flaky_property() {
    let mut run = crate::reporting::report::Run::default();
    for (nodeid, outcome) in [("a.py::ok", "passed"), ("a.py::bad", "failed")] {
        run.record(
            None,
            crate::proto::Report {
                start: None,
                stop: None,
                nodeid: nodeid.into(),
                when: "call".into(),
                outcome: outcome.into(),
                duration: 0.01,
                longrepr: (outcome == "failed").then(|| "assert 1 == 2".into()),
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
    }
    run.mark_flaky("a.py::ok".into(), 1);
    let path = std::env::temp_dir().join(format!("rstest-junit-test-{}.xml", std::process::id()));
    write(&path, &run, 1.5).unwrap();
    let xml = std::fs::read_to_string(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    assert!(xml.contains(r#"failures="1""#), "{xml}");
    assert!(xml.contains(r#"tests="2""#), "{xml}");
    assert!(
        xml.contains(r#"<property name="flaky" value="true" />"#),
        "{xml}"
    );
    assert!(xml.contains("assert 1 == 2"), "{xml}");
}

fn rep(nodeid: &str, when: &str, outcome: &str, skip_reason: Option<&str>) -> crate::proto::Report {
    crate::proto::Report {
        start: None,
        stop: None,
        nodeid: nodeid.into(),
        when: when.into(),
        outcome: outcome.into(),
        duration: 0.0,
        longrepr: (outcome == "failed").then(|| "boom".into()),
        wasxfail: false,
        skip_reason: skip_reason.map(Into::into),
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
fn renders_error_skipped_quarantined_and_plain_pass() {
    let mut run = crate::reporting::report::Run::default();
    run.record(None, rep("a.py::plain", "call", "passed", None)); // -> `/>`
    run.record(None, rep("a.py::setup_err", "setup", "failed", None)); // -> <error>
    run.record(None, rep("a.py::skip", "call", "skipped", Some("no mac"))); // -> <skipped>
    run.record(None, rep("a.py::quar", "call", "failed", None)); // will be quarantined
                                                                 // Quarantine the failing test => no <failure>, a property instead.
    run.quarantine(|nodeid| nodeid.contains("quar"));

    let path = std::env::temp_dir().join(format!("rstest-junit-kinds-{}.xml", std::process::id()));
    write(&path, &run, 2.0).unwrap();
    let xml = std::fs::read_to_string(&path).unwrap();
    let _ = std::fs::remove_file(&path);

    assert!(xml.contains(r#"tests="4""#), "{xml}");
    assert!(xml.contains(r#"errors="1""#), "{xml}");
    assert!(xml.contains(r#"skipped="1""#), "{xml}");
    assert!(xml.contains("<error message=\"boom\">"), "{xml}");
    assert!(
        xml.contains(r#"<skipped type="pytest.skip" message="no mac" />"#),
        "{xml}"
    );
    assert!(
        xml.contains(r#"<property name="quarantined" value="true" />"#),
        "{xml}"
    );
    // The plain pass is a self-closed testcase with no child element.
    assert!(xml.contains(r#"name="plain" time="0.000" />"#), "{xml}");
    // Quarantined failure must NOT surface as a <failure> (gate stays green).
    assert!(!xml.contains("<failure"), "{xml}");
}

#[test]
fn xfailed_routes_to_skipped_via_shared_outcome() {
    // outcome()=="xfailed" (call skipped + wasxfail) must render as
    // <skipped>, like pytest — proving junit rides the shared bucket, not a
    // private re-derivation that would drop the xfail into a plain pass.
    let mut run = crate::reporting::report::Run::default();
    run.record(None, rep("a.py::xf", "setup", "passed", None));
    let mut r = rep("a.py::xf", "call", "skipped", Some("expected fail"));
    r.wasxfail = true;
    run.record(None, r);
    run.record(None, rep("a.py::xf", "teardown", "passed", None));

    let path = std::env::temp_dir().join(format!("rstest-junit-xfail-{}.xml", std::process::id()));
    write(&path, &run, 1.0).unwrap();
    let xml = std::fs::read_to_string(&path).unwrap();
    let _ = std::fs::remove_file(&path);

    assert!(xml.contains(r#"skipped="1""#), "{xml}");
    assert!(
        xml.contains(r#"<skipped type="pytest.xfail" message="expected fail" />"#),
        "{xml}"
    );
}
