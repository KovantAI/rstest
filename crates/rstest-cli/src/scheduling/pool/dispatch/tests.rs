use super::*;
use std::collections::HashMap;

fn ids(names: &[&str]) -> Vec<String> {
    names.iter().map(|s| s.to_string()).collect()
}

/// Throughput-order build_dispatch with no flake history — the shape the
/// pre-fail-fast tests exercised. Fail-fast has its own tests below.
#[allow(clippy::too_many_arguments)]
fn dispatch(
    ids: &[String],
    serial: Vec<u64>,
    groups: HashMap<String, String>,
    cache: &HashMap<String, f64>,
    dist: Dist,
    shuffle: Option<u64>,
    keep: Option<&HashSet<u64>>,
) -> Option<Dispatch> {
    build_dispatch(
        ids,
        serial,
        groups,
        cache,
        &Default::default(),
        &HashMap::new(),
        4,
        dist,
        super::super::Order::Throughput,
        shuffle,
        keep,
        &HashMap::new(),
    )
}

fn drain(d: &mut Dispatch, want: usize, designate: bool) -> Vec<Vec<u64>> {
    let mut batches = Vec::new();
    loop {
        match d.take(want, designate) {
            Take::Items(items) => batches.push(items),
            Take::Exhausted => return batches,
        }
    }
}

#[test]
fn chunk_sizes() {
    // Small suites floor at 1; never exceed 64.
    assert_eq!(chunk_size(4, 8), 1);
    assert_eq!(chunk_size(1600, 2), 50);
    assert_eq!(chunk_size(1_000_000, 4), 64);
}

#[test]
fn a_first_run_dispatches_small_chunks() {
    // aiohttp cold: 4469 tests at -n 8 went out 34 at a time, and its 34
    // slow proxy tests (153s) landed on one worker as one chunk.
    let ids: Vec<String> = (0..4469).map(|i| format!("t.py::t{i}")).collect();
    let at = |cache: &HashMap<String, f64>, dist| {
        build_dispatch(
            &ids,
            vec![],
            HashMap::new(),
            cache,
            &Default::default(),
            &HashMap::new(),
            8,
            dist,
            super::super::Order::Throughput,
            None,
            None,
            &HashMap::new(),
        )
        .unwrap()
        .chunk
    };
    let none = HashMap::new();
    assert_eq!(at(&none, Dist::Load), 2);
    // Durations recorded only for tests this run doesn't have: still cold.
    let other = HashMap::from([("gone.py::t".to_string(), 3.0)]);
    assert_eq!(at(&other, Dist::Load), 2);
    // One recorded duration in this run: the warm chunk.
    let warm = HashMap::from([("t.py::t0".to_string(), 0.01)]);
    assert_eq!(at(&warm, Dist::Load), chunk_size(4469, 8));
    assert_eq!(chunk_size(4469, 8), 34);
    // Affinity modes keep their chunk: their order is the point.
    assert_eq!(at(&none, Dist::Loadfile), 34);
}

#[test]
fn load_orders_slow_first_and_excludes_serial() {
    let names = ids(&["t/a.py::t1", "t/a.py::t2", "t/b.py::t3", "t/b.py::t4"]);
    let mut cache = HashMap::new();
    cache.insert("t/b.py::t3".to_string(), 5.0); // long pole
    let d = dispatch(
        &names,
        vec![1],
        HashMap::new(),
        &cache,
        Dist::Load,
        None,
        None,
    )
    .unwrap();
    // slow item first, serial index 1 absent, rest in collection order
    assert_eq!(d.order, vec![2, 0, 3]);
    assert_eq!(d.slow_count, 1);
    assert_eq!(d.serial, VecDeque::from(vec![1]));
}

#[test]
fn failfast_dispatch_puts_red_first_and_singles_red_and_long_poles() {
    use crate::reporting::flakes::FlakeStats;
    let names = ids(&["t/a.py::ok_slow", "t/a.py::red", "t/b.py::ok_fast"]);
    let cache = HashMap::from([
        ("t/a.py::ok_slow".to_string(), 9.0),
        ("t/b.py::ok_fast".to_string(), 0.1),
    ]);
    let flakes = HashMap::from([(
        "t/a.py::red".to_string(),
        FlakeStats {
            failed: 1,
            ..Default::default()
        },
    )]);
    let d = build_dispatch(
        &names,
        vec![],
        HashMap::new(),
        &cache,
        &crate::scheduling::ordering::FailFastSignals {
            flakes,
            ..Default::default()
        },
        &HashMap::new(),
        4,
        Dist::Load,
        super::super::Order::FailFast,
        None,
        None,
        &HashMap::new(),
    )
    .unwrap();
    // red (index 1) first, then the throughput tail: long pole, then rest.
    assert_eq!(d.order, vec![1, 0, 2]);
    // Red and the long pole both dispatch one at a time.
    assert_eq!(d.slow_count, 2);
}

/// A fail-fast queue over `names` with `cofail` partners and no other
/// signal: collection order, nothing single-dispatched.
fn cofail_queue(names: &[String], cofail: &[(&str, &[&str])]) -> Dispatch {
    let signals = crate::scheduling::ordering::FailFastSignals {
        cofail: cofail
            .iter()
            .map(|(a, bs)| {
                (
                    a.to_string(),
                    bs.iter().map(|b| (b.to_string(), 1.0)).collect(),
                )
            })
            .collect(),
        ..Default::default()
    };
    build_dispatch(
        names,
        vec![],
        HashMap::new(),
        &HashMap::new(),
        &signals,
        &HashMap::new(),
        2,
        Dist::Load,
        super::super::Order::FailFast,
        None,
        None,
        &HashMap::new(),
    )
    .unwrap()
}

#[test]
fn promote_pulls_undispatched_partners_to_the_head_one_at_a_time() {
    let names = ids(&["a", "b", "c", "d", "e", "f"]);
    let mut d = cofail_queue(&names, &[("a", &["b", "e", "f"])]);
    assert_eq!((d.order.clone(), d.slow_count), (vec![0, 1, 2, 3, 4, 5], 0));
    // a and b went out; then a failed.
    assert!(matches!(d.take(2, false), Take::Items(v) if v == [0, 1]));
    assert_eq!(d.promote(0), 2, "b already dispatched: only e and f move");
    assert_eq!(d.order, vec![0, 1, 4, 5, 2, 3]);
    assert_eq!(d.slow_count, 4);
    // Each partner goes out alone (the pool asks for one item while
    // in_slow_zone, see io::dispatch_to), then chunking resumes; nothing
    // twice.
    let mut batches = Vec::new();
    while let Take::Items(v) = d.take(if d.in_slow_zone() { 1 } else { 2 }, false) {
        batches.push(v);
    }
    assert_eq!(batches, vec![vec![4], vec![5], vec![2, 3]]);
    // A test promotes once.
    assert_eq!(d.promote(0), 0);
}

#[test]
fn promote_inside_the_single_dispatch_prefix_keeps_its_length_honest() {
    let names = ids(&["a", "b", "c", "d", "e"]);
    let mut d = cofail_queue(&names, &[("a", &["c", "e"])]);
    // Pretend the first three were the single-dispatch lead.
    d.slow_count = 3;
    assert!(matches!(d.take(1, false), Take::Items(v) if v == [0]));
    // c moves within the prefix, e joins it from the tail.
    assert_eq!(d.promote(0), 2);
    assert_eq!(d.order, vec![0, 2, 4, 1, 3]);
    assert_eq!(d.slow_count, 4);
}

#[test]
fn partners_map_to_queue_indices_of_dispatched_tests_only() {
    let names = ids(&["a", "b", "c"]);
    // "gone" isn't in this run; c is shard-filtered out.
    let signals = crate::scheduling::ordering::FailFastSignals {
        cofail: HashMap::from([(
            "a".to_string(),
            vec![
                ("gone".to_string(), 1.0),
                ("c".to_string(), 1.0),
                ("b".to_string(), 0.6),
            ],
        )]),
        ..Default::default()
    };
    let keep: HashSet<u64> = [0, 1].into();
    let d = build_dispatch(
        &names,
        vec![],
        HashMap::new(),
        &HashMap::new(),
        &signals,
        &HashMap::new(),
        2,
        Dist::Load,
        super::super::Order::FailFast,
        None,
        Some(&keep),
        &HashMap::new(),
    )
    .unwrap();
    assert_eq!(d.partners, HashMap::from([(0, vec![1])]));
}

#[test]
fn failfast_dispatch_caps_single_dispatch_suspect_prefix() {
    use crate::reporting::flakes::FlakeStats;
    use crate::scheduling::ordering::FAILFAST_SUSPECT_CAP;
    // Mass failure: more suspects than the cap, none slow.
    let n = FAILFAST_SUSPECT_CAP + 50;
    let owned: Vec<String> = (0..n).map(|i| format!("t/a.py::t{i}")).collect();
    let flakes: HashMap<String, FlakeStats> = owned
        .iter()
        .map(|id| {
            (
                id.clone(),
                FlakeStats {
                    failed: 1,
                    last_epoch: 1,
                    ..Default::default()
                },
            )
        })
        .collect();
    let d = build_dispatch(
        &owned,
        vec![],
        HashMap::new(),
        &HashMap::new(),
        &crate::scheduling::ordering::FailFastSignals {
            flakes,
            ..Default::default()
        },
        &HashMap::new(),
        4,
        Dist::Load,
        super::super::Order::FailFast,
        None,
        None,
        &HashMap::new(),
    )
    .unwrap();
    assert_eq!(d.slow_count, FAILFAST_SUSPECT_CAP);
}

#[test]
fn shuffle_is_deterministic_and_defeats_duration_order() {
    let names = ids(&["t/a.py::t1", "t/a.py::t2", "t/b.py::t3", "t/b.py::t4"]);
    let mut cache = HashMap::new();
    cache.insert("t/b.py::t3".to_string(), 5.0);
    let a = dispatch(
        &names,
        vec![],
        HashMap::new(),
        &cache,
        Dist::Load,
        Some(7),
        None,
    )
    .unwrap();
    let b = dispatch(
        &names,
        vec![],
        HashMap::new(),
        &cache,
        Dist::Load,
        Some(7),
        None,
    )
    .unwrap();
    assert_eq!(a.order, b.order); // same seed, same order
    assert_eq!(a.slow_count, 0); // shuffle defeats long-pole-first
    let mut seen = a.order.clone();
    seen.sort_unstable();
    assert_eq!(seen, vec![0, 1, 2, 3]); // a permutation, nothing lost
                                        // Some seed must produce a different order than seed 7.
    assert!((0..20u64).any(|s| {
        dispatch(
            &names,
            vec![],
            HashMap::new(),
            &cache,
            Dist::Load,
            Some(s),
            None,
        )
        .unwrap()
        .order
            != a.order
    }));
}

#[test]
fn shuffle_keeps_groups_contiguous() {
    let names = ids(&[
        "t/a.py::t1",
        "t/a.py::t2",
        "t/a.py::t3",
        "t/b.py::t4",
        "t/b.py::t5",
    ]);
    for seed in 0..10u64 {
        let mut d = dispatch(
            &names,
            vec![],
            HashMap::new(),
            &HashMap::new(),
            Dist::Loadfile,
            Some(seed),
            None,
        )
        .unwrap();
        let batches = drain(&mut d, 1, false);
        // Whole files, in-file order intact; only group ORDER varies.
        assert!(
            batches == vec![vec![0, 1, 2], vec![3, 4]]
                || batches == vec![vec![3, 4], vec![0, 1, 2]],
            "seed {seed}: {batches:?}"
        );
    }
}

#[test]
fn loadfile_never_splits_a_file() {
    let names = ids(&[
        "t/a.py::t1",
        "t/a.py::t2",
        "t/a.py::t3",
        "t/b.py::t4",
        "t/b.py::t5",
    ]);
    let mut d = dispatch(
        &names,
        vec![],
        HashMap::new(),
        &HashMap::new(),
        Dist::Loadfile,
        None,
        None,
    )
    .unwrap();
    // want=1 but whole groups must come out regardless
    let batches = drain(&mut d, 1, false);
    assert_eq!(batches, vec![vec![0, 1, 2], vec![3, 4]]);
}

#[test]
fn loadscope_groups_by_class() {
    let names = ids(&[
        "t/a.py::TestX::t1",
        "t/a.py::TestX::t2",
        "t/a.py::TestY::t3",
        "t/a.py::t4",
    ]);
    let mut d = dispatch(
        &names,
        vec![],
        HashMap::new(),
        &HashMap::new(),
        Dist::Loadscope,
        None,
        None,
    )
    .unwrap();
    let batches = drain(&mut d, 1, false);
    // TestX together; TestY alone; module-level function keys on the file
    assert_eq!(batches, vec![vec![0, 1], vec![2], vec![3]]);
}

#[test]
fn loadgroup_consolidates_marks_across_files() {
    let names = ids(&[
        "t/a.py::t1", // group g
        "t/a.py::t2",
        "t/b.py::t3", // group g (different file)
        "t/b.py::t4",
    ]);
    let mut groups = HashMap::new();
    groups.insert("0".to_string(), "g".to_string());
    groups.insert("2".to_string(), "g".to_string());
    let mut d = dispatch(
        &names,
        vec![],
        groups,
        &HashMap::new(),
        Dist::Loadgroup,
        None,
        None,
    )
    .unwrap();
    let batches = drain(&mut d, 1, false);
    // marked group lands at its first member's position, cross-file;
    // unmarked tests are singleton units
    assert_eq!(batches, vec![vec![0, 2], vec![1], vec![3]]);
}

#[test]
fn take_serves_requeued_before_queue() {
    let names = ids(&["a.py::t1", "a.py::t2", "a.py::t3"]);
    let mut d = dispatch(
        &names,
        vec![],
        HashMap::new(),
        &HashMap::new(),
        Dist::Load,
        None,
        None,
    )
    .unwrap();
    d.requeued.push_back(2);
    match d.take(2, false) {
        Take::Items(items) => assert_eq!(items, vec![2, 0]),
        Take::Exhausted => panic!("expected items"),
    }
}

#[test]
fn serial_only_for_active_designate() {
    let names = ids(&["a.py::t1", "a.py::t2"]);
    let mut d = dispatch(
        &names,
        vec![0, 1],
        HashMap::new(),
        &HashMap::new(),
        Dist::Load,
        None,
        None,
    )
    .unwrap();
    // parallel queue is empty (all serial); inactive phase = exhausted
    assert!(matches!(d.take(2, true), Take::Exhausted));
    d.serial_active = true;
    // non-designate never receives serial items
    assert!(matches!(d.take(2, false), Take::Exhausted));
    match d.take(2, true) {
        Take::Items(items) => assert_eq!(items, vec![0, 1]),
        Take::Exhausted => panic!("designate should get serial items"),
    }
}

#[test]
fn each_mode_builds_no_dispatch() {
    let names = ids(&["a.py::t1", "a.py::t2"]);
    let d = dispatch(
        &names,
        vec![],
        HashMap::new(),
        &HashMap::new(),
        Dist::Each,
        None,
        None,
    );
    assert!(d.is_none());
}

/// Throughput build with saved module/class setup costs and a pool size.
fn grouped(
    ids: &[String],
    cache: &HashMap<String, f64>,
    scope_costs: &HashMap<String, f64>,
    workers: usize,
    shuffle: Option<u64>,
) -> Dispatch {
    build_dispatch(
        ids,
        vec![],
        HashMap::new(),
        cache,
        &Default::default(),
        scope_costs,
        workers,
        Dist::Load,
        super::super::Order::Throughput,
        shuffle,
        None,
        &HashMap::new(),
    )
    .unwrap()
}

fn costs(entries: &[(&str, f64)]) -> HashMap<String, f64> {
    entries.iter().map(|(k, v)| (k.to_string(), *v)).collect()
}

#[test]
fn a_costly_module_goes_to_one_worker_whole() {
    // 8 cheap tests in a.py, 6 in db.py whose module fixture takes 3s.
    let names: Vec<String> = (0..8)
        .map(|i| format!("a.py::t{i}"))
        .chain((0..6).map(|i| format!("db.py::t{i}")))
        .collect();
    let cache: HashMap<String, f64> = names.iter().map(|n| (n.clone(), 0.1)).collect();
    let mut d = grouped(&names, &cache, &costs(&[("db.py", 3.0)]), 4, None);
    // db.py leads as ONE dispatch, however small the chunk; then a.py.
    let batches = drain(&mut d, 2, false);
    assert_eq!(batches[0], vec![8, 9, 10, 11, 12, 13]);
    assert_eq!(batches[1..].concat(), (0..8).collect::<Vec<u64>>());
    assert!(batches[1..].iter().all(|b| b.len() <= 2));
}

#[test]
fn a_cheap_or_unknown_scope_keeps_the_throughput_order() {
    let names = ids(&["a.py::t0", "a.py::t1", "b.py::t0", "b.py::t1"]);
    let cache: HashMap<String, f64> = HashMap::from([("b.py::t1".to_string(), 2.0)]);
    let plain = dispatch(
        &names,
        vec![],
        HashMap::new(),
        &cache,
        Dist::Load,
        None,
        None,
    )
    .unwrap();
    // Below the threshold, a costly scope no test belongs to, and costly
    // session ("") and package scopes, which no module or class matches.
    for sc in [
        costs(&[("a.py", 0.1)]),
        costs(&[("gone.py", 9.0)]),
        costs(&[("", 9.0), (".", 9.0)]),
    ] {
        let d = grouped(&names, &cache, &sc, 4, None);
        assert_eq!(d.order, plain.order);
        assert_eq!(d.slow_count, plain.slow_count);
        assert!(d.lead_ends.is_empty());
    }
}

#[test]
fn a_costly_class_groups_only_its_own_tests() {
    let names = ids(&[
        "m.py::TestDb::t0",
        "m.py::test_free",
        "m.py::TestDb::t1",
        "m.py::TestOther::t0",
    ]);
    let mut d = grouped(
        &names,
        &HashMap::new(),
        &costs(&[("m.py::TestDb", 2.0)]),
        2,
        None,
    );
    let batches = drain(&mut d, 1, false);
    assert_eq!(batches[0], vec![0, 2]);
    assert_eq!(batches[1..].concat(), vec![1, 3]);
}

#[test]
fn a_costly_module_beats_its_costly_class() {
    let names = ids(&["m.py::TestA::t0", "m.py::t1", "n.py::t0"]);
    let sc = costs(&[("m.py", 1.0), ("m.py::TestA", 5.0)]);
    let mut d = grouped(&names, &HashMap::new(), &sc, 2, None);
    assert_eq!(drain(&mut d, 1, false)[0], vec![0, 1]);
}

#[test]
fn a_group_bigger_than_a_workers_share_is_split_into_balanced_pieces() {
    // One 1s setup over 40 tests of 1s: 41s of work for 4 workers (share
    // ~10.25s) splits into 4 pieces of 10, each paying the setup again.
    let names: Vec<String> = (0..40).map(|i| format!("db.py::t{i}")).collect();
    let cache: HashMap<String, f64> = names.iter().map(|n| (n.clone(), 1.0)).collect();
    let mut d = grouped(&names, &cache, &costs(&[("db.py", 1.0)]), 4, None);
    let batches = drain(&mut d, 64, false);
    assert_eq!(batches.len(), 4);
    assert!(batches.iter().all(|b| b.len() == 10));
}

#[test]
fn units_and_long_poles_lead_biggest_first() {
    // db.py: 2s setup + 2 x 0.5s = 3s; slow.py::t: a lone 5s long pole.
    let names = ids(&["db.py::t0", "db.py::t1", "slow.py::t", "x.py::t"]);
    let cache = costs(&[
        ("db.py::t0", 0.5),
        ("db.py::t1", 0.5),
        ("slow.py::t", 5.0),
        ("x.py::t", 0.1),
    ]);
    let mut d = grouped(&names, &cache, &costs(&[("db.py", 2.0)]), 4, None);
    assert_eq!(drain(&mut d, 8, false), vec![vec![2], vec![0, 1], vec![3]]);
}

#[test]
fn shuffle_and_a_single_worker_never_group() {
    let names = ids(&["db.py::t0", "a.py::t0", "db.py::t1"]);
    let sc = costs(&[("db.py", 3.0)]);
    assert!(grouped(&names, &HashMap::new(), &sc, 4, Some(7))
        .lead_ends
        .is_empty());
    assert!(grouped(&names, &HashMap::new(), &sc, 1, None)
        .lead_ends
        .is_empty());
}

#[test]
fn a_requeued_item_is_not_merged_into_a_lead_unit() {
    let names = ids(&["db.py::t0", "db.py::t1", "a.py::t0"]);
    let mut d = grouped(&names, &HashMap::new(), &costs(&[("db.py", 3.0)]), 2, None);
    d.requeued.push_back(2);
    assert_eq!(drain(&mut d, 1, false), vec![vec![2], vec![0, 1], vec![2]]);
}

/// [`drain`] as the pool does it (`io.rs`): one item per take in the slow zone.
fn drain_pool(d: &mut Dispatch, chunk: usize) -> Vec<Vec<u64>> {
    let mut batches = Vec::new();
    loop {
        let want = if d.in_slow_zone() { 1 } else { chunk };
        match d.take(want, false) {
            Take::Items(items) => batches.push(items),
            Take::Exhausted => return batches,
        }
    }
}

/// Load-mode build with pytest-dependency chains (index -> chain root).
fn chained(
    ids: &[String],
    cache: &HashMap<String, f64>,
    chains: &[(u64, u64)],
    shuffle: Option<u64>,
    keep: Option<&HashSet<u64>>,
) -> Dispatch {
    build_dispatch(
        ids,
        Vec::new(),
        HashMap::new(),
        cache,
        &Default::default(),
        &HashMap::new(),
        4,
        Dist::Load,
        super::super::Order::Throughput,
        shuffle,
        keep,
        &chains.iter().copied().collect(),
    )
    .unwrap()
}

/// The repro: the slow dependent (5) used to go out first, alone, as a cached
/// long pole, on another worker than its dependency (2), which then skipped.
#[test]
fn a_chain_goes_out_whole_and_in_collection_order() {
    let ids: Vec<String> = (0..20).map(|i| format!("t.py::t{i}")).collect();
    let cache = HashMap::from([
        ("t.py::t5".to_string(), 10.0),
        ("t.py::t2".to_string(), 0.1),
    ]);
    let mut d = chained(&ids, &cache, &[(2, 2), (5, 2)], None, None);
    assert_eq!(d.pending(), 20);
    let batches = drain_pool(&mut d, 3);
    let with = |i: u64| {
        batches
            .iter()
            .filter(|b| b.contains(&i))
            .collect::<Vec<_>>()
    };
    assert_eq!(with(2), vec![&vec![2, 5]]);
    assert_eq!(with(5), vec![&vec![2, 5]]);
    assert_eq!(batches[0], vec![2, 5], "a chain is a long pole: it leads");
    let mut all: Vec<u64> = batches.concat();
    all.sort_unstable();
    assert_eq!(all, (0..20).collect::<Vec<_>>());
    assert_eq!(d.pending(), 0);
}

#[test]
fn a_chain_survives_shuffle_and_a_fixture_lead() {
    let ids: Vec<String> = (0..20).map(|i| format!("t.py::t{i}")).collect();
    for seed in [1, 7, 42] {
        let mut d = chained(
            &ids,
            &HashMap::new(),
            &[(3, 3), (9, 3), (15, 3)],
            Some(seed),
            None,
        );
        let batches = drain_pool(&mut d, 4);
        assert!(
            batches.contains(&vec![3, 9, 15]),
            "seed {seed}: {batches:?}"
        );
    }
}

#[test]
fn a_chain_cut_to_one_member_is_no_unit() {
    let ids: Vec<String> = (0..6).map(|i| format!("t.py::t{i}")).collect();
    let keep: HashSet<u64> = [0, 1, 2, 3, 4].into();
    let mut d = chained(&ids, &HashMap::new(), &[(2, 2), (5, 2)], None, Some(&keep));
    assert!(d.units.is_empty());
    let all: Vec<u64> = drain(&mut d, 1, false).concat();
    assert_eq!(all.len(), 5);
}

#[test]
fn a_requeued_chain_member_is_not_expanded_again() {
    let ids: Vec<String> = (0..4).map(|i| format!("t.py::t{i}")).collect();
    let mut d = chained(&ids, &HashMap::new(), &[(0, 0), (1, 0)], None, None);
    let Take::Items(first) = d.take(1, false) else {
        panic!()
    };
    assert_eq!(first, vec![0, 1]);
    d.requeued.push_back(0); // its worker crashed
    let Take::Items(again) = d.take(1, false) else {
        panic!()
    };
    assert_eq!(again, vec![0]);
}

#[test]
fn loadfile_keeps_files_linked_by_a_chain_on_one_worker() {
    let ids = ids(&["a.py::base", "a.py::x", "b.py::y", "c.py::cross", "c.py::z"]);
    let chains: HashMap<u64, u64> = [(0, 0), (3, 0)].into();
    let mut d = build_dispatch(
        &ids,
        Vec::new(),
        HashMap::new(),
        &HashMap::new(),
        &Default::default(),
        &HashMap::new(),
        4,
        Dist::Loadfile,
        super::super::Order::Throughput,
        None,
        None,
        &chains,
    )
    .unwrap();
    assert_eq!(drain(&mut d, 1, false), vec![vec![0, 1, 3, 4], vec![2]]);
}

#[test]
fn a_known_culprit_goes_last_behind_the_lead() {
    // psf/requests: `read_timeout` leaves the session `httpbin` server busy
    // ~20s, and whichever `httpbin` test comes after it on its worker waits
    // that out. Sent last, its wait goes into the worker's teardown.
    let names = ids(&["pole", "read_timeout", "connect", "encoded", "retries"]);
    let cache = HashMap::from([("pole".to_string(), 5.0)]);
    let mut d = dispatch(
        &names,
        vec![],
        HashMap::new(),
        &cache,
        Dist::Load,
        None,
        None,
    )
    .unwrap();
    assert_eq!((d.order.clone(), d.slow_count), (vec![0, 1, 2, 3, 4], 1));
    d.defer(&HashSet::from([1]));
    assert_eq!(d.order, [0, 2, 3, 4, 1]);
    // A lead item stays in the lead.
    d.defer(&HashSet::from([0]));
    assert_eq!(d.order, [0, 2, 3, 4, 1]);
}

#[test]
fn a_worker_with_a_long_unit_gets_one_short_test_behind_it() {
    let ids: Vec<String> = (0..6).map(|i| format!("t.py::t{i}")).collect();
    let cache = HashMap::from([
        ("t.py::t3".to_string(), 55.0),
        ("t.py::t4".to_string(), 11.0),
        ("t.py::t5".to_string(), 10.0),
    ]);
    let mut d = chained(&ids, &cache, &[], None, None);
    let held = |v: &[u64]| VecDeque::from(v.to_vec());
    assert_eq!(d.lookahead(&held(&[])), Lookahead::Next);
    assert_eq!(d.take(1, false), Take::Items(vec![3]));
    // Behind the 55s test: a short one, not the 11s one; then nothing more.
    assert_eq!(d.lookahead(&held(&[3])), Lookahead::Short(0));
    assert_eq!(d.lookahead(&held(&[3, 0])), Lookahead::Enough);
    // The long test is done: the next long one.
    assert_eq!(d.lookahead(&held(&[0])), Lookahead::Next);
    assert_eq!(d.take(1, false), Take::Items(vec![4]));
    assert_eq!(d.lookahead(&held(&[4])), Lookahead::Short(1));
    assert_eq!(d.pending(), 2);
    // No long unit left: back to plain chunks.
    assert_eq!(d.take(1, false), Take::Items(vec![5]));
    assert_eq!(d.lookahead(&held(&[5])), Lookahead::Next);
    assert_eq!(d.take(3, false), Take::Items(vec![2]));

    // Only long tests left: one of them has to be the lookahead.
    let mut d = chained(&ids[3..], &cache, &[], None, None);
    assert_eq!(d.take(1, false), Take::Items(vec![0]));
    assert_eq!(d.lookahead(&held(&[0])), Lookahead::Next);
}

#[test]
fn a_chain_or_a_fixture_group_in_flight_counts_as_long() {
    let ids: Vec<String> = (0..8).map(|i| format!("t.py::t{i}")).collect();
    let cache = HashMap::from([("t.py::t7".to_string(), 5.0)]);
    let mut d = chained(&ids, &cache, &[(2, 2), (5, 2)], None, None);
    assert_eq!(d.take(1, false), Take::Items(vec![2, 5]));
    // Its second test is still in flight: no long test behind it.
    assert_eq!(d.lookahead(&VecDeque::from([5])), Lookahead::Short(0));
}
