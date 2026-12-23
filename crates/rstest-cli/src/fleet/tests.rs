use std::collections::HashMap;
use std::path::PathBuf;

use super::*;
use crate::remote::{DirTransport, Segment, SEGMENT_SCHEMA};
use crate::reporting::history::{outcome_code, Entry, RunCost, RunMeta, RunSlice};

fn spec(name: &str) -> Spec {
    Spec {
        name: name.into(),
        remote: format!("./{name}"),
    }
}

fn meta(seq: u64, wall: Option<f32>) -> RunMeta {
    RunMeta {
        seq,
        id: format!("r{seq}"),
        epoch: 100 * (seq + 1),
        commit: Some("c0".into()),
        env: String::new(),
        fixtures: Vec::new(),
        cost: wall.map(|wall| RunCost {
            wall,
            workers: 2,
            cores: 2,
            busy: vec![wall, wall],
            cpu: None,
        }),
    }
}

fn entry(run: u64, c: char, call: f32) -> Entry {
    Entry {
        run,
        outcome: outcome_code(if c == 'f' { "failed" } else { "passed" }).unwrap(),
        call: Some(call),
        setup: 0.0,
    }
}

/// One run per strip char; `walls[i]` is run i's wall (`None`: pre-schema-4).
fn history(walls: &[Option<f32>], tests: &[(&str, &str, f32)]) -> History {
    let mut h = History::default();
    for (seq, w) in walls.iter().enumerate() {
        h.runs.push(meta(seq as u64, *w));
    }
    for (id, strip, call) in tests {
        let s = strip
            .chars()
            .enumerate()
            .map(|(i, c)| entry(i as u64, c, *call))
            .collect();
        h.tests.insert(id.to_string(), s);
    }
    h
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[test]
fn spec_names_split_only_before_a_remote() {
    let got = parse_specs(&strings(&[
        "a=./x",
        "./y",
        "s3://b/libs-core/",
        "n=s3://b/p",
        "./dir/k=v",
    ]))
    .unwrap();
    let pairs: Vec<(&str, &str)> = got
        .iter()
        .map(|s| (s.name.as_str(), s.remote.as_str()))
        .collect();
    assert_eq!(
        pairs,
        [
            ("a", "./x"),
            ("y", "./y"),
            ("libs-core", "s3://b/libs-core/"),
            ("n", "s3://b/p"),
            ("k=v", "./dir/k=v"),
        ]
    );
}

#[test]
fn duplicate_suite_names_are_refused() {
    let e = parse_specs(&strings(&["s3://a/core", "s3://b/core"])).unwrap_err();
    assert!(e.to_string().contains("`core`"), "{e}");
    assert!(parse_specs(&strings(&["a=s3://a/core", "s3://b/core"])).is_ok());
}

#[test]
fn suites_rank_by_median_wall_and_fall_back_to_test_time() {
    let fast = history(
        &[Some(10.0), Some(12.0), Some(11.0)],
        &[("t::a", "ppp", 1.0)],
    );
    let slow = history(&[Some(90.0), Some(100.0)], &[("t::a", "pp", 1.0)]);
    // Schema-3 runs: no wall, so summed call seconds (2 tests x 20s).
    let old = history(&[None, None], &[("t::a", "pp", 20.0), ("t::b", "pp", 20.0)]);
    let r = gather(
        vec![
            (spec("fast"), Ok(fast)),
            (spec("gone"), Err("boom".into())),
            (spec("empty"), Ok(History::default())),
            (spec("old"), Ok(old)),
            (spec("slow"), Ok(slow)),
        ],
        3,
        50,
    );
    let names: Vec<&str> = r.suites.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["slow", "old", "fast", "empty", "gone"]);
    let by = |n: &str| r.suites.iter().find(|s| s.name == n).unwrap();
    assert_eq!(by("slow").median_wall_seconds, Some(95.0));
    assert_eq!(by("fast").median_wall_seconds, Some(11.0));
    assert!(!by("fast").wall_is_test_time);
    assert_eq!(by("old").median_wall_seconds, Some(40.0));
    assert!(by("old").wall_is_test_time);
    assert_eq!(by("empty").runs, 0);
    assert_eq!(by("gone").error.as_deref(), Some("boom"));
    let text = render(&r, 1000).join("\n");
    assert!(text.contains("gone   unreachable: boom"), "{text}");
    assert!(text.contains("test time 40.0s"), "{text}");
}

#[test]
fn flaky_tests_rank_across_suites_with_their_suite() {
    let a = history(
        &[Some(1.0); 4],
        &[("t::once", "pfpp", 0.1), ("t::green", "pppp", 0.1)],
    );
    let b = history(&[Some(1.0); 4], &[("t::often", "pfpf", 0.1)]);
    let r = gather(vec![(spec("a"), Ok(a)), (spec("b"), Ok(b))], 3, 50);
    let rows: Vec<(&str, &str, usize)> = r
        .flaky
        .iter()
        .map(|f| (f.suite.as_str(), f.test.nodeid.as_str(), f.test.flips))
        .collect();
    assert_eq!(rows, [("b", "t::often", 2), ("a", "t::once", 1)]);
    let text = render(&r, 1000).join("\n");
    assert!(text.contains("2 flips  "), "{text}");
    assert!(text.contains("b: t::often"), "{text}");
}

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rstest-fleet-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A shared-cache dir holding one pushed segment per wall.
fn remote_dir(root: &Path, name: &str, walls: &[f32]) -> String {
    let dir = root.join(name);
    let t = DirTransport::new(&dir);
    for (i, w) in walls.iter().enumerate() {
        let seq = i as u64;
        let seg = Segment {
            schema: SEGMENT_SCHEMA,
            id: format!("{name}-{i}"),
            generated_at: 100 * (seq + 1),
            durations: HashMap::new(),
            flake_events: Vec::new(),
            cov_index: Default::default(),
            history: Some(RunSlice {
                run: RunMeta {
                    id: format!("{name}-{i}"),
                    ..meta(seq, Some(*w))
                },
                tests: HashMap::from([("t::a".to_string(), entry(seq, 'p', 0.5))]),
            }),
            green: None,
            scope_costs: HashMap::new(),
            setups: HashMap::new(),
        };
        crate::remote::push(&t, &seg).unwrap();
    }
    dir.to_string_lossy().into_owned()
}

#[test]
fn pulls_each_remote_and_reports_an_unreachable_one() {
    let root = tmp("pull");
    let core = remote_dir(&root, "core", &[30.0, 50.0]);
    let cli = remote_dir(&root, "cli", &[5.0]);
    let missing = root.join("nope").to_string_lossy().into_owned();
    let (mut sink, cap) = Sink::captured();
    let code = run_fleet(&mut sink, &[cli, core, missing], true, None).unwrap();
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(&cap.out()).unwrap();
    assert_eq!(v["meta"]["kind"], "fleet");
    let rows: Vec<(String, u64, Option<f64>)> = v["suites"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["name"].as_str().unwrap().to_string(),
                s["runs"].as_u64().unwrap(),
                s["median_wall_seconds"].as_f64(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            ("core".into(), 2, Some(40.0)),
            ("cli".into(), 1, Some(5.0)),
            ("nope".into(), 0, None)
        ]
    );
    assert!(v["suites"][2]["error"]
        .as_str()
        .unwrap()
        .contains("no such directory"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn exits_1_only_when_no_remote_is_readable() {
    let root = tmp("none");
    let missing = root.join("nope").to_string_lossy().into_owned();
    let (mut sink, cap) = Sink::captured();
    assert_eq!(run_fleet(&mut sink, &[missing], false, None).unwrap(), 1);
    assert!(
        cap.out().contains("unreachable: no such directory"),
        "{}",
        cap.out()
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_newer_builds_local_history_is_named_not_read_as_empty() {
    let root = tmp("newer");
    // Schema is the first field; 99 is from a build this one can't read.
    let doc = serde_json::json!([99, [], {}]);
    std::fs::write(root.join(history::FILE), rmp_serde::to_vec(&doc).unwrap()).unwrap();
    let (mut sink, _) = Sink::captured();
    let e = load(&root.to_string_lossy(), &mut sink).unwrap_err();
    assert!(e.to_string().contains("newer rstest"), "{e}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn html_escapes_names_and_lists_every_section() {
    let a = history(&[Some(1.0); 4], &[("t::<b>", "pfpf", 0.1)]);
    let r = gather(
        vec![
            (spec("a<x>"), Ok(a)),
            (spec("gone"), Err("<denied>".into())),
        ],
        3,
        50,
    );
    let html = render_html(&r, 1000);
    assert!(html.contains("a&lt;x&gt;") && !html.contains("a<x>"));
    assert!(html.contains("t::&lt;b&gt;"));
    assert!(html.contains("unreachable: &lt;denied&gt;"));
    assert!(html.contains("<h2>Flakiest tests</h2>"));
}
