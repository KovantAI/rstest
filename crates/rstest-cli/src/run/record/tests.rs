use super::{
    maybe_auto_compact, merged_lastfailed, report_push_result, resolve_compact_threshold,
    write_report_json,
};
use crate::reporting::report::Run;
use crate::reporting::sink::Sink;
use crate::run::gates::build_run_meta;
use crate::test_env;
use std::time::Instant;

fn utf8(buf: Vec<u8>) -> String {
    String::from_utf8(buf).unwrap()
}

fn segment(durations: usize, events: usize) -> crate::remote::Segment {
    use crate::remote::{FlakeEvent, FlakeKind, Segment};
    Segment {
        scope_costs: Default::default(),
        setups: Default::default(),
        teardowns: Default::default(),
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
