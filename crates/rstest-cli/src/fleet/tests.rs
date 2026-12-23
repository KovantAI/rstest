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
        false,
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
    let r = gather(vec![(spec("a"), Ok(a)), (spec("b"), Ok(b))], 3, 50, false);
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
    let code = run_fleet(&mut sink, &[cli, core, missing], false, true, None).unwrap();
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
    assert_eq!(
        run_fleet(&mut sink, &[missing], false, false, None).unwrap(),
        1
    );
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
        false,
    );
    let html = render_html(&r, 1000);
    assert!(html.contains("a&lt;x&gt;") && !html.contains("a<x>"));
    assert!(html.contains("t::&lt;b&gt;"));
    assert!(html.contains("unreachable: &lt;denied&gt;"));
    assert!(html.contains("<h2>Flakiest tests</h2>"));
}

#[test]
fn delta_is_newest_against_the_median_of_the_window_before_it() {
    assert_eq!(delta(&[], 10), None);
    assert_eq!(delta(&[5.0], 10), Some((5.0, None)));
    // Fewer than N before it: all of them.
    assert_eq!(delta(&[1.0, 9.0, 3.0, 7.0], 10), Some((7.0, Some(3.0))));
    // Only the N before the newest count: 100 falls out of the window.
    assert_eq!(delta(&[100.0, 2.0, 4.0, 6.0], 2), Some((6.0, Some(3.0))));
}

#[test]
fn trend_reads_the_newest_run_and_skips_pre_schema_4() {
    assert_eq!(trend(&history(&[None, None], &[("t::a", "pp", 1.0)])), None);
    // Walls 10, 10, 12: newest 12 against median 10 is +20%. Every run has
    // two equally busy workers at wall seconds each: efficiency 100%.
    let h = history(
        &[None, Some(10.0), Some(10.0), Some(12.0)],
        &[("t::a", "pppp", 1.0)],
    );
    let t = trend(&h).unwrap();
    assert_eq!(t.wall_seconds, 12.0);
    assert!((t.wall_change_pct.unwrap() - 20.0).abs() < 1e-9);
    assert_eq!(t.efficiency_pct, Some(100.0));
    assert_eq!(t.efficiency_change_pt, Some(0.0));
    assert_eq!(t.long_pole_seconds, 1.0);
    assert_eq!(t.long_pole_change_pct, Some(0.0));
    let text = trend_text(&t);
    assert_eq!(
        text,
        "wall 12.0s ▲20%, efficiency 100% =pt, long pole 1.0s =%"
    );
    // One run with metrics: no change to report.
    let one = trend(&history(&[Some(3.0)], &[("t::a", "p", 1.0)])).unwrap();
    assert_eq!(one.wall_change_pct, None);
    assert_eq!(
        trend_text(&one),
        "wall 3.0s, efficiency 100%, long pole 1.0s"
    );
}

#[test]
fn sort_regress_puts_the_largest_wall_rise_first() {
    let steady = history(&[Some(100.0), Some(100.0), Some(100.0)], &[]);
    let rising = history(&[Some(10.0), Some(10.0), Some(15.0)], &[]);
    let load = || {
        vec![
            (spec("steady"), Ok(steady.clone())),
            (spec("rising"), Ok(rising.clone())),
        ]
    };
    let names = |r: FleetReport| -> Vec<String> { r.suites.into_iter().map(|s| s.name).collect() };
    assert_eq!(names(gather(load(), 3, 50, false)), ["steady", "rising"]);
    let r = gather(load(), 3, 50, true);
    let text = render(&r, 1000).join("\n");
    assert!(
        text.starts_with("2 suite(s), largest wall rise first:"),
        "{text}"
    );
    assert!(text.contains("newest wall 15.0s ▲50%"), "{text}");
    assert_eq!(names(r), ["rising", "steady"]);
}

fn art(name: &str, run: &str) -> crate::remote::gh::Artifact {
    crate::remote::gh::Artifact {
        name: name.into(),
        run: run.into(),
    }
}

#[test]
fn by_scope_keeps_trusted_runs_and_the_newest_n_per_scope() {
    let trusted: std::collections::HashSet<String> =
        ["3", "2", "1"].iter().map(|s| s.to_string()).collect();
    let got = by_scope(
        vec![
            art("rstest-seg-py3.13--3-1-1", "3"),
            art("rstest-seg-py3.13--3-1-2", "3"),
            art("rstest-seg-py3.12--3-1-0", "3"),
            art("rstest-seg-py3.13--9-1-0", "9"), // a PR run: untrusted
            art("rstest-seg-py3.13--2-1-1", "2"),
            art("rstest-seg-py3.13--1-1-1", "1"), // past n = 2 runs
            art("rstest-seg-noscope", "2"),
        ],
        &trusted,
        2,
    );
    let names: Vec<(String, Vec<String>)> = got
        .into_iter()
        .map(|(s, a)| (s, a.into_iter().map(|a| a.name).collect()))
        .collect();
    assert_eq!(
        names,
        [
            (
                "py3.12".to_string(),
                vec!["rstest-seg-py3.12--3-1-0".to_string()]
            ),
            (
                "py3.13".to_string(),
                vec![
                    "rstest-seg-py3.13--3-1-1".to_string(),
                    "rstest-seg-py3.13--3-1-2".to_string(),
                    "rstest-seg-py3.13--2-1-1".to_string(),
                ]
            ),
        ]
    );
}

/// A fake `gh` for an org: `routes` maps an api path prefix to its stdout
/// (`None`: the call fails); a download writes `seg-<name>.json` holding a
/// one-run segment with that artifact's wall (from `walls`).
struct FakeOrg {
    routes: Vec<(&'static str, Option<&'static str>)>,
    walls: HashMap<&'static str, f32>,
    calls: std::cell::RefCell<Vec<Vec<String>>>,
}

impl crate::remote::gh::CommandRunner for FakeOrg {
    fn run(
        &self,
        program: &str,
        args: &[String],
        _: Option<&[u8]>,
    ) -> Result<crate::remote::gh::CliOutput> {
        assert_eq!(program, "gh");
        self.calls.borrow_mut().push(args.to_vec());
        let reply = |ok: bool, out: &str| crate::remote::gh::CliOutput {
            success: ok,
            stdout: out.as_bytes().to_vec(),
            stderr: if ok {
                String::new()
            } else {
                "HTTP 403: Resource not accessible\n".into()
            },
        };
        if args[0] == "api" {
            let path = args
                .iter()
                .find(|a| {
                    a.starts_with("repos/") || a.starts_with("orgs/") || a.starts_with("users/")
                })
                .unwrap();
            for (prefix, out) in &self.routes {
                if path.starts_with(prefix) {
                    return Ok(match out {
                        Some(o) => reply(true, o),
                        None => reply(false, ""),
                    });
                }
            }
            panic!("unrouted gh api {path}");
        }
        let name = &args[args.iter().position(|a| a == "-n").unwrap() + 1];
        let dir = Path::new(&args[args.iter().position(|a| a == "-D").unwrap() + 1]);
        std::fs::create_dir_all(dir).unwrap();
        let seq = self.walls.len() as u64;
        let seg = Segment {
            schema: SEGMENT_SCHEMA,
            id: name.clone(),
            generated_at: 0,
            durations: HashMap::new(),
            flake_events: Vec::new(),
            cov_index: Default::default(),
            history: Some(RunSlice {
                run: RunMeta {
                    id: name.clone(),
                    epoch: 1000 + name.len() as u64,
                    ..meta(seq, Some(self.walls[name.as_str()]))
                },
                tests: HashMap::from([("t::a".to_string(), entry(seq, 'p', 0.5))]),
            }),
            green: None,
            scope_costs: HashMap::new(),
            setups: HashMap::new(),
        };
        std::fs::write(
            dir.join(format!("seg-{name}.json")),
            serde_json::to_vec(&seg).unwrap(),
        )
        .unwrap();
        Ok(reply(true, ""))
    }
    fn program_exists(&self, program: &str) -> bool {
        program == "gh"
    }
}

#[test]
fn gh_org_expands_into_a_suite_per_repo_and_scope() {
    let fake = FakeOrg {
        routes: vec![
            ("orgs/acme/repos", Some("acme/core\tmain\nacme/locked\tmain\nacme/docs\tmaster\n")),
            (
                "repos/acme/core/actions/artifacts",
                Some("rstest-seg-py3.13--7-1-0\t7\nrstest-seg-py3.13--5-1-0\t5\nrstest-seg-py3.13--6-1-0\t6\n"),
            ),
            // Run 6 is a pull_request run: not among the push runs.
            ("repos/acme/core/actions/runs", Some("7\n5\n")),
            ("repos/acme/locked/actions/artifacts", None),
            ("repos/acme/docs/actions/artifacts", Some("")),
        ],
        walls: HashMap::from([
            ("rstest-seg-py3.13--7-1-0", 30.0),
            ("rstest-seg-py3.13--5-1-0", 10.0),
            ("rstest-seg-py3.13--6-1-0", 99.0),
        ]),
        calls: Default::default(),
    };
    let root = tmp("gh-org");
    let (mut sink, cap) = Sink::captured();
    let loaded = load_all(
        &fake,
        parse_specs(&strings(&["gh:acme"])).unwrap(),
        &root,
        &mut sink,
    )
    .unwrap();
    let names: Vec<&str> = loaded.iter().map(|(s, _)| s.name.as_str()).collect();
    assert_eq!(names, ["core/py3.13", "locked"]);
    assert!(loaded[1].1.as_ref().unwrap_err().contains("HTTP 403"));
    let core = loaded[0].1.as_ref().unwrap();
    let mut walls: Vec<f32> = core
        .runs
        .iter()
        .map(|r| r.cost.as_ref().unwrap().wall)
        .collect();
    walls.sort_by(f32::total_cmp);
    assert_eq!(walls, [10.0, 30.0], "the untrusted run 6 never downloaded");
    assert!(
        cap.err()
            .contains("1 repo(s) without rstest-seg-* artifacts"),
        "{}",
        cap.err()
    );
    let calls = fake.calls.borrow();
    assert!(
        calls[0].contains(&"--paginate".to_string()),
        "org listing pages: {:?}",
        calls[0]
    );
    assert!(calls
        .iter()
        .any(|c| c.contains(&"event=push".to_string()) && c.contains(&"branch=main".to_string())));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn gh_repo_target_reads_its_default_branch_and_a_failed_org_is_one_row() {
    let fake = FakeOrg {
        routes: vec![
            (
                "repos/acme/core/actions/artifacts",
                Some("rstest-seg-a--1-1-0\t1\n"),
            ),
            ("repos/acme/core/actions/runs", Some("1\n")),
            ("repos/acme/core", Some("trunk\n")),
            ("orgs/ghost", None),
            ("users/ghost", None),
        ],
        walls: HashMap::from([("rstest-seg-a--1-1-0", 4.0)]),
        calls: Default::default(),
    };
    let root = tmp("gh-repo");
    let (mut sink, _) = Sink::captured();
    let specs = parse_specs(&strings(&["gh:acme/core", "gh:ghost"])).unwrap();
    let loaded = load_all(&fake, specs, &root, &mut sink).unwrap();
    let names: Vec<&str> = loaded.iter().map(|(s, _)| s.name.as_str()).collect();
    assert_eq!(names, ["core/a", "ghost"]);
    assert_eq!(loaded[0].1.as_ref().unwrap().runs.len(), 1);
    assert!(loaded[1].1.is_err());
    assert!(fake
        .calls
        .borrow()
        .iter()
        .any(|c| c.contains(&"branch=trunk".to_string())));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn gh_source_without_gh_is_one_error() {
    struct NoGh;
    impl crate::remote::gh::CommandRunner for NoGh {
        fn run(
            &self,
            _: &str,
            _: &[String],
            _: Option<&[u8]>,
        ) -> Result<crate::remote::gh::CliOutput> {
            unreachable!()
        }
        fn program_exists(&self, _: &str) -> bool {
            false
        }
    }
    let (mut sink, _) = Sink::captured();
    let e = load_all(
        &NoGh,
        parse_specs(&strings(&["gh:acme"])).unwrap(),
        Path::new("."),
        &mut sink,
    )
    .unwrap_err();
    assert!(e.to_string().contains("gh auth login"), "{e}");
}

#[test]
fn github_home_from_actions_env_or_origin() {
    let none = |_: &str| None;
    let origin = |u: &'static str| move || Some(u.to_string());
    let env = |k: &str| match k {
        "GITHUB_REPOSITORY_OWNER" => Some("ci-org".to_string()),
        "GITHUB_REPOSITORY" => Some("ci-org/app".to_string()),
        _ => None,
    };
    assert_eq!(
        github_home(&env, &origin("git@github.com:o/r.git")),
        Some(("ci-org".into(), Some("ci-org/app".into())))
    );
    for url in [
        "git@github.com:o/r.git\n",
        "https://github.com/o/r",
        "https://github.com/o/r.git/",
        "ssh://git@github.com/o/r.git",
    ] {
        assert_eq!(
            github_home(&none, &origin(url)),
            Some(("o".into(), Some("o/r".into()))),
            "{url}"
        );
    }
    assert_eq!(github_home(&none, &origin("git@gitlab.com:o/r.git")), None);
    assert_eq!(github_home(&none, &|| None), None);
}

#[test]
fn pick_newest_takes_the_scope_with_the_newest_run() {
    let old = history(&[Some(1.0)], &[]);
    let new = history(&[Some(1.0), Some(1.0)], &[]);
    let (mut sink, cap) = Sink::captured();
    let ((name, _), others) = pick_newest(
        vec![
            (spec("r/old"), Ok(old)),
            (spec("r/new"), Ok(new)),
            (spec("r/empty"), Ok(History::default())),
            (spec("r/gone"), Err("boom".into())),
        ],
        &mut sink,
    )
    .unwrap();
    assert_eq!(name, "r/new");
    assert_eq!(others, ["r/old"]);
    assert!(cap.err().contains("r/gone: unreachable: boom"));
}

#[test]
fn scratch_dir_is_fresh_private_and_removed() {
    let a = Scratch::new().unwrap();
    let b = Scratch::new().unwrap();
    assert_ne!(
        a.0, b.0,
        "names are unpredictable per call, not just per pid"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&a.0).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }
    let p = a.0.clone();
    drop(a);
    assert!(!p.exists());
}
