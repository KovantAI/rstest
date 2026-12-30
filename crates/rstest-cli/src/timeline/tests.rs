use super::*;

fn journal(assignment: &[&[&str]], timeline: Option<Timeline>) -> Journal {
    let mut j = Journal::record(
        "r1".into(),
        assignment.len(),
        "load".into(),
        None,
        vec![],
        None,
        0,
        assignment
            .iter()
            .map(|w| w.iter().map(|s| s.to_string()).collect())
            .collect(),
    );
    j.timeline = timeline;
    j
}

fn two_workers() -> Journal {
    journal(
        &[&["t.py::a", "t.py::b"], &["t.py::c"]],
        Some(Timeline {
            pool_ms: 10_000,
            ready_ms: vec![1_000, 2_000],
            spans: vec![vec![[1_000, 5_000], [5_000, 9_500]], vec![[2_000, 4_000]]],
            untracked: 0,
        }),
    )
}

#[test]
fn renders_rows_footer_and_longest_test() {
    let j = two_workers();
    // 26 columns: "gw0 |" + 20 buckets of 0.5 s + "|".
    let lines = render(&doc(&j, j.timeline.as_ref().unwrap()), 26);
    assert_eq!(
        lines,
        vec![
            "run r1: 2 workers, 10.0s pool wall time, one column = 0.50s",
            "gw0 |..################# |",
            "gw1 |....####            |",
            "",
            "gw0  85% busy     2 tests  ready 1.0s  idle tail 0.5s",
            "gw1  20% busy     1 tests  ready 2.0s  idle tail 6.0s",
            "longest test: 4.5s on gw0: t.py::b",
        ]
    );
}

#[test]
fn a_shards_timeline_names_the_shard() {
    let mut j = two_workers();
    let tl = j.timeline.clone().unwrap();
    assert!(serde_json::to_value(doc(&j, &tl))
        .unwrap()
        .get("shard")
        .is_none());
    j.shard = Some("2/3".into());
    let d = doc(&j, &tl);
    assert!(render(&d, 26)[0].starts_with("run r1 (shard 2/3): 2 workers"));
    assert_eq!(serde_json::to_value(&d).unwrap()["shard"], "2/3");
}

#[test]
fn partly_busy_and_sub_ms_buckets_show_plus() {
    let j = journal(
        &[&["a", "b"], &["c"]],
        Some(Timeline {
            pool_ms: 1_000,
            ready_ms: vec![0, 0],
            // a fills a fifth of bucket 0; b takes 0 ms in bucket 5.
            spans: vec![vec![[0, 20], [500, 500]], vec![[0, 1_000]]],
            untracked: 2,
        }),
    );
    let lines = render(&doc(&j, j.timeline.as_ref().unwrap()), 16);
    assert_eq!(lines[1], "gw0 |+    +    |");
    assert_eq!(lines[2], "gw1 |##########|");
    assert_eq!(
        lines.last().unwrap(),
        "2 rerun or redistributed attempt(s) not drawn; their time shows as idle"
    );
}

#[test]
fn recorder_keeps_spans_one_to_one_with_the_assignment() {
    let mut r = Recorder::new(2, Instant::now());
    r.seen(0);
    r.start(0, "a".into());
    r.done(0);
    r.untracked(); // a rerun attempt
    r.done(0); // its done: no open span, nothing changes
    r.start(1, "b".into());
    r.start(1, "c".into()); // respawn after a crash: b closes here
    let (assignment, tl) = r.finish(); // c closes here
    assert_eq!(assignment, vec![vec!["a"], vec!["b", "c"]]);
    assert_eq!(tl.spans.iter().map(Vec::len).collect::<Vec<_>>(), [1, 2]);
    assert_eq!(tl.untracked, 1);
    for (w, spans) in tl.spans.iter().enumerate() {
        for [a, b] in spans {
            assert!(
                a <= b && *b <= tl.pool_ms,
                "gw{w}: {a}..{b} in {}",
                tl.pool_ms
            );
        }
    }
}

#[test]
fn an_empty_recorder_ignores_every_call() {
    let mut r = Recorder::new(0, Instant::now());
    r.seen(3);
    r.start(3, "a".into());
    r.done(3);
    let (assignment, tl) = r.finish();
    assert!(assignment.is_empty() && tl.spans.is_empty());
}

#[test]
fn a_journal_without_a_timeline_says_so_and_still_loads() {
    let dir = std::env::temp_dir().join(format!(
        "rstest-timeline-{}",
        crate::time::now_epoch_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("old.json");
    let mut old = serde_json::to_value(journal(&[&["a"], &["b"]], None)).unwrap();
    assert!(old.get("timeline").is_none(), "None is not written");
    old["rstest_version"] = "0.14.0".into();
    std::fs::write(&file, old.to_string()).unwrap();
    assert!(
        crate::replay::load(None, Some(&file)).is_ok(),
        "replay still reads it"
    );
    let (mut sink, cap) = Sink::captured();
    assert_eq!(
        run_timeline(&mut sink, None, Some(&file), false).unwrap(),
        0
    );
    assert!(cap.out().contains("has no timeline"), "{}", cap.out());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn json_reads_the_journal_file() {
    let dir = std::env::temp_dir().join(format!(
        "rstest-timeline-{}",
        crate::time::now_epoch_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("ci.json");
    std::fs::write(&file, serde_json::to_vec(&two_workers()).unwrap()).unwrap();
    let (mut sink, cap) = Sink::captured();
    assert_eq!(
        run_timeline(&mut sink, Some("ignored"), Some(&file), true).unwrap(),
        0
    );
    let v: serde_json::Value = serde_json::from_str(&cap.out()).unwrap();
    assert_eq!(v["schema"], 1);
    assert_eq!(v["pool_seconds"], 10.0);
    assert_eq!(v["workers_detail"][0]["spans"][1]["nodeid"], "t.py::b");
    assert_eq!(v["workers_detail"][0]["spans"][1]["stop"], 9.5);
    assert_eq!(v["workers_detail"][1]["idle_tail_seconds"], 6.0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_routes_timeline_flags_and_rejects_them_without_it() {
    use crate::cli::{Cli, Command};
    use clap::Parser;
    let cli = Cli::parse_from([
        "rstest",
        "report",
        "--timeline",
        "uid1",
        "--journal",
        "f.json",
        "--json",
    ]);
    assert!(matches!(
        cli.command,
        Some(Command::Report { timeline: true, json: true, run_id: Some(ref id), journal: Some(_), .. }) if id == "uid1"
    ));
    for bad in [
        &["rstest", "report", "uid1"][..],
        &["rstest", "report", "--json"],
        &["rstest", "report", "--timeline", "--out", "r.html"],
    ] {
        assert!(
            Cli::try_parse_from(bad).is_err(),
            "{bad:?} should not parse"
        );
    }
}
