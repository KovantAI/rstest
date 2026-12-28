use super::*;

#[test]
fn budget_costs_add_the_history_setup_the_cache_has_not_measured() {
    let ids: Vec<String> = ["cached", "history", "unknown"].map(String::from).into();
    let cache = HashMap::from([("cached".to_string(), 1.5)]);
    let b = Budget {
        secs: 60.0,
        label: "1m".into(),
        setup: HashMap::from([("cached".to_string(), 3.0), ("history".to_string(), 0.5)]),
    };
    assert_eq!(
        budget_costs(&ids, &cache, &b),
        HashMap::from([("cached".to_string(), 4.5), ("history".to_string(), 0.5)])
    );
}

#[test]
fn budget_summary_names_the_pick_and_flags_cold_and_overrun() {
    use crate::scheduling::ordering::BudgetPick;
    let b = Budget {
        secs: 60.0,
        label: "1m".into(),
        setup: Default::default(),
    };
    let pick = BudgetPick {
        keep: [0, 1, 2].into_iter().collect(),
        est_secs: 50.0,
        candidates: 10,
        changed: 1,
        failed: 1,
        fill: 1,
        ..Default::default()
    };
    assert_eq!(
        budget_summary(&b, &pick, 4.0, 2),
        "rstest: --budget 1m -> 3 of 10 test(s), est. 54s on 2 worker(s) \
             (1 changed-file, 1 failed, 0 near-change, 0 flaky, 1 fill)"
    );
    // Collection time counts: 50s of tests after 20s spent is over 60s.
    assert!(budget_summary(&b, &pick, 20.0, 2)
        .ends_with("; over budget: tests in changed test files always run"));
    let cold = BudgetPick {
        candidates: 10,
        cold: true,
        ..Default::default()
    };
    assert!(budget_summary(&b, &cold, 4.0, 2).contains("no recorded durations yet, running all 10"));
}

fn queue(len: u64, cursor: usize, slow_count: usize, groups: bool) -> Dispatch {
    Dispatch {
        chunk: 1,
        order: (0..len).collect(),
        slow_count,
        lead_ends: Vec::new(),
        long: HashSet::new(),
        fixture_groups: Vec::new(),
        failfast: None,
        partners: Default::default(),
        units: Default::default(),
        hidden: 0,
        cursor,
        group_ends: groups.then(|| vec![2, len as usize]),
        requeued: VecDeque::new(),
        serial: VecDeque::new(),
        serial_active: false,
    }
}

#[test]
fn seed_defers_lookahead_only_when_it_would_starve_a_worker() {
    // Ordinary items with plenty left: the contiguous pair goes out at once.
    assert!(!seed_defers_lookahead(&queue(8, 1, 0, false), 1, 1));
    // Tiny suite: 2 tests at -n 2, the second belongs to the other worker.
    assert!(seed_defers_lookahead(&queue(2, 1, 0, false), 1, 1));
    // Next take is a long pole: spread them one per worker.
    assert!(seed_defers_lookahead(&queue(5, 1, 4, false), 1, 0));
    // Affinity groups: one group per worker first.
    assert!(seed_defers_lookahead(&queue(4, 2, 0, true), 1, 0));
    // Nothing left: the second dispatch just releases the held item.
    assert!(!seed_defers_lookahead(&queue(2, 2, 0, true), 1, 3));
}

#[test]
fn seed_round_waits_for_every_worker_or_deadline() {
    let now = std::time::Instant::now();
    let later = now + SEED_ROUND_WAIT;
    // Nobody seeded yet: no deadline, never due.
    assert!(!seed_round_due([false, false].into_iter(), None, now));
    // One worker still collecting, deadline ahead: hold the lookahead.
    assert!(!seed_round_due([true, false].into_iter(), Some(later), now));
    // Every slot seeded (or dead): release.
    assert!(seed_round_due([true, true].into_iter(), Some(later), now));
    // A slow collector can't stall the pool past the deadline.
    assert!(seed_round_due([true, false].into_iter(), Some(now), later));
}

#[test]
fn without_quarantined_drops_only_matching_ids() {
    use crate::reporting::flakes::FlakeStats;
    let red = FlakeStats {
        failed: 3,
        ..Default::default()
    };
    let h = std::collections::HashMap::from([
        ("q.py::always_red".to_string(), red),
        ("a.py::real_red".to_string(), red),
    ]);
    let q = regex::RegexSet::new(["^q\\.py::.*$"]).unwrap();
    let kept = without_quarantined(h.clone(), Some(&q));
    assert!(!kept.contains_key("q.py::always_red"));
    assert!(kept.contains_key("a.py::real_red"));
    // No --quarantine: history untouched.
    assert_eq!(without_quarantined(h, None).len(), 2);
}

#[test]
fn order_from_str_parses_and_rejects() {
    assert_eq!("throughput".parse::<Order>().unwrap(), Order::Throughput);
    assert_eq!("fail-fast".parse::<Order>().unwrap(), Order::FailFast);
    assert_eq!("failfast".parse::<Order>().unwrap(), Order::FailFast);
    assert_eq!("fail_fast".parse::<Order>().unwrap(), Order::FailFast);
    assert_eq!(Order::default(), Order::Throughput);
    assert!("sideways".parse::<Order>().is_err());
}

#[test]
fn partition_skip_dedups_and_splits() {
    // nodeid "a" appears at two positions; both are skippable and must
    // collapse to a single cached entry, while "b" runs.
    let ids = vec![
        "a".to_string(),
        "b".to_string(),
        "a".to_string(),
        "c".to_string(),
    ];
    let skip: HashSet<String> = ["a".to_string(), "c".to_string()].into_iter().collect();
    let (run, mut cached, skipped_positions) = partition_skip(&ids, None, &skip);
    assert_eq!(run, [1u64].into_iter().collect::<HashSet<u64>>());
    cached.sort();
    assert_eq!(cached, vec!["a".to_string(), "c".to_string()]);
    // "a" occupies two positions + "c" one: three runs skipped, two cached.
    assert_eq!(skipped_positions, 3);
}

#[test]
fn partition_skip_respects_keep() {
    // Under a shard `keep` of {0,1}, index 2 ("c") is out of scope entirely;
    // "a" is skippable (cached), leaving only "b" to run.
    let ids = vec!["a".to_string(), "b".to_string(), "c".to_string()];
    let skip: HashSet<String> = ["a".to_string()].into_iter().collect();
    let keep: HashSet<u64> = [0u64, 1].into_iter().collect();
    let (run, cached, skipped_positions) = partition_skip(&ids, Some(&keep), &skip);
    assert_eq!(run, [1u64].into_iter().collect::<HashSet<u64>>());
    assert_eq!(cached, vec!["a".to_string()]);
    // Only position 0 ("a") is both in scope and skipped.
    assert_eq!(skipped_positions, 1);
}

#[test]
fn merge_status_rules() {
    assert_eq!(merge_statuses(&[]), 0);
    assert_eq!(merge_statuses(&[0, 0]), 0);
    assert_eq!(merge_statuses(&[0, 1]), 1);
    // "no tests" only when EVERY worker says so
    assert_eq!(merge_statuses(&[5, 5]), 5);
    assert_eq!(merge_statuses(&[5, 0]), 0);
    // severe codes dominate
    assert_eq!(merge_statuses(&[1, 2, 0]), 2);
    assert_eq!(merge_statuses(&[4, 1]), 4);
    assert_eq!(merge_statuses(&[3, 5]), 3);
}

#[test]
fn dist_group_key_by_mode() {
    let id = "pkg/test_a.py::TestX::test_y[1]";
    assert_eq!(Dist::Loadfile.group_key(id), "pkg/test_a.py");
    assert_eq!(Dist::Loadscope.group_key(id), "pkg/test_a.py::TestX");
    assert_eq!(
        Dist::Loadscope.group_key("pkg/test_a.py::test_f"),
        "pkg/test_a.py"
    );
    assert_eq!(Dist::Load.group_key(id), id);
}

#[test]
fn a_shard_keeps_a_dependency_chain_whole() {
    let ids: Vec<String> = (0..40).map(|i| format!("t.py::t{i}")).collect();
    let chains: HashMap<u64, u64> = [(3, 3), (30, 3)].into();
    let shards: Vec<Vec<u64>> = (1..=4)
        .map(|k| shard_partition(&ids, None, &chains, Dist::Load, &HashMap::new(), k, 4))
        .collect();
    let with_3 = shards.iter().position(|s| s.contains(&3)).unwrap();
    assert!(shards[with_3].contains(&30), "{shards:?}");
    assert_eq!(shards.iter().map(Vec::len).sum::<usize>(), 40);
}

#[test]
fn incremental_reruns_a_whole_chain_when_one_member_changed() {
    let ids: Vec<String> = ["a::base", "a::child", "a::other"]
        .map(String::from)
        .to_vec();
    let chains: HashMap<u64, u64> = [(0, 0), (1, 0)].into();
    // base unchanged (skippable), child changed: base must run too.
    let skip: HashSet<String> = ["a::base", "a::other"].map(String::from).into();
    assert_eq!(
        chain_rerun_ids(&ids, &chains, &skip),
        ["a::base", "a::child"].map(String::from).into()
    );
    let all: HashSet<String> = ids.iter().cloned().collect();
    assert!(chain_rerun_ids(&ids, &chains, &all).is_empty());
}

#[test]
fn a_budget_keeps_a_whole_chain() {
    let chains: HashMap<u64, u64> = [(2, 2), (7, 2), (9, 9), (11, 9)].into();
    let mut keep: HashSet<u64> = [7, 1].into();
    close_chains(&mut keep, &chains, |_| true);
    assert_eq!(keep, [1, 2, 7].into());
    let mut keep: HashSet<u64> = [7].into();
    close_chains(&mut keep, &chains, |i| i != 2);
    assert_eq!(keep, [7].into());
}

#[test]
fn dist_name_round_trips() {
    for name in ["load", "loadfile", "loadscope", "loadgroup", "each"] {
        assert_eq!(name.parse::<Dist>().unwrap().name(), name);
    }
}
