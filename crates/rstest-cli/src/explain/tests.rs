use super::*;
use crate::select::CoverageFile;
use crate::select::COVERAGE_INDEX_SCHEMA;
use std::collections::HashMap;

fn index_with(nodeid: &str) -> CoverageIndex {
    let mut lines: HashMap<u32, Vec<String>> = HashMap::new();
    lines.insert(1, vec![nodeid.to_string(), "other::t".to_string()]);
    lines.insert(2, vec![nodeid.to_string()]);
    let mut files = HashMap::new();
    files.insert(
        "src/a.py".to_string(),
        CoverageFile {
            module: None,
            hash: "h".to_string(),
            lines,
        },
    );
    // A second file the test never touched.
    let mut other = HashMap::new();
    other.insert(9, vec!["other::t".to_string()]);
    files.insert(
        "src/b.py".to_string(),
        CoverageFile {
            module: None,
            hash: "h2".to_string(),
            lines: other,
        },
    );
    CoverageIndex {
        shared_lines: Default::default(),
        schema: COVERAGE_INDEX_SCHEMA,
        files,
    }
}

#[test]
fn footprint_inverts_index_for_one_test() {
    let idx = index_with("t/x.py::test_a");
    let cov = footprint(&idx, "t/x.py::test_a").expect("covers something");
    assert_eq!(cov.file_count, 1);
    assert_eq!(cov.files, vec!["src/a.py".to_string()]);
    // Two lines in src/a.py carried this nodeid.
    assert_eq!(cov.line_count, 2);
}

#[test]
fn footprint_none_when_test_covers_nothing() {
    let idx = index_with("t/x.py::test_a");
    assert!(footprint(&idx, "t/x.py::test_absent").is_none());
}

#[test]
fn ago_buckets() {
    let now = 100 * 24 * 60 * 60;
    assert_eq!(ago(now, now), "just now");
    assert_eq!(ago(now - 120, now), "2m ago");
    assert_eq!(ago(now - 3 * 60 * 60, now), "3h ago");
    assert_eq!(ago(now - 5 * 24 * 60 * 60, now), "5d ago");
    // Future epoch (skew) never goes negative.
    assert_eq!(ago(now + 999, now), "just now");
}

#[test]
fn ago_bucket_boundaries() {
    let now = 100 * 24 * 60 * 60;
    assert_eq!(ago(now - 59, now), "just now");
    assert_eq!(ago(now - 60, now), "1m ago");
    assert_eq!(ago(now - (60 * 60 - 1), now), "59m ago");
    assert_eq!(ago(now - 60 * 60, now), "1h ago");
    assert_eq!(ago(now - (24 * 60 * 60 - 1), now), "23h ago");
    assert_eq!(ago(now - 24 * 60 * 60, now), "1d ago");
    // A zeroed epoch is a real (huge) age, not a panic.
    assert_eq!(ago(0, now), "100d ago");
}

#[test]
fn footprint_counts_lines_across_files_and_sorts_them() {
    let id = "t/x.py::test_a";
    let mut idx = index_with(id);
    let mut lines = HashMap::new();
    lines.insert(3, vec![id.to_string()]);
    lines.insert(4, vec!["other::t".to_string()]);
    idx.files.insert(
        "src/0_first.py".to_string(),
        CoverageFile {
            module: None,
            hash: "h3".to_string(),
            lines,
        },
    );
    let cov = footprint(&idx, id).expect("covers something");
    assert_eq!(cov.file_count, 2);
    assert_eq!(cov.line_count, 3);
    assert_eq!(cov.files, vec!["src/0_first.py", "src/a.py"]);
}

#[test]
fn footprint_matches_nodeid_exactly_not_by_prefix() {
    // `test_a` must not claim lines covered by `test_a[1]` or `test_ab`.
    let mut idx = index_with("t/x.py::test_a[1]");
    idx.files
        .get_mut("src/b.py")
        .unwrap()
        .lines
        .insert(10, vec!["t/x.py::test_ab".to_string()]);
    assert!(footprint(&idx, "t/x.py::test_a").is_none());
}

#[test]
fn footprint_none_on_empty_index() {
    let idx = CoverageIndex {
        shared_lines: Default::default(),
        schema: COVERAGE_INDEX_SCHEMA,
        files: HashMap::new(),
    };
    assert!(footprint(&idx, "t/x.py::test_a").is_none());
}

#[test]
fn fixture_breakdown_takes_per_setup_medians_from_history() {
    use crate::reporting::history::{FixtureTiming, History};
    let mut h = History::default();
    for seq in 0..3u64 {
        let mut r = run(seq, None);
        r.fixtures.push(FixtureTiming {
            id: "tests::db".into(),
            scope: "session".into(),
            count: 2,
            setup: 1.0 + seq as f32,
            teardown: 0.2,
        });
        h.runs.push(r);
    }
    let got = fixture_breakdown(&["tests::db".into(), "tmp_path".into()], &h);
    assert_eq!(got[0].scope.as_deref(), Some("session"));
    assert_eq!(got[0].runs, 3);
    assert_eq!(
        got[0].setup_median,
        Some(1.0),
        "per setup 0.5, 1.0, 1.5: median 1.0"
    );
    assert_eq!(got[0].teardown_median, Some(0.1));
    assert_eq!(got[1].runs, 0);
    assert_eq!(got[1].setup_median, None);
    let mut r = report("t.py::a");
    r.fixtures = got;
    let (mut sink, cap) = Sink::captured();
    render(&mut sink, &r);
    let out = cap.out();
    assert!(
        out.contains(
            "  fixtures   tests::db  session: setup 1.0000s, teardown 0.1000s per setup (3 runs)"
        ),
        "{out}"
    );
    assert!(
        out.contains("             tmp_path  no recorded runs"),
        "{out}"
    );
}

#[test]
fn waits_render_both_sides() {
    use crate::reporting::absorbed::{Absorbed, AbsorbedWait};
    let mut r = report("t.py::timeout");
    r.waits = Some(Waits {
        leaves: Some(AbsorbedWait {
            culprit: "t.py::timeout".into(),
            lump_seconds: 9.98,
            runs: 3,
            of_runs: 3,
            absorbed_by: vec!["t.py::a".into(), "t.py::b".into()],
        }),
        absorbs: vec![Absorbed {
            culprit: "t.py::setup_server".into(),
            lump_seconds: 1.5,
            runs: 2,
        }],
    });
    let (mut sink, cap) = Sink::captured();
    render(&mut sink, &r);
    let out = cap.out();
    assert!(
        out.contains(
            "  waits      leaves ~9.98s for a later test on its worker (3 of 3 runs); \
                 absorbed by t.py::a, t.py::b\n"
        ),
        "{out}"
    );
    assert!(
        out.contains(
            "             absorbed ~1.50s left by t.py::setup_server (2 run(s)), \
                 not its own time\n"
        ),
        "{out}"
    );
    // Nothing to say: no line.
    let (mut sink, cap) = Sink::captured();
    render(&mut sink, &report("t.py::x"));
    assert!(!cap.out().contains("waits"), "{}", cap.out());
}

fn report(nodeid: &str) -> ExplainReport {
    ExplainReport {
        meta: Meta {
            runner: "rstest",
            kind: "explain",
            schema: SCHEMA,
            rstest_version: env!("CARGO_PKG_VERSION"),
        },
        nodeid: nodeid.to_string(),
        found: true,
        duration_seconds: None,
        last_outcome: None,
        source_line: None,
        flakes: None,
        coverage: None,
        history: None,
        waits: None,
        fixtures: Vec::new(),
    }
}

fn full_report() -> ExplainReport {
    let now = crate::time::now_epoch_secs();
    ExplainReport {
        duration_seconds: Some(0.12345),
        last_outcome: Some("passed"),
        source_line: Some(42),
        flakes: Some(FlakeStats {
            flaky: 2,
            failed: 1,
            last_epoch: now.saturating_sub(3 * 60 * 60),
            last_failed_epoch: 0,
        }),
        coverage: Some(Coverage {
            file_count: 2,
            line_count: 7,
            files: vec!["src/a.py".to_string(), "src/b.py".to_string()],
        }),
        history: Some(HistorySummary {
            runs: 4,
            outcomes: ["passed", "flaky", "failed", "failed"]
                .map(String::from)
                .to_vec(),
            call_median: Some(0.1),
            call_p95: Some(0.3),
            setup_median: Some(0.0),
            last_pass_commit: Some("0123456789abcdef".into()),
            first_fail_commit: Some("fedcba9876543210".into()),
            env_changed: Some(true),
            suspect_commits: Some(vec![SuspectCommit {
                sha: "fedcba9".into(),
                author: "Ada".into(),
                subject: "rework parser".into(),
            }]),
            flips: 2,
            auto_quarantine_at: 3,
            auto_quarantined_next_run: false,
        }),
        waits: None,
        ..report("tests/test_x.py::TestC::test_m[a::b]")
    }
}

fn rendered(r: &ExplainReport) -> (String, String) {
    let (mut sink, cap) = Sink::captured();
    render(&mut sink, r);
    (cap.out(), cap.err())
}

#[test]
fn render_full_dossier() {
    let (out, err) = rendered(&full_report());
    assert!(err.is_empty(), "err={err}");
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines[0], "test: tests/test_x.py::TestC::test_m[a::b]");
    // The source location uses the file part only (param `::` not split).
    assert_eq!(lines[1], "  tests/test_x.py:42");
    assert_eq!(lines[2], "");
    assert_eq!(lines[3], "  duration   0.1235s (last recorded)");
    assert_eq!(lines[4], "  outcome    passed last incremental run");
    assert_eq!(lines[5], "  flakes     flaked 2x, failed 1x (last 3h ago)");
    assert_eq!(lines[6], "  history    ✓~✗✗ (4 runs, oldest first)");
    assert_eq!(lines[7], "             call median 0.1000s, p95 0.3000s");
    assert_eq!(lines[8], "             last passed at 0123456789");
    assert_eq!(lines[9], "             failing since fedcba9876");
    assert_eq!(lines[10], "             1 commit(s) in between:");
    assert_eq!(lines[11], "               fedcba9 rework parser (Ada)");
    assert_eq!(lines[12], "             flipped 2x (auto-quarantine at 3)");
    assert_eq!(
        lines[13],
        "             environment changed too (interpreter, lockfile or installed packages)"
    );
    assert_eq!(lines[14], "  coverage   covers 2 file(s), 7 line(s):");
    assert_eq!(lines[15], "               src/a.py");
    assert_eq!(lines[16], "               src/b.py");
    assert_eq!(lines.len(), 17, "out={out}");
}

#[test]
fn render_placeholders_for_absent_sections() {
    // Found via duration alone: every other section prints its placeholder,
    // and no source-location line appears without a recorded def line.
    let r = ExplainReport {
        duration_seconds: Some(1.0),
        ..report("t/x.py::test_a")
    };
    let (out, _) = rendered(&r);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines[0], "test: t/x.py::test_a");
    assert_eq!(lines[1], "");
    assert_eq!(lines[2], "  duration   1.0000s (last recorded)");
    assert_eq!(lines[3], "  outcome    no last-green record");
    assert_eq!(lines[4], "  flakes     no flake/fail history");
    assert_eq!(lines[5], "  history    no recorded runs");
    assert!(lines[6].starts_with("  coverage   cold"), "{}", lines[6]);
    assert!(lines[6].contains("--cov-context=test"));
    assert_eq!(lines.len(), 7, "out={out}");
}

#[test]
fn render_no_cached_timing() {
    let r = ExplainReport {
        last_outcome: Some("passed"),
        ..report("t/x.py::test_a")
    };
    let (out, _) = rendered(&r);
    assert!(out.contains("  duration   no cached timing\n"), "out={out}");
}

#[test]
fn render_flakes_only_failed_or_only_flaky_or_neither() {
    let now = crate::time::now_epoch_secs();
    let flakes = |flaky, failed| ExplainReport {
        flakes: Some(FlakeStats {
            flaky,
            failed,
            last_epoch: now,
            last_failed_epoch: 0,
        }),
        ..report("t/x.py::test_a")
    };
    let (out, _) = rendered(&flakes(0, 4));
    assert!(
        out.contains("  flakes     failed 4x (last just now)\n"),
        "out={out}"
    );
    let (out, _) = rendered(&flakes(3, 0));
    assert!(
        out.contains("  flakes     flaked 3x (last just now)\n"),
        "out={out}"
    );
    // An entry with zeroed counts (legal on disk) still renders sanely.
    let (out, _) = rendered(&flakes(0, 0));
    assert!(
        out.contains("  flakes     no events (last just now)\n"),
        "out={out}"
    );
}

#[test]
fn render_not_found_goes_to_stderr_only() {
    // A needle no real cache could contain, so `suggestions` adds nothing.
    let r = ExplainReport {
        found: false,
        ..report("zz/\u{1f600}_nope.py::never_seen")
    };
    let (out, err) = rendered(&r);
    assert!(out.is_empty(), "out={out}");
    assert!(
        err.contains("explain: no cached data for zz/\u{1f600}_nope.py::never_seen"),
        "err={err}"
    );
    assert!(err.contains("FAILED"), "err={err}");
    assert!(!err.contains("did you mean"), "err={err}");
}

#[test]
fn json_shape_is_stable() {
    let v = serde_json::to_value(full_report()).unwrap();
    assert_eq!(v["meta"]["runner"], "rstest");
    assert_eq!(v["meta"]["kind"], "explain");
    assert_eq!(v["meta"]["schema"], SCHEMA);
    assert_eq!(v["meta"]["rstest_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(v["nodeid"], "tests/test_x.py::TestC::test_m[a::b]");
    assert_eq!(v["found"], true);
    assert_eq!(v["duration_seconds"], 0.12345);
    assert_eq!(v["last_outcome"], "passed");
    assert_eq!(v["source_line"], 42);
    assert_eq!(v["flakes"]["flaky"], 2);
    assert_eq!(v["flakes"]["failed"], 1);
    assert!(v["flakes"]["last_epoch"].is_u64());
    assert_eq!(v["coverage"]["file_count"], 2);
    assert_eq!(v["coverage"]["line_count"], 7);
    assert_eq!(v["coverage"]["files"][1], "src/b.py");
    assert_eq!(v["history"]["runs"], 4);
    assert_eq!(v["history"]["outcomes"][1], "flaky");
    assert_eq!(v["history"]["env_changed"], true);
    assert_eq!(v["history"]["flips"], 2);
    assert_eq!(v["history"]["auto_quarantine_at"], 3);
    assert_eq!(v["history"]["auto_quarantined_next_run"], false);
    assert_eq!(v["history"]["suspect_commits"][0]["sha"], "fedcba9");
    assert_eq!(v["history"]["suspect_commits"][0]["author"], "Ada");
    assert_eq!(
        v["history"]["suspect_commits"][0]["subject"],
        "rework parser"
    );
    assert_eq!(v["history"]["call_median"], 0.1);
    assert_eq!(v["history"]["call_p95"], 0.3);
    assert_eq!(v["history"]["last_pass_commit"], "0123456789abcdef");
    assert_eq!(v["history"]["first_fail_commit"], "fedcba9876543210");
}

#[test]
fn json_absent_fields_are_null_not_omitted() {
    // Tooling keys on every field existing; absence must serialize as null.
    let v = serde_json::to_value(ExplainReport {
        found: false,
        ..report("t/x.py::test_a")
    })
    .unwrap();
    let obj = v.as_object().unwrap();
    for k in [
        "duration_seconds",
        "last_outcome",
        "source_line",
        "flakes",
        "coverage",
        "history",
    ] {
        assert!(obj.get(k).is_some_and(|x| x.is_null()), "{k}: {v}");
    }
    assert_eq!(v["found"], false);
}

fn run(seq: u64, commit: Option<&str>) -> RunMeta {
    RunMeta {
        seq,
        id: format!("r{seq}"),
        epoch: 0,
        commit: commit.map(String::from),
        env: String::new(),
        fixtures: Vec::new(),
        cost: None,
    }
}

#[test]
fn env_changed_compares_last_pass_with_first_fail() {
    let mut runs: Vec<RunMeta> = (0..4).map(|i| run(i, Some("c"))).collect();
    runs[2].env = "new".into();
    runs[3].env = "new".into();
    let es = [
        ent("passed", Some(0.1)),
        ent("passed", Some(0.1)),
        ent("failed", None),
        ent("failed", None),
    ];
    let series: Vec<_> = runs.iter().zip(es.iter()).collect();
    assert_eq!(summarize(&series).unwrap().env_changed, Some(true));
    // Same env on both sides of the break.
    assert_eq!(summarize(&series[..2]).unwrap().env_changed, None); // not failing
    runs[2].env = String::new();
    runs[3].env = String::new();
    let series: Vec<_> = runs.iter().zip(es.iter()).collect();
    assert_eq!(summarize(&series).unwrap().env_changed, Some(false));
}

#[test]
fn suspects_parse_git_log_and_tolerate_git_errors() {
    let git = |args: &[&str]| -> Result<String> {
        assert_eq!(args, ["log", "--format=%h%x1f%an%x1f%s", "aaa..bbb"]);
        Ok("bbb\x1fAda\x1ffix: a \x1f in subject\nccc\x1fBo\x1finit\n".into())
    };
    let cs = suspects("aaa", "bbb", git).unwrap();
    assert_eq!(cs.len(), 2);
    // A dirty run's commit still resolves.
    assert_eq!(suspects("aaa-dirty", "bbb-dirty", git).unwrap().len(), 2);
    assert_eq!((cs[0].sha.as_str(), cs[0].author.as_str()), ("bbb", "Ada"));
    assert_eq!(cs[0].subject, "fix: a \x1f in subject");
    assert_eq!(cs[1].subject, "init");
    // Unknown commit (shallow clone, CI-only sha): None, not an error.
    assert!(suspects("a", "b", |_| anyhow::bail!("bad revision")).is_none());
    // Same commit: an empty range.
    assert!(suspects("a", "a", |_| Ok(String::new()))
        .unwrap()
        .is_empty());
}

#[test]
fn render_auto_quarantine_line() {
    let with = |flips: usize, at: u32, next: bool| {
        let mut r = full_report();
        let h = r.history.as_mut().unwrap();
        (h.flips, h.auto_quarantine_at, h.auto_quarantined_next_run) = (flips, at, next);
        rendered(&r).0
    };
    assert!(with(4, 3, true)
        .contains("             flipped 4x: auto-quarantined on the next run (at 3+ flips)"));
    // Never flipped, or auto-quarantine off: no line at all.
    assert!(!with(0, 3, false).contains("flipped"));
    assert!(!with(5, 0, false).contains("flipped"));
    // Over the threshold but not quarantined: failing steadily now.
    assert!(with(4, 3, false).contains(
        "             flipped 4x (auto-quarantine at 3): failing steadily now, so not quarantined"
    ));
    // Under the threshold: no reason needed.
    let under = with(2, 3, false);
    assert!(under.contains("             flipped 2x (auto-quarantine at 3)\n"));
    assert!(!under.contains("failing steadily"));
}

#[test]
fn steadily_failing_flipper_is_not_quarantined_next_run() {
    // `pfpfpffff` on one clean commit: 3 flips, but the last 3 runs all
    // failed, so `History::flippers` releases it and the run fails on it.
    let runs: Vec<RunMeta> = (0..9).map(|i| run(i, Some("c"))).collect();
    let es: Vec<Entry> = "pfpfpffff"
        .chars()
        .map(|c| ent(if c == 'p' { "passed" } else { "failed" }, None))
        .collect();
    let series: Vec<_> = runs.iter().zip(es.iter()).collect();
    let mut h = summarize(&series).unwrap();
    h.auto_quarantine_at = 3;
    assert_eq!(h.flips, 3);
    assert!(!quarantines_next_run(&h));
    // Still flapping (last run passed): quarantined.
    h.outcomes.push("passed".into());
    assert!(quarantines_next_run(&h));
}

#[test]
fn summarize_counts_flips() {
    // One clean commit: pass->fail flips only count within one.
    let runs: Vec<RunMeta> = (0..5).map(|i| run(i, Some("c"))).collect();
    let es = [
        ent("passed", None),
        ent("failed", None),
        ent("flaky", None),
        ent("failed", None),
        ent("failed", None),
    ];
    let series: Vec<_> = runs.iter().zip(es.iter()).collect();
    assert_eq!(summarize(&series).unwrap().flips, 3);
}

#[test]
fn render_suspect_edge_cases() {
    let with = |cs: Option<Vec<SuspectCommit>>| {
        let mut r = full_report();
        let h = r.history.as_mut().unwrap();
        h.suspect_commits = cs;
        h.env_changed = Some(false);
        rendered(&r).0
    };
    let mut r = full_report();
    let h = r.history.as_mut().unwrap();
    h.first_fail_commit = h.last_pass_commit.clone();
    h.suspect_commits = Some(vec![]);
    assert!(rendered(&r)
        .0
        .contains("same commit as the last pass: not a code change"));
    // Uncommitted edits on either side are a code change git can't list.
    for (last, first) in [("abc", "abc-dirty"), ("abc-dirty", "abc")] {
        let mut r = full_report();
        let h = r.history.as_mut().unwrap();
        h.last_pass_commit = Some(last.into());
        h.first_fail_commit = Some(first.into());
        h.suspect_commits = Some(vec![]);
        let out = rendered(&r).0;
        assert!(!out.contains("not a code change"), "{last}..{first}: {out}");
        assert!(out.contains("uncommitted edits"), "{last}..{first}: {out}");
    }
    // Failing commit is an ancestor of the passing one: `git log` is empty,
    // but the code differs (an older checkout).
    let mut r = full_report();
    let h = r.history.as_mut().unwrap();
    h.last_pass_commit = Some("bbb".into());
    h.first_fail_commit = Some("aaa".into());
    h.suspect_commits = Some(vec![]);
    let out = rendered(&r).0;
    assert!(!out.contains("not a code change"), "{out}");
    assert!(out.contains("older than the last pass"), "{out}");
    assert!(with(None)
        .contains("commits in between: unknown here (not a git checkout, or not fetched)"));
    let many: Vec<SuspectCommit> = (0..12)
        .map(|i| SuspectCommit {
            sha: format!("s{i}"),
            author: "A".into(),
            subject: "x".into(),
        })
        .collect();
    let out = with(Some(many));
    assert!(out.contains("12 commit(s) in between:"));
    assert!(out.contains("               s9 x (A)"));
    assert!(!out.contains("s10 x"));
    assert!(out.contains("... 2 more (--json lists all)"));
    assert!(!out.contains("environment changed"));
}

fn ent(outcome: &str, call: Option<f32>) -> Entry {
    Entry {
        run: 0,
        outcome: crate::reporting::history::outcome_code(outcome).unwrap(),
        call,
        setup: 0.01,
    }
}

#[test]
fn summarize_empty_is_none() {
    assert!(summarize(&[]).is_none());
}

#[test]
fn summarize_stats_use_passing_runs_only() {
    let runs: Vec<RunMeta> = (0..5).map(|i| run(i, Some(&format!("c{i}")))).collect();
    let es = [
        ent("passed", Some(0.1)),
        ent("passed", Some(0.3)),
        // A fail-fast call's time must not drag the median down.
        ent("failed", Some(0.0001)),
        ent("flaky", Some(0.2)),
        ent("skipped", None),
    ];
    let series: Vec<_> = runs.iter().zip(es.iter()).collect();
    let h = summarize(&series).unwrap();
    assert_eq!(h.runs, 5);
    assert_eq!(
        h.outcomes,
        ["passed", "passed", "failed", "flaky", "skipped"]
    );
    assert_eq!(h.call_median, Some(0.2));
    assert_eq!(h.call_p95, Some(0.3));
    assert_eq!(h.setup_median, Some(0.01));
    assert_eq!(h.last_pass_commit.as_deref(), Some("c3"));
    // Latest run is not a failure: no failing streak.
    assert_eq!(h.first_fail_commit, None);
}

#[test]
fn summarize_finds_start_of_trailing_failure_streak() {
    let runs: Vec<RunMeta> = (0..5).map(|i| run(i, Some(&format!("c{i}")))).collect();
    let es = [
        ent("failed", None),
        ent("passed", Some(0.1)),
        ent("errors", None),
        ent("crashed", None),
        ent("failed", None),
    ];
    let series: Vec<_> = runs.iter().zip(es.iter()).collect();
    let h = summarize(&series).unwrap();
    assert_eq!(h.last_pass_commit.as_deref(), Some("c1"));
    assert_eq!(h.first_fail_commit.as_deref(), Some("c2"));
    // Never passed: no call stats, no last pass.
    let h = summarize(&series[2..]).unwrap();
    assert_eq!(h.call_median, None);
    assert_eq!(h.call_p95, None);
    assert_eq!(h.last_pass_commit, None);
    assert_eq!(h.first_fail_commit.as_deref(), Some("c2"));
}

#[test]
fn skip_does_not_break_or_end_failure_streak() {
    let runs: Vec<RunMeta> = (0..5).map(|i| run(i, Some(&format!("c{i}")))).collect();
    let es = [
        ent("passed", Some(0.1)),
        ent("failed", None),
        ent("skipped", None),
        ent("failed", None),
        ent("skipped", None),
    ];
    let series: Vec<_> = runs.iter().zip(es.iter()).collect();
    let h = summarize(&series).unwrap();
    assert_eq!(h.first_fail_commit.as_deref(), Some("c1"));
}

#[test]
fn render_keeps_dirty_marker_on_short_commit() {
    let mut r = report("t");
    r.found = true;
    r.history = Some(HistorySummary {
        runs: 2,
        outcomes: ["passed", "failed"].map(String::from).to_vec(),
        call_median: None,
        call_p95: None,
        setup_median: None,
        last_pass_commit: Some("0123456789abcdef-dirty".into()),
        first_fail_commit: Some("fedcba9876543210".into()),
        env_changed: None,
        suspect_commits: None,
        flips: 0,
        auto_quarantine_at: 0,
        auto_quarantined_next_run: false,
    });
    let (out, _) = rendered(&r);
    assert!(out.contains("last passed at 0123456789-dirty\n"), "{out}");
    assert!(out.contains("failing since fedcba9876\n"), "{out}");
}

/// A corrupt or hand-edited cache must not panic `explain`: the short
/// commit cuts on chars, not bytes.
#[test]
fn render_survives_non_ascii_commit() {
    let mut r = report("t");
    r.found = true;
    r.history = Some(HistorySummary {
        runs: 1,
        outcomes: vec!["passed".into()],
        call_median: None,
        call_p95: None,
        setup_median: None,
        last_pass_commit: Some("€€€€€€€€€€€-dirty".into()),
        first_fail_commit: None,
        env_changed: None,
        suspect_commits: None,
        flips: 0,
        auto_quarantine_at: 0,
        auto_quarantined_next_run: false,
    });
    let (out, _) = rendered(&r);
    assert!(out.contains("last passed at €€€€€€€€€€-dirty\n"), "{out}");
}

#[test]
fn median_and_p95() {
    assert_eq!(median(&[]), None);
    assert_eq!(median(&[1.0, 2.0, 4.0, 8.0]), Some(3.0));
    assert_eq!(median(&[1.0, 2.0, 4.0]), Some(2.0));
    assert_eq!(p95(&[]), None);
    assert_eq!(p95(&[5.0]), Some(5.0));
    let v: Vec<f64> = (1..=20).map(f64::from).collect();
    assert_eq!(p95(&v), Some(19.0));
}

#[test]
fn per_setup_median_divides_by_count_then_takes_the_middle() {
    let ft = |setup: f32, count: u32| FixtureTiming {
        id: "f".into(),
        scope: "function".into(),
        count,
        setup,
        teardown: 0.0,
    };
    let pick: fn(&FixtureTiming) -> f32 = |f| f.setup;
    assert_eq!(per_setup_median::<()>(&[], pick), None);
    // count 0 counts as 1; odd count takes the middle.
    let (a, b, c) = (ft(1.0, 0), ft(4.0, 2), ft(9.0, 3));
    assert_eq!(
        per_setup_median(&[((), &a), ((), &b), ((), &c)], pick),
        Some(2.0)
    );
    // even count averages the two middles.
    assert_eq!(per_setup_median(&[((), &a), ((), &c)], pick), Some(2.0));
}

#[test]
fn glyphs() {
    let s: String = [
        "passed",
        "flaky",
        "failed",
        "quarantined",
        "skipped",
        "xfailed",
    ]
    .iter()
    .map(|o| glyph(o))
    .collect();
    assert_eq!(s, "✓~✗✗--");
}
