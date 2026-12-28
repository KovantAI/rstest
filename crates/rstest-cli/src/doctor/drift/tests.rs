use super::super::tests::testutil::record_test;
use super::*;
use crate::reporting::history::{Entry, History, RunMeta};

#[test]
fn drift_needs_a_steady_rise_of_1_5x_and_0_2s() {
    let creep: Vec<f64> = (0..12).map(|i| 0.4 + 0.03 * f64::from(i)).collect();
    let (a, b, c) = drift_of(&creep).unwrap();
    assert!(a < b && b < c);
    // Under 9 runs: not judged.
    assert!(drift_of(&creep[..8]).is_none());
    // Noisy but flat: medians don't rise step by step.
    let flat = [1.0, 2.0, 1.5, 1.0, 2.0, 1.5, 1.0, 2.0, 1.5];
    assert!(drift_of(&flat).is_none());
    // Rising, but only 10%: noise, not drift.
    let small: Vec<f64> = (0..9).map(|i| 1.0 + 0.012 * f64::from(i)).collect();
    assert!(drift_of(&small).is_none());
    // 2x, but only 0.1s overall: too small to matter.
    let tiny: Vec<f64> = (0..9).map(|i| 0.1 + 0.0125 * f64::from(i)).collect();
    assert!(drift_of(&tiny).is_none());
    // A jump then flat: medians 1, 3, 3 don't rise twice.
    let jump = [1.0, 1.0, 1.0, 3.0, 3.0, 3.0, 3.0, 3.0, 3.0];
    assert!(drift_of(&jump).is_none());
}

#[test]
fn drift_section_lists_creeping_tests_in_this_run() {
    let mut h = History::default();
    for seq in 0..12u64 {
        h.runs.push(RunMeta {
            seq,
            id: format!("r{seq}"),
            epoch: seq,
            commit: None,
            env: String::new(),
            fixtures: Vec::new(),
            cost: None,
        });
        for (id, secs) in [
            ("t.py::creep", 0.4 + 0.05 * seq as f32),
            ("t.py::steady", 0.5),
            ("t.py::gone", 0.1 + 0.2 * seq as f32),
        ] {
            h.tests.entry(id.into()).or_default().push_back(Entry {
                run: seq,
                outcome: crate::reporting::history::outcome_code("passed").unwrap(),
                call: Some(secs),
                setup: 0.0,
            });
        }
    }
    let mut run = Run::default();
    record_test(&mut run, "t.py::creep", 0, 1.0);
    record_test(&mut run, "t.py::steady", 0, 0.5);
    let d = drift(&run, &h).unwrap();
    assert_eq!(d.drifting_tests, 1);
    assert_eq!(d.tests[0].nodeid, "t.py::creep");
    assert_eq!(d.tests[0].runs, 12);
    assert!(drift(&run, &History::default()).is_none());
}

#[test]
fn drift_lists_fixtures_set_up_in_this_run_by_time_per_setup() {
    use crate::reporting::history::FixtureTiming;
    use crate::reporting::report::FixtureTotals;
    let mut h = History::default();
    for seq in 0..12u64 {
        let fx = |id: &str, count: u32, setup: f32| FixtureTiming {
            id: id.into(),
            scope: "function".into(),
            count,
            setup,
            teardown: 0.0,
        };
        h.runs.push(RunMeta {
            seq,
            id: format!("r{seq}"),
            epoch: seq,
            commit: None,
            env: String::new(),
            // `db` creeps per setup; `busy` only ran for more tests
            // (count grows with the total), so per setup it is flat.
            fixtures: vec![
                fx("t::db", 4, 4.0 * (0.4 + 0.05 * seq as f32)),
                fx("t::busy", 1 + seq as u32, 0.5 * (1 + seq) as f32),
                fx("t::gone", 1, 0.1 + 0.2 * seq as f32),
            ],
            cost: None,
        });
    }
    let mut run = Run::default();
    for id in ["t::db", "t::busy"] {
        run.fixture_times
            .insert((id.into(), "function".into()), FixtureTotals::default());
    }
    let d = drift(&run, &h).unwrap();
    assert_eq!(d.drifting_tests, 0);
    assert_eq!(d.drifting_fixtures, 1);
    assert_eq!(d.fixtures[0].fixture, "t::db");
    assert_eq!(d.fixtures[0].runs, 12);
}
