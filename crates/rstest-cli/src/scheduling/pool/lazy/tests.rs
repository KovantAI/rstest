use super::{file_batch, longest_first, order_files, usable_workers, wants_files, Steal};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use crate::scheduling::selection::{file_costs, FileCosts};

fn costs(cache: &HashMap<String, f64>) -> FileCosts {
    file_costs(cache, None)
}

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
fn usable_workers_exceeds_the_file_count_only_for_a_splittable_file() {
    let cwd = Path::new("/proj");
    let files = [PathBuf::from("test_big.py"), PathBuf::from("test_ok.py")];
    let cache = |big: &[f64]| -> HashMap<String, f64> {
        let big = big.iter().enumerate();
        big.map(|(i, &s)| (format!("test_big.py::t{i}"), s))
            .chain([("test_ok.py::t".to_string(), 0.1)])
            .collect()
    };
    let usable = |n, cache: &HashMap<String, f64>, steal| {
        usable_workers(n, &files, &costs(cache), cwd, cwd, steal)
    };
    let even = cache(&[8.0; 16]);
    assert_eq!(usable(8, &even, Steal::OverShare), 8);
    assert_eq!(usable(8, &even, Steal::All), 8);
    // 16 for the big file, one for the other.
    assert_eq!(usable(32, &even, Steal::OverShare), 17);
    // Strict affinity: a file is never split.
    assert_eq!(usable(8, &even, Steal::None), 2);
    // One long test holds nearly all the time: one more worker takes the rest.
    assert_eq!(usable(8, &cache(&[10.0, 0.1, 0.1]), Steal::OverShare), 3);
    // Nothing heavy, or nothing timed yet: one worker per file.
    assert_eq!(usable(8, &cache(&[0.01; 16]), Steal::OverShare), 2);
    assert_eq!(usable(8, &HashMap::new(), Steal::OverShare), 2);
    assert_eq!(usable(1, &even, Steal::OverShare), 1);
    assert_eq!(
        usable_workers(8, &[], &costs(&even), cwd, cwd, Steal::OverShare),
        1
    );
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
    let ordered = order_files(files, &costs(&cache), cwd, cwd, 1).0;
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
    let ordered = order_files(files, &costs(&cache), cwd, cwd, 1).0;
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
    let ordered = order_files(files, &costs(&cache), cwd, Path::new("/proj/pkg"), 1).0;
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
    let ordered = order_files(files, &costs(&cache), cwd, cwd, 2).0;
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
    let ordered = order_files(files, &costs(&HashMap::new()), cwd, cwd, 1).0;
    assert_eq!(ordered, vec!["z.py", "a.py"]); // no cache => unchanged
}

#[test]
fn order_files_keeps_full_path_when_outside_cwd() {
    // A file that isn't under cwd can't be stripped; it stays absolute and,
    // unmatched by the cwd-relative cache keys, lands in the unknown tail.
    let cwd = Path::new("/proj");
    let files = vec![PathBuf::from("/other/test_x.py")];
    let ordered = order_files(files, &costs(&HashMap::new()), cwd, cwd, 1).0;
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
    let (ordered, weights, _) = order_files(files, &costs(&cache), &alias, &alias, 1);
    std::fs::remove_dir_all(&base).unwrap();
    assert_eq!(ordered, vec!["test_b.py", "test_a.py"]);
    assert_eq!(weights.get("test_b.py"), Some(&5.0));
}

#[test]
fn order_files_marks_only_files_well_over_the_fair_share() {
    // 8 + 3 + 1 + 0.4 = 12.4s over 4 workers: share 3.1s. test_big is 4.9s
    // over it (split); test_mid at 3.0s is under (kept whole); nothing at
    // all is over by less than a second, however small the suite.
    let cwd = Path::new("/proj");
    let files: Vec<PathBuf> = ["sub/test_big.py", "test_mid.py", "test_a.py", "test_b.py"]
        .iter()
        .map(|n| cwd.join(n))
        .collect();
    let cache = HashMap::from([
        ("sub/test_big.py::t[0]".to_string(), 4.0),
        ("sub/test_big.py::t[1]".to_string(), 4.0),
        ("test_mid.py::t".to_string(), 3.0),
        ("test_a.py::t".to_string(), 1.0),
        ("test_b.py::t".to_string(), 0.4),
    ]);
    let (_, _, over) = order_files(files.clone(), &costs(&cache), cwd, cwd, 4);
    assert_eq!(over, HashSet::from(["sub/test_big.py".to_string()]));
    // One worker: the share is the whole suite, nothing is over it.
    assert!(order_files(files.clone(), &costs(&cache), cwd, cwd, 1)
        .2
        .is_empty());
    // Keyed like the nodeids workers collect: relative to the rootdir
    // (`/proj/sub` here), not the cwd.
    let (_, _, over) = order_files(
        files,
        &costs(&rootdir_keyed(&cache)),
        cwd,
        &cwd.join("sub"),
        4,
    );
    assert_eq!(over, HashSet::from(["test_big.py".to_string()]));
}

fn rootdir_keyed(cache: &HashMap<String, f64>) -> HashMap<String, f64> {
    cache
        .iter()
        .filter_map(|(k, &v)| Some((k.strip_prefix("sub/")?.to_string(), v)))
        .collect()
}

#[test]
fn order_files_never_splits_a_file_long_only_by_its_test_count() {
    // packaging's shape: one file of many sub-millisecond tests records
    // ~0s of call time. It is collection-bound, so splitting it would only
    // make each thief collect it again: not over-share.
    let cwd = Path::new("/proj");
    let files: Vec<PathBuf> = ["test_version.py", "test_a.py", "test_b.py"]
        .iter()
        .map(|n| cwd.join(n))
        .collect();
    let mut cache: HashMap<String, f64> = (0..20_000)
        .map(|i| (format!("test_version.py::t[{i}]"), 0.0))
        .collect();
    cache.insert("test_a.py::t".into(), 0.3);
    cache.insert("test_b.py::t".into(), 0.3);
    let (_, _, over) = order_files(files, &costs(&cache), cwd, cwd, 4);
    assert!(over.is_empty(), "{over:?}");
}

#[test]
fn longest_first_pairs_each_long_test_with_a_short_one() {
    let ids = |names: &[&str]| -> Vec<String> { names.iter().map(|n| n.to_string()).collect() };
    let durations = HashMap::from([
        ("t::a".to_string(), 0.1),
        ("t::mid".to_string(), 10.0),
        ("t::b".to_string(), 0.2),
        ("t::long".to_string(), 55.0),
        ("t::c".to_string(), 0.3),
    ]);
    // "t::new" has no cached time: it counts as short.
    let got = longest_first(
        ids(&["t::a", "t::mid", "t::b", "t::long", "t::c", "t::new"]),
        &durations,
    );
    assert_eq!(
        got,
        ids(&["t::long", "t::a", "t::mid", "t::b", "t::c", "t::new"])
    );
    // More long tests than short ones, and none at all.
    let got = longest_first(ids(&["t::mid", "t::a", "t::long"]), &durations);
    assert_eq!(got, ids(&["t::long", "t::a", "t::mid"]));
    let short = ids(&["t::c", "t::a", "t::b"]);
    assert_eq!(longest_first(short.clone(), &durations), short);
}
