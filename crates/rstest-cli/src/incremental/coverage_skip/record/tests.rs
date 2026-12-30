use super::*;
use crate::incremental::coverage_skip::{load, stored_index_cov_args};

#[test]
fn record_keeps_unrun_green_tests_of_a_subset_run() {
    let scope = std::env::temp_dir().join(format!("rstest-covskip-merge-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scope);
    std::fs::create_dir_all(&scope).unwrap();
    let file = |name: &str, body: &str| {
        let p = scope.join(name);
        std::fs::write(&p, body).unwrap();
        p.to_string_lossy().into_owned()
    };
    let a = file("t_a.py", "def test_a(): pass\n");
    let b = file("t_b.py", "def test_b(): pass\n");
    let c = file("t_c.py", "def test_c(): pass\n");
    let ids = |names: &[&str]| -> HashSet<String> { names.iter().map(|s| s.to_string()).collect() };
    let (ta, tb, tc) = (
        format!("{a}::test_a"),
        format!("{b}::test_b"),
        format!("{c}::test_c"),
    );
    let cfg = |fp: &str| ConfigState {
        fp: fp.to_string(),
        ..ConfigState::default()
    };
    record(
        &scope,
        &cfg("A"),
        ids(&[&ta, &tb, &tc]),
        HashMap::new(),
        &ids(&[&ta, &tb, &tc]),
        None,
        &Default::default(),
    );
    // A subset run executes only test_b (green). test_a and test_c were not
    // run: kept. test_c's file was edited meanwhile, so it keeps the hash
    // it was recorded under (never the new content's), which busts its skip.
    let c_old = current_sha256(Path::new(&c)).unwrap();
    std::fs::write(&c, "def test_c(): assert 1\n").unwrap();
    record(
        &scope,
        &cfg("A"),
        ids(&[&tb]),
        HashMap::new(),
        &ids(&[&tb]),
        None,
        &Default::default(),
    );
    let b1 = load(&scope, "A");
    assert_eq!(b1.green, ids(&[&ta, &tb, &tc]));
    assert_eq!(b1.test_file_hashes.get(&c), Some(&c_old));
    // A test file this run hashed with new content drops the unrun tests
    // recorded under its old content.
    let tb2 = format!("{b}::test_b2");
    std::fs::write(&b, "def test_b(): pass\ndef test_b2(): pass\n").unwrap();
    record(
        &scope,
        &cfg("A"),
        ids(&[&tb2]),
        HashMap::new(),
        &ids(&[&tb2]),
        None,
        &Default::default(),
    );
    let b2 = load(&scope, "A").green;
    assert!(b2.contains(&tb2) && !b2.contains(&tb), "{b2:?}");
    // A test this run executed and that is not green now is dropped.
    record(
        &scope,
        &cfg("A"),
        ids(&[&tb]),
        HashMap::new(),
        &ids(&[&ta, &tb]),
        None,
        &Default::default(),
    );
    assert!(!load(&scope, "A").green.contains(&ta));
    // A different config fingerprint carries nothing over.
    record(
        &scope,
        &cfg("A"),
        ids(&[&ta, &tb]),
        HashMap::new(),
        &ids(&[&ta, &tb]),
        None,
        &Default::default(),
    );
    record(
        &scope,
        &cfg("B"),
        ids(&[&tb]),
        HashMap::new(),
        &ids(&[&tb]),
        None,
        &Default::default(),
    );
    assert_eq!(load(&scope, "B").green, ids(&[&tb]));
    let _ = std::fs::remove_dir_all(&scope);
}

#[test]
fn test_file_hashes_hashes_existing_files_only() {
    // An existing test file is hashed once; a nonexistent one is omitted.
    let dir = std::env::temp_dir().join(format!("rstest-tfh-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let real = dir.join("t_real.py");
    std::fs::write(&real, b"def test_x(): pass\n").unwrap();
    let real_id = format!("{}::test_x", real.to_string_lossy());
    let green: HashSet<String> = [real_id.clone(), "does_not_exist.py::test_y".to_string()]
        .into_iter()
        .collect();
    let hashes = test_file_hashes(&green);
    assert!(hashes.contains_key(real.to_string_lossy().as_ref()));
    assert!(!hashes.contains_key("does_not_exist.py"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn record_and_read_round_trip_with_config_gate() {
    let scope = std::env::temp_dir().join(format!("rstest-covskip-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scope);
    std::fs::create_dir_all(&scope).unwrap();
    let green: HashSet<String> = ["t.py::test_a".to_string()].into_iter().collect();
    let lines: HashMap<String, u64> = [("t.py::test_a".to_string(), 7)].into_iter().collect();
    let cfg = |fp: &str| ConfigState {
        started: None,
        fp: fp.to_string(),
        test_named: HashMap::new(),
        index_cov_args: Some(vec!["--cov=pkg".to_string()]),
        index_cov_cwd: None,
        meta: HashMap::new(),
    };
    record(
        &scope,
        &cfg("cfg-A"),
        green,
        lines,
        &HashSet::new(),
        None,
        &Default::default(),
    );
    let b = load(&scope, "cfg-A");
    assert!(b.green.contains("t.py::test_a"));
    // The def line round-trips for restoring a cached entry next run.
    assert_eq!(b.test_lines.get("t.py::test_a"), Some(&7));
    // A config change (different fingerprint) disables skipping.
    assert!(load(&scope, "cfg-B").green.is_empty());
    // The index's coverage args round-trip, ungated by the fingerprint.
    assert_eq!(
        stored_index_cov_args(&scope),
        Some(vec!["--cov=pkg".to_string()])
    );
}

#[test]
fn test_file_hashes_dedups_shared_test_file() {
    // Two green nodeids in ONE test file: the file is hashed exactly once
    // (the `contains_key` short-circuit), not re-read per nodeid.
    let dir = std::env::temp_dir().join(format!("rstest-tfh-dedup-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let tf = dir.join("t_shared.py");
    std::fs::write(&tf, b"def test_x(): pass\ndef test_y(): pass\n").unwrap();
    let rel = tf.to_string_lossy().to_string();
    let green: HashSet<String> = [format!("{rel}::test_x"), format!("{rel}::test_y")]
        .into_iter()
        .collect();
    let hashes = test_file_hashes(&green);
    // One distinct file -> one entry, regardless of the two nodeids.
    assert_eq!(hashes.len(), 1);
    assert!(hashes.contains_key(rel.as_str()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_record_reuses_a_module_level_hash_only_while_file_and_lines_match() {
    let m = ModuleHash {
        keep: vec!["f".to_string()],
        file: "W".to_string(),
        lines: "D".to_string(),
    };
    let prev = Outcomes {
        import_hashes: [("a.py".to_string(), "M".to_string())].into(),
        import_keep: [("a.py".to_string(), m.clone())].into(),
        ..Outcomes::default()
    };
    assert_eq!(
        reusable(&prev, "a.py", "W", "D"),
        Some(("M".to_string(), m))
    );
    assert_eq!(reusable(&prev, "a.py", "W2", "D"), None, "file edited");
    assert_eq!(
        reusable(&prev, "a.py", "W", "D2"),
        None,
        "shared lines moved"
    );
    assert_eq!(reusable(&prev, "b.py", "W", "D"), None, "not recorded");
}

#[test]
fn inputs_are_trusted_only_from_a_run_of_every_green_test() {
    let ids = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<HashSet<_>>();
    let seen = crate::reporting::report::SeenInputs {
        spawners: ["t.py::a".to_string()].into_iter().collect(),
        ..Default::default()
    };
    // A cached test read nothing this run: no record yet means none now.
    assert_eq!(
        next_inputs(
            None,
            &seen,
            &ids(&["t.py::a", "t.py::b"]),
            &ids(&["t.py::a"])
        ),
        None
    );
    let all = next_inputs(None, &seen, &ids(&["t.py::a"]), &ids(&["t.py::a"])).unwrap();
    assert!(all.spawners.contains("t.py::a"));
    // Later runs add to it; a spawner that stopped being green is dropped.
    let prev = RecordedInputs {
        reads: ["docs/x.md".to_string()].into_iter().collect(),
        spawners: ids(&["t.py::gone"]).into_iter().collect(),
        ..Default::default()
    };
    let next = next_inputs(Some(&prev), &seen, &ids(&["t.py::a"]), &HashSet::new()).unwrap();
    assert!(next.reads.contains("docs/x.md"));
    assert_eq!(next.spawners, ids(&["t.py::a"]).into_iter().collect());
}

#[test]
fn a_test_file_saved_mid_run_is_not_recorded_green() {
    let scope = std::env::temp_dir().join(format!("rstest-covskip-midrun-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scope);
    std::fs::create_dir_all(&scope).unwrap();
    let t = scope.join("t_w.py");
    std::fs::write(&t, "def test_w(): pass\n").unwrap();
    let id: HashSet<String> = [format!("{}::test_w", t.display())].into();
    let cfg = |started| ConfigState {
        fp: "A".to_string(),
        started: Some(started),
        ..ConfigState::default()
    };
    let rec = |started| {
        record(
            &scope,
            &cfg(started),
            id.clone(),
            HashMap::new(),
            &id,
            None,
            &Default::default(),
        )
    };
    // Saved before the run started: recorded.
    let before = std::time::SystemTime::now();
    std::thread::sleep(std::time::Duration::from_millis(20));
    rec(std::time::SystemTime::now());
    assert_eq!(load(&scope, "A").green, id);
    // Saved after the run started (the run tested the old body): the record
    // is dropped, so the next run skips nothing.
    std::fs::write(&t, "def test_w(): assert 0\n").unwrap();
    rec(before);
    assert!(load(&scope, "A").green.is_empty());
    let _ = std::fs::remove_dir_all(&scope);
}

/// A two-test project whose index says `renders` executed `page.html` and
/// `helper.py`, recorded after `touched` was rewritten mid-run.
fn green_after_mid_run_save(name: &str, touched: &str) -> (HashSet<String>, HashSet<String>) {
    let scope = std::env::temp_dir().join(format!("rstest-covskip-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scope);
    std::fs::create_dir_all(&scope).unwrap();
    let path = |f: &str| scope.join(f).to_string_lossy().into_owned();
    for f in ["t_w.py", "page.html", "helper.py"] {
        std::fs::write(scope.join(f), "x\n").unwrap();
    }
    let renders = format!("{}::test_renders", path("t_w.py"));
    let other = format!("{}::test_other", path("t_w.py"));
    let entry = || crate::select::CoverageFile {
        lines: [(1, vec![renders.clone()])].into(),
        ..Default::default()
    };
    let index = crate::select::CoverageIndex {
        files: [(path("page.html"), entry()), (path("helper.py"), entry())].into(),
        ..Default::default()
    };
    std::thread::sleep(std::time::Duration::from_millis(20));
    let started = std::time::SystemTime::now();
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(scope.join(touched), "x\n").unwrap();
    let all: HashSet<String> = [renders, other.clone()].into();
    record_with_index(
        &scope,
        &ConfigState {
            fp: "A".to_string(),
            started: Some(started),
            ..ConfigState::default()
        },
        all.clone(),
        HashMap::new(),
        &all,
        None,
        &Default::default(),
        &index,
    );
    let green = load(&scope, "A").green;
    let _ = std::fs::remove_dir_all(&scope);
    (green, [other].into())
}

#[test]
fn a_template_touched_mid_run_forgets_only_the_tests_that_rendered_it() {
    // jinja2: one test `os.utime`s a template that coverage measures, so every
    // run dropped the whole record and `--incremental` never skipped anything.
    let (green, untouched) = green_after_mid_run_save("template", "page.html");
    assert_eq!(green, untouched);
}

#[test]
fn a_covered_python_file_saved_mid_run_drops_the_record() {
    // Tests can depend on it without covering it (a fixture that ran under
    // another test), so nothing is vouched for.
    assert!(green_after_mid_run_save("python", "helper.py").0.is_empty());
}

#[test]
fn a_future_mtime_is_not_a_mid_run_save() {
    // `os.utime`, `touch -d` or an unpacked archive can date mtime ahead of
    // the clock. A file written before the run must not read as saved during
    // it, or every record is dropped until the clock catches up (Windows used
    // to compare mtime, so DV-13 flaked there).
    let dir = std::env::temp_dir().join(format!("rstest-covskip-future-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("m.py");
    std::fs::write(&f, "x = 1\n").unwrap();
    let file = std::fs::File::options().write(true).open(&f).unwrap();
    file.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(3600))
        .unwrap();
    drop(file);
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert!(!saved_since(&f, std::time::SystemTime::now()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn filetime_converts_from_the_1601_epoch() {
    let t = |ticks| filetime_to_system(ticks);
    assert_eq!(t(116_444_736_000_000_000), Some(std::time::UNIX_EPOCH));
    assert_eq!(
        t(116_444_736_000_000_000 + 15),
        Some(std::time::UNIX_EPOCH + std::time::Duration::from_nanos(1500))
    );
    assert_eq!(t(0), None);
}
