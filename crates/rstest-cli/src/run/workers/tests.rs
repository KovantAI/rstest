use super::{
    cap_workers_by_files, cap_workers_by_time, names_existing_path, parse_numprocesses,
    size_by_cache, Selection, Timed,
};

fn sv(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

#[test]
fn parse_numprocesses_parses_and_rejects() {
    assert_eq!(parse_numprocesses("4", &[]).unwrap(), 4);
    assert_eq!(parse_numprocesses("0", &[]).unwrap(), 0);
    assert!(parse_numprocesses("-1", &[]).is_err());
    // Regression: the error names the bad value and where it comes from,
    // not just a bare `invalid digit found in string`.
    let err = format!("{:#}", parse_numprocesses("abc", &[]).unwrap_err());
    assert!(err.contains("\"abc\""), "{err}");
    assert!(err.contains("--numprocesses"), "{err}");
    assert!(err.contains("non-negative integer or \"auto\""), "{err}");
}

#[test]
fn names_existing_path_counts_paths_and_nodeids_not_flags() {
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    // Cargo runs unit tests from the crate root, where Cargo.toml exists.
    assert!(names_existing_path(&s(&["Cargo.toml"])));
    assert!(names_existing_path(&s(&["Cargo.toml::test_x"])));
    assert!(names_existing_path(&s(&["--pyargs", "some.pkg"])));
    assert!(!names_existing_path(&s(&["-q", "--maxfail=1"])));
    assert!(!names_existing_path(&s(&[
        "nope.py::test_x",
        "missing_dir"
    ])));
}

#[test]
fn foreign_cache_does_not_size_workers() {
    // A rootdir walk that climbs out of the project (a monorepo root with no
    // pytest config) lands on another repo's cache: 8 tiny tests, none in the
    // selection. It must not shrink -n auto (langgraph ran every project -n1).
    let cache: std::collections::HashMap<String, f64> = (0..8)
        .map(|i| (format!("other/tests/test_x.py::t{i}"), 0.02))
        .collect();
    let none_timed = Timed {
        tests: 0,
        secs: 0.0,
        cold: 168,
    };
    assert_eq!(size_by_cache(14, &none_timed, false, &cache), 14);
    // A partly timed whole suite still trusts the cache it matched.
    let partly = Timed {
        tests: 8,
        secs: 0.16,
        cold: 3,
    };
    assert_eq!(size_by_cache(14, &partly, false, &cache), 1);
}

#[test]
fn cap_workers_helpers_shrink_but_never_below_one() {
    // Files: never more workers than files; an empty walk is a no-op.
    assert_eq!(cap_workers_by_files(8, 3), 3);
    assert_eq!(cap_workers_by_files(8, 0), 8);
    assert_eq!(cap_workers_by_files(2, 5), 2);
    // Time: ~0.25s of work per worker, floored at 1.
    assert_eq!(cap_workers_by_time(8, 1.0, 0), 4); // ceil(1/0.25)=4
    assert_eq!(cap_workers_by_time(8, 0.1, 0), 1); // ceil(0.4)=1
    assert_eq!(cap_workers_by_time(8, 0.0, 0), 1); // never below 1

    // 50 trivial tests: 10ms of overhead, 1 worker.
    assert_eq!(cap_workers_by_time(8, 0.0, 50), 1);
    // 10,000 trivial tests record 0.0s each but cost ~2s of framework
    // overhead: they need workers, not 1 (-n auto ran 3x slower than -n 8).
    assert_eq!(cap_workers_by_time(14, 0.0, 10_000), 8);
}

#[test]
fn auto_selection_counts_timed_tests_not_files() {
    let root = std::env::temp_dir().join(format!("rstest-auto-sel-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("tests")).unwrap();
    for f in ["test_a.py", "test_b.py"] {
        std::fs::write(root.join("tests").join(f), "").unwrap();
    }
    let a = root.join("tests/test_a.py");
    let b = root.join("tests/test_b.py");
    let cache: std::collections::HashMap<String, f64> = (0..20)
        .map(|i| (format!("tests/test_a.py::test_io[{i}]"), 0.25))
        .collect();

    // One timed file: its 20 tests are the units, not 1 file.
    let sel = Selection::from_args(&root, &sv(&["tests/test_a.py"]));
    let t = sel.timed(std::slice::from_ref(&a), &cache, &root);
    assert_eq!((t.tests, t.cold, t.units()), (20, 0, 20));
    assert!((t.secs - 5.0).abs() < 1e-9);

    // An untimed file is one cold unit.
    let t = sel.timed(&[a.clone(), b.clone()], &cache, &root);
    assert_eq!((t.tests, t.cold), (20, 1));

    // A nodeid matches itself and its parametrizations only.
    let sel = Selection::from_args(&root, &sv(&["-k", "x", "tests/test_a.py::test_io"]));
    assert!(sel.paths.is_empty() && sel.nodeids.len() == 1);
    assert_eq!(sel.timed(&[], &cache, &root).units(), 20);
    let sel = Selection::from_args(&root, &sv(&["tests/test_a.py::test_io[3]"]));
    assert_eq!(sel.timed(&[], &cache, &root).units(), 1);
    let sel = Selection::from_args(&root, &sv(&["tests/test_b.py::test_x"]));
    assert_eq!(
        sel.timed(&[], &cache, &root),
        Timed {
            tests: 0,
            secs: 0.0,
            cold: 1
        }
    );
    let _ = std::fs::remove_dir_all(&root);
}
