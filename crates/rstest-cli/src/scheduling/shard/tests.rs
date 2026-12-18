use super::*;

fn ids(names: &[&str]) -> Vec<String> {
    names.iter().map(|s| s.to_string()).collect()
}

#[test]
fn parse_valid_and_invalid() {
    assert_eq!(parse_shard("2/4").unwrap(), (2, 4));
    assert_eq!(parse_shard("1/1").unwrap(), (1, 1));
    assert!(parse_shard("0/4").is_err()); // K must be >= 1
    assert!(parse_shard("5/4").is_err()); // K must be <= N
    assert!(parse_shard("2/0").is_err()); // N must be >= 1
    assert!(parse_shard("2").is_err()); // needs a slash
    assert!(parse_shard("a/4").is_err()); // non-integer
}

#[test]
fn buckets_partition_the_suite() {
    // Union of all shards == full set, and shards are disjoint.
    let names: Vec<String> = (0..50).map(|i| format!("t{i}")).collect();
    let cache: HashMap<String, f64> = (0..50).map(|i| (format!("t{i}"), (i % 7) as f64)).collect();
    let n = 4;
    let mut seen = Vec::new();
    for k in 1..=n {
        let mut bucket = shard_indices(&names, &cache, k, n);
        seen.append(&mut bucket);
    }
    seen.sort_unstable();
    assert_eq!(seen, (0..50u64).collect::<Vec<_>>());
}

#[test]
fn cold_cache_splits_evenly_by_count() {
    let names: Vec<String> = (0..12).map(|i| format!("t{i}")).collect();
    let empty = HashMap::new();
    let sizes: Vec<usize> = (1..=3)
        .map(|k| shard_indices(&names, &empty, k, 3).len())
        .collect();
    assert_eq!(sizes, vec![4, 4, 4]); // round-robin, no cache
}

#[test]
fn warm_cache_balances_wall_time() {
    // One 100s hog + many 1s tests: the hog's bucket must not also get a
    // disproportionate pile of the small ones.
    let names = ids(&["hog", "a", "b", "c", "d", "e", "f", "g"]);
    let mut cache = HashMap::new();
    cache.insert("hog".to_string(), 100.0);
    for t in ["a", "b", "c", "d", "e", "f", "g"] {
        cache.insert(t.to_string(), 1.0);
    }
    // Bucket with the hog gets only the hog (100 >> 7*1).
    let with_hog: Vec<Vec<u64>> = (1..=2)
        .map(|k| shard_indices(&names, &cache, k, 2))
        .collect();
    let hog_bucket = if with_hog[0].contains(&0) { 0 } else { 1 };
    assert_eq!(with_hog[hog_bucket], vec![0]);
    assert_eq!(with_hog[1 - hog_bucket].len(), 7);
}

#[test]
fn deterministic_across_calls() {
    let names: Vec<String> = (0..30).map(|i| format!("t{i}")).collect();
    let cache: HashMap<String, f64> = (0..30)
        .map(|i| (format!("t{i}"), (i * 3 % 11) as f64))
        .collect();
    assert_eq!(
        shard_indices(&names, &cache, 2, 5),
        shard_indices(&names, &cache, 2, 5)
    );
}

#[test]
fn zero_duration_tests_spread_across_shards() {
    // 400 trivial tests cached at 0.0 plus one long pole: the trivial
    // ones must not all pile into one bucket.
    let mut names: Vec<String> = (0..400).map(|i| format!("t{i}")).collect();
    names.push("long".to_string());
    let mut cache: HashMap<String, f64> = names.iter().map(|n| (n.clone(), 0.0)).collect();
    cache.insert("long".to_string(), 0.5);
    let n = 4;
    let buckets: Vec<Vec<u64>> = (1..=n)
        .map(|k| shard_indices(&names, &cache, k, n))
        .collect();
    let sizes: Vec<usize> = buckets.iter().map(Vec::len).collect();
    let mut seen: Vec<u64> = buckets.iter().flatten().copied().collect();
    seen.sort_unstable();
    assert_eq!(seen, (0..401u64).collect::<Vec<_>>());
    for b in buckets.iter().filter(|b| !b.contains(&400)) {
        assert!((50..=200).contains(&b.len()), "sizes {sizes:?}");
    }
}

#[test]
fn equal_loads_tie_break_by_count() {
    let assign = lpt_assign(&[0.0; 9], 3);
    let mut sizes = [0usize; 3];
    for b in assign {
        sizes[b] += 1;
    }
    assert_eq!(sizes, [3, 3, 3]);
}

#[test]
fn shard_files_times_backslash_paths() {
    // Windows paths carry `\`, cached nodeids `/`: a lookup miss would
    // weigh every file the same and pair the long file with a short one.
    let cwd = PathBuf::from("/p");
    let files: Vec<PathBuf> = ["big", "a", "b"]
        .iter()
        .map(|f| cwd.join(format!("tests\\{f}.py")))
        .collect();
    let cache = HashMap::from([
        ("tests/big.py::t".to_string(), 10.0),
        ("tests/a.py::t".to_string(), 1.0),
        ("tests/b.py::t".to_string(), 1.0),
    ]);
    let shards: Vec<_> = (1..=2)
        .map(|k| shard_files(&files, &cache, &cwd, &cwd, k, 2))
        .collect();
    assert!(shards.contains(&vec![files[0].clone()]), "got {shards:?}");
}

#[test]
fn shard_files_weighs_by_cache_keyed_on_a_rootdir_below_cwd() {
    // Cached nodeids hang off the rootdir (`/p/pkg`), not the cwd: a
    // lookup miss would weigh every file the same and pair the long file
    // with a short one.
    let cwd = PathBuf::from("/p");
    let files: Vec<PathBuf> = ["big", "a", "b"]
        .iter()
        .map(|f| PathBuf::from(format!("pkg/tests/{f}.py")))
        .collect();
    let cache = HashMap::from([
        ("tests/big.py::t".to_string(), 10.0),
        ("tests/a.py::t".to_string(), 1.0),
        ("tests/b.py::t".to_string(), 1.0),
    ]);
    let root = cwd.join("pkg");
    let shards: Vec<_> = (1..=2)
        .map(|k| shard_files(&files, &cache, &cwd, &root, k, 2))
        .collect();
    assert!(shards.contains(&vec![files[0].clone()]), "got {shards:?}");
}

#[test]
fn shard_files_partition_and_spread_zero_files() {
    let cwd = PathBuf::from("/p");
    let files: Vec<PathBuf> = (0..8).map(|i| cwd.join(format!("t{i}.py"))).collect();
    let mut cache = HashMap::new();
    for i in 0..8 {
        for t in 0..5 {
            cache.insert(format!("t{i}.py::test_{t}"), 0.0);
        }
    }
    let n = 4;
    let mut seen = Vec::new();
    for k in 1..=n {
        let got = shard_files(&files, &cache, &cwd, &cwd, k, n);
        assert_eq!(got.len(), 2);
        seen.extend(got);
    }
    seen.sort();
    assert_eq!(seen, files);
}

#[test]
fn shard_files_near_tie_is_deterministic() {
    // b.py = 0.6 vs a.py = 0.1 + 0.2 + 0.3: an unordered float sum could
    // land either side of 0.6. Every shard must agree across calls.
    let cwd = PathBuf::from("/p");
    let files = vec![cwd.join("b.py"), cwd.join("a.py")];
    let mut cache = HashMap::new();
    cache.insert("b.py::t".to_string(), 0.6);
    cache.insert("a.py::x".to_string(), 0.1);
    cache.insert("a.py::y".to_string(), 0.2);
    cache.insert("a.py::z".to_string(), 0.3);
    let first: Vec<Vec<PathBuf>> = (1..=2)
        .map(|k| shard_files(&files, &cache, &cwd, &cwd, k, 2))
        .collect();
    for _ in 0..50 {
        let c2: HashMap<String, f64> = cache.iter().map(|(k, v)| (k.clone(), *v)).collect();
        for k in 1..=2 {
            assert_eq!(shard_files(&files, &c2, &cwd, &cwd, k, 2), first[k - 1]);
        }
    }
    assert_eq!(first[0].len() + first[1].len(), 2);
}

#[test]
fn single_shard_keeps_all() {
    let names = ids(&["a", "b", "c"]);
    assert_eq!(shard_indices(&names, &HashMap::new(), 1, 1), vec![0, 1, 2]);
}

#[test]
fn groups_never_split_and_partition() {
    // Two files, several tests each. No test of a file may land in a
    // different shard than its siblings; union == full set; disjoint.
    let names = ids(&[
        "a.py::t0", "a.py::t1", "a.py::t2", "b.py::t0", "b.py::t1", "c.py::t0",
    ]);
    let keys: Vec<Option<String>> = names
        .iter()
        .map(|id| Some(id.split("::").next().unwrap().to_string()))
        .collect();
    let cache: HashMap<String, f64> = names
        .iter()
        .enumerate()
        .map(|(i, n)| (n.clone(), i as f64))
        .collect();
    let n = 3;
    let mut seen = Vec::new();
    for k in 1..=n {
        let bucket = shard_groups(&names, &keys, &cache, k, n);
        // Every file present in this bucket is present in full.
        for &window in &["a.py", "b.py", "c.py"] {
            let in_bucket: Vec<u64> = bucket
                .iter()
                .copied()
                .filter(|&i| names[i as usize].starts_with(window))
                .collect();
            let total: Vec<u64> = (0..names.len() as u64)
                .filter(|&i| names[i as usize].starts_with(window))
                .collect();
            assert!(
                in_bucket.is_empty() || in_bucket == total,
                "file {window} split across shards: {in_bucket:?} vs {total:?}"
            );
        }
        seen.extend(bucket);
    }
    seen.sort_unstable();
    assert_eq!(seen, (0..names.len() as u64).collect::<Vec<_>>());
}

#[test]
fn keyless_indices_are_singletons() {
    // None keys behave like independent tests (load mode parity).
    let names = ids(&["t0", "t1", "t2", "t3"]);
    let keys = vec![None, None, None, None];
    let empty = HashMap::new();
    let sizes: Vec<usize> = (1..=2)
        .map(|k| shard_groups(&names, &keys, &empty, k, 2).len())
        .collect();
    assert_eq!(sizes, vec![2, 2]);
}
