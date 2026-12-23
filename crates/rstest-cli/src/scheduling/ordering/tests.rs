use super::*;

#[test]
fn empty_cache_keeps_collection_order() {
    let ids: Vec<String> = (0..4).map(|i| format!("t{i}")).collect();
    assert_eq!(dispatch_order(&ids, &HashMap::new()), vec![0, 1, 2, 3]);
}

#[test]
fn failfast_orders_failed_then_flaky_then_throughput_tail() {
    use crate::reporting::flakes::FlakeStats;
    let names: Vec<String> = ["failed", "flaky", "fast", "slow"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let cache = HashMap::from([("fast".to_string(), 0.1), ("slow".to_string(), 9.0)]);
    let flakes = HashMap::from([
        (
            "failed".to_string(),
            FlakeStats {
                failed: 2,
                ..Default::default()
            },
        ),
        (
            "flaky".to_string(),
            FlakeStats {
                flaky: 3,
                ..Default::default()
            },
        ),
    ]);
    // index 0=failed, 1=flaky, 2=fast, 3=slow
    // hard-failed first, then flaky, then the clean tail in throughput
    // order: the long pole first, then collection order.
    assert_eq!(
        failfast_order(
            &names,
            &cache,
            &FailFastSignals {
                flakes: flakes.clone(),
                ..Default::default()
            },
            |_| true
        )
        .0,
        vec![0, 1, 3, 2]
    );
}

#[test]
fn failfast_prefers_recent_failure_over_stale_repeat_failure() {
    use crate::reporting::flakes::FlakeStats;
    let names: Vec<String> = ["stale", "recent", "recent_flaky"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let cache = HashMap::new();
    let flakes = HashMap::from([
        // Failed often, but long ago (and since fixed).
        (
            "stale".to_string(),
            FlakeStats {
                failed: 5,
                last_epoch: 100,
                ..Default::default()
            },
        ),
        // Failed once, last run.
        (
            "recent".to_string(),
            FlakeStats {
                failed: 1,
                last_epoch: 900,
                ..Default::default()
            },
        ),
        // Flaked last run: newer, but a flake still ranks below any failure.
        (
            "recent_flaky".to_string(),
            FlakeStats {
                flaky: 4,
                last_epoch: 1000,
                ..Default::default()
            },
        ),
    ]);
    assert_eq!(
        failfast_order(
            &names,
            &cache,
            &FailFastSignals {
                flakes: flakes.clone(),
                ..Default::default()
            },
            |_| true
        )
        .0,
        vec![1, 0, 2]
    );
}

#[test]
fn failfast_caps_suspects_and_keeps_cohort_in_collection_order() {
    use crate::reporting::flakes::FlakeStats;
    // A mass failure: every test failed in the same run (full tie), and a
    // later-collected test failed alone in a newer run.
    let n = FAILFAST_SUSPECT_CAP + 10;
    let names: Vec<String> = (0..n).map(|i| format!("m{}.py::t{i}", i % 3)).collect();
    let mut flakes: HashMap<String, FlakeStats> = names
        .iter()
        .map(|id| {
            (
                id.clone(),
                FlakeStats {
                    failed: 1,
                    last_epoch: 100,
                    ..Default::default()
                },
            )
        })
        .collect();
    flakes.get_mut(&names[n - 1]).unwrap().last_epoch = 200;
    let order = failfast_order(
        &names,
        &HashMap::new(),
        &FailFastSignals {
            flakes: flakes.clone(),
            ..Default::default()
        },
        |_| true,
    )
    .0;
    assert_eq!(order.len(), n, "a permutation, nothing lost");
    // Newest failure leads, then the tied cohort in collection order
    // (no duration shuffling), capped; overflow rejoins in collection order.
    assert_eq!(order[0], (n - 1) as u64);
    let expected: Vec<u64> = std::iter::once((n - 1) as u64)
        .chain(0..(n - 1) as u64)
        .collect();
    assert_eq!(order, expected);
}

#[test]
fn failfast_ranks_hard_failures_by_last_failure_not_last_flake() {
    use crate::reporting::flakes::FlakeStats;
    let names: Vec<String> = ["old_fail_new_flake", "new_fail"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let flakes = HashMap::from([
        // Hard-failed long ago, flaked last run.
        (
            "old_fail_new_flake".to_string(),
            FlakeStats {
                failed: 1,
                flaky: 1,
                last_epoch: 1000,
                last_failed_epoch: 100,
            },
        ),
        // Hard-failed more recently than the other's failure.
        (
            "new_fail".to_string(),
            FlakeStats {
                failed: 1,
                last_epoch: 900,
                last_failed_epoch: 900,
                ..Default::default()
            },
        ),
    ]);
    assert_eq!(
        failfast_order(
            &names,
            &HashMap::new(),
            &FailFastSignals {
                flakes: flakes.clone(),
                ..Default::default()
            },
            |_| true
        )
        .0,
        vec![1, 0]
    );
}

#[test]
fn failfast_caps_after_filtering() {
    use crate::reporting::flakes::FlakeStats;
    // 2*CAP suspects; the filter keeps only odd indices (a shard). The cap
    // must count kept suspects, so all CAP kept ones lead.
    let n = 2 * FAILFAST_SUSPECT_CAP + 2;
    let names: Vec<String> = (0..n).map(|i| format!("a.py::t{i}")).collect();
    let flakes: HashMap<String, FlakeStats> = names
        .iter()
        .enumerate()
        .map(|(i, id)| {
            (
                id.clone(),
                FlakeStats {
                    failed: 1,
                    // Even (filtered-out) ones are newest: a pre-filter
                    // cap would spend every slot on them.
                    last_epoch: if i % 2 == 0 { 200 } else { 100 },
                    ..Default::default()
                },
            )
        })
        .collect();
    let order = failfast_order(
        &names,
        &HashMap::new(),
        &FailFastSignals {
            flakes: flakes.clone(),
            ..Default::default()
        },
        |i| i % 2 == 1,
    )
    .0;
    assert_eq!(order.len(), n / 2);
    assert!(order.iter().all(|i| i % 2 == 1));
    let expected: Vec<u64> = (0..n as u64).filter(|i| i % 2 == 1).collect();
    assert_eq!(order, expected);
}

#[test]
fn failfast_no_signal_matches_throughput_order() {
    use crate::reporting::flakes::FlakeStats;
    let names: Vec<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
    // Cold flakes.json: nothing to pull forward, so the order is exactly
    // the throughput one (long pole b first, then collection order).
    let cache = HashMap::from([("a".to_string(), 0.5), ("b".to_string(), 3.0)]);
    let flakes: HashMap<String, FlakeStats> = HashMap::new();
    assert_eq!(
        failfast_order(
            &names,
            &cache,
            &FailFastSignals {
                flakes: flakes.clone(),
                ..Default::default()
            },
            |_| true
        )
        .0,
        vec![1, 0, 2]
    );
    assert_eq!(
        failfast_order(
            &names,
            &cache,
            &FailFastSignals {
                flakes: flakes.clone(),
                ..Default::default()
            },
            |_| true
        )
        .0,
        dispatch_order(&names, &cache)
    );
}

#[test]
fn failfast_ranks_near_changes_between_failed_and_flaky() {
    use crate::reporting::flakes::FlakeStats;
    use crate::select::{NEAR_AFFECTED, NEAR_DIRTY_TEST, NEAR_TEST};
    let names: Vec<String> = [
        "t/a.py::clean",
        "t/a.py::flaky",
        "t/b.py::affected",
        "t/c.py::committed",
        "t/d.py::dirty",
        "t/e.py::failed",
        "t/f.py::clean",
        "t/g.py::clean",
        "t/h.py::clean",
        "t/i.py::clean",
        "t/j.py::clean",
        "t/k.py::clean",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let flakes = HashMap::from([
        (
            "t/a.py::flaky".to_string(),
            FlakeStats {
                flaky: 3,
                ..Default::default()
            },
        ),
        (
            "t/e.py::failed".to_string(),
            FlakeStats {
                failed: 1,
                ..Default::default()
            },
        ),
    ]);
    // Whole files and a coverage-precise nodeid both match.
    let near = HashMap::from([
        ("t/b.py::affected".to_string(), NEAR_AFFECTED),
        ("t/c.py".to_string(), NEAR_TEST),
        ("t/d.py".to_string(), NEAR_DIRTY_TEST),
        // A hard failure outranks its own proximity.
        ("t/e.py".to_string(), NEAR_DIRTY_TEST),
    ]);
    let (order, lead) = failfast_order(
        &names,
        &HashMap::new(),
        &FailFastSignals {
            flakes,
            near,
            ..Default::default()
        },
        |_| true,
    );
    assert_eq!(&order[..5], &[5, 4, 3, 2, 1]);
    assert_eq!(
        lead,
        FailFastLead {
            failed: 1,
            near: 3,
            flaky: 1
        }
    );
    assert_eq!(&order[5..], &[0, 6, 7, 8, 9, 10, 11]);
}

#[test]
fn failfast_drops_affected_tier_when_it_covers_too_much_of_the_run() {
    use crate::select::{NEAR_AFFECTED, NEAR_TEST};
    // A core-module change reaches 2 of 4 tests (> 25%): only the edited
    // test file still leads.
    let names: Vec<String> = ["a.py::t", "b.py::t", "c.py::t", "d.py::t"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let near = HashMap::from([
        ("b.py".to_string(), NEAR_AFFECTED),
        ("c.py".to_string(), NEAR_AFFECTED),
        ("d.py".to_string(), NEAR_TEST),
    ]);
    let (order, lead) = failfast_order(
        &names,
        &HashMap::new(),
        &FailFastSignals {
            near: near.clone(),
            ..Default::default()
        },
        |_| true,
    );
    assert_eq!((order, lead.len()), (vec![3, 0, 1, 2], 1));
    // The share counts only tests this run dispatches: with a.py filtered
    // out, the edited file alone still leads (2 of 3 affected).
    let (order, lead) = failfast_order(
        &names,
        &HashMap::new(),
        &FailFastSignals {
            near: near.clone(),
            ..Default::default()
        },
        |i| i != 0,
    );
    assert_eq!((order, lead.len()), (vec![3, 1, 2], 1));
}

#[test]
fn failfast_near_changes_share_the_suspect_cap() {
    use crate::select::NEAR_TEST;
    let n = FAILFAST_SUSPECT_CAP + 10;
    let names: Vec<String> = (0..n).map(|i| format!("t{i}.py::t")).collect();
    let near: HashMap<String, u8> = names
        .iter()
        .map(|id| (crate::text::nodeid_file(id).to_string(), NEAR_TEST))
        .collect();
    let (order, lead) = failfast_order(
        &names,
        &HashMap::new(),
        &FailFastSignals {
            near: near.clone(),
            ..Default::default()
        },
        |_| true,
    );
    assert_eq!(lead.near, FAILFAST_SUSPECT_CAP);
    assert_eq!(order, (0..n as u64).collect::<Vec<_>>());
}

fn strs(names: &[&str]) -> Vec<String> {
    names.iter().map(|s| s.to_string()).collect()
}

fn secs(entries: &[(&str, f64)]) -> HashMap<String, f64> {
    entries.iter().map(|(k, v)| (k.to_string(), *v)).collect()
}

fn kept(pick: &BudgetPick) -> Vec<u64> {
    let mut k: Vec<u64> = pick.keep.iter().copied().collect();
    k.sort_unstable();
    k
}

#[test]
fn budget_always_runs_changed_test_files_even_over_budget() {
    use crate::select::{NEAR_DIRTY_TEST, NEAR_TEST};
    let names = strs(&["a.py::t", "b.py::t", "c.py::t"]);
    let cost = secs(&[("a.py::t", 10.0), ("b.py::t", 1.0), ("c.py::t", 1.0)]);
    let near = HashMap::from([
        ("a.py".to_string(), NEAR_TEST),
        ("c.py::t".to_string(), NEAR_DIRTY_TEST),
    ]);
    // 0 workers counts as 1, never a division by zero.
    for workers in [0, 1] {
        let pick = budget_select(
            &names,
            &cost,
            &HashMap::new(),
            &HashMap::new(),
            &near,
            5.0,
            workers,
            |_| true,
        );
        assert_eq!(kept(&pick), vec![0, 2]);
        assert_eq!((pick.changed, pick.fill, pick.candidates), (2, 0, 3));
        assert_eq!(pick.est_secs, 11.0);
    }
}

#[test]
fn budget_ranks_failed_near_flaky_then_fills_shortest_first() {
    use crate::reporting::flakes::FlakeStats;
    use crate::select::NEAR_AFFECTED;
    let names = strs(&[
        "a.py::clean",
        "b.py::flaky",
        "c.py::affected",
        "d.py::failed_dear",
        "e.py::failed_cheap",
        "f.py::clean_short",
    ]);
    let cost = secs(&[
        ("a.py::clean", 1.0),
        ("b.py::flaky", 1.0),
        ("c.py::affected", 1.0),
        ("d.py::failed_dear", 2.0),
        ("e.py::failed_cheap", 1.0),
        ("f.py::clean_short", 0.5),
    ]);
    let stats = |failed, flaky| FlakeStats {
        failed,
        flaky,
        ..Default::default()
    };
    let flakes = HashMap::from([
        ("b.py::flaky".to_string(), stats(0, 2)),
        ("d.py::failed_dear".to_string(), stats(1, 0)),
        ("e.py::failed_cheap".to_string(), stats(1, 0)),
    ]);
    let near = HashMap::from([("c.py".to_string(), NEAR_AFFECTED)]);
    let pick = |budget| {
        budget_select(
            &names,
            &cost,
            &HashMap::new(),
            &flakes,
            &near,
            budget,
            1,
            |_| true,
        )
    };
    // Both failures, and nothing else fits.
    let p = pick(3.0);
    assert_eq!(kept(&p), vec![3, 4]);
    assert_eq!((p.failed, p.near, p.flaky, p.fill), (2, 0, 0, 0));
    // Then the affected test. The flaky one (1s) no longer fits in the
    // 0.5s left, but the shortest clean test after it still does.
    let p = pick(4.5);
    assert_eq!(kept(&p), vec![2, 3, 4, 5]);
    assert_eq!((p.failed, p.near, p.flaky, p.fill), (2, 1, 0, 1));
    assert_eq!(p.est_secs, 4.5);
}

#[test]
fn budget_costs_an_untimed_test_at_the_median() {
    let names = strs(&["a.py::t", "b.py::t", "c.py::t", "d.py::new"]);
    let cost = secs(&[("a.py::t", 1.0), ("b.py::t", 3.0), ("c.py::t", 2.0)]);
    let pick = budget_select(
        &names,
        &cost,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        3.0,
        1,
        |_| true,
    );
    // Free, d.py::new would have fit; at the 2s median it loses the tie
    // with c.py::t on collection order.
    assert_eq!(kept(&pick), vec![0, 2]);
}

#[test]
fn budget_pays_scope_fixtures_once_and_packages_and_session_per_worker() {
    let names = strs(&["pkg/m.py::t0", "pkg/m.py::t1", "pkg/m.py::TestK::t"]);
    let cost = secs(&[
        ("pkg/m.py::t0", 1.0),
        ("pkg/m.py::t1", 1.0),
        ("pkg/m.py::TestK::t", 1.0),
    ]);
    let scopes = secs(&[
        ("", 1.0),
        ("pkg", 1.0),
        ("pkg/m.py", 2.0),
        ("pkg/m.py::TestK", 1.0),
    ]);
    let pick = |budget| {
        budget_select(
            &names,
            &cost,
            &scopes,
            &HashMap::new(),
            &HashMap::new(),
            budget,
            2,
            |_| true,
        )
    };
    // 2 workers x (5s - 1s session) = 8 worker-seconds: t0 pays its own
    // 1, the module's 2 and the package's 1 on both workers (5); t1 only
    // its own 1; the class test its own 1 and the class's 1.
    let p = pick(5.0);
    assert_eq!(kept(&p), vec![0, 1, 2]);
    assert_eq!(p.est_secs, 5.0);
    // 7 worker-seconds: the class fixture no longer fits.
    assert_eq!(kept(&pick(4.5)), vec![0, 1]);
}

#[test]
fn budget_spent_on_session_setup_runs_only_changed_files() {
    use crate::select::NEAR_TEST;
    let names = strs(&["a.py::t", "b.py::t"]);
    let cost = secs(&[("a.py::t", 1.0), ("b.py::t", 0.25)]);
    let near = HashMap::from([("a.py".to_string(), NEAR_TEST)]);
    let pick = budget_select(
        &names,
        &cost,
        &secs(&[("", 10.0)]),
        &HashMap::new(),
        &near,
        5.0,
        1,
        |_| true,
    );
    assert_eq!(kept(&pick), vec![0]);
    assert_eq!(pick.est_secs, 11.0);
}

#[test]
fn budget_picks_only_from_included_and_keeps_all_when_cold() {
    let names = strs(&["a.py::t", "b.py::t", "c.py::t"]);
    let none = HashMap::new();
    let pick = budget_select(
        &names,
        &none,
        &none,
        &HashMap::new(),
        &HashMap::new(),
        1.0,
        1,
        |i| i != 1,
    );
    assert_eq!(kept(&pick), vec![0, 2]);
    assert!(pick.cold);
    assert_eq!(pick.candidates, 2);
    // Warm: the excluded test is never picked, even when it fits best.
    let cost = secs(&[("a.py::t", 1.0), ("b.py::t", 0.25), ("c.py::t", 1.0)]);
    let pick = budget_select(
        &names,
        &cost,
        &none,
        &HashMap::new(),
        &HashMap::new(),
        1.0,
        1,
        |i| i != 1,
    );
    assert_eq!(kept(&pick), vec![0]);
    assert!(!pick.cold);
    // Nothing to pick from is not a cold cache.
    let pick = budget_select(
        &names,
        &none,
        &none,
        &HashMap::new(),
        &HashMap::new(),
        1.0,
        1,
        |_| false,
    );
    assert_eq!(pick, BudgetPick::default());
}

#[test]
fn failfast_puts_one_test_per_cofailure_cluster_first() {
    use crate::reporting::flakes::FlakeStats;
    let names: Vec<String> = ["a", "a_twin", "b", "a_loose"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let failed = |epoch| FlakeStats {
        failed: 1,
        last_epoch: epoch,
        ..Default::default()
    };
    // Newest failure first: a, a_twin, b, a_loose.
    let flakes = HashMap::from([
        ("a".to_string(), failed(40)),
        ("a_twin".to_string(), failed(30)),
        ("b".to_string(), failed(20)),
        ("a_loose".to_string(), failed(10)),
    ]);
    // a_twin fails nearly every time a does; a_loose only sometimes.
    let cofail = HashMap::from([(
        "a".to_string(),
        vec![("a_twin".to_string(), 0.9), ("a_loose".to_string(), 0.6)],
    )]);
    let signals = FailFastSignals {
        flakes,
        cofail,
        ..Default::default()
    };
    let (order, lead) = failfast_order(&names, &HashMap::new(), &signals, |_| true);
    assert_eq!(order, vec![0, 2, 3, 1]);
    assert_eq!(lead.failed, 4);
}

#[test]
fn long_poles_first_longest_first() {
    let ids: Vec<String> = (0..5).map(|i| format!("t{i}")).collect();
    let mut cache = HashMap::new();
    cache.insert("t1".to_string(), 2.0);
    cache.insert("t3".to_string(), 9.0);
    cache.insert("t0".to_string(), 0.2); // under threshold: stays put
    assert_eq!(dispatch_order(&ids, &cache), vec![3, 1, 0, 2, 4]);
}
