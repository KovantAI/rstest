use std::collections::HashSet;

use super::{is_changed, session_args, without_coverage, Tally, Verdict};
use crate::reporting::report::ReportDoc;
use crate::reporting::sink::Sink;

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[test]
fn a_nodeid_matches_its_function_or_a_new_class_around_it() {
    let defs: HashSet<String> = ["test_a", "TestC.test_m", "TestNew"]
        .map(String::from)
        .into();
    for id in [
        "t/test_x.py::test_a",
        "t/test_x.py::test_a[1-::-x]",
        "t/test_x.py::TestC::test_m[a[0]]",
        "t/test_x.py::TestNew::test_inherited",
    ] {
        assert!(is_changed(id, &defs), "{id}");
    }
    for id in [
        "t/test_x.py::test_ab",
        "t/test_x.py::TestC::test_a",
        "t/test_x.py::TestC::test_other[test_a]",
        "t/test_x.py",
    ] {
        assert!(!is_changed(id, &defs), "{id}");
    }
}

#[test]
fn coverage_options_are_dropped_with_their_values() {
    let args = strings(&[
        "--cov",
        "src",
        "-q",
        "--cov",
        "--cov-report",
        "xml",
        "--cov-fail-under=90",
        "--cov=a",
        "--cov-branch",
        "-k",
        "cov",
    ]);
    assert_eq!(without_coverage(&args), ["-q", "-k", "cov"]);
}

#[test]
fn a_round_drops_the_selection_and_pins_the_root() {
    let root = std::env::temp_dir().join(format!("rstest-stress-args-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let root = root.canonicalize().unwrap();
    std::fs::write(root.join("pytest.ini"), "[pytest]\n").unwrap();
    std::fs::write(root.join("test_x.py"), "").unwrap();
    let file = root.join("test_x.py").display().to_string();
    let args = strings(&["-x", "-m", "fast", &file, &format!("{file}::test_a")]);
    let rootdir = format!("--rootdir={}", root.display());
    let ini = root.join("pytest.ini").display().to_string();

    let got = session_args(&args, &args, &root);
    assert_eq!(
        got,
        ["-x", "-m", "fast", "--maxfail=0", &rootdir, "-c", &ini]
    );

    // --cov from addopts is switched off; an explicit config file is kept.
    let args = strings(&["-c", "other.ini"]);
    let got = session_args(&args, &strings(&["--cov", "-c", "other.ini"]), &root);
    assert_eq!(
        got,
        ["-c", "other.ini", "--no-cov", "--maxfail=0", &rootdir]
    );
    let _ = std::fs::remove_dir_all(&root);
}

fn doc(tests: serde_json::Value) -> ReportDoc {
    ReportDoc::parse(serde_json::json!({ "tests": tests }).to_string().as_bytes()).unwrap()
}

#[test]
fn the_tally_counts_failures_and_tests_that_went_missing() {
    let ids = strings(&["t.py::a", "t.py::b", "t.py::c", "t.py::d"]);
    let mut tally = Tally::default();
    let green = serde_json::json!({"call": "passed"});
    let all_green = serde_json::json!({
        "t.py::a": green, "t.py::b": green, "t.py::c": {"setup": "skipped"}, "t.py::d": green
    });
    assert!(!tally.add(1, &ids, &doc(all_green)));
    // b is gone (its worker died), d is on the quarantine list, and a test
    // nobody asked about does not count.
    let red = serde_json::json!({
        "t.py::a": {"call": "failed", "longrepr": "E  boom"},
        "t.py::c": green,
        "t.py::d": {"call": "failed", "quarantined": true},
        "t.py::z": {"call": "failed"}
    });
    assert!(tally.add(2, &ids, &doc(red)));
    tally.replay = Some("abc".into());

    let (mut sink, cap) = Sink::captured();
    assert!(matches!(tally.report(4, 5, &mut sink), Verdict::Failed));
    let err = cap.err();
    assert!(err.contains("after 2 of 5 rounds"), "{err}");
    assert!(
        err.contains("t.py::a  failed 1/2, first in round 2 (--shuffle=2)\n    E  boom"),
        "{err}"
    );
    assert!(
        err.contains("t.py::b  failed 1/2, first in round 2 (--shuffle=2)\n    did not run"),
        "{err}"
    );
    assert!(
        !err.contains("t.py::d") && !err.contains("t.py::z"),
        "{err}"
    );
    assert!(err.contains("rstest replay abc"), "{err}");
}

#[test]
fn an_all_green_tally_passes() {
    let ids = strings(&["t.py::a"]);
    let mut tally = Tally::default();
    tally.add(
        1,
        &ids,
        &doc(serde_json::json!({"t.py::a": {"call": "passed"}})),
    );
    let (mut sink, cap) = Sink::captured();
    assert!(matches!(tally.report(1, 1, &mut sink), Verdict::Passed));
    assert_eq!(cap.err(), "rstest: --stress-new: 1 test passed 1 round\n");
}

#[test]
fn no_finished_round_fails_but_a_partial_green_one_passes() {
    let (mut sink, cap) = Sink::captured();
    let mut tally = Tally::default();
    assert!(matches!(tally.report(1, 5, &mut sink), Verdict::Failed));
    assert!(cap.err().contains("after 0 of 5 rounds"), "{}", cap.err());

    let green = doc(serde_json::json!({"t.py::a": {"call": "passed"}}));
    tally.add(1, &strings(&["t.py::a"]), &green);
    assert!(matches!(tally.report(1, 5, &mut sink), Verdict::Passed));
}
