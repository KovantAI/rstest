use super::{
    apply_diff_cov_gate, build_diff_lines, build_run_meta, copy_diff_cov_json, cov_failed,
    covtool_command, diff_cov_gate, finalize_output, maybe_auto_compact, merge_fixtures,
    merged_lastfailed, print_warnings_summary, quarantine_note, report_push_result,
    resolve_compact_threshold, results_bar_line, stopping_banner, validate_regress_ratio,
    warn_cov_only_in_addopts, warn_doctor_gate_passthrough, write_report_json, write_run_reports,
    write_teamcity_flaky, GateVerdicts,
};
use crate::proto::{FixtureStat, WarningEntry};
use crate::reporting::color::Palette;
use crate::reporting::progress;
use crate::reporting::report::Run;
use crate::reporting::sink::Sink;
use crate::scheduling::pool;
use crate::test_env;
use std::time::Instant;

// Color-disabled palette: deterministic strings, no tty/env dependence.
fn plain_palette() -> Palette {
    Palette::detect(&["--color=no".to_string()])
}

fn utf8(buf: Vec<u8>) -> String {
    String::from_utf8(buf).unwrap()
}

#[test]
fn merged_lastfailed_strips_worker_suffix_and_dedups() {
    use crate::proto::Report;
    let fail = |nodeid: &str| Report {
        start: None,
        stop: None,
        nodeid: nodeid.into(),
        when: "call".into(),
        outcome: "failed".into(),
        duration: 0.1,
        longrepr: None,
        wasxfail: false,
        skip_reason: None,
        cpu: None,
        wide_setup: None,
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
    let mut run = Run::default();
    // Same test failing on two workers => one plain key after merge.
    run.record(Some(0), fail("t.py::a [gw0]"));
    run.record(Some(1), fail("t.py::a [gw1]"));
    run.record(Some(0), fail("t.py::b [gw0]"));
    // A nodeid with no worker suffix passes through untouched.
    run.record(None, fail("t.py::c"));

    let merged = merged_lastfailed(Default::default(), &run);
    let keys: Vec<&String> = merged.keys().collect();
    assert_eq!(keys, vec!["t.py::a", "t.py::b", "t.py::c"]);
    assert!(merged.values().all(|v| *v == serde_json::Value::Bool(true)));
}

#[test]
fn merged_lastfailed_updates_the_previous_file_like_pytest() {
    use crate::proto::Report;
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
    let prev: std::collections::BTreeMap<String, serde_json::Value> = [
        "other.py::old_failure", // not run this time: kept
        "t.py::fixed",           // passes now: removed
        "t.py::skipped_now",     // skipped now: removed
        "t.py::stopped",         // interrupted mid-run: kept
        "broken.py",             // collects fine now: swapped for its tests
        "gone.py",               // collector not seen this run: kept
    ]
    .into_iter()
    .map(|k| (k.to_string(), serde_json::Value::Bool(true)))
    .collect();
    let mut run = Run::default();
    run.record(Some(0), rep("t.py::fixed", "call", "passed"));
    run.record(Some(0), rep("t.py::skipped_now", "setup", "skipped"));
    run.record(Some(0), rep("t.py::new_failure", "call", "failed"));
    run.record(Some(1), rep("broken.py::test_x", "call", "passed"));
    // test_y was collected but never ran (deselected / cut by -x).
    run.lf_recollected.insert(
        "broken.py".into(),
        vec!["broken.py::test_x".into(), "broken.py::test_y".into()],
    );
    run.record(Some(1), rep("t.py::stopped", "call", "failed"));
    run.mark_interrupted("t.py::stopped");
    run.record(Some(1), rep("t.py::running", "call", "failed"));
    run.mark_interrupted("t.py::running");
    run.collect_error("bad.py".into(), "ImportError".into());
    run.collect_error("<internal>".into(), "boom".into());

    let merged = merged_lastfailed(prev, &run);
    let keys: Vec<&str> = merged.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        vec![
            "bad.py",
            "broken.py::test_y",
            "gone.py",
            "other.py::old_failure",
            "t.py::new_failure",
            "t.py::stopped",
        ]
    );
}

#[test]
fn build_run_meta_passes_through_fields() {
    let m = build_run_meta(Instant::now(), 7, 1_700_000_000, 4);
    assert_eq!(m.exitstatus, 7);
    assert_eq!(m.workers, 4);
    assert_eq!(m.started_at_epoch, 1_700_000_000);
    assert!(m.duration_seconds >= 0.0);
    assert!(!m.argv.is_empty());
}

#[test]
fn write_run_reports_writes_requested_formats_only() {
    let run = Run::default();
    let meta = build_run_meta(Instant::now(), 0, 1_700_000_000, 2);
    let base = std::env::temp_dir().join(format!("rstest-reports-{}", std::process::id()));
    let xml = base.with_extension("xml");
    let html = base.with_extension("html");

    // Neither requested => no files, no error.
    write_run_reports(None, None, &run, 1.0, &meta, &mut Default::default()).unwrap();
    assert!(!xml.exists() && !html.exists());

    // Both requested => both written.
    write_run_reports(
        Some(&xml),
        Some(&html),
        &run,
        1.0,
        &meta,
        &mut Default::default(),
    )
    .unwrap();
    assert!(xml.exists(), "junit report not written");
    assert!(html.exists(), "html report not written");

    let _ = std::fs::remove_file(&xml);
    let _ = std::fs::remove_file(&html);
}

#[test]
fn merge_fixtures_sums_by_name_and_scope() {
    let stat = |name: &str, scope: &str, count, total, constant| FixtureStat {
        name: name.into(),
        scope: scope.into(),
        count,
        total,
        constant,
        repeated: false,
        redundant: 0.0,
        fingerprint: constant.then(|| "v".to_string()),
    };
    let merged = merge_fixtures(vec![
        stat("db", "session", 2, 1.0, false),
        stat("db", "session", 3, 0.5, false), // same key => summed
        stat("db", "function", 1, 0.25, true), // different scope => distinct
        stat("cache", "session", 4, 2.0, false),
        // constant in one worker, NOT in another => merged non-constant.
        stat("cfg", "function", 5, 0.5, true),
        stat("cfg", "function", 5, 0.5, false),
        // constant in one worker; another ran it once (reports true) =>
        // still constant, the light worker does not veto.
        stat("key", "function", 5, 0.5, true),
        stat("key", "function", 1, 0.1, true),
    ]);
    assert_eq!(merged.len(), 5);
    let db_session = merged
        .iter()
        .find(|f| f.name == "db" && f.scope == "session")
        .unwrap();
    assert_eq!(db_session.count, 5);
    assert!((db_session.total - 1.5).abs() < 1e-9);
    // One dissenting worker vetoes the promotion candidacy.
    let cfg = merged.iter().find(|f| f.name == "cfg").unwrap();
    assert!(!cfg.constant);
    let key = merged.iter().find(|f| f.name == "key").unwrap();
    assert!(key.constant);
    assert_eq!(key.count, 6);
}

#[test]
fn merge_fixtures_keeps_per_session_promotion_evidence() {
    let stat = |count, total, constant, repeated, redundant| FixtureStat {
        name: "f".into(),
        scope: "function".into(),
        count,
        total,
        constant,
        repeated,
        redundant,
        fingerprint: constant.then(|| "v".to_string()),
    };
    // `--dist loadfile`: one session ran it 12x (11s redundant), others
    // never touched it. The saving is that session's, not diluted by -n.
    let pinned = merge_fixtures(vec![stat(12, 12.0, true, true, 11.0)]);
    assert!(pinned[0].repeated);
    assert!((pinned[0].redundant - 11.0).abs() < 1e-9);

    // Five one-call sessions (a respawned worker): count 5 > 4 workers, but
    // no session compared two values, so there is no evidence.
    let respawn = merge_fixtures((0..5).map(|_| stat(1, 1.0, true, false, 0.0)).collect());
    assert_eq!(respawn[0].count, 5);
    assert!(respawn[0].constant && !respawn[0].repeated);
    assert_eq!(respawn[0].redundant, 0.0);

    // Spread load: the largest per-session saving wins.
    let spread = merge_fixtures(vec![
        stat(10, 1.0, true, true, 0.9),
        stat(6, 0.6, true, true, 0.5),
    ]);
    assert!((spread[0].redundant - 0.9).abs() < 1e-9);

    // Constant within each worker but a different value per worker (e.g.
    // derived from request.module under --dist loadfile): not constant.
    let mut a = stat(3, 0.3, true, true, 0.2);
    let mut b = stat(3, 0.3, true, true, 0.2);
    a.fingerprint = Some("mod_a".into());
    b.fingerprint = Some("mod_b".into());
    let per_worker = merge_fixtures(vec![a, b]);
    assert!(!per_worker[0].constant);
}

#[test]
fn quarantine_note_counts_and_stays_silent_at_zero() {
    assert_eq!(quarantine_note(0), None);
    assert!(quarantine_note(1).unwrap().contains("1 failure above is"));
    assert!(quarantine_note(3).unwrap().contains("3 failures above are"));
}

#[test]
fn stopping_banner_matches_pytest_wording() {
    assert_eq!(
        stopping_banner(1),
        "!!!!!!!!!! stopping after 1 failures !!!!!!!!!!"
    );
    assert!(stopping_banner(3).contains("stopping after 3 failures"));
}

#[test]
fn warn_cov_only_in_addopts_fires_only_in_the_pool_without_cli_cov() {
    let warns = |cli, eff, pooled| {
        let mut buf = Vec::new();
        warn_cov_only_in_addopts(&mut buf, cli, eff, pooled);
        !buf.is_empty()
    };
    assert!(warns(false, true, true));
    // --cov on the command line: rstest combines and reports.
    assert!(!warns(true, true, true));
    // In-process session: pytest-cov reports on its own.
    assert!(!warns(false, true, false));
    assert!(!warns(false, false, true));
}

#[test]
fn warn_doctor_gate_passthrough_fires_only_when_gated_and_passthrough() {
    // Gate set + passthrough: the one case that warns.
    let mut buf = Vec::new();
    warn_doctor_gate_passthrough(&mut buf, false, true);
    assert!(utf8(buf).contains("--doctor-fail-on is ignored under -s/--pdb/--co"));
    // No gate, or not passthrough => silent.
    let mut buf = Vec::new();
    warn_doctor_gate_passthrough(&mut buf, true, true);
    assert!(buf.is_empty());
    let mut buf = Vec::new();
    warn_doctor_gate_passthrough(&mut buf, false, false);
    assert!(buf.is_empty());
}

#[test]
fn validate_regress_ratio_requires_greater_than_one() {
    assert!(validate_regress_ratio(1.5).is_ok());
    // 1.0 and below are rejected (a regression must be strictly slower).
    assert!(validate_regress_ratio(1.0).is_err());
    assert!(validate_regress_ratio(0.5).is_err());
    let err = validate_regress_ratio(0.9).unwrap_err().to_string();
    assert!(err.contains("must be > 1.0"), "got {err}");
}

#[test]
fn covtool_command_scrubs_the_remote_cache_token() {
    // covtool loads the project's coverage plugins, so a pull request's
    // code must not be able to read the shared cache's write token.
    let cmd = covtool_command(std::path::Path::new("python"), &[]);
    let removed = cmd
        .get_envs()
        .any(|(k, v)| k == "RSTEST_CACHE_REMOTE_TOKEN" && v.is_none());
    assert!(removed, "covtool inherits RSTEST_CACHE_REMOTE_TOKEN");
}

/// Each gate on its own, so the fold is checked per field.
fn each_breach() -> Vec<(&'static str, GateVerdicts)> {
    let none = GateVerdicts::default();
    vec![
        (
            "coverage",
            GateVerdicts {
                coverage: true,
                ..none
            },
        ),
        (
            "diff_coverage",
            GateVerdicts {
                diff_coverage: true,
                ..none
            },
        ),
        (
            "doctor",
            GateVerdicts {
                doctor: true,
                ..none
            },
        ),
        (
            "leaks",
            GateVerdicts {
                leaks: true,
                ..none
            },
        ),
        (
            "durations_regress",
            GateVerdicts {
                durations_regress: true,
                ..none
            },
        ),
    ]
}

#[test]
fn gate_verdicts_each_breach_turns_a_green_run_red() {
    for (name, v) in each_breach() {
        assert_eq!(v.exit_code(0), 1, "{name}");
    }
}

#[test]
fn gate_verdicts_never_rewrite_a_red_run() {
    // Failed tests, interrupted, internal error, usage error, nothing
    // collected, and anything else non-zero pass through as they were.
    let all = GateVerdicts {
        coverage: true,
        diff_coverage: true,
        doctor: true,
        leaks: true,
        durations_regress: true,
    };
    for base in [1, 2, 3, 4, 5, 137, -1] {
        assert_eq!(all.exit_code(base), base, "all breached, base {base}");
        assert_eq!(
            GateVerdicts::default().exit_code(base),
            base,
            "none, base {base}"
        );
        for (name, v) in each_breach() {
            assert_eq!(v.exit_code(base), base, "{name}, base {base}");
        }
    }
    assert_eq!(all.exit_code(0), 1);
}

#[test]
fn gate_verdicts_without_a_breach_keep_a_green_run() {
    assert_eq!(GateVerdicts::default().exit_code(0), 0);
}

#[test]
fn cov_failed_on_a_nonzero_covtool_exit_only() {
    let mut sink = Vec::new();
    assert!(cov_failed(&mut sink, Ok(false)));
    assert!(!cov_failed(&mut sink, Ok(true)));
    assert!(sink.is_empty());
    // Spawn error warns but never fails the run.
    let mut buf = Vec::new();
    assert!(!cov_failed(&mut buf, Err("no python".into())));
    assert!(utf8(buf).contains("coverage reporting failed to run: no python"));
}

#[test]
fn diff_cov_gate_breaches_below_threshold() {
    let (breached, msg) = diff_cov_gate(Some(50.0), 80.0);
    assert!(breached);
    assert!(msg.contains("diff coverage 50.0% is below 80%"), "{msg}");
    let (breached, msg) = diff_cov_gate(Some(100.0), 80.0);
    assert!(!breached);
    assert!(msg.contains("meets 80%"), "{msg}");
}

#[test]
fn diff_cov_gate_meets_threshold_passes() {
    let (breached, msg) = diff_cov_gate(Some(80.0), 80.0);
    assert!(!breached);
    assert!(msg.contains("meets 80%"), "{msg}");
    // Exactly-at with float slop (e.g. 79.9999996) still counts as meeting.
    let (breached, _) = diff_cov_gate(Some(80.0 - 1e-10), 80.0);
    assert!(!breached);
}

#[test]
fn build_diff_lines_warns_and_yields_none_on_git_error() {
    let mut buf = Vec::new();
    let out = build_diff_lines(&mut buf, Err(anyhow::anyhow!("bad rev")));
    assert!(out.is_none());
    assert!(utf8(buf).contains("--cov-diff-fail-under: bad rev"));
}

#[test]
fn build_diff_lines_writes_normalized_map_on_ok() {
    let mut map = std::collections::BTreeMap::new();
    map.insert(std::path::PathBuf::from("pkg/mod.py"), vec![1u32, 2]);
    let mut buf = Vec::new();
    let (lines_path, out_path) = build_diff_lines(&mut buf, Ok(map)).unwrap();
    assert!(buf.is_empty());
    let written = std::fs::read(&lines_path).unwrap();
    let smap: std::collections::BTreeMap<String, Vec<u32>> =
        serde_json::from_slice(&written).unwrap();
    assert_eq!(smap.get("pkg/mod.py"), Some(&vec![1, 2]));
    // out_path is only a name for covtool to fill; it must not exist yet.
    assert!(!out_path.exists());
    std::fs::remove_file(&lines_path).ok();
}

#[test]
fn apply_diff_cov_gate_reads_pct_and_warns() {
    let path =
        std::env::temp_dir().join(format!("rstest-diffcov-test-{}.json", std::process::id()));
    std::fs::write(&path, br#"{"pct": 40.0}"#).unwrap();
    let mut buf = Vec::new();
    // 40% below an 80% bar breaches.
    assert!(apply_diff_cov_gate(&mut buf, &path, 80.0));
    assert!(utf8(buf).contains("diff coverage 40.0% is below 80%"));
    std::fs::remove_file(&path).ok();
}

#[test]
fn apply_diff_cov_gate_missing_file_scores_none() {
    let path = std::env::temp_dir().join(format!(
        "rstest-diffcov-missing-{}.json",
        std::process::id()
    ));
    std::fs::remove_file(&path).ok();
    let mut buf = Vec::new();
    // No result file => None pct => reported, never failed.
    assert!(!apply_diff_cov_gate(&mut buf, &path, 80.0));
    assert!(utf8(buf).contains("no added executable lines to score"));
}

#[test]
fn copy_diff_cov_json_copies_result_to_dst() {
    let dir = std::env::temp_dir();
    let src = dir.join(format!("rstest-diffcov-src-{}.json", std::process::id()));
    let dst = dir.join(format!("rstest-diffcov-dst-{}.json", std::process::id()));
    std::fs::write(&src, br#"{"pct": 90.0}"#).unwrap();
    std::fs::remove_file(&dst).ok();
    let mut buf = Vec::new();
    copy_diff_cov_json(&mut buf, &src, &dst);
    // Success is silent; the destination now holds the scored result.
    assert!(utf8(buf).is_empty());
    assert_eq!(std::fs::read(&dst).unwrap(), br#"{"pct": 90.0}"#);
    std::fs::remove_file(&src).ok();
    std::fs::remove_file(&dst).ok();
}

#[test]
fn copy_diff_cov_json_missing_src_warns() {
    let dir = std::env::temp_dir();
    let src = dir.join(format!("rstest-diffcov-nosrc-{}.json", std::process::id()));
    let dst = dir.join(format!("rstest-diffcov-nodst-{}.json", std::process::id()));
    // No source => copy errors => warn, never gate.
    std::fs::remove_file(&src).ok();
    std::fs::remove_file(&dst).ok();
    let mut buf = Vec::new();
    copy_diff_cov_json(&mut buf, &src, &dst);
    assert!(utf8(buf).contains("could not write --cov-diff-json"));
    assert!(!dst.exists());
}

#[test]
fn diff_cov_gate_none_reports_nothing_scored_without_failing() {
    let (breached, msg) = diff_cov_gate(None, 80.0);
    assert!(!breached);
    assert!(msg.contains("no added executable lines to score"), "{msg}");
}

fn segment(durations: usize, events: usize) -> crate::remote::Segment {
    use crate::remote::{FlakeEvent, FlakeKind, Segment};
    Segment {
        scope_costs: Default::default(),
        setups: Default::default(),
        schema: 1,
        id: "seg".into(),
        generated_at: 0,
        durations: (0..durations).map(|i| (format!("t{i}"), 0.1)).collect(),
        flake_events: (0..events)
            .map(|i| FlakeEvent {
                nodeid: format!("t{i}"),
                kind: FlakeKind::Flaky,
            })
            .collect(),
        cov_index: Default::default(),
        history: None,
        green: None,
    }
}

#[test]
fn report_push_result_prints_counts_on_ok_and_warns_on_err() {
    // Ok: a success line carrying the segment's counts.
    let mut buf = Vec::new();
    report_push_result(&mut buf, Ok(()), &segment(2, 1), "s3://bucket");
    let out = utf8(buf);
    assert!(out.contains("pushed segment (2 duration(s), 1 event(s), 0 covered file(s))"));
    assert!(out.contains("s3://bucket"));
    // Err: a warning, never a panic or gate.
    let mut buf = Vec::new();
    report_push_result(
        &mut buf,
        Err(anyhow::anyhow!("network down")),
        &segment(0, 0),
        "s3://bucket",
    );
    assert!(utf8(buf).contains("cache: push failed: network down"));
}

#[test]
fn resolve_compact_threshold_flag_then_env() {
    let held = test_env::lock();
    use crate::cli::Cli;
    use clap::Parser;
    let mut cli = Cli::parse_from(["rstest"]);
    assert_eq!(
        resolve_compact_threshold(cli.cache_compact_threshold).unwrap(),
        None
    );
    cli.cache_compact_threshold = Some(7);
    assert_eq!(
        resolve_compact_threshold(cli.cache_compact_threshold).unwrap(),
        Some(7)
    ); // flag wins

    let mut cli2 = Cli::parse_from(["rstest"]);
    cli2.cache_compact_threshold = None;
    let _env = test_env::set_var(&held, "RSTEST_CACHE_COMPACT_THRESHOLD", "3");
    assert_eq!(
        resolve_compact_threshold(cli2.cache_compact_threshold).unwrap(),
        Some(3)
    ); // env fallback
       // A non-numeric env is a hard error, never a silent None (feature-off).
    let _env = test_env::set_var(&held, "RSTEST_CACHE_COMPACT_THRESHOLD", "notnum");
    assert!(resolve_compact_threshold(cli2.cache_compact_threshold).is_err());
}

fn auto_compact_root(label: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("rstest-autocompact-{}-{label}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn seed_segments(t: &crate::remote::DirTransport, n: u64) {
    for i in 0..n {
        let mut s = segment(1, 0);
        s.id = format!("s{i}");
        s.generated_at = i;
        crate::remote::push(t, &s).unwrap();
    }
}

#[test]
fn maybe_auto_compact_folds_when_over_threshold() {
    let _held = test_env::lock();
    // 3 loose segments, threshold 2 => compaction fires. No env retention
    // window, so all fold into a fresh base and are pruned.
    use crate::cli::Cli;
    use crate::remote::{DirTransport, Transport};
    use clap::Parser;
    let root = auto_compact_root("over");
    let t = DirTransport::new(&root);
    seed_segments(&t, 3);
    let mut cli = Cli::parse_from(["rstest"]);
    cli.cache_compact_threshold = Some(2);
    maybe_auto_compact(
        cli.cache_compact_threshold,
        &t,
        "dir",
        &mut Sink::captured().0,
    );
    assert!(t.read_base().unwrap().is_some(), "base written");
    assert!(
        t.list_segment_ids().unwrap().is_empty(),
        "all folded (no retention window)"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn maybe_auto_compact_noop_at_or_under_threshold() {
    let _held = test_env::lock();
    // 2 segments, threshold 2 => count (2) is not > 2, no compaction.
    use crate::cli::Cli;
    use crate::remote::{DirTransport, Transport};
    use clap::Parser;
    let root = auto_compact_root("under");
    let t = DirTransport::new(&root);
    seed_segments(&t, 2);
    let mut cli = Cli::parse_from(["rstest"]);
    cli.cache_compact_threshold = Some(2);
    maybe_auto_compact(
        cli.cache_compact_threshold,
        &t,
        "dir",
        &mut Sink::captured().0,
    );
    assert!(t.read_base().unwrap().is_none(), "no base written");
    assert_eq!(t.list_segment_ids().unwrap().len(), 2, "segments intact");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn maybe_auto_compact_off_without_threshold() {
    let _held = test_env::lock();
    // No flag, no env => feature off, never touches the remote.
    use crate::cli::Cli;
    use crate::remote::{DirTransport, Transport};
    use clap::Parser;
    let root = auto_compact_root("off");
    let t = DirTransport::new(&root);
    seed_segments(&t, 5);
    let cli = Cli::parse_from(["rstest"]);
    maybe_auto_compact(
        cli.cache_compact_threshold,
        &t,
        "dir",
        &mut Sink::captured().0,
    );
    assert!(t.read_base().unwrap().is_none());
    assert_eq!(t.list_segment_ids().unwrap().len(), 5);
    let _ = std::fs::remove_dir_all(&root);
}

/// Transport whose failures are toggled per method, to drive the
/// best-effort auto-compact error branches without a real remote.
struct BrokenTransport {
    ids: Vec<String>,
    list_fails: bool,
    base_fails: bool,
}

impl crate::remote::Transport for BrokenTransport {
    fn list_segment_ids(&self) -> anyhow::Result<Vec<String>> {
        if self.list_fails {
            anyhow::bail!("boom-list");
        }
        Ok(self.ids.clone())
    }
    fn read_segment(&self, _id: &str) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(Some(Vec::new()))
    }
    fn read_base(&self) -> anyhow::Result<Option<Vec<u8>>> {
        if self.base_fails {
            anyhow::bail!("boom-base");
        }
        Ok(None)
    }
    fn write_segment(&self, _id: &str, _bytes: &[u8]) -> anyhow::Result<()> {
        Ok(())
    }
    fn write_base(&self, _bytes: &[u8]) -> anyhow::Result<()> {
        Ok(())
    }
    fn delete_segment(&self, _id: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

#[test]
fn maybe_auto_compact_warns_when_listing_fails() {
    let _held = test_env::lock();
    // A failed segment listing is non-fatal: warn and return, never touch
    // the retention/compaction path.
    use crate::cli::Cli;
    use clap::Parser;
    let t = BrokenTransport {
        ids: Vec::new(),
        list_fails: true,
        base_fails: false,
    };
    let mut cli = Cli::parse_from(["rstest"]);
    cli.cache_compact_threshold = Some(0);
    let (mut sink, cap) = Sink::captured();
    maybe_auto_compact(cli.cache_compact_threshold, &t, "dir", &mut sink);
    assert!(cap.err().contains("listing failed"), "got: {}", cap.err());
}

#[test]
fn maybe_auto_compact_warns_on_bad_retention_env() {
    let held = test_env::lock();
    // count over threshold, but RSTEST_CACHE_KEEP_LAST is unparseable =>
    // skip with a warning rather than fold everything.
    use crate::cli::Cli;
    use crate::remote::DirTransport;
    use clap::Parser;
    let root = auto_compact_root("badenv");
    let t = DirTransport::new(&root);
    seed_segments(&t, 3);
    let mut cli = Cli::parse_from(["rstest"]);
    cli.cache_compact_threshold = Some(2);
    let _env = test_env::set_var(&held, "RSTEST_CACHE_KEEP_LAST", "notnum");
    let (mut sink, cap) = Sink::captured();
    maybe_auto_compact(cli.cache_compact_threshold, &t, "dir", &mut sink);
    assert!(
        cap.err().contains("bad retention env"),
        "got: {}",
        cap.err()
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn maybe_auto_compact_warns_when_compaction_fails() {
    let held = test_env::lock();
    // Over threshold, retention env clean, but the compaction read fails =>
    // non-fatal warning, no panic.
    use crate::cli::Cli;
    use clap::Parser;
    let _env = test_env::remove_var(&held, "RSTEST_CACHE_KEEP_LAST");
    let t = BrokenTransport {
        ids: vec!["a".into(), "b".into()],
        list_fails: false,
        base_fails: true,
    };
    let mut cli = Cli::parse_from(["rstest"]);
    cli.cache_compact_threshold = Some(0);
    let (mut sink, cap) = Sink::captured();
    maybe_auto_compact(cli.cache_compact_threshold, &t, "dir", &mut sink);
    assert!(
        cap.err().contains("auto-compact failed"),
        "got: {}",
        cap.err()
    );
}

#[test]
fn maybe_auto_compact_warns_on_bad_threshold() {
    let held = test_env::lock();
    // An unparseable threshold env is non-fatal: warn and return before
    // ever touching the transport.
    use crate::cli::Cli;
    use clap::Parser;
    let t = BrokenTransport {
        ids: Vec::new(),
        // list must never be reached; make it explode if it is.
        list_fails: true,
        base_fails: false,
    };
    let mut cli = Cli::parse_from(["rstest"]);
    cli.cache_compact_threshold = None;
    let _env = test_env::set_var(&held, "RSTEST_CACHE_COMPACT_THRESHOLD", "notnum");
    let (mut sink, cap) = Sink::captured();
    maybe_auto_compact(cli.cache_compact_threshold, &t, "dir", &mut sink);
    assert!(cap.err().contains("bad threshold"), "got: {}", cap.err());
}

#[test]
fn maybe_auto_compact_skips_when_keep_last_ge_threshold() {
    let held = test_env::lock();
    // Over threshold, but a keep-last window >= threshold pins the loose
    // set above it, so folding would run every push. Skip with a warning
    // rather than thrash; segments stay intact.
    use crate::cli::Cli;
    use crate::remote::{DirTransport, Transport};
    use clap::Parser;
    let root = auto_compact_root("keepge");
    let t = DirTransport::new(&root);
    seed_segments(&t, 3);
    let mut cli = Cli::parse_from(["rstest"]);
    cli.cache_compact_threshold = Some(2);
    let _env = test_env::set_var(&held, "RSTEST_CACHE_KEEP_LAST", "2"); // keep (2) >= threshold (2)
    let (mut sink, cap) = Sink::captured();
    maybe_auto_compact(cli.cache_compact_threshold, &t, "dir", &mut sink);
    assert!(cap.err().contains("keep-last window"), "got: {}", cap.err());
    assert!(t.read_base().unwrap().is_none(), "no base written");
    assert_eq!(t.list_segment_ids().unwrap().len(), 3, "segments intact");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn write_report_json_writes_only_when_requested() {
    let run = Run::default();
    let meta = build_run_meta(Instant::now(), 0, 1_700_000_000, 2);
    // None => no write, no error.
    write_report_json(None, &run, &meta).unwrap();
    // Some => snapshot written to the path.
    let path = std::env::temp_dir().join(format!("rstest-reportjson-{}.json", std::process::id()));
    write_report_json(Some(&path), &run, &meta).unwrap();
    assert!(path.exists(), "report-json snapshot not written");
    std::fs::remove_file(&path).ok();
}

#[test]
fn results_bar_line_tallies_pass_fail_other() {
    let mut counts: std::collections::BTreeMap<&'static str, u64> = [
        ("passed", 3),
        ("failed", 1),
        ("errors", 1),
        ("collect_errors", 0),
        ("skipped", 2),
        ("xfailed", 0),
        ("xpassed", 0),
    ]
    .into();
    // 3 passed, 2 fail (failed+errors), 2 other (skipped) => 7 total.
    let line = results_bar_line(&counts, 1.23, &plain_palette());
    assert!(line.contains("Results (1.23s):"), "got {line}");
    assert!(line.contains("7/7"), "got {line}");
    // Zeroing everything gives 0/0 without panicking on the index lookups.
    for v in counts.values_mut() {
        *v = 0;
    }
    assert!(results_bar_line(&counts, 0.0, &plain_palette()).contains("0/0"));
}

#[test]
fn finalize_output_streams_sessionfinish_in_any_mode() {
    // A --stream-json side channel gets the closing sessionfinish envelope
    // even under a human output mode (here Dots), independent of the
    // stdout-facing --output json path.
    let mut outcome = pool::PoolOutcome {
        fixture_groups: Vec::new(),
        run: Run::default(),
        prog: progress::Progress::default(),
        fixtures: vec![],
        warnings: vec![],
        cache_dir: None,
        exitstatus: 0,
        collection_hash: None,
        collection_size: 0,
        startup_seconds: 0.0,
        fork_prewarmed: false,
        warm_record: Default::default(),
        warm: None,
        peak_rss: None,
        sources: Default::default(),
        collect_seconds: None,
        lazy: false,
        exiting: Vec::new(),
    };
    let (mut sink, _cap) = Sink::captured();
    let stream = sink.attach_captured_stream();
    finalize_output(
        &mut outcome,
        false,
        progress::Mode::Dots,
        None,
        false,
        Instant::now(),
        &mut sink,
    );
    let text = String::from_utf8(stream.lock().unwrap().clone()).unwrap();
    let last: serde_json::Value = serde_json::from_str(text.lines().next_back().unwrap()).unwrap();
    assert_eq!(last["event"], "sessionfinish");
    assert_eq!(last["exitstatus"], 0);
    assert!(last["counts"].is_object());
}

#[test]
fn write_teamcity_flaky_emits_only_for_reruns() {
    // A flaky test => a service message on the stream.
    let mut buf = Vec::new();
    write_teamcity_flaky(&mut buf, &[("t.py::a".to_string(), 2)]);
    let out = utf8(buf);
    assert!(out.contains("##teamcity[message"), "got {out}");
    assert!(out.contains("flaky: t.py::a"), "got {out}");
    // No flaky tests => nothing written.
    let mut buf = Vec::new();
    write_teamcity_flaky(&mut buf, &[]);
    assert!(buf.is_empty());
}

#[test]
fn print_warnings_summary_matches_pytest() {
    let warn = |location: &str, text: &str, count| WarningEntry {
        when: "runtest".into(),
        category: "UserWarning".into(),
        message: "careful".into(),
        filename: "/abs/t.py".into(),
        lineno: 3,
        count,
        location: location.into(),
        text: text.into(),
    };
    let careful = "/abs/t.py:3: UserWarning: careful\n  warnings.warn(\"careful\")\n";
    let mut buf = Vec::new();
    // Two workers reporting the same warning from different tests: one
    // block, each test's nodeid above the indented text and source line.
    print_warnings_summary(
        &mut buf,
        &[
            warn("t.py::test_a", careful, 1),
            warn("t.py::test_b", careful, 1),
        ],
        &plain_palette(),
    );
    assert_eq!(
        utf8(buf),
        "\n=========== warnings summary ===========\n\
             t.py::test_a\n\
             t.py::test_b\n  \
             /abs/t.py:3: UserWarning: careful\n    \
             warnings.warn(\"careful\")\n\
             \n\
             -- Docs: https://docs.pytest.org/en/stable/how-to/capture-warnings.html\n"
    );
    // 10+ locations collapse to per-file counts, as pytest does.
    let mut buf = Vec::new();
    print_warnings_summary(
        &mut buf,
        &[
            warn("t.py::test_a", careful, 9),
            warn("u.py::test_c", careful, 1),
        ],
        &plain_palette(),
    );
    let out = utf8(buf);
    assert!(
        out.contains("t.py: 9 warnings\nu.py: 1 warning\n  /abs/t.py:3"),
        "{out}"
    );
    // A warning with no location prints its text unindented.
    let mut buf = Vec::new();
    print_warnings_summary(&mut buf, &[warn("", careful, 1)], &plain_palette());
    assert!(utf8(buf).contains("summary ===========\n/abs/t.py:3: UserWarning"));

    // Empty input => nothing at all.
    let mut buf = Vec::new();
    print_warnings_summary(&mut buf, &[], &plain_palette());
    assert!(buf.is_empty());
}
