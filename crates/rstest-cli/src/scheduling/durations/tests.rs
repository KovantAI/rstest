use super::*;

#[test]
fn empty_cache_keeps_collection_order() {
    let ids: Vec<String> = (0..4).map(|i| format!("t{i}")).collect();
    assert_eq!(dispatch_order(&ids, &HashMap::new()), vec![0, 1, 2, 3]);
}

#[test]
fn regression_rows_respect_floors() {
    let mut run = Run::default();
    for (id, d) in [
        ("t/a.py::slow", 2.0),         // 4x over 0.5s baseline -> flags
        ("t/a.py::micro", 0.02),       // baseline under 50ms floor
        ("t/a.py::brand_new", 3.0),    // absent from baseline
        ("t/a.py::small_growth", 0.9), // growth under 0.5s floor
    ] {
        run.record(
            None,
            crate::scheduling::proto::Report {
                start: None,
                stop: None,
                nodeid: id.into(),
                when: "call".into(),
                outcome: "passed".into(),
                duration: d,
                longrepr: None,
                wasxfail: false,
                skip_reason: None,
                cpu: None,
                wide_setup: None,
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
            },
        );
    }
    let mut base = HashMap::new();
    base.insert("t/a.py::slow".to_string(), 0.5);
    base.insert("t/a.py::micro".to_string(), 0.005);
    base.insert("t/a.py::small_growth".to_string(), 0.42);
    let rows = regressions(&run, &base, &History::default(), 2.0);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].nodeid, "t/a.py::slow");
    assert_eq!(rows[0].baseline, 0.5);
    assert_eq!((rows[0].median_runs, rows[0].ceiling), (None, None));
}

fn call_report(id: &str, outcome: &str, d: f64) -> crate::scheduling::proto::Report {
    crate::scheduling::proto::Report {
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

/// One recorded run of a test: (outcome, call seconds).
type Run1<'a> = (&'a str, Option<f32>);

/// History where each test has the given runs.
fn history_of(tests: &[(&str, &[Run1])]) -> History {
    use crate::reporting::history::{outcome_code, Entry, RunMeta};
    let mut h = History::default();
    let n = tests.iter().map(|(_, r)| r.len()).max().unwrap_or(0);
    for seq in 0..n as u64 {
        h.runs.push(RunMeta {
            seq,
            id: format!("r{seq}"),
            epoch: seq,
            commit: None,
            env: String::new(),
            fixtures: Vec::new(),
        });
    }
    for (id, runs) in tests {
        let series = runs
            .iter()
            .enumerate()
            .map(|(i, (o, call))| Entry {
                run: i as u64,
                outcome: outcome_code(o).unwrap(),
                call: *call,
                setup: 0.0,
            })
            .collect();
        h.tests.insert(id.to_string(), series);
    }
    h
}

#[test]
fn regressions_judge_against_the_history_distribution() {
    let p = |c: f32| ("passed", Some(c));
    let noisy: &[Run1] = &[p(1.0), p(1.0), p(1.0), p(3.0), p(3.0), p(3.0), p(2.0)];
    let stable: &[Run1] = &[
        p(0.2),
        p(0.2),
        p(0.2),
        // Failed and regressed runs carry no usable call time.
        ("failed", Some(0.0001)),
        ("passed", None),
        p(0.2),
        p(0.2),
    ];
    let short: &[Run1] = &[p(0.2), p(0.2), p(0.2), p(0.2)];
    let h = history_of(&[
        ("t::noisy", noisy),
        ("t::stable", stable),
        ("t::short", short),
    ]);
    // Last recorded values: noisy's last fast run, stable's usual time,
    // and short's only signal.
    let base = HashMap::from([
        ("t::noisy".to_string(), 1.0),
        ("t::stable".to_string(), 0.2),
        ("t::short".to_string(), 0.2),
    ]);
    let mut run = Run::default();
    // noisy: median 2.0, normal up to 2 + 3 * 1.4826 = 6.45. 4.5s is 2x
    // the median and 4.5x its last run, but inside its usual spread.
    run.record(None, call_report("t::noisy", "passed", 4.5));
    // stable: median 0.2; the failed and time-less runs don't count.
    run.record(None, call_report("t::stable", "passed", 0.9));
    // short: 4 runs, under HISTORY_MIN_RUNS: judged on the last value.
    run.record(None, call_report("t::short", "passed", 0.8));
    let rows = regressions(&run, &base, &h, 2.0);
    let ids: Vec<&str> = rows.iter().map(|r| r.nodeid.as_str()).collect();
    assert_eq!(ids, ["t::stable", "t::short"]);
    assert_eq!(rows[0].baseline, 0.2_f32 as f64);
    assert_eq!(rows[0].median_runs, Some(5));
    assert_eq!(rows[1].median_runs, None);
    assert_eq!(rows[1].baseline, 0.2);

    // Past the noise band, the noisy test flags too.
    let mut run = Run::default();
    run.record(None, call_report("t::noisy", "passed", 7.0));
    let rows = regressions(&run, &base, &h, 2.0);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].baseline, 2.0);
    assert_eq!(rows[0].median_runs, Some(7));
    let ceiling = rows[0].ceiling.unwrap();
    assert!((ceiling - 6.4478).abs() < 1e-3, "{ceiling}");
}

#[test]
fn regressions_accept_a_slowdown_recorded_by_an_ungated_run() {
    // Five fast runs, then one run without --durations-regress at 1.2s:
    // its time is in durations.json (and one slow sample in history).
    let p = |c: f32| ("passed", Some(c));
    let runs: &[Run1] = &[p(0.1), p(0.1), p(0.1), p(0.1), p(0.1), p(1.2)];
    let h = history_of(&[("t::poll", runs)]);
    let base = HashMap::from([("t::poll".to_string(), 1.2)]);
    let mut run = Run::default();
    run.record(None, call_report("t::poll", "passed", 1.25));
    // The documented way to accept an intended slowdown must still work:
    // the next gated run at the new speed passes.
    assert!(regressions(&run, &base, &h, 2.0).is_empty());
    // A further real regression past the accepted time still flags,
    // against the accepted value.
    let mut run = Run::default();
    run.record(None, call_report("t::poll", "passed", 3.0));
    let rows = regressions(&run, &base, &h, 2.0);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].baseline, 1.2);
    assert_eq!(rows[0].median_runs, None);
}

#[test]
fn learned_timings_skip_failed_and_regressed() {
    let mut run = Run::default();
    run.record(None, call_report("t/a.py::ok", "passed", 0.3));
    run.record(None, call_report("t/a.py::red", "failed", 0.0002));
    run.record(None, call_report("t/a.py::slow", "passed", 1.0));
    let mut base = HashMap::new();
    base.insert("t/a.py::slow".to_string(), 0.1);
    base.insert("t/a.py::red".to_string(), 0.3);
    // The gate still sees every measured duration...
    assert_eq!(run.durations().count(), 3);
    let rows = regressions(&run, &base, &History::default(), 2.0);
    assert_eq!(rows.len(), 1);
    for r in &rows {
        run.mark_duration_regressed(&r.nodeid, r.baseline, r.new);
    }
    // ...but only the passing, non-regressed one is learned.
    let learned: Vec<(&String, f64)> = run.learned_timings().map(|(id, c, _)| (id, c)).collect();
    assert_eq!(learned, vec![(&"t/a.py::ok".to_string(), 0.3)]);
}

#[test]
fn an_absorbed_wait_is_neither_learned_nor_judged() {
    let mut run = Run::default();
    run.record(None, call_report("t/a.py::next", "passed", 10.0));
    let base = HashMap::from([("t/a.py::next".to_string(), 0.5)]);
    // A 20x slowdown, but it was a wait `timeout` left behind.
    assert_eq!(regressions(&run, &base, &History::default(), 2.0).len(), 1);
    run.mark_absorbed("t/a.py::next", "t/a.py::timeout", 0.5);
    assert_eq!(regressions(&run, &base, &History::default(), 2.0), []);
    let learned: Vec<(&String, f64)> = run.learned_timings().map(|(id, c, _)| (id, c)).collect();
    assert_eq!(learned, vec![(&"t/a.py::next".to_string(), 0.5)]);
    // The report keeps what happened.
    assert_eq!(run.durations().next().map(|(_, d)| d), Some(10.0));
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

// --- invalidation --------------------------------------------------------

#[test]
fn read_map_accepts_legacy_bare_and_tagged() {
    // Legacy: bare floats -> untagged.
    let legacy = read_map(br#"{"a::t":1.5}"#);
    assert_eq!(legacy["a::t"].secs, 1.5);
    assert!(!legacy["a::t"].is_tagged());
    // Tagged: full object round-trips.
    let tagged = read_map(br#"{"a::t":{"secs":2.0,"src":"a.py","hash":"ab"}}"#);
    assert_eq!(tagged["a::t"].secs, 2.0);
    assert_eq!(
        (tagged["a::t"].src.as_str(), tagged["a::t"].hash.as_str()),
        ("a.py", "ab")
    );
    // Garbage degrades to empty, never a panic.
    assert!(read_map(b"not json").is_empty());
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
    let root = temp_root("own-setup");
    let path = root.join("durations.json");
    let setup = |id: &str, d: f64, wide: Option<f64>| crate::scheduling::proto::Report {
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
    let save = |add: Vec<(String, f64, Option<f64>)>| {
        persist_to(
            &path,
            add.into_iter(),
            &Collected::default(),
            &project_base(),
        )
    };
    save(
        run.learned_timings()
            .map(|(id, call, setup)| (id.clone(), call, Some(setup)))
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
    save(vec![(a.to_string(), 0.25, None)]);
    assert_eq!(costs_from(&path)[a], 1.25);
    // One without a local one either leaves it unmeasured, for --budget to
    // fill from the history, as an entry written before setups were.
    let old = "src/lib.rs::old";
    save(vec![(old.to_string(), 0.3, None)]);
    assert_eq!(costs_from(&path)[old], 0.3);
    assert_eq!(
        setup_measured_from(&path),
        HashSet::from([a.to_string(), tiny.to_string()])
    );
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
    std::fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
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
            .map(|(id, call, setup)| (id.clone(), call, Some(setup)))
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
    let hash = crate::select::current_sha256(&base.join("pkg/test_a.py")).unwrap();
    let tagged = |src: &str| Timing {
        secs: 1.0,
        src: src.into(),
        hash: hash.clone(),
        setup: None,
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
    persist_to(&path, [(id.clone(), 1.0, None)].into_iter(), &run, &base);
    assert_eq!(secs_only(fresh(load_raw_from(&path), &base))[&id], 1.0);
    assert_eq!(parsed(&path)[&id].secs, 1.0);
    persist_to(&path, [(id.clone(), 2.5, None)].into_iter(), &run, &base);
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
    persist_to(&path, [(x.clone(), 1.0, None)].into_iter(), &run_a, &base);
    let run_b = collected_at(&base.join("pkg_b/tests"), &[&y]);
    persist_to(&path, [(y.clone(), 2.0, None)].into_iter(), &run_b, &base);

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
        [(id.clone(), 1.0, None)].into_iter(),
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
        [(k.clone(), 1.0, None)].into_iter(),
        &collected_at(&root, &[&k]),
        &root,
    );
    persist_to(
        &path,
        [(k.clone(), 3.0, None), (n.clone(), 4.0, None)].into_iter(),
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
        [(e, 1.0, None), (s.clone(), 2.0, None)].into_iter(),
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

#[test]
fn wall_ttl_parse_defaults_and_disables() {
    const DAY: u64 = 24 * 60 * 60;
    assert_eq!(parse_ttl_days(None), 30 * DAY);
    assert_eq!(parse_ttl_days(Some("garbage".into())), 30 * DAY);
    assert_eq!(parse_ttl_days(Some("7".into())), 7 * DAY);
    assert_eq!(parse_ttl_days(Some("0".into())), 0);
}

#[test]
fn wall_expiry_respects_window_zero_and_skew() {
    const DAY: u64 = 24 * 60 * 60;
    let now = 100 * DAY;
    assert!(wall_expired(now - 31 * DAY, now, 30 * DAY)); // older than window
    assert!(!wall_expired(now - 29 * DAY, now, 30 * DAY)); // inside window
    assert!(!wall_expired(now - 31 * DAY, now, 0)); // TTL 0 = keep forever
    assert!(!wall_expired(0, now, 30 * DAY)); // legacy/unstamped epoch kept
    assert!(!wall_expired(now + DAY, now, 30 * DAY)); // future epoch (skew) kept
}

#[test]
fn stored_wall_accepts_legacy_bare_and_tagged() {
    let bare: StoredWall = serde_json::from_slice(b"12.5").unwrap();
    assert!(matches!(bare, StoredWall::Bare(s) if s == 12.5));
    let tag: StoredWall = serde_json::from_slice(br#"{"secs":9.0,"epoch":5}"#).unwrap();
    assert!(matches!(tag, StoredWall::Tagged(w) if w.secs == 9.0 && w.epoch == 5));
}
