use super::*;

fn call_report(id: &str, outcome: &str, d: f64) -> crate::proto::Report {
    crate::proto::Report {
        start: None,
        stop: None,
        nodeid: id.into(),
        when: "call".into(),
        outcome: outcome.into(),
        duration: d,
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
    }
}

// --- invalidation --------------------------------------------------------

#[test]
fn stamped_round_trip_and_an_unstamped_cache_reads_empty() {
    let root = temp_root("stamp");
    let path = root.join(FILE);
    let tests = HashMap::from([("a::t".to_string(), tagged(2.0, "a.py", Some("ab".into())))]);
    store_to(&path, tests);
    let got = load_raw_from(&path);
    assert_eq!(
        (
            got["a::t"].secs,
            got["a::t"].src.as_str(),
            got["a::t"].hash.as_str()
        ),
        (2.0, "a.py", "ab")
    );
    assert_eq!(sum_secs_in(&root), Some(2.0));
    // The pre-schema shapes (a bare nodeid map, of floats or of objects)
    // start cold, as does garbage.
    for old in [
        &br#"{"a::t":1.5}"#[..],
        br#"{"a::t":{"secs":2.0,"src":"a.py","hash":"ab"}}"#,
        b"not json",
    ] {
        std::fs::write(&path, old).unwrap();
        assert!(load_raw_from(&path).is_empty());
        assert_eq!(sum_secs_in(&root), None);
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// A unique temp dir standing in for the cwd / rootdir, so tests resolve
/// real files without depending on the process cwd.
fn temp_root(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "rstest-dur-{}-{}-{tag}",
        std::process::id(),
        crate::time::now_epoch_nanos()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn tagged(secs: f64, src: &str, hash: Option<String>) -> Timing {
    Timing {
        secs,
        src: src.to_string(),
        hash: hash.unwrap_or_default(),
        setup: None,
        teardown: None,
    }
}

fn collected_at(root: &Path, ids: &[&String]) -> Collected {
    let mut c = Collected::default();
    c.set_rootdir(root.to_str().unwrap());
    c.record(ids.iter().copied());
    c
}

#[test]
fn rootdir_mismatch_names_pytests_rootdir_only_when_it_differs() {
    let root = temp_root("mismatch");
    let sub = root.join("tests");
    std::fs::create_dir_all(&sub).unwrap();
    let at = |dir: &Path| {
        let mut c = Collected::default();
        c.set_rootdir(dir.to_str().unwrap());
        c
    };
    assert_eq!(at(&root).rootdir_mismatch(&root), None);
    // pytest rooted below rstest's guess (`PYTEST_ADDOPTS=--rootdir=tests`).
    assert_eq!(at(&sub).rootdir_mismatch(&root), Some(sub.as_path()));
    assert_eq!(at(&root).rootdir_mismatch(&sub), Some(root.as_path()));
    // Same dir spelled through `..` still matches (canonical compare).
    assert_eq!(at(&sub.join("..")).rootdir_mismatch(&root), None);
    // No worker reported one (single-session run): nothing to compare.
    assert_eq!(Collected::default().rootdir_mismatch(&root), None);
}

#[test]
fn fresh_keeps_matching_drops_changed_and_vanished() {
    let root = temp_root("keep");
    let file = root.join("test_a.py");
    std::fs::write(&file, b"def test_a(): pass\n").unwrap();
    let h = content_hash(&file);
    assert!(h.is_some());
    let one = || {
        HashMap::from([(
            "test_a.py::t".to_string(),
            tagged(1.0, "test_a.py", h.clone()),
        )])
    };

    // Matching hash survives.
    assert_eq!(fresh(one(), &root).len(), 1);

    // Same-size edit: only the content hash catches it. Bump the mtime so
    // the (len, mtime) memo sees the edit even where the clock tick is
    // coarser than the gap between the two writes (Windows).
    std::fs::write(&file, b"def test_a(): pas5\n").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(SystemTime::now() + std::time::Duration::from_secs(60))
        .unwrap();
    assert!(fresh(one(), &root).is_empty());

    // Deleted file -> dropped.
    std::fs::remove_file(&file).unwrap();
    assert!(fresh(one(), &root).is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn own_fixture_setup_is_learned_apart_from_the_call_and_scheduled_with_it() {
    // Reads the CWD, which sibling tests change.
    let _held = crate::test_env::lock();
    let root = temp_root("own-setup");
    let path = root.join("durations.json");
    let setup = |id: &str, d: f64, wide: Option<f64>| crate::proto::Report {
        when: "setup".into(),
        wide_setup: wide,
        ..call_report(id, "passed", d)
    };
    // Ids under the crate dir (the tests' cwd), so they stay fresh.
    let (a, tiny) = ("src/lib.rs::a", "src/lib.rs::tiny");
    let mut run = Run::default();
    // First on its worker: 3s of setup, 2s of it the module's fixtures.
    run.record(None, setup(a, 3.0, Some(2.0)));
    run.record(None, call_report(a, "passed", 0.1));
    run.record(None, setup(tiny, 0.0004, None));
    run.record(None, call_report(tiny, "passed", 0.2));
    let save = |add: Vec<Learned>| {
        persist_to(
            &path,
            add.into_iter(),
            &Collected::default(),
            &project_base(),
        )
    };
    save(
        run.learned_timings()
            .map(|(id, call, setup, td)| (id.clone(), call, Some(setup), Some(td)))
            .collect(),
    );
    let raw = load_raw_from(&path);
    assert_eq!(
        raw[a].setup,
        Some(1.0),
        "wide fixtures are not the test's own"
    );
    assert_eq!(
        raw[tiny].setup,
        Some(0.0),
        "a negligible setup is measured as 0"
    );
    // The call alone stays the regress baseline / explain figure;
    // scheduling costs the setup too.
    assert_eq!(load_from(&path)[a], 0.1);
    assert_eq!(costs_from(&path)[a], 1.1);
    assert_eq!(costs_from(&path)[tiny], 0.2);
    // An overlay without a setup (an older build's push) keeps the local one.
    save(vec![(a.to_string(), 0.25, None, None)]);
    assert_eq!(costs_from(&path)[a], 1.25);
    // One without a local one either leaves it unmeasured, for --budget to
    // fill from the history, as an entry written before setups were.
    let old = "src/lib.rs::old";
    save(vec![(old.to_string(), 0.3, None, None)]);
    assert_eq!(costs_from(&path)[old], 0.3);
    assert_eq!(
        setup_measured_from(&path),
        HashSet::from([a.to_string(), tiny.to_string()])
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn own_teardown_is_learned_apart_from_the_call_and_scheduled_with_it() {
    let root = temp_root("own-teardown");
    let path = root.join("durations.json");
    let teardown = |id: &str, d: f64, wide: Option<f64>| crate::proto::Report {
        when: "teardown".into(),
        wide_teardown: wide,
        ..call_report(id, "passed", d)
    };
    // Ids under the crate dir (the tests' cwd), so they stay fresh.
    let (slow, last, tiny) = ("src/lib.rs::slow", "src/lib.rs::last", "src/lib.rs::tiny");
    let mut run = Run::default();
    for (id, secs, wide) in [
        (slow, 3.0, None),
        // Last of its module: 2s of it tears down the module's fixtures.
        (last, 2.5, Some(2.0)),
        (tiny, 0.0004, None),
    ] {
        run.record(None, call_report(id, "passed", 0.1));
        run.record(None, teardown(id, secs, wide));
    }
    let save = |add: Vec<Learned>| {
        persist_to(
            &path,
            add.into_iter(),
            &Collected::default(),
            &project_base(),
        )
    };
    save(
        run.learned_timings()
            .map(|(id, call, setup, td)| (id.clone(), call, Some(setup), Some(td)))
            .collect(),
    );
    let raw = load_raw_from(&path);
    let learned = [slow, last, tiny].map(|id| raw[id].teardown);
    assert_eq!(learned, [Some(3.0), Some(0.5), None]);
    // --durations-regress and explain still read the call alone.
    assert_eq!(load_from(&path)[slow], 0.1);
    assert_eq!(costs_from(&path)[slow], 3.1);
    assert_eq!(costs_from(&path)[tiny], 0.1);
    // An older build's push sends none and keeps it; a measured fast one
    // replaces it.
    save(vec![(slow.to_string(), 0.25, None, None)]);
    assert_eq!(costs_from(&path)[slow], 3.25);
    save(vec![(slow.to_string(), 0.25, None, Some(0.0))]);
    assert_eq!(costs_from(&path)[slow], 0.25);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_slow_setup_skip_is_costed_and_keeps_the_call_baseline() {
    let skipped = |id: &str, setup: f64, teardown: f64| {
        let mut run = Run::default();
        for (when, outcome, d) in [
            ("setup", "skipped", setup),
            ("teardown", "passed", teardown),
        ] {
            run.record(
                None,
                crate::proto::Report {
                    when: when.into(),
                    ..call_report(id, outcome, d)
                },
            );
        }
        run
    };
    let id = "t/a.py::t";
    let learn = |raw: &HashMap<String, Timing>, setup, teardown| {
        skipped_costs(raw, &skipped(id, setup, teardown))
    };
    let costed = |call| vec![(id.to_string(), call, Some(4.0), Some(5.0))];
    let entry = |secs| HashMap::from([(id.to_string(), Timing::untagged(secs))]);
    assert_eq!(learn(&HashMap::new(), 4.0, 5.0), costed(0.0));
    // The --durations-regress baseline is the call of its last real run.
    assert_eq!(learn(&entry(0.7), 4.0, 5.0), costed(0.7));
    // An instant skip adds no entry and touches no real one, but does replace
    // what a slow skip left.
    assert_eq!(learn(&HashMap::new(), 0.0002, 0.0001), vec![]);
    assert_eq!(learn(&entry(0.7), 0.0002, 0.0001), vec![]);
    assert_eq!(learn(&entry(0.0), 0.0002, 0.0001).len(), 1);
}

#[test]
fn a_cache_written_before_teardowns_still_loads() {
    let root = temp_root("no-teardown");
    let path = root.join(FILE);
    let id = "src/lib.rs::t";
    let old = br#"{"schema":1,"tests":{"src/lib.rs::t":{"secs":1.0,"setup":0.5}}}"#;
    std::fs::write(&path, old).unwrap();
    assert_eq!(costs_from(&path)[id], 1.5);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn regressed_baseline_survives_an_edit_to_its_file() {
    // The change both edited test_a.py and slowed test_a.py::slow down: the
    // flagged test's old time must be written back under the new hash, not
    // pruned as stale, or the next --durations-regress run has no baseline.
    let root = temp_root("regressed");
    let file = root.join("test_a.py");
    std::fs::write(&file, b"def test_slow(): pass\n").unwrap();
    let old = content_hash(&file);
    let path = root.join("durations.json");
    let raw = HashMap::from([
        (
            "test_a.py::slow".to_string(),
            tagged(0.1, "test_a.py", old.clone()),
        ),
        ("test_a.py::ok".to_string(), tagged(0.2, "test_a.py", old)),
    ]);
    store_to(&path, raw);
    std::fs::write(&file, b"# edited\ndef test_slow(): pass\n").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(SystemTime::now() + std::time::Duration::from_secs(60))
        .unwrap();

    let mut run = Run::default();
    run.record(None, call_report("test_a.py::slow", "passed", 1.2));
    run.mark_duration_regressed("test_a.py::slow", 0.1, 1.2);
    let ids = ["test_a.py::slow".to_string()];
    let collected = collected_at(&root, &ids.iter().collect::<Vec<_>>());
    let carried = regressed_baselines(&load_raw_from(&path), &run);
    persist_to(
        &path,
        run.learned_timings()
            .map(|(id, call, setup, td)| (id.clone(), call, Some(setup), Some(td)))
            .chain(carried),
        &collected,
        &root,
    );

    let after = fresh(load_raw_from(&path), &root);
    assert_eq!(after.get("test_a.py::slow").map(|t| t.secs), Some(0.1));
    // An unflagged test in the edited file is still pruned, to be re-timed.
    assert!(!after.contains_key("test_a.py::ok"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn fresh_survives_mtime_and_line_ending_changes() {
    // A fresh checkout restamps mtimes; autocrlf rewrites LF as CRLF. Neither
    // changes the (newline-normalized) content hash.
    let root = temp_root("mtime");
    let file = root.join("test_m.py");
    std::fs::write(&file, b"def test_m():\n    pass\n").unwrap();
    let h = content_hash(&file);
    std::fs::write(&file, b"def test_m():\r\n    pass\r\n").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1))
        .unwrap();
    let m = HashMap::from([("test_m.py::t".to_string(), tagged(1.0, "test_m.py", h))]);
    assert_eq!(fresh(m, &root).len(), 1);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn fresh_keeps_untagged_entries_only_while_their_file_exists() {
    // No recorded source (legacy, or a run that could not locate it): no
    // hash to check, so kept while the id's file exists under the rootdir.
    // pandas 2026-11-16: 177k untagged ids keyed under another rootdir
    // (`tests/...` where the rootdir holds `venv/.../pandas/tests/...`)
    // were kept forever and made auto-lazy's walk check fail.
    let root = temp_root("untagged");
    std::fs::create_dir_all(root.join("pkg")).unwrap();
    std::fs::write(root.join("pkg/test_a.py"), b"a\n").unwrap();
    let m = HashMap::from([
        ("pkg/test_a.py::t".to_string(), Timing::untagged(1.0)),
        ("pkg/test_a.py::u[1]".to_string(), Timing::untagged(1.0)),
        ("tests/test_a.py::t".to_string(), Timing::untagged(1.0)),
    ]);
    let kept = fresh(m, &root);
    assert_eq!(kept.len(), 2);
    assert!(!kept.contains_key("tests/test_a.py::t"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn entry_keyed_under_another_rootdir_is_dropped() {
    // pandas 2026-11-03: re-rooting the project left 155k ids keyed under
    // the old rootdir (`corpus/work/pandas/venv/...::t`) whose `src`
    // (`venv/...`) still hashed the same, so they were kept forever and
    // parsed on every load. A valid entry's src ends with its id's file.
    let base = temp_root("reroot");
    std::fs::create_dir_all(base.join("pkg")).unwrap();
    std::fs::write(base.join("pkg/test_a.py"), b"a\n").unwrap();
    let hash = crate::cache::current_sha256(&base.join("pkg/test_a.py")).unwrap();
    let tagged = |src: &str| Timing {
        secs: 1.0,
        src: src.into(),
        hash: hash.clone(),
        setup: None,
        teardown: None,
    };
    let map: HashMap<String, Timing> = [
        (
            "old/root/pkg/test_a.py::t".to_string(),
            tagged("pkg/test_a.py"),
        ),
        ("pkg/test_a.py::t".to_string(), tagged("pkg/test_a.py")),
        ("test_a.py::t".to_string(), tagged("pkg/test_a.py")), // rootdir below base
    ]
    .into();
    let kept = fresh(map, &base);
    assert!(!kept.contains_key("old/root/pkg/test_a.py::t"));
    assert!(kept.contains_key("pkg/test_a.py::t") && kept.contains_key("test_a.py::t"));
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn load_reparses_a_rewritten_file_and_revalidates_edits() {
    // The parse is memoized per process; neither a rewritten cache nor an
    // edited test file (a long-lived watch/serve process) may go stale.
    let base = temp_root("memo");
    std::fs::write(base.join("test_m.py"), b"v1\n").unwrap();
    let id = "test_m.py::t".to_string();
    let path = base.join(FILE);
    let run = collected_at(&base, &[&id]);
    persist_to(
        &path,
        [(id.clone(), 1.0, None, None)].into_iter(),
        &run,
        &base,
    );
    assert_eq!(secs_only(fresh(load_raw_from(&path), &base))[&id], 1.0);
    assert_eq!(parsed(&path)[&id].secs, 1.0);
    persist_to(
        &path,
        [(id.clone(), 2.5, None, None)].into_iter(),
        &run,
        &base,
    );
    assert_eq!(parsed(&path)[&id].secs, 2.5, "rewrite re-parsed");
    let mut check = Freshness::new(&base);
    assert!(check.keep(&id, &parsed(&path)[&id]));
    std::fs::write(base.join("test_m.py"), b"v2, edited\n").unwrap();
    let mut check = Freshness::new(&base);
    assert!(
        !check.keep(&id, &parsed(&path)[&id]),
        "edited file invalidates"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn entries_from_different_rootdirs_coexist() {
    // Two runs with different rootdirs (no ini, different path args) record
    // the same relative nodeid shape; each entry carries its own source, so
    // the second save must not prune the first.
    let base = temp_root("roots");
    for pkg in ["pkg_a/tests", "pkg_b/tests"] {
        std::fs::create_dir_all(base.join(pkg)).unwrap();
    }
    std::fs::write(base.join("pkg_a/tests/test_x.py"), b"a\n").unwrap();
    std::fs::write(base.join("pkg_b/tests/test_y.py"), b"b\n").unwrap();
    let path = base.join(FILE);
    let (x, y) = ("test_x.py::t".to_string(), "test_y.py::t".to_string());
    let run_a = collected_at(&base.join("pkg_a/tests"), &[&x]);
    persist_to(
        &path,
        [(x.clone(), 1.0, None, None)].into_iter(),
        &run_a,
        &base,
    );
    let run_b = collected_at(&base.join("pkg_b/tests"), &[&y]);
    persist_to(
        &path,
        [(y.clone(), 2.0, None, None)].into_iter(),
        &run_b,
        &base,
    );

    let raw = load_raw_from(&path);
    assert_eq!(
        raw[&x].src, "pkg_a/tests/test_x.py",
        "stored relative to the cwd"
    );
    let got = secs_only(fresh(raw, &base));
    assert_eq!((got[&x], got[&y]), (1.0, 2.0));
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn source_above_cwd_is_stored_with_parent_components() {
    // Run from a subdirectory with the rootdir above it.
    let root = temp_root("above");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::write(root.join("test_r.py"), b"r\n").unwrap();
    let id = "test_r.py::t".to_string();
    let cwd = root.join("sub");
    let path = cwd.join(FILE);
    persist_to(
        &path,
        [(id.clone(), 1.0, None, None)].into_iter(),
        &collected_at(&root, &[&id]),
        &cwd,
    );
    let raw = load_raw_from(&path);
    assert_eq!(raw[&id].src, "../test_r.py");
    assert_eq!(fresh(raw, &cwd).len(), 1);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn save_without_rootdir_reuses_known_source_else_untagged() {
    // Single-session / remote overlay: no collection report. A test with a
    // previously recorded source keeps being validated; a new one lands
    // untagged and is kept rather than dropped on the next load.
    let root = temp_root("norootdir");
    std::fs::write(root.join("test_k.py"), b"k\n").unwrap();
    std::fs::write(root.join("test_n.py"), b"n\n").unwrap();
    let (k, n) = ("test_k.py::t".to_string(), "test_n.py::t".to_string());
    let path = root.join(FILE);
    persist_to(
        &path,
        [(k.clone(), 1.0, None, None)].into_iter(),
        &collected_at(&root, &[&k]),
        &root,
    );
    persist_to(
        &path,
        [(k.clone(), 3.0, None, None), (n.clone(), 4.0, None, None)].into_iter(),
        &Collected::default(),
        &root,
    );
    let raw = load_raw_from(&path);
    assert!(raw[&k].is_tagged() && raw[&k].secs == 3.0);
    assert!(!raw[&n].is_tagged());
    assert_eq!(fresh(raw, &root).len(), 2);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn save_tags_with_collection_time_hash() {
    // A file edited after collection: its timing is tagged with the
    // pre-edit hash, so the next load drops it. A touched-but-unchanged
    // file keeps its timing.
    let root = temp_root("collected");
    std::fs::write(root.join("test_e.py"), b"def test_e(): pass\n").unwrap();
    std::fs::write(root.join("test_s.py"), b"def test_s(): pass\n").unwrap();
    let (e, s) = ("test_e.py::t".to_string(), "test_s.py::t".to_string());
    let collected = collected_at(&root, &[&e, &s]);

    std::fs::write(root.join("test_e.py"), b"def test_e(): return 1\n").unwrap();
    std::fs::File::options()
        .write(true)
        .open(root.join("test_s.py"))
        .unwrap()
        .set_modified(SystemTime::now() + std::time::Duration::from_secs(60))
        .unwrap();

    let path = root.join(FILE);
    persist_to(
        &path,
        [(e, 1.0, None, None), (s.clone(), 2.0, None, None)].into_iter(),
        &collected,
        &root,
    );
    let got = secs_only(fresh(load_raw_from(&path), &root));
    assert_eq!(got.len(), 1, "test edited after collection re-times");
    assert_eq!(got[&s], 2.0);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn collected_ignores_ids_before_rootdir_is_known() {
    let mut c = Collected::default();
    c.record([&"test_x.py::t".to_string()]);
    assert!(c.hashes.is_empty());
}

#[test]
fn relative_to_walks_up_and_down() {
    let r = |p: &str, b: &str| relative_to(Path::new(p), Path::new(b));
    assert_eq!(r("/a/b/c.py", "/a"), Some(PathBuf::from("b/c.py")));
    assert_eq!(r("/a/c.py", "/a/b"), Some(PathBuf::from("../c.py")));
    assert_eq!(
        r("/a/x/c.py", "/a/b/d"),
        Some(PathBuf::from("../../x/c.py"))
    );
}
