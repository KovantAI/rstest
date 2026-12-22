use super::{
    collect_errors, commits_per_day, compute_parity, dead_master_warnings, fmt_secs,
    not_comparable, red_note, rstest_leg, workers_clause,
};
use crate::migrate::{Outcomes, Phase, Rec};

#[test]
fn not_comparable_on_a_collection_error_names_it() {
    let ok = outcomes(&[("a", Phase::Pass)]);
    let r = not_comparable("pytest", &ok, &["test_bad.py".into()], 2).unwrap();
    assert!(r.contains("1 collection error (test_bad.py)"), "{r}");
    // Even with no tests recorded, the collection error is the reason.
    let r = not_comparable("rstest", &Outcomes::new(), &["x.py".into()], 2).unwrap();
    assert!(r.starts_with("rstest hit 1 collection error"), "{r}");
    let many: Vec<String> = (0..5).map(|i| format!("t{i}.py")).collect();
    let r = not_comparable("pytest", &ok, &many, 2).unwrap();
    assert!(
        r.contains("5 collection errors (t0.py, t1.py, t2.py, +2 more)"),
        "{r}"
    );
}

#[test]
fn not_comparable_on_zero_tests_and_fine_otherwise() {
    let r = not_comparable("pytest", &Outcomes::new(), &[], 5).unwrap();
    assert!(r.contains("ran no tests") && r.contains("exit 5"), "{r}");
    let ok = outcomes(&[("a", Phase::Fail)]);
    assert_eq!(not_comparable("pytest", &ok, &[], 1), None);
}

#[test]
fn exit_codes_doc_lists_the_not_comparable_exit() {
    // Regression: exit-codes.md's `try` row gave `2` only for "couldn't
    // run pytest, refused to dispatch, or an error", missing the most
    // common `2`: nothing to compare (a collection error or no tests).
    let (mut sink, cap) = crate::reporting::sink::Sink::captured();
    let code = super::report_not_comparable(&mut sink, "pytest ran no tests (exit 5)");
    assert!(cap.out().contains("could not compare"), "{}", cap.out());
    let doc = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/reference/exit-codes.md"),
    )
    .unwrap();
    let row = doc
        .lines()
        .find(|l| l.starts_with("| [`try`]"))
        .expect("exit-codes.md has a `try` row");
    // The row's text for this code: from `N` to the next backticked code.
    let marker = format!("`{code}`");
    let tail = &row[row.find(&marker).expect("try row lists the code") + marker.len()..];
    let next = regex::Regex::new(r"`\d+`").unwrap();
    let cell = next.find(tail).map_or(tail, |m| &tail[..m.start()]);
    for words in ["nothing to compare", "collection error", "no tests"] {
        assert!(
            cell.contains(words),
            "try row, `{code}`: {cell:?} lacks {words:?}"
        );
    }
}

#[test]
fn collect_errors_reads_the_top_level_list() {
    let doc = serde_json::json!({"collect_errors": ["a.py", "b.py"], "tests": {}});
    assert_eq!(collect_errors(&doc), vec!["a.py", "b.py"]);
    assert!(collect_errors(&serde_json::json!({"tests": {}})).is_empty());
}

#[test]
fn rstest_leg_turns_on_the_dead_master_scan() {
    let cmd = rstest_leg(
        std::path::Path::new("rstest"),
        std::path::Path::new("python3"),
        "auto",
        &["tests/".to_string()],
        std::path::Path::new("r.json"),
    );
    assert!(cmd.get_args().any(|a| a == "--warn-on-dead-master-path"));
}

#[test]
fn rstest_leg_passes_the_worker_count_through() {
    let n_of = |n: &str| {
        let cmd = rstest_leg(
            std::path::Path::new("rstest"),
            std::path::Path::new("python3"),
            n,
            &[],
            std::path::Path::new("r.json"),
        );
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let i = args.iter().position(|a| a == "-n").expect("-n present");
        args[i + 1].clone()
    };
    assert_eq!(n_of("auto"), "auto");
    assert_eq!(n_of("3"), "3");
}

#[test]
fn dead_master_warnings_keep_only_the_scan_lines() {
    let err = "rstest: warning: pytest-foo 1.0 reads workerinput[\"k\"], which only an \
                   xdist controller sets; ...\n\
                   rstest: warning: pytest-bar 2 requires pytest<8, ...\n\
                   Traceback mentioning an xdist controller\n\
                   rstest: warning: conftest.py:3 runs only when there is no workerinput \
                   (the xdist controller); ...\n";
    let got = dead_master_warnings(err);
    assert_eq!(got.len(), 2);
    assert!(got[0].contains("pytest-foo"));
    assert!(got[1].starts_with("rstest: warning: conftest.py:3"));
}

#[test]
fn workers_clause_names_the_resolved_count() {
    assert_eq!(workers_clause(Some(4)), "at -n auto = -n 4");
    // Single-worker mode records 0 workers.
    assert_eq!(workers_clause(Some(0)), "at -n auto = -n 1");
    assert_eq!(workers_clause(None), "at -n auto");
}

#[test]
fn red_note_never_says_zero_failing() {
    assert!(red_note(2, 0, 1).contains("(2 failing)"));
    assert!(red_note(0, 1, 2).contains("(1 collection error)"));
    assert!(red_note(1, 2, 2).contains("(1 failing, 2 collection errors)"));
    let n = red_note(0, 0, 3);
    assert!(n.contains("(exit 3)") && !n.contains("0 failing"), "{n}");
}

fn outcomes(entries: &[(&str, Phase)]) -> Outcomes {
    entries
        .iter()
        .map(|(id, phase)| {
            (
                id.to_string(),
                Rec {
                    phase: *phase,
                    wall: 0.0,
                    cpu: None,
                    resource: None,
                },
            )
        })
        .collect()
}

#[test]
fn compute_parity_identical_when_same_ids_and_phases() {
    let py = outcomes(&[("a", Phase::Pass), ("b", Phase::Fail)]);
    let rs = outcomes(&[("a", Phase::Pass), ("b", Phase::Fail)]);
    let p = compute_parity(&py, &rs);
    assert!(p.identical);
    assert_eq!(p.total, 2);
    assert_eq!(p.diffs, 0);
    assert_eq!(p.only_py, 0);
    assert_eq!(p.only_rs, 0);
}

#[test]
fn compute_parity_tells_skipped_from_passed() {
    // Regression: a skip read as a pass, so a test that ran under pytest
    // but skipped under rstest (a skipif on PYTEST_XDIST_WORKER, which
    // only rstest sets), and the reverse, showed as identical outcomes.
    let doc = |a: serde_json::Value, b: serde_json::Value| {
        crate::migrate::parse_outcomes(&serde_json::json!({"tests": {"a": a, "b": b}}), false)
            .unwrap()
    };
    let ran = || serde_json::json!({"setup": "passed", "call": "passed"});
    let skipped = || serde_json::json!({"setup": "skipped", "teardown": "passed"});
    let py = doc(ran(), skipped());
    let rs = doc(skipped(), ran());
    let p = compute_parity(&py, &rs);
    assert!(!p.identical);
    assert_eq!(p.diffs, 2);
    // Skipped on both sides is parity.
    assert!(compute_parity(&py, &py).identical);
}

#[test]
fn compute_parity_flags_phase_divergence() {
    // Same id, opposite phase -> one differing outcome, not identical.
    let py = outcomes(&[("a", Phase::Pass)]);
    let rs = outcomes(&[("a", Phase::Fail)]);
    let p = compute_parity(&py, &rs);
    assert!(!p.identical);
    assert_eq!(p.diffs, 1);
    assert_eq!(p.total, 1);
}

#[test]
fn compute_parity_counts_ids_unique_to_each_side() {
    // 'a' shared+agreeing, 'b' only pytest, 'c' only rstest.
    let py = outcomes(&[("a", Phase::Pass), ("b", Phase::Pass)]);
    let rs = outcomes(&[("a", Phase::Pass), ("c", Phase::Pass)]);
    let p = compute_parity(&py, &rs);
    assert!(!p.identical);
    assert_eq!(p.diffs, 0, "the shared id agrees");
    assert_eq!(p.only_py, 1);
    assert_eq!(p.only_rs, 1);
    assert_eq!(p.total, 3, "union of a, b, c");
}

#[test]
fn commits_per_day_is_positive_or_none_and_never_panics() {
    // Runs `git rev-list` over the ambient repo. The count isn't pinned, but
    // the contract holds: Some((per_day, n)) with both > 0, or None. It must
    // parse cleanly and never panic.
    if let Some((per_day, n)) = commits_per_day() {
        assert!(n > 0, "Some is only returned when there are commits");
        assert!(per_day > 0.0, "per-day rate derives from n > 0");
        assert!((per_day - n as f64 / 30.0).abs() < 1e-9);
    }
}

#[test]
fn fmt_secs_sub_minute_is_one_decimal_seconds() {
    assert_eq!(fmt_secs(0.0), "0.0s");
    assert_eq!(fmt_secs(5.2), "5.2s");
    assert_eq!(fmt_secs(59.9), "59.9s");
}

#[test]
fn fmt_secs_minute_and_over_is_zero_padded_minutes_seconds() {
    // Exactly a minute -> the seconds field is zero-padded to two digits.
    assert_eq!(fmt_secs(60.0), "1m00s");
    assert_eq!(fmt_secs(90.0), "1m30s");
    assert_eq!(fmt_secs(125.0), "2m05s");
}
