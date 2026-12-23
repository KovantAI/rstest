use super::*;

fn snap(commit: &str, python: &str, pkgs: &[(&str, &str)], env: &[(&str, &str)]) -> Snapshot {
    Snapshot {
        schema: SCHEMA,
        commit: Some(commit.into()),
        dirty: false,
        epoch: 1000,
        python: Some(python.into()),
        packages: pkgs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        env: env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    }
}

fn no_git(_: &[&str]) -> Result<String> {
    Ok(String::new())
}

#[test]
fn compare_finds_package_interpreter_and_env_changes() {
    let green = snap(
        "aaa",
        "3.12.1",
        &[("httpx", "0.27.0"), ("gone", "1.0"), ("same", "2.0")],
        &[("TZ", "UTC"), ("LANG", "C")],
    );
    let now = snap(
        "bbb",
        "3.12.4",
        &[("httpx", "0.28.1"), ("new-dep", "0.1"), ("same", "2.0")],
        &[("TZ", "UTC"), ("PYTHONHASHSEED", "0")],
    );
    let git = |args: &[&str]| -> Result<String> {
        assert_eq!(args[2], "aaa..bbb");
        Ok("bbb\x1fAda\x1fbump httpx\n".into())
    };
    let d = compare(Some(&green), &now, git);
    assert!(d.found && !d.is_empty());
    assert_eq!(d.commits.as_ref().unwrap()[0].subject, "bump httpx");
    let p = d.python.as_ref().unwrap();
    assert_eq!(
        (p.green.as_deref(), p.now.as_deref()),
        (Some("3.12.1"), Some("3.12.4"))
    );
    let lines: Vec<String> = d.packages.iter().map(change_line).collect();
    assert_eq!(
        lines,
        [
            "gone 1.0 (removed)",
            "httpx 0.27.0 -> 0.28.1",
            "new-dep 0.1 (added)"
        ]
    );
    let env: Vec<String> = d.env.iter().map(change_line).collect();
    assert_eq!(env, ["LANG C (removed)", "PYTHONHASHSEED 0 (added)"]);
}

#[test]
fn render_red_block_goes_to_stderr() {
    let green = snap("aaa", "3.12.1", &[("httpx", "0.27.0")], &[]);
    let now = snap("aaa", "3.12.1", &[("httpx", "0.28.1")], &[]);
    let d = compare(Some(&green), &now, no_git);
    let (mut sink, cap) = Sink::captured();
    render(&mut sink, &d, 1000 + 7200, true);
    assert_eq!(cap.out(), "", "stdout stays a clean stream");
    let err = cap.err();
    assert!(
        err.contains("rstest: changed since the last green run (aaa, 2h ago):"),
        "{err}"
    );
    assert!(
        err.contains("  1 package(s):\n    httpx 0.27.0 -> 0.28.1\n"),
        "{err}"
    );
    // Same commit: an empty range, so no commit line at all.
    assert!(!err.contains("commit(s)"), "{err}");
}

#[test]
fn render_nothing_changed_and_no_green_yet() {
    let s = snap("aaa", "3.12.1", &[("x", "1")], &[]);
    let (mut sink, cap) = Sink::captured();
    render(&mut sink, &compare(Some(&s), &s, no_git), 1000, false);
    assert!(cap
        .out()
        .contains("nothing: same commit, interpreter, packages and environment"));

    let (mut sink, cap) = Sink::captured();
    render(&mut sink, &compare(None, &s, no_git), 1000, false);
    assert!(cap.out().contains("no green run recorded here yet"));

    // git can't resolve the range: say so instead of "no commits".
    let other = snap("bbb", "3.12.1", &[("x", "1")], &[]);
    let d = compare(Some(&s), &other, |_| anyhow::bail!("bad revision"));
    let (mut sink, cap) = Sink::captured();
    render(&mut sink, &d, 1000, false);
    assert!(cap.out().contains("commits: unknown here"), "{}", cap.out());
}

#[test]
fn narrowed_selections_never_count_as_green() {
    let root = std::env::temp_dir().join(format!("rstest-sg-narrow-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("tests/unit")).unwrap();
    std::fs::create_dir_all(root.join("docs")).unwrap();
    std::fs::create_dir_all(root.join("pkgs/a/tests")).unwrap();
    std::fs::create_dir_all(root.join("pkgs/b/tests")).unwrap();
    std::fs::write(root.join("tests/unit/test_a.py"), "").unwrap();
    let mut project = crate::config::ProjectConfig {
        rootdir: root.clone(),
        testpaths: vec!["tests".into()],
        ..Default::default()
    };
    let p = |rel: &str| root.join(rel).display().to_string();
    let narrows = |args: &[String], project: &crate::config::ProjectConfig| {
        narrows_selection(args, project, &root)
    };
    let v = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    // Full: no args, the testpaths dir itself, the rootdir, plain flags.
    assert!(!narrows(&v(&[]), &project));
    assert!(!narrows(&[p("tests")], &project));
    assert!(!narrows(&[p(".")], &project));
    assert!(!narrows(&v(&["-x", "-v", "--durations=5"]), &project));
    // Narrowed: a sub-dir, a file, a nodeid, selection flags in every form.
    assert!(narrows(&[p("tests/unit")], &project));
    assert!(narrows(&[p("tests/unit/test_a.py")], &project));
    assert!(narrows(&v(&["tests/unit/test_a.py::test_x"]), &project));
    for args in [
        v(&["-k", "slow"]),
        v(&["-kslow"]),
        v(&["-m=integration"]),
        v(&["--lf"]),
        v(&["--deselect", "t.py::x"]),
        v(&["--ignore=tests/unit"]),
        v(&["--sw"]),
    ] {
        assert!(narrows(&args, &project), "{args:?}");
    }
    // Without testpaths, only the rootdir (or above) is the whole suite.
    project.testpaths.clear();
    assert!(narrows(&[p("tests")], &project));
    assert!(!narrows(&[p(".")], &project));
    // No args below the rootdir: pytest collects the invocation dir.
    project.testpaths = vec!["tests".into()];
    assert!(narrows_selection(&[], &project, &root.join("tests/unit")));
    assert!(!narrows_selection(&[], &project, &root.join("tests")));
    // Globbed testpaths: the paths together must cover every match.
    project.testpaths = vec!["pkgs/*/tests".into()];
    assert!(!narrows(&[p("pkgs")], &project));
    assert!(!narrows(&[p("pkgs/a/tests"), p("pkgs/b/tests")], &project));
    assert!(narrows(&[p("pkgs/a/tests")], &project));
    // A testpaths glob matching nothing falls back to the rootdir.
    project.testpaths = vec!["nope/*".into()];
    assert!(narrows(&[p("tests")], &project));
    let _ = std::fs::remove_dir_all(&root);
}

fn part(commit: Option<&str>, epoch: u64, shard: Option<(usize, usize)>) -> GreenPart {
    GreenPart {
        snapshot: Snapshot {
            commit: commit.map(String::from),
            epoch,
            ..snap("x", "3.12", &[], &[])
        },
        shard,
    }
}

#[test]
fn a_sharded_run_is_green_once_every_shard_is() {
    // Two of three shards: not green yet; both wait for the third.
    let (best, pending) = newest_complete(
        vec![
            part(Some("c1"), 10, Some((1, 3))),
            part(Some("c1"), 12, Some((2, 3))),
        ],
        50,
    );
    assert_eq!(best, None);
    assert_eq!(pending.len(), 2);

    // All three (one pushed twice): green, at the last shard's time.
    let (best, pending) = newest_complete(
        vec![
            part(Some("c1"), 10, Some((1, 3))),
            part(Some("c1"), 12, Some((2, 3))),
            part(Some("c1"), 11, Some((3, 3))),
            part(Some("c1"), 10, Some((1, 3))),
        ],
        50,
    );
    assert_eq!(best.map(|b| b.epoch), Some(12));
    assert!(pending.is_empty());

    // Shards of different shard counts or commits never add up.
    let (best, _) = newest_complete(
        vec![
            part(Some("c1"), 10, Some((1, 2))),
            part(Some("c1"), 11, Some((2, 3))),
            part(Some("c2"), 12, Some((2, 2))),
            // No commit: can't be matched with its siblings.
            part(None, 13, Some((1, 1))),
        ],
        50,
    );
    assert_eq!(best, None);
}

#[test]
fn a_dirty_green_part_never_becomes_the_baseline() {
    // Pushed from a tree with uncommitted edits (or by an older rstest
    // that pushed those): newer than the clean one, but it never tested
    // its commit.
    let dirty = |mut p: GreenPart| {
        p.snapshot.dirty = true;
        p
    };
    let parts = vec![
        part(Some("c1"), 10, None),
        dirty(part(Some("c2"), 20, None)),
        part(Some("c3"), 30, Some((1, 2))),
        dirty(part(Some("c3"), 31, Some((2, 2)))),
    ];
    let (best, pending) = newest_complete(parts, 50);
    assert_eq!(best.map(|b| b.epoch), Some(10));
    let epochs: Vec<u64> = pending.iter().map(|p| p.snapshot.epoch).collect();
    assert_eq!(epochs, [30]);
}

#[test]
fn newest_green_wins_and_stale_waiting_shards_go() {
    let complete = || {
        vec![
            part(Some("c2"), 50, Some((1, 2))),
            part(Some("c2"), 51, Some((2, 2))),
        ]
    };
    // A newer complete sharded run beats an older full run...
    let mut parts = complete();
    parts.push(part(Some("c1"), 40, None));
    assert_eq!(newest_complete(parts, 50).0.map(|b| b.epoch), Some(51));
    // ...and a newer full run beats it.
    let mut parts = complete();
    parts.push(part(Some("c3"), 60, None));
    assert_eq!(newest_complete(parts, 50).0.map(|b| b.epoch), Some(60));
    // Waiting shards older than the green can't improve on it; newer
    // ones keep waiting, capped, newest first.
    let mut parts = complete();
    parts.push(part(Some("c0"), 30, Some((1, 2))));
    for e in 70..75 {
        parts.push(part(Some(&format!("n{e}")), e, Some((1, 2))));
    }
    let (best, pending) = newest_complete(parts, 3);
    assert_eq!(best.map(|b| b.epoch), Some(51));
    let epochs: Vec<u64> = pending.iter().map(|p| p.snapshot.epoch).collect();
    assert_eq!(epochs, [74, 73, 72]);
}

#[test]
fn json_shape() {
    let green = snap("aaa", "3.12.1", &[("httpx", "0.27.0")], &[]);
    let now = snap("aaa", "3.12.1", &[], &[]);
    let v = serde_json::to_value(compare(Some(&green), &now, no_git)).unwrap();
    assert_eq!(v["meta"]["kind"], "since-green");
    assert_eq!(v["found"], true);
    assert_eq!(v["green_commit"], "aaa");
    assert_eq!(v["packages"][0]["name"], "httpx");
    assert!(v["packages"][0]["now"].is_null());
    assert!(v["python"].is_null());
    let v = serde_json::to_value(compare(None, &now, no_git)).unwrap();
    assert_eq!(v["found"], false);
}

#[test]
fn only_a_full_clean_green_run_records() {
    let held = crate::test_env::lock();
    let base = std::env::temp_dir().join(format!(
        "rstest-since-green-{}-{}",
        std::process::id(),
        crate::time::now_epoch_nanos()
    ));
    std::fs::create_dir_all(&base).unwrap();
    {
        let _cache = crate::test_env::set_var(&held, "RSTEST_CACHE", &base);
        let (mut sink, _cap) = Sink::captured();
        let green = snap("aaa", "3.12.1", &[("httpx", "0.27.0")], &[]);
        after_run(&mut sink, 0, true, &green);
        assert_eq!(load(), Some(green.clone()));
        // A passing subset (`--co`, `-k`, a shard) keeps the old baseline.
        let bumped = snap("aaa", "3.12.1", &[("httpx", "0.28.1")], &[]);
        after_run(&mut sink, 0, false, &bumped);
        assert_eq!(load(), Some(green.clone()));
        // So does a green dirty tree.
        after_run(
            &mut sink,
            0,
            true,
            &Snapshot {
                dirty: true,
                ..bumped
            },
        );
        assert_eq!(load(), Some(green));
    }
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn narrows_selection_spots_subsets() {
    let project = crate::config::ProjectConfig::default();
    let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    for a in [
        &["-k", "smoke"][..],
        &["-ksmoke"],
        &["-m", "not slow"],
        &["--co"],
        &["--collect-only"],
        &["--lf"],
        &["--deselect=t.py::x"],
        &["tests/test_a.py::test_one"],
        &["--deselect", "t.py::x"],
        &["--setup-plan"],
        &["--setup-only"],
        &["--fixtures"],
        &["--fixtures-per-test"],
        &["--funcargs"],
        &["--markers"],
        &["--pyargs", "mypkg.tests.unit"],
    ] {
        assert!(
            narrows_selection(&v(a), &project, &project.rootdir),
            "{a:?}"
        );
    }
    for a in [
        &[][..],
        &["-v", "-x"],
        &["--maxfail=2"],
        &["-W", "error::DeprecationWarning"],
        &["-Wignore::UserWarning"],
        &["-o", "filterwarnings=error::DeprecationWarning"],
    ] {
        assert!(
            !narrows_selection(&v(a), &project, &project.rootdir),
            "{a:?}"
        );
    }
}

#[test]
fn uncommitted_edits_are_named() {
    let green = snap("aaa", "3.12.1", &[], &[]);
    let now = Snapshot {
        dirty: true,
        ..green.clone()
    };
    let d = compare(Some(&green), &now, no_git);
    let (mut sink, cap) = Sink::captured();
    render(&mut sink, &d, 1000, false);
    assert!(cap.out().contains("uncommitted changes"), "{}", cap.out());
    assert!(!cap.out().contains("nothing: same commit"), "{}", cap.out());
}

#[test]
fn head_behind_green_is_a_change() {
    // `git log green..HEAD` is empty when HEAD is an ancestor of green.
    let green = snap("bbb", "3.12.1", &[], &[]);
    let now = snap("aaa", "3.12.1", &[], &[]);
    let d = compare(Some(&green), &now, no_git);
    assert!(!d.is_empty());
    let (mut sink, cap) = Sink::captured();
    render(&mut sink, &d, 1000, false);
    assert!(
        cap.out().contains("HEAD aaa is behind the green commit"),
        "{}",
        cap.out()
    );
}

#[test]
fn pytest_addopts_selection_narrows_the_run() {
    let held = crate::test_env::lock();
    let root = std::env::temp_dir().join(format!("rstest-sg-addopts-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("pytest.ini"), "[pytest]\n").unwrap();
    let args: Vec<String> = Vec::new();
    {
        let _v = crate::test_env::set_var(&held, "PYTEST_ADDOPTS", "-k 'smoke or api'");
        assert!(run_narrows_suite(&args, &root));
    }
    {
        let _v = crate::test_env::set_var(&held, "PYTEST_ADDOPTS", "-W error::UserWarning");
        assert!(!run_narrows_suite(&args, &root));
    }
    let _v = crate::test_env::remove_var(&held, "PYTEST_ADDOPTS");
    assert!(!run_narrows_suite(&args, &root));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_suite_is_pytests_rootdir_for_the_args() {
    let held = crate::test_env::lock();
    let _v = crate::test_env::remove_var(&held, "PYTEST_ADDOPTS");
    let root = std::env::temp_dir().join(format!("rstest-sg-rootdir-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::create_dir_all(root.join("pkgs/a/tests")).unwrap();
    // A plain pyproject.toml (no pytest section) still anchors the
    // rootdir: running from `tests/` is a subset of it.
    std::fs::write(root.join("pyproject.toml"), "[project]\nname = \"x\"\n").unwrap();
    assert!(run_narrows_suite(&[], &root.join("tests")));
    assert!(!run_narrows_suite(&[], &root));
    // A sub-project with its own pytest config is its own suite.
    std::fs::write(
        root.join("pkgs/a/pyproject.toml"),
        "[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n",
    )
    .unwrap();
    let a = root.join("pkgs/a").display().to_string();
    assert!(!run_narrows_suite(&[a], &root));
    let a_tests = root.join("pkgs/a/tests").display().to_string();
    assert!(!run_narrows_suite(&[a_tests], &root));
    // An @argsfile counts by what it lists, rootdir included: one naming
    // the sub-project is that project's whole suite, `-k` narrows.
    std::fs::write(
        root.join("full.txt"),
        format!("{}\n", root.join("pkgs/a").display()),
    )
    .unwrap();
    std::fs::write(root.join("sub.txt"), "-k\nslow\n").unwrap();
    assert!(!run_narrows_suite(&["@full.txt".into()], &root));
    assert!(run_narrows_suite(&["@sub.txt".into()], &root));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn tracked_dirty_ignores_untracked_report_files() {
    // Spawns `git`, which resolves through PATH that a sibling test may be
    // shimming.
    let _held = crate::test_env::lock();
    let repo = std::env::temp_dir().join(format!(
        "rstest-since-green-git-{}-{}",
        std::process::id(),
        crate::time::now_epoch_nanos()
    ));
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let ok = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(&repo)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    };
    std::fs::write(repo.join("m.py"), "x = 1\n").unwrap();
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-qm", "init"]);
    assert!(!tracked_dirty(&repo));
    // A leftover `--junitxml` report is no local edit.
    std::fs::write(repo.join("report.xml"), "<testsuites/>").unwrap();
    assert!(!tracked_dirty(&repo));
    std::fs::write(repo.join("m.py"), "x = 2\n").unwrap();
    assert!(tracked_dirty(&repo));
    std::fs::remove_dir_all(&repo).ok();
}
