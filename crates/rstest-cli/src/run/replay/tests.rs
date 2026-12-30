use super::*;
use crate::replay::tests::{journal, with_cache_dir};
use crate::replay::write;

#[test]
fn replay_guide_says_the_quarantine_file_still_applies() {
    // run_replay neutralizes reruns and auto-quarantine but keeps
    // `--quarantine` / `[tool.rstest] quarantine`, so a listed victim
    // replays green with no fix. replay.md once said "green means the fix
    // holds" without that caveat.
    let page = crate::doc_pages::pages()
        .into_iter()
        .find(|(p, _)| p == "docs/guides/replay.md")
        .expect("replay.md not found")
        .1;
    assert!(
        crate::doc_pages::sentences(&page)
            .iter()
            .any(|s| s.contains("quarantine file") && s.contains("still applies")),
        "docs/guides/replay.md must say the quarantine file still applies under replay"
    );
}

#[cfg(unix)]
#[test]
fn missing_absolute_paths_flags_only_absent_absolute_paths() {
    let here = std::env::temp_dir().display().to_string();
    let args: Vec<String> = vec![
        "/no/such/dir/tests".into(),
        "/no/such/t.py::test".into(),
        "--basetemp=/no/such/tmp".into(),
        here,
        "tests".into(),
        "-q".into(),
    ];
    assert_eq!(
        missing_absolute_paths(&args),
        vec![
            "/no/such/dir/tests",
            "/no/such/t.py::test",
            "--basetemp=/no/such/tmp"
        ]
    );
}

#[test]
fn display_args_quotes_whitespace_tokens() {
    let a: Vec<String> = ["tests", "-k", "not slow", ""].map(String::from).to_vec();
    assert_eq!(display_args(&a), "tests -k 'not slow' ''");
    assert_eq!(display_args(&[]), "(none)");
}

#[test]
fn display_args_escapes_control_characters() {
    let a: Vec<String> = ["-p", "evil\x1b[2K\rtests"].map(String::from).to_vec();
    let shown = display_args(&a);
    assert!(!shown.chars().any(char::is_control), "got {shown:?}");
    assert!(shown.contains("evil"), "got {shown:?}");
}

#[test]
fn strip_cache_selection_drops_filtering_flags_only() {
    let args: Vec<String> = [
        "tests",
        "--lf",
        "--ff",
        "--lfnf",
        "all",
        "--sw",
        "-k",
        "slow",
        "--last-failed-no-failures=none",
        "--stepwise-skip",
        "--nf",
    ]
    .map(String::from)
    .to_vec();
    let (kept, dropped) = strip_cache_selection(&args);
    assert_eq!(kept, ["tests", "--ff", "-k", "slow", "--nf"]);
    assert_eq!(
        dropped,
        [
            "--lf",
            "--lfnf",
            "all",
            "--sw",
            "--last-failed-no-failures=none",
            "--stepwise-skip"
        ]
    );
}

#[test]
fn load_pinned_returns_the_journal_and_its_schedule() {
    with_cache_dir(|_| {
        let j = journal("pin", vec![vec!["a::t1"], vec!["a::t2", "a::t3"]]);
        write(&j);
        let (got, pinned) = load_pinned(Some("pin"), None).unwrap();
        assert_eq!(got, j);
        assert_eq!(pinned.assignment, j.assignment);
        assert_eq!(pinned.collection_hash.as_deref(), Some("abc"));
        assert_eq!(pinned.collection_size, 3);
        assert!(load_pinned(Some("absent"), None).is_err());
    });
}

// Unix path spelling (`/no/such/...` is not absolute on Windows).
#[cfg(unix)]
#[test]
fn run_replay_warns_about_the_journal_then_runs_its_args() {
    // The recorded args reach the run: `--looponfail` is rejected there,
    // before any interpreter is needed, so the run fails fast and the
    // warnings printed on the way are observable.
    let held = crate::test_env::lock();
    let base = std::env::temp_dir().join(format!(
        "rstest-replay-run-{}-{}",
        std::process::id(),
        crate::time::now_epoch_nanos()
    ));
    std::fs::create_dir_all(&base).unwrap();
    let _remote = crate::test_env::remove_var(&held, "RSTEST_CACHE_REMOTE");
    let workers = 4 * std::thread::available_parallelism().map_or(1, usize::from) + 1;
    let mut j = journal("r", vec![vec!["a::t"]]);
    j.workers = workers;
    j.assignment.resize(workers, Vec::new());
    j.collection_size = 1;
    j.args = [
        "--looponfail",
        "--lf",
        "/no/such/dir/tests",
        "-k",
        "not slow",
    ]
    .map(String::from)
    .to_vec();
    let path = base.join("j.json");
    std::fs::write(&path, serde_json::to_vec(&j).unwrap()).unwrap();
    let cli = <Cli as clap::Parser>::parse_from(["rstest"]);
    let (mut sink, cap) = crate::reporting::sink::Sink::captured();
    let err = run_replay(&cli, None, Some(&path), None, &mut sink)
        .unwrap_err()
        .to_string();
    let _ = std::fs::remove_dir_all(&base);
    assert!(err.starts_with("--looponfail is pytest-xdist's"), "{err}");
    let lines: Vec<String> = cap.err().lines().map(String::from).collect();
    assert_eq!(
            lines[0],
            format!("rstest: replay: run r (test recorded), {workers} worker(s), 1 test(s) across {workers} slot(s)")
        );
    assert_eq!(
        lines[1],
        "rstest: replay: args: --looponfail --lf /no/such/dir/tests -k 'not slow'"
    );
    assert!(
        lines[2].starts_with(&format!(
            "rstest: replay: the journal records {workers} workers"
        )),
        "{lines:?}"
    );
    assert!(
        lines[3].starts_with("rstest: replay: recorded arg /no/such/dir/tests is an absolute path"),
        "{lines:?}"
    );
    assert!(
        lines[4].starts_with("rstest: replay: ignoring recorded --lf (they select"),
        "{lines:?}"
    );
    assert_eq!(lines.len(), 5, "{lines:?}");
    // A missing journal fails before printing anything.
    let (mut sink, cap) = crate::reporting::sink::Sink::captured();
    assert!(run_replay(&cli, None, Some(&base.join("gone.json")), None, &mut sink).is_err());
    assert_eq!(cap.err(), "");
}

fn ci_root(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rstest-replay-ci-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

#[test]
fn ci_fetch_downloads_the_one_replay_artifact() {
    use crate::remote::gh::tests::FakeGh;
    let gh = FakeGh::new(&["rstest-junit-Linux-py3.13", "rstest-replay-Linux-py3.13"]);
    let root = ci_root("one");
    let path = fetch_ci_journal(&gh, "https://github.com/o/r/actions/runs/9", None, &root).unwrap();
    assert_eq!(path, root.join("9").join(LATEST));
    assert!(path.is_file());
    let calls = gh.calls.borrow();
    assert!(
        calls[1].contains(&"rstest-replay-Linux-py3.13".to_string()),
        "{calls:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn ci_fetch_picks_a_matrix_leg_or_lists_them() {
    use crate::remote::gh::tests::FakeGh;
    let legs = ["rstest-replay-Linux-py3.12", "rstest-replay-Linux-py3.13"];
    let root = ci_root("legs");
    // Several journals and no --leg: list them, download nothing.
    let gh = FakeGh::new(&legs);
    let err = fetch_ci_journal(&gh, "9", None, &root)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("--leg") && err.contains("py3.12") && err.contains("py3.13"),
        "{err}"
    );
    assert_eq!(gh.calls.borrow().len(), 1, "no download");
    // --leg narrows to one.
    let gh = FakeGh::new(&legs);
    fetch_ci_journal(&gh, "9", Some("py3.12"), &root).unwrap();
    assert!(gh.calls.borrow()[1].contains(&legs[0].to_string()));
    // --leg matching nothing names what exists.
    let gh = FakeGh::new(&legs);
    let err = fetch_ci_journal(&gh, "9", Some("py3.9"), &root)
        .unwrap_err()
        .to_string();
    assert!(err.contains("py3.9") && err.contains(legs[1]), "{err}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn ci_fetch_leg_prefers_the_name_that_ends_with_it() {
    use crate::remote::gh::tests::FakeGh;
    let root = ci_root("shards");
    let one = "rstest-replay-Linux-py3.13-shard-1";
    let gh = FakeGh::new(&["rstest-replay-Linux-py3.13-shard-10", one]);
    fetch_ci_journal(&gh, "9", Some("shard-1"), &root).unwrap();
    assert!(gh.calls.borrow()[1].contains(&one.to_string()));
    // Two legs with that shard: still ambiguous, and shard-10 is not offered.
    let gh = FakeGh::new(&[
        one,
        "rstest-replay-Linux-py3.12-shard-1",
        "rstest-replay-x-shard-10",
    ]);
    let err = fetch_ci_journal(&gh, "9", Some("shard-1"), &root)
        .unwrap_err()
        .to_string();
    let _ = std::fs::remove_dir_all(&root);
    assert!(
        err.contains("has 2 journals") && !err.contains("shard-10"),
        "{err}"
    );
}

#[test]
fn ci_fetch_explains_a_run_without_a_journal() {
    use crate::remote::gh::tests::FakeGh;
    let gh = FakeGh::new(&["rstest-junit-Linux-py3.13"]);
    let err = fetch_ci_journal(&gh, "9", None, &ci_root("none"))
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("no rstest-replay-* artifact") && err.contains("upload-replay"),
        "{err}"
    );
}

#[test]
fn ci_fetched_journal_replaces_an_older_download() {
    use crate::remote::gh::tests::FakeGh;
    // gh refuses to overwrite: a second fetch of the same run must still work
    // and hold the new bytes.
    let root = ci_root("again");
    let mut gh = FakeGh::new(&["rstest-replay-x"]);
    fetch_ci_journal(&gh, "9", None, &root).unwrap();
    gh.payload = b"{\"new\":1}".to_vec();
    let path = fetch_ci_journal(&gh, "9", None, &root).unwrap();
    assert_eq!(std::fs::read(path).unwrap(), b"{\"new\":1}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn ci_fetch_prefers_a_failing_stress_round() {
    use crate::remote::gh::tests::FakeGh;
    let root = ci_root("stress");
    let mut gh = FakeGh::new(&["rstest-replay-x"]);
    gh.more_files = vec![STRESS];
    let path = fetch_ci_journal(&gh, "9", None, &root).unwrap();
    assert_eq!(path, root.join("9").join(STRESS));
    // The main run may have none (RSTEST_NO_REPLAY_JOURNAL).
    let mut gh = FakeGh::new(&["rstest-replay-x"]);
    gh.payload_name = STRESS;
    let path = fetch_ci_journal(&gh, "9", None, &root).unwrap();
    assert_eq!(path, root.join("9").join(STRESS));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn ci_fetch_rejects_an_artifact_without_latest_at_its_root() {
    use crate::remote::gh::tests::FakeGh;
    let root = ci_root("nested");
    let mut gh = FakeGh::new(&["rstest-replay-x"]);
    gh.payload_name = "other.json";
    let err = fetch_ci_journal(&gh, "9", None, &root)
        .unwrap_err()
        .to_string();
    let _ = std::fs::remove_dir_all(&root);
    assert!(
        err.contains("artifact rstest-replay-x has no latest.json") && err.contains("--journal"),
        "{err}"
    );
}

#[test]
fn run_replay_with_ci_fetches_before_loading_any_journal() {
    // --ci wins over --journal: a bad run reference fails on the fetch, not
    // on the (absent) local journal, and nothing is printed first.
    let cli = <Cli as clap::Parser>::parse_from(["rstest"]);
    let (mut sink, cap) = crate::reporting::sink::Sink::captured();
    let gone = std::env::temp_dir().join("rstest-replay-no-such-journal.json");
    let err = run_replay(
        &cli,
        None,
        Some(&gone),
        Some(("not-a-run", None)),
        &mut sink,
    )
    .unwrap_err()
    .to_string();
    assert!(!err.contains("no replay journal"), "{err}");
    assert_eq!(cap.err(), "");
}
