use super::*;
use testutil::record_test;

#[test]
fn network_access_ranks_most_destinations_first_and_keeps_top_20() {
    let mut run = Run::default();
    assert!(network_access(&run).is_none());
    for i in 0..22 {
        run.network
            .insert(format!("t.py::one_{i:02}"), vec!["a:80".into()]);
    }
    run.network
        .insert("t.py::two".into(), vec!["a:80".into(), "b:443".into()]);
    let n = network_access(&run).unwrap();
    assert_eq!(n.tests_with_network, 23);
    let ids: Vec<&str> = n.tests.iter().map(|t| t.nodeid.as_str()).collect();
    assert_eq!(ids.len(), 20);
    // Most destinations first, then by nodeid.
    assert_eq!(ids[..3], ["t.py::two", "t.py::one_00", "t.py::one_01"]);
    assert_eq!(ids[19], "t.py::one_18");
}

/// One test whose time is mostly fixture setup/teardown, with per-phase
/// wall and CPU as the worker reports them.
fn record_phases(run: &mut Run, nodeid: &str, worker: usize, phases: [(f64, f64); 3]) {
    for (when, (duration, cpu)) in ["setup", "call", "teardown"].into_iter().zip(phases) {
        run.record(
            Some(worker),
            crate::proto::Report {
                start: None,
                stop: None,
                nodeid: nodeid.into(),
                when: when.into(),
                outcome: "passed".into(),
                duration,
                longrepr: None,
                wasxfail: false,
                skip_reason: None,
                cpu: Some(cpu),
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
            },
        );
    }
}

#[test]
fn fixture_time_counts_toward_every_number() {
    // 8 tests on 4 workers, each 0.25s setup + 0.02s call + 0.1s teardown,
    // all sleeping: the work is 2.96s, not the 0.16s of call phases.
    let mut run = Run::default();
    for i in 0..8 {
        record_phases(
            &mut run,
            &format!("t.py::t{i}"),
            i % 4,
            [(0.25, 0.0), (0.02, 0.0), (0.1, 0.0)],
        );
    }
    let r = analyze(&run, &[], 0.8, 0.0, false, 4, None);
    assert!(
        (r.test_time_seconds - 2.96).abs() < 1e-6,
        "{}",
        r.test_time_seconds
    );
    assert!((r.slowest_files[0].total_seconds - 2.96).abs() < 1e-6);
    let pe = r.parallel_efficiency.as_ref().unwrap();
    assert!((pe.long_pole_seconds - 0.37).abs() < 1e-6);
    assert!((pe.workers_busy[0].busy_seconds - 0.74).abs() < 1e-6);
    assert!((pe.realized_speedup - 3.7).abs() < 1e-6);
    // Fixture sleeps are waiting: shown and gateable.
    let wb = r.wait_bound.as_ref().expect("wait-bound section");
    assert!((wb.wait_pct - 100.0).abs() < 1e-6);
    assert_eq!(wb.tests.len(), 8);
    assert_eq!(r.long_pole_seconds, Some(0.37));
}

#[test]
fn fixture_cpu_is_computing_not_waiting() {
    // A CPU-heavy fixture: setup/teardown CPU equals their wall, so the
    // test is not waiting.
    let mut run = Run::default();
    record_phases(
        &mut run,
        "t.py::hot",
        0,
        [(0.6, 0.6), (0.01, 0.01), (0.4, 0.4)],
    );
    let r = analyze(&run, &[], 1.1, 0.0, false, 1, None);
    assert!(r.wait_bound.is_none());
    let (wait, pct) = r.measured_wait.expect("cpu measured");
    assert!(wait.abs() < 1e-6 && pct.abs() < 1e-6, "{wait} {pct}");
}

#[test]
fn single_worker_run_reports_one_worker_and_gateable_numbers() {
    // `-n 0` passes 0 workers: the report still says 1, keeps the long
    // pole, and measures wait below the WAIT-BOUND display threshold.
    let mut run = Run::default();
    record_phases(
        &mut run,
        "t.py::sleep",
        0,
        [(0.0, 0.0), (0.8, 0.0), (0.0, 0.0)],
    );
    record_phases(
        &mut run,
        "t.py::cpu",
        0,
        [(0.0, 0.0), (1.0, 1.0), (0.0, 0.0)],
    );
    let r = analyze(&run, &[], 1.9, 0.0, false, 0, None);
    assert_eq!(r.workers, 1);
    assert!(r.parallel_efficiency.is_none());
    assert!(
        r.wait_bound.is_none(),
        "0.8s wait is below the 1s display floor"
    );
    let (wait, pct) = r.measured_wait.unwrap();
    assert!((wait - 0.8).abs() < 1e-6 && (pct - 44.444).abs() < 0.01);
    assert_eq!(r.long_pole_seconds, Some(1.0));
}

#[test]
fn all_work_on_one_worker_reports_max_imbalance() {
    // -n 8 but every test lands on gw0: the seven idle workers are
    // absent from the per-worker map, yet imbalance must read ~100%,
    // not 0%.
    let mut run = Run::default();
    for i in 0..4 {
        record_test(&mut run, &format!("t.py::t{i}"), 0, 2.0);
    }
    let pe = analyze(&run, &[], 8.0, 0.0, false, 8, None)
        .parallel_efficiency
        .expect("multi-worker run has efficiency");
    assert_eq!(pe.workers_busy.len(), 1);
    assert!(
        (pe.imbalance_pct - 100.0).abs() < 1e-6,
        "imbalance {} should be ~100%",
        pe.imbalance_pct
    );
    // test_time 8.0 over wall 8.0 => 1× realized of 8× possible.
    assert!((pe.realized_speedup - 1.0).abs() < 1e-6);
    assert_eq!(pe.ideal_speedup, 8);
    assert!((pe.efficiency_pct - 12.5).abs() < 1e-6);
    assert!((pe.long_pole_seconds - 2.0).abs() < 1e-6);
}

#[test]
fn balanced_pool_is_not_a_parallel_floor() {
    // Four ~1s tests on four workers: the longest sits at the ideal share
    // plus jitter, which is not a floor.
    let mut run = Run::default();
    for (i, d) in [1.0047, 1.0012, 1.0031, 1.0008].into_iter().enumerate() {
        record_test(&mut run, &format!("t.py::t{i}"), i, d);
    }
    assert!(analyze(&run, &[], 1.1, 0.0, false, 4, None)
        .parallel_floor
        .is_none());
    // One test clearly longer than the share still is.
    let mut run = Run::default();
    record_test(&mut run, "t.py::long", 0, 4.0);
    record_test(&mut run, "t.py::short", 1, 0.5);
    let floor = analyze(&run, &[], 4.0, 0.0, false, 2, None)
        .parallel_floor
        .expect("4s test over a 2.25s share is a floor");
    assert_eq!(floor.gate_tests.len(), 1);
}

#[test]
fn balanced_workers_report_low_imbalance() {
    let mut run = Run::default();
    record_test(&mut run, "t.py::a", 0, 10.0);
    record_test(&mut run, "t.py::b", 1, 10.0);
    let pe = analyze(&run, &[], 10.0, 0.0, false, 2, None)
        .parallel_efficiency
        .expect("multi-worker run has efficiency");
    assert_eq!(pe.workers_busy.len(), 2);
    assert!(
        pe.imbalance_pct.abs() < 1e-6,
        "imbalance {} should be 0%",
        pe.imbalance_pct
    );
    // 20.0s test time over 10.0s wall => 2× of 2× possible.
    assert!((pe.realized_speedup - 2.0).abs() < 1e-6);
    assert!((pe.efficiency_pct - 100.0).abs() < 1e-6);
}

#[test]
fn some_idle_workers_still_counted() {
    // 4 workers configured, 3 active, one loaded heavier: min must be
    // the idle 0, so imbalance reflects the heaviest vs idle gap.
    let mut run = Run::default();
    record_test(&mut run, "t.py::a", 0, 8.0);
    record_test(&mut run, "t.py::b", 1, 4.0);
    record_test(&mut run, "t.py::c", 2, 4.0);
    let pe = analyze(&run, &[], 9.0, 0.0, false, 4, None)
        .parallel_efficiency
        .expect("multi-worker run has efficiency");
    assert_eq!(pe.workers_busy.len(), 3);
    // max 8.0, min 0.0 (idle gw3) => 100%.
    assert!((pe.imbalance_pct - 100.0).abs() < 1e-6);
}

fn fstat(name: &str, count: u64, total: f64, constant: bool, redundant: f64) -> FixtureStat {
    FixtureStat {
        name: name.into(),
        scope: "function".into(),
        count,
        total,
        constant,
        repeated: redundant > 0.0,
        redundant,
        fingerprint: None,
    }
}

/// A run that timed each `(name, count, setup)` function fixture.
fn timed(fixtures: &[(&str, u64, f64)]) -> Run {
    let mut run = Run::default();
    for (name, count, setup) in fixtures {
        run.fixture_times.insert(
            (name.to_string(), "function".into()),
            crate::reporting::report::FixtureTotals {
                count: *count,
                setup: *setup,
                teardown: 0.0,
            },
        );
    }
    run
}

#[test]
fn scope_promotion_projects_largest_per_worker_saving() {
    let run = timed(&[("cfg", 40, 4.0)]);
    // Merged stat: the busiest session skipped 1.1s of repeat setup.
    let fixtures = vec![fstat("cfg", 40, 4.0, true, 1.1)];
    let r = analyze(&run, &fixtures, 10.0, 0.0, false, 4, None);
    let e = r.fixtures.iter().find(|f| f.name == "cfg").unwrap();
    assert!(e.constant);
    assert!((e.projected_saving_seconds - 1.1).abs() < 1e-9);
}

#[test]
fn non_constant_and_unrepeated_fixtures_project_no_saving() {
    let run = timed(&[("varies", 40, 4.0), ("once_each", 5, 5.0)]);
    let fixtures = vec![
        // Value varied in some session => never a candidate.
        fstat("varies", 40, 4.0, false, 0.0),
        // Never varied, but no session ran it twice (e.g. 5 sessions
        // after a respawn, one call each): no evidence, nothing to save.
        fstat("once_each", 5, 5.0, true, 0.0),
    ];
    let r = analyze(&run, &fixtures, 10.0, 0.0, false, 4, None);
    for f in &r.fixtures {
        assert_eq!(f.projected_saving_seconds, 0.0, "{}", f.name);
        assert!(!f.constant, "{}", f.name);
    }
}

#[test]
fn fixture_rows_come_from_every_run_timing_keyed_by_definition() {
    // Two `db` fixtures from different conftests stay apart; the advisor's
    // verdict lands on the one it was measured for; teardown counts toward
    // the ranking.
    let mut run = timed(&[("tests/a::db", 2, 0.5), ("tests/b::db", 2, 1.0)]);
    run.fixture_times
        .get_mut(&("tests/a::db".into(), "function".into()))
        .unwrap()
        .teardown = 2.0;
    let fixtures = vec![fstat("tests/b::db", 2, 1.0, true, 0.5)];
    let r = analyze(&run, &fixtures, 10.0, 0.0, false, 1, None);
    let names: Vec<&str> = r.fixtures.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["tests/a::db", "tests/b::db"],
        "ranked by setup + teardown"
    );
    assert_eq!(r.fixtures[0].teardown_seconds, 2.0);
    assert!(!r.fixtures[0].constant);
    assert!(r.fixtures[1].constant);
    // The advisor alone (no timing) adds no row.
    let r = analyze(&Run::default(), &fixtures, 10.0, 0.0, false, 1, None);
    assert!(r.fixtures.is_empty());
}

#[test]
fn json_omits_zero_saving_and_false_constant() {
    let r = testutil::report(12);
    let v = serde_json::to_value(&r).unwrap();
    let fixtures = v["fixtures"].as_array().unwrap();
    // `db`: not constant, no saving => both fields skipped.
    let db = &fixtures[0];
    assert_eq!(db["name"], "db");
    assert!(db.get("constant").is_none());
    assert!(db.get("projected_saving_seconds").is_none());
    // `settings`: a candidate => both fields serialized.
    let settings = &fixtures[1];
    assert_eq!(settings["name"], "settings");
    assert_eq!(settings["constant"], true);
    assert_eq!(settings["projected_saving_seconds"], 0.9);
}

#[cfg(test)]
mod grouping_tests {
    use super::*;

    fn group(scope: &str, pieces: usize, chunked: usize, secs: f64) -> FixtureGroup {
        FixtureGroup {
            scope: scope.into(),
            tests: 10,
            pieces,
            setup_seconds: secs,
            chunked_setups: chunked,
        }
    }

    #[test]
    fn grouping_saves_the_setups_chunking_would_have_repeated() {
        assert!(fixture_grouping(&Run::default(), &[]).is_none());
        let mut run = Run::default();
        run.add_scope_costs(vec![
            crate::proto::ScopeCost {
                key: "db.py".into(),
                total: 0.6,
                count: 1,
            },
            // Set up more often than chunking would have (reruns): no saving,
            // never a negative one.
            crate::proto::ScopeCost {
                key: "m.py::T".into(),
                total: 3.0,
                count: 3,
            },
        ]);
        let g = fixture_grouping(
            &run,
            &[
                group("m.py::T", 1, 2, 1.0),
                group("db.py", 1, 4, 0.5),
                group("gone.py", 2, 3, 2.0),
            ],
        )
        .unwrap();
        let rows: Vec<(&str, usize, f64)> = g
            .groups
            .iter()
            .map(|e| (e.scope.as_str(), e.setups, e.saved_seconds))
            .collect();
        // gone.py reported no setups: its 2 planned pieces count.
        assert_eq!(
            rows,
            vec![("gone.py", 2, 2.0), ("db.py", 1, 1.5), ("m.py::T", 3, 0.0)],
            "most saved first"
        );
        assert_eq!(g.saved_seconds, 3.5);
    }
}

/// Report builders shared by the `analyze`/`gate`/`render` test modules. A
/// descendant of the types' module, so it can populate their private fields.
pub(crate) mod testutil {
    use super::super::drift::{DriftFixture, DriftTest};
    use super::super::waste::WasteTest;
    use super::super::*;
    use crate::reporting::report::Run;

    pub fn report(tests: usize) -> DoctorReport {
        DoctorReport {
            schema: SCHEMA_VERSION,
            rstest_version: "test",
            workers: 4,
            wall_seconds: 9.0,
            startup_seconds: 0.3,
            fork_prewarm: false,
            warm: None,
            tests,
            test_time_seconds: 30.0,
            cpu_time_seconds: 6.0,
            measured_wait: Some((24.0, 80.0)),
            long_pole_seconds: Some(8.4),
            wait_bound: Some(WaitBound {
                wait_seconds: 24.0,
                wait_pct: 80.0,
                tests: vec![WaitTest {
                    nodeid: "tests/test_a.py::test_sleepy".into(),
                    duration: 5.1,
                    wait: 5.0,
                }],
            }),
            parallel_floor: Some(ParallelFloor {
                longest_seconds: 8.4,
                ideal_share_seconds: 7.5,
                gate_tests: vec![GateTest {
                    nodeid: "tests/test_a.py::test_long".into(),
                    duration: 8.4,
                }],
            }),
            parallel_efficiency: Some(ParallelEfficiency {
                realized_speedup: 3.3,
                ideal_speedup: 4,
                efficiency_pct: 82.5,
                workers_busy: vec![
                    WorkerLoad {
                        worker: "gw0".into(),
                        busy_seconds: 16.0,
                        tests: 6,
                    },
                    WorkerLoad {
                        worker: "gw1".into(),
                        busy_seconds: 14.0,
                        tests: 6,
                    },
                ],
                imbalance_pct: 12.5,
                long_pole_seconds: 8.4,
            }),
            fixtures: vec![
                FixtureEntry {
                    name: "db".into(),
                    scope: "session".into(),
                    count: 4,
                    total_seconds: 6.1,
                    teardown_seconds: 1.2,
                    constant: false,
                    projected_saving_seconds: 0.0,
                },
                FixtureEntry {
                    name: "settings".into(),
                    scope: "function".into(),
                    count: 40,
                    total_seconds: 4.0,
                    teardown_seconds: 0.0,
                    constant: true,
                    projected_saving_seconds: 0.9,
                },
            ],
            slowest_files: vec![FileEntry {
                file: "tests/test_a.py".into(),
                total_seconds: 20.0,
                pct: 66.7,
            }],
            coverage_waste: Some(CoverageWaste {
                wasted_seconds: 12.0,
                redundant_tests: 1,
                tests: vec![WasteTest {
                    nodeid: "tests/test_a.py::test_redundant".into(),
                    duration: 12.0,
                    covered_lines: 40,
                    also_covered_by: 3,
                }],
            }),
            fixture_grouping: Some(FixtureGrouping {
                saved_seconds: 1.8,
                groups: vec![GroupEntry {
                    scope: "tests/test_db.py".into(),
                    tests: 40,
                    setups: 1,
                    chunked_setups: 4,
                    setup_seconds: 0.6,
                    saved_seconds: 1.8,
                }],
            }),
            timeouts: Some(TimeoutAdvice {
                suite_timeout: 3,
                tests_judged: 40,
                override_count: 1,
                marker_covered: 0,
                overrides: vec![TimeoutOverride {
                    nodeid: "tests/test_a.py::test_long".into(),
                    slowest_seconds: 8.4,
                    runs: 12,
                    timeout: 26,
                    current: None,
                }],
            }),
            drift: Some(Drift {
                drifting_tests: 1,
                tests: vec![DriftTest {
                    nodeid: "tests/test_a.py::test_creep".into(),
                    older_median: 0.4,
                    middle_median: 0.55,
                    newer_median: 0.7,
                    runs: 30,
                }],
                drifting_fixtures: 1,
                fixtures: vec![DriftFixture {
                    fixture: "tests::db".into(),
                    scope: "session".into(),
                    older_median: 0.3,
                    middle_median: 0.45,
                    newer_median: 0.9,
                    runs: 12,
                }],
            }),
            network: Some(NetworkAccess {
                tests_with_network: 1,
                tests: vec![NetworkTest {
                    nodeid: "tests/test_a.py::test_fetch".into(),
                    destinations: vec!["api.example.com:443 (93.184.215.14)".into()],
                }],
            }),
            leaks: Vec::new(),
            absorbed_waits: Vec::new(),
        }
    }

    /// Record one completed test (setup/call/teardown) on `worker` with the
    /// given call duration, mirroring what the pool feeds `Run::record`.
    pub fn record_test(run: &mut Run, nodeid: &str, worker: usize, dur: f64) {
        let r = |when: &str, duration: f64| crate::proto::Report {
            start: None,
            stop: None,
            nodeid: nodeid.into(),
            when: when.into(),
            outcome: "passed".into(),
            duration,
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
        };
        run.record(Some(worker), r("setup", 0.0));
        run.record(Some(worker), r("call", dur));
        run.record(Some(worker), r("teardown", 0.0));
    }
}

mod timeout_tests {
    use super::super::*;
    use super::testutil::record_test;
    use crate::reporting::history::{outcome_code, Entry, History, RunMeta};

    /// History giving each test `runs` passing runs at `secs`, plus one
    /// failed run whose time must not count.
    fn history(tests: &[(&str, f32, usize)]) -> History {
        let mut h = History::default();
        let n = tests.iter().map(|t| t.2).max().unwrap_or(0) + 1;
        for seq in 0..n as u64 {
            h.runs.push(RunMeta {
                seq,
                id: format!("r{seq}"),
                epoch: seq,
                commit: None,
                env: String::new(),
                fixtures: Vec::new(),
                cost: None,
            });
        }
        for (id, secs, runs) in tests {
            let mut series: std::collections::VecDeque<Entry> = (0..*runs)
                .map(|i| Entry {
                    run: i as u64,
                    outcome: outcome_code("passed").unwrap(),
                    call: Some(*secs),
                    setup: 0.0,
                })
                .collect();
            series.push_back(Entry {
                run: *runs as u64,
                outcome: outcome_code("failed").unwrap(),
                call: Some(99.0),
                setup: 0.0,
            });
            h.tests.insert(id.to_string(), series);
        }
        h
    }

    #[test]
    fn timeout_for_is_3x_with_a_one_second_floor() {
        assert_eq!(timeout_for(0.1), 2); // 0.1 + 1 = 1.1 -> 2
        assert_eq!(timeout_for(0.5), 2); // 1.5 -> 2
        assert_eq!(timeout_for(5.0), 15);
        assert_eq!(timeout_for(8.4), 26); // 25.2 -> 26
        assert_eq!(timeout_for(0.0), 1);
    }

    #[test]
    fn suite_timeout_covers_95_pct_and_slow_tests_get_overrides() {
        let mut tests: Vec<(String, f32, usize)> = (0..38)
            .map(|i| (format!("t.py::fast{i}"), 0.1, 5))
            .collect();
        tests.push(("t.py::slow".into(), 5.0, 6));
        tests.push(("t.py::slowest".into(), 8.4, 12));
        tests.push(("t.py::young".into(), 30.0, 4)); // under 5 runs: not judged
        tests.push(("t.py::not_run".into(), 50.0, 9)); // not in this run
        let refs: Vec<(&str, f32, usize)> = tests
            .iter()
            .map(|(id, s, n)| (id.as_str(), *s, *n))
            .collect();
        let h = history(&refs);
        let mut run = Run::default();
        for (id, ..) in &tests[..41] {
            record_test(&mut run, id, 0, 0.1);
        }
        let t = timeout_advice(&run, &h).unwrap();
        assert_eq!(t.tests_judged, 40);
        assert_eq!(t.suite_timeout, 2);
        assert_eq!(t.override_count, 2);
        let o: Vec<(&str, u64, usize)> = t
            .overrides
            .iter()
            .map(|o| (o.nodeid.as_str(), o.timeout, o.runs))
            .collect();
        assert_eq!(o, [("t.py::slowest", 26, 12), ("t.py::slow", 15, 6)]);
        // The failed 99s run never counts as "slowest".
        assert!((t.overrides[0].slowest_seconds - 8.4).abs() < 1e-3);

        // No history: no section.
        assert!(timeout_advice(&run, &History::default()).is_none());
        // A small suite: the 95th percentile is its slowest, so no overrides.
        let h = history(&[("a", 0.1, 5), ("b", 5.0, 5)]);
        let mut run = Run::default();
        record_test(&mut run, "a", 0, 0.1);
        record_test(&mut run, "b", 0, 0.1);
        let t = timeout_advice(&run, &h).unwrap();
        assert_eq!((t.suite_timeout, t.override_count), (15, 0));
    }

    #[test]
    fn a_timeout_marker_that_covers_the_suggestion_is_not_an_override() {
        let mut tests: Vec<(String, f32, usize)> = (0..38)
            .map(|i| (format!("t.py::fast{i}"), 0.1, 5))
            .collect();
        tests.push(("t.py::marked_enough".into(), 5.0, 6)); // needs 15
        tests.push(("t.py::marked_low".into(), 8.4, 12)); // needs 26
        let refs: Vec<(&str, f32, usize)> = tests
            .iter()
            .map(|(id, s, n)| (id.as_str(), *s, *n))
            .collect();
        let h = history(&refs);
        let mut run = Run::default();
        for (id, ..) in &tests[..38] {
            record_test(&mut run, id, 0, 0.1);
        }
        record_marked(&mut run, "t.py::marked_enough", 20.0);
        record_marked(&mut run, "t.py::marked_low", 10.0);
        let t = timeout_advice(&run, &h).unwrap();
        assert_eq!(t.tests_judged, 40);
        assert_eq!(t.suite_timeout, 2);
        assert_eq!((t.override_count, t.marker_covered), (1, 1));
        let o = &t.overrides[0];
        assert_eq!(
            (o.nodeid.as_str(), o.timeout, o.current),
            ("t.py::marked_low", 26, Some(10.0))
        );
    }

    /// A passing test whose call report carries a `@pytest.mark.timeout`.
    fn record_marked(run: &mut Run, nodeid: &str, marker: f64) {
        run.record(
            Some(0),
            crate::proto::Report {
                start: None,
                stop: None,
                nodeid: nodeid.into(),
                when: "call".into(),
                outcome: "passed".into(),
                duration: 0.1,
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
                marker_timeout: Some(marker),
                no_rerun: false,
                subtest_desc: None,
                subtest_shown: false,
                xleak: None,
            },
        );
    }
}
