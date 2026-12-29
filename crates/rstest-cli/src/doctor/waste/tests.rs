use super::super::analyze;
use super::super::tests::testutil::record_test;
use super::*;

/// Line -> nodeids that covered it (test fixture shorthand).
type LineSpec<'a> = (u32, &'a [&'a str]);
/// (file path, lines) for one file in a test index.
type FileSpec<'a> = (&'a str, &'a [LineSpec<'a>]);

/// Build a coverage index from `file -> [(line, [nodeids])]` (hash unused
/// by the waste analysis, so a fixed placeholder is fine).
fn cov(files: &[FileSpec]) -> CoverageIndex {
    use crate::select::CoverageFile;
    let mut idx = CoverageIndex {
        shared_lines: Default::default(),
        schema: 1,
        files: HashMap::new(),
    };
    for (path, lines) in files {
        let mut lm = HashMap::new();
        for (ln, ids) in *lines {
            lm.insert(*ln, ids.iter().map(|s| s.to_string()).collect());
        }
        idx.files.insert(
            (*path).to_string(),
            CoverageFile {
                module: None,
                hash: "H".into(),
                lines: lm,
            },
        );
    }
    idx
}

/// The fixtures' only test file is `t.py`; everything else is product code.
fn test_py(file: &str) -> bool {
    file == "t.py"
}

fn durs<'a>(pairs: &[(&'a str, f64)]) -> HashMap<&'a str, f64> {
    pairs.iter().map(|(id, d)| (*id, *d)).collect()
}

#[test]
fn zero_unique_slow_test_is_flagged_as_waste() {
    // test_dup covers only lines test_keep also covers (mod.py:1-2), so it
    // adds no unique coverage. test_keep owns a unique line (mod.py:3).
    let idx = cov(&[(
        "mod.py",
        &[
            (1, &["t.py::test_dup", "t.py::test_keep"]),
            (2, &["t.py::test_dup", "t.py::test_keep"]),
            (3, &["t.py::test_keep"]),
        ],
    )]);
    let d = durs(&[("t.py::test_dup", 5.0), ("t.py::test_keep", 5.0)]);
    let cw = coverage_waste(&d, &idx, WASTE_MIN_SECONDS, test_py).expect("a waste candidate");
    assert_eq!(cw.redundant_tests, 1);
    assert_eq!(cw.tests.len(), 1);
    assert_eq!(cw.tests[0].nodeid, "t.py::test_dup");
    assert_eq!(cw.tests[0].covered_lines, 2);
    // Its two lines are shared with exactly one other test (test_keep).
    assert_eq!(cw.tests[0].also_covered_by, 1);
    assert!((cw.wasted_seconds - 5.0).abs() < 1e-6);
}

#[test]
fn a_fast_redundant_test_is_below_the_floor() {
    // Fully redundant, but too fast to be worth deleting for time.
    let idx = cov(&[("mod.py", &[(1, &["t.py::test_dup", "t.py::test_keep"])])]);
    let d = durs(&[("t.py::test_dup", 0.1), ("t.py::test_keep", 0.1)]);
    assert!(coverage_waste(&d, &idx, WASTE_MIN_SECONDS, test_py).is_none());
}

#[test]
fn a_test_with_any_unique_line_is_not_waste() {
    // test_a shares line 1 but owns line 2 - not redundant despite being slow.
    let idx = cov(&[(
        "mod.py",
        &[
            (1, &["t.py::test_a", "t.py::test_b"]),
            (2, &["t.py::test_a"]),
        ],
    )]);
    let d = durs(&[("t.py::test_a", 9.0), ("t.py::test_b", 9.0)]);
    let cw = coverage_waste(&d, &idx, WASTE_MIN_SECONDS, test_py).expect("test_b is redundant");
    let ids: Vec<&str> = cw.tests.iter().map(|t| t.nodeid.as_str()).collect();
    assert_eq!(ids, vec!["t.py::test_b"], "only the fully-shared test");
}

#[test]
fn a_tests_own_file_lines_dont_count_as_unique_coverage() {
    // Under `--cov=.` the index also records each test's own body (a line
    // only that test runs). If those counted, no test would ever look
    // redundant. Here both tests cover the same product line (mod.py:1) and
    // each also "covers" its own test-file body line - which must be ignored,
    // so test_dup still reads as pure product-redundant.
    let idx = cov(&[
        ("mod.py", &[(1, &["t.py::test_dup", "t.py::test_keep"])]),
        // The test file itself, each test's own line (self-only coverage):
        (
            "t.py",
            &[(1, &["t.py::test_dup"]), (2, &["t.py::test_keep"])],
        ),
    ]);
    let d = durs(&[("t.py::test_dup", 5.0), ("t.py::test_keep", 5.0)]);
    let cw = coverage_waste(&d, &idx, WASTE_MIN_SECONDS, test_py)
        .expect("still redundant on product code");
    let ids: Vec<&str> = cw.tests.iter().map(|t| t.nodeid.as_str()).collect();
    // mod.py:1 is shared, so one of the pair is product-redundant (the tie
    // breaks on nodeid); the other must stay to keep the line covered.
    assert_eq!(ids, vec!["t.py::test_dup"]);
    // covered_lines counts PRODUCT lines only (1), not the test-file body.
    let dup = cw
        .tests
        .iter()
        .find(|t| t.nodeid == "t.py::test_dup")
        .unwrap();
    assert_eq!(dup.covered_lines, 1);
}

#[test]
fn identical_coverers_yield_one_candidate_not_both() {
    // test_a and test_b cover exactly the same lines. Each is individually
    // redundant, but deleting BOTH drops mod.py:1-2, so only the slower one
    // (test_a) is a candidate and only its time is reclaimable.
    let idx = cov(&[(
        "mod.py",
        &[
            (1, &["t.py::test_a", "t.py::test_b"]),
            (2, &["t.py::test_a", "t.py::test_b"]),
        ],
    )]);
    let d = durs(&[("t.py::test_a", 7.0), ("t.py::test_b", 3.0)]);
    let cw = coverage_waste(&d, &idx, WASTE_MIN_SECONDS, test_py).expect("one is redundant");
    let ids: Vec<&str> = cw.tests.iter().map(|t| t.nodeid.as_str()).collect();
    assert_eq!(ids, vec!["t.py::test_a"]);
    assert_eq!(cw.redundant_tests, 1);
    assert!((cw.wasted_seconds - 7.0).abs() < 1e-6);
}

#[test]
fn a_nodeid_absent_from_the_run_is_not_a_coverer() {
    // The index says test_gone also covers mod.py:1, but it was deleted
    // since the coverage run (no duration). test_slow is now the sole
    // coverer of that line, so it is not waste.
    let idx = cov(&[("mod.py", &[(1, &["t.py::test_slow", "t.py::test_gone"])])]);
    let d = durs(&[("t.py::test_slow", 9.0)]);
    assert!(coverage_waste(&d, &idx, WASTE_MIN_SECONDS, test_py).is_none());
}

#[test]
fn a_doctest_module_is_product_code_not_a_test_file() {
    // Under --doctest-modules, pkg/mod.py hosts a doctest nodeid. It is
    // still product code: test_slow's only unique line lives there, so it
    // is not waste (a "some nodeid lives here" rule would skip the file and
    // flag test_slow as fully shared).
    let idx = cov(&[
        (
            "pkg/mod.py",
            &[
                (1, &["t.py::test_slow", "pkg/mod.py::pkg.mod.f"]),
                (7, &["t.py::test_slow"]),
            ],
        ),
        (
            "pkg/other.py",
            &[(1, &["t.py::test_slow", "t.py::test_keep"])],
        ),
    ]);
    let d = durs(&[
        ("t.py::test_slow", 9.0),
        ("t.py::test_keep", 5.0),
        ("pkg/mod.py::pkg.mod.f", 0.1),
    ]);
    let cw = coverage_waste(&d, &idx, WASTE_MIN_SECONDS, test_py);
    let ids: Vec<String> = cw
        .map(|c| c.tests.into_iter().map(|t| t.nodeid).collect())
        .unwrap_or_default();
    assert!(!ids.contains(&"t.py::test_slow".to_string()), "{ids:?}");
}

#[test]
fn a_skipped_test_is_not_a_coverer() {
    // The index says test_skip also covers mod.py:1, but this run it skipped
    // (a call-phase pytest.skip still has a duration). test_slow is the only
    // test that really covered the line, so it is not waste.
    let mut run = Run::default();
    record_test(&mut run, "tests/test_a.py::test_slow", 0, 9.0);
    for when in ["setup", "call", "teardown"] {
        run.record(
            Some(0),
            crate::proto::Report {
                start: None,
                stop: None,
                nodeid: "tests/test_a.py::test_skip".into(),
                when: when.into(),
                outcome: if when == "call" { "skipped" } else { "passed" }.into(),
                duration: if when == "call" { 9.0 } else { 0.0 },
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
            },
        );
    }
    let idx = cov(&[(
        "mod.py",
        &[(
            1,
            &["tests/test_a.py::test_slow", "tests/test_a.py::test_skip"],
        )],
    )]);
    let project = ProjectConfig::default();
    let report = analyze(&run, &[], 9.0, 0.0, false, 1, Some((&idx, &project)));
    assert!(report.coverage_waste.is_none());
    // Control: with both passing, one of the pair IS waste.
    let mut both = Run::default();
    record_test(&mut both, "tests/test_a.py::test_slow", 0, 9.0);
    record_test(&mut both, "tests/test_a.py::test_skip", 0, 9.0);
    assert!(
        analyze(&both, &[], 9.0, 0.0, false, 1, Some((&idx, &project)))
            .coverage_waste
            .is_some()
    );
}

#[test]
fn no_coverage_index_yields_no_section() {
    // analyze without an index never produces a waste section.
    let mut run = Run::default();
    record_test(&mut run, "t.py::a", 0, 5.0);
    assert!(analyze(&run, &[], 5.0, 0.0, false, 1, None)
        .coverage_waste
        .is_none());
}
