use super::{file_batch, order_files, wants_files};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};

fn queue(n: usize) -> VecDeque<String> {
    (0..n).map(|i| format!("t{i}.py")).collect()
}

#[test]
fn file_batch_without_timings_takes_a_quarter_share_and_at_least_one() {
    let none = HashMap::new();
    assert_eq!(file_batch(&queue(1000), &none, 8), 32);
    assert_eq!(file_batch(&queue(1000), &none, 1), 250);
    assert_eq!(file_batch(&queue(3), &none, 8), 1);
    assert_eq!(file_batch(&queue(0), &none, 8), 0);
}

#[test]
fn file_batch_deals_heavy_files_one_per_batch() {
    // Heaviest first, as `order_files` leaves it: 8 files hold 90% of the
    // seconds. Counting files, the first worker to ask took all 8.
    let q = queue(1000);
    let weights: HashMap<String, f64> = q
        .iter()
        .enumerate()
        .map(|(i, f)| (f.clone(), if i < 8 { 100.0 } else { 0.1 }))
        .collect();
    assert_eq!(file_batch(&q, &weights, 8), 1);
    // The light tail goes back to the count cap.
    let tail: VecDeque<String> = q.into_iter().skip(8).collect();
    assert_eq!(file_batch(&tail, &weights, 8), 31);
}

#[test]
fn wants_files_only_when_idle_enough() {
    assert!(wants_files(0, 0, 0, 64));
    assert!(wants_files(0, 64, 64, 64)); // at the limit
    assert!(!wants_files(1, 0, 0, 64)); // still collecting
    assert!(!wants_files(0, 0, 65, 64)); // enough in flight
                                         // Plenty queued but little in flight: took files before, piling the
                                         // heaviest files on one worker.
    assert!(!wants_files(0, 78_000, 10, 64));
}

#[test]
fn order_files_sorts_known_by_total_then_unknown_in_path_order() {
    let cwd = Path::new("/proj");
    let files = vec![
        PathBuf::from("/proj/test_a.py"),
        PathBuf::from("/proj/test_b.py"),
        PathBuf::from("/proj/test_c.py"),
    ];
    // Nodeid keys group by the file prefix (before `::`); test_a sums to 3.0.
    let cache = HashMap::from([
        ("test_a.py::t1".to_string(), 1.0),
        ("test_a.py::t2".to_string(), 2.0),
        ("test_b.py::t".to_string(), 5.0),
        // test_c.py absent => unknown, ordered last in input order.
    ]);
    let ordered = order_files(files, &cache, cwd, cwd, 1).0;
    assert_eq!(ordered, vec!["test_b.py", "test_a.py", "test_c.py"]);
}

#[test]
fn order_files_matches_backslash_paths_to_slash_cache_keys() {
    // Windows paths carry `\`, cached nodeids `/`: they must still match.
    let cwd = Path::new("/proj");
    let files = vec![
        PathBuf::from("/proj/tests\\test_a.py"),
        PathBuf::from("/proj/tests\\test_b.py"),
    ];
    let cache = HashMap::from([
        ("tests/test_a.py::t".to_string(), 1.0),
        ("tests/test_b.py::t".to_string(), 5.0),
    ]);
    let ordered = order_files(files, &cache, cwd, cwd, 1).0;
    assert_eq!(ordered, vec!["tests/test_b.py", "tests/test_a.py"]);
}

#[test]
fn order_files_matches_cache_keyed_on_a_rootdir_below_cwd() {
    // pandas from the corpus: cwd is the venv's parent, pytest's rootdir
    // the installed package, so cached nodeids read `tests/...` while the
    // walked files read `pkg/tests/...`. Workers still get cwd paths.
    let cwd = Path::new("/proj");
    let files = vec![
        PathBuf::from("pkg/tests/test_a.py"),
        PathBuf::from("pkg/tests/test_b.py"),
    ];
    let cache = HashMap::from([
        ("tests/test_a.py::t".to_string(), 1.0),
        ("tests/test_b.py::t".to_string(), 5.0),
    ]);
    let ordered = order_files(files, &cache, cwd, Path::new("/proj/pkg"), 1).0;
    assert_eq!(ordered, vec!["pkg/tests/test_b.py", "pkg/tests/test_a.py"]);
}

#[test]
fn order_files_puts_only_long_poles_first_and_keeps_path_order() {
    // agent-platform-backend: one flat tests/ dir whose neighbouring files
    // share imports and fixtures. Sorting every file by weight scattered
    // them over the workers (65.1s against 52.7s); only a long pole
    // (total / (POLE_SHARE * workers) or more) jumps the queue.
    let cwd = Path::new("/proj");
    let names = [
        "test_a.py",
        "test_b.py",
        "test_big.py",
        "test_c.py",
        "test_d.py",
    ];
    let files: Vec<PathBuf> = names.iter().map(|n| cwd.join(n)).collect();
    let cache = HashMap::from([
        ("test_a.py::t".to_string(), 0.5),
        ("test_b.py::t".to_string(), 0.1),
        ("test_big.py::t".to_string(), 20.0),
        ("test_c.py::t".to_string(), 0.4),
        ("test_d.py::t".to_string(), 0.2),
    ]);
    // 21.2s over 2 workers: the pole cut is 21.2 / (16 * 2) = 0.66s, so
    // only test_big leads; the light files keep path order, not weight
    // order.
    let ordered = order_files(files, &cache, cwd, cwd, 2).0;
    assert_eq!(
        ordered,
        vec![
            "test_big.py",
            "test_a.py",
            "test_b.py",
            "test_c.py",
            "test_d.py"
        ]
    );
}

#[test]
fn order_files_all_unknown_keeps_input_order() {
    let cwd = Path::new("/proj");
    let files = vec![PathBuf::from("/proj/z.py"), PathBuf::from("/proj/a.py")];
    let ordered = order_files(files, &HashMap::new(), cwd, cwd, 1).0;
    assert_eq!(ordered, vec!["z.py", "a.py"]); // no cache => unchanged
}

#[test]
fn order_files_keeps_full_path_when_outside_cwd() {
    // A file that isn't under cwd can't be stripped; it stays absolute and,
    // unmatched by the cwd-relative cache keys, lands in the unknown tail.
    let cwd = Path::new("/proj");
    let files = vec![PathBuf::from("/other/test_x.py")];
    let ordered = order_files(files, &HashMap::new(), cwd, cwd, 1).0;
    assert_eq!(ordered, vec!["/other/test_x.py"]);
}

#[cfg(unix)]
#[test]
fn order_files_strips_a_cwd_spelled_differently_from_the_walk() {
    // Windows CI: the walk yields canonical `\\?\C:\...` paths while the
    // cwd is GitHub's 8.3 `RUNNER~1` spelling. Unstripped, workers got
    // absolute paths outside pytest's rootdir, every file's nodeids came
    // back as `::test_x[i]`, and 4 files x 500 tests ran as 500. A
    // symlinked cwd is the same split on unix.
    let base = std::env::temp_dir().join(format!("rstest-lazy-alias-{}", std::process::id()));
    let real = base.join("real");
    std::fs::create_dir_all(&real).unwrap();
    let alias = base.join("alias");
    let _ = std::fs::remove_file(&alias);
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    let real = real.canonicalize().unwrap();
    for f in ["test_a.py", "test_b.py"] {
        std::fs::write(real.join(f), "").unwrap();
    }
    let files = vec![real.join("test_a.py"), real.join("test_b.py")];
    let cache = HashMap::from([("test_b.py::t".to_string(), 5.0)]);
    let (ordered, weights) = order_files(files, &cache, &alias, &alias, 1);
    std::fs::remove_dir_all(&base).unwrap();
    assert_eq!(ordered, vec!["test_b.py", "test_a.py"]);
    assert_eq!(weights.get("test_b.py"), Some(&5.0));
}
