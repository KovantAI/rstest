use super::*;
use crate::reporting::history::{outcome_code, Entry, RunMeta};

fn cost(cores: u16, busy: &[f32], wall: f32, cpu: Option<f32>) -> RunCost {
    RunCost {
        wall,
        workers: busy.len() as u16,
        cores,
        busy: busy.to_vec(),
        cpu,
    }
}

/// Append a run of `tests` tests; `t0` takes `pole` seconds (setup 0.5 plus
/// call), the rest 0.1.
fn push(h: &mut History, cost: Option<RunCost>, tests: usize, pole: f32) {
    let seq = h.runs.len() as u64;
    h.runs.push(RunMeta {
        seq,
        id: format!("r{seq}"),
        epoch: seq,
        commit: None,
        env: String::new(),
        fixtures: Vec::new(),
        cost,
    });
    for i in 0..tests {
        h.tests
            .entry(format!("t{i}"))
            .or_default()
            .push_back(Entry {
                run: seq,
                outcome: outcome_code("passed").unwrap(),
                call: Some(if i == 0 { pole - 0.5 } else { 0.1 }),
                setup: if i == 0 { 0.5 } else { 0.0 },
            });
    }
}

/// Two runs from before schema 4, then: three whole-suite runs and one
/// `--lf`-sized run on 16 cores at -n 8 with most workers idle, and one
/// balanced run on 4 cores at -n 4 that measured CPU.
fn fleet() -> History {
    let mut h = History::default();
    push(&mut h, None, 10, 1.0);
    push(&mut h, None, 10, 1.0);
    let idle = [100.0, 90.0, 50.0, 50.0, 50.0, 50.0, 50.0, 50.0];
    for _ in 0..3 {
        push(&mut h, Some(cost(16, &idle, 100.0, None)), 10, 40.0);
    }
    // A subset run: its 5 tests are under 90% of the group's 10.
    push(&mut h, Some(cost(16, &[1.0; 8], 2.0, None)), 5, 1.0);
    push(&mut h, Some(cost(4, &[9.5; 4], 10.0, Some(30.0))), 10, 1.0);
    h
}

#[test]
fn groups_by_runner_size_and_suggests_a_smaller_n() {
    assert_eq!(
        render(&gather(&fleet())),
        [
            "Cost per runner size (median of the newest 20 whole-suite runs):",
            "",
            "  4 cores, -n 4: 1 run(s), wall 10.0s, 0.7 core-minutes per run, workers busy 95%",
            "",
            "  16 cores, -n 8: 3 run(s), wall 1m40s, 26.7 core-minutes per run, workers busy 61%",
            "    -n 8 on 16 cores: 8 cores unused",
            "    6 of 8 workers idle 40% or more of the run; -n 7 keeps wall within 10% \
             (est. 1m49s, long pole 40.0s)",
            "",
            "CPU measured on 1 of 4 runs; 1 subset run(s) left out; 2 run(s) predate cost data.",
        ]
    );
}

#[test]
fn json_carries_the_same_numbers() {
    let r = gather(&fleet());
    assert_eq!((r.runs_without_cost, r.subset_runs), (2, 1));
    let g = &r.groups[1];
    assert_eq!(
        (
            g.cores,
            g.workers,
            g.runs,
            g.idle_workers,
            g.suggested_workers
        ),
        (16, 8, 3, 6, Some(7))
    );
    assert_eq!(g.busy_seconds, 490.0);
    assert_eq!(g.suggested_wall_seconds, Some(108.75));
    let v = serde_json::to_value(&r).unwrap();
    assert_eq!(v["meta"]["kind"], "cost");
    assert_eq!(v["groups"][0]["cpu_runs"], 1);
    assert!(v["groups"][0]["suggested_workers"].is_null());
}

#[test]
fn newest_runs_only() {
    let mut h = History::default();
    // 5 old slow runs, then 20 fast ones: only the fast ones count.
    for wall in [[50.0; 5].as_slice(), &[10.0; 20]].concat() {
        push(&mut h, Some(cost(2, &[wall, wall], wall, None)), 3, 1.0);
    }
    let g = &gather(&h).groups[0];
    assert_eq!((g.runs, g.wall_seconds), (20, 10.0));
}

#[test]
fn history_without_cost_data_says_so() {
    let mut h = History::default();
    assert_eq!(
        render(&gather(&h)),
        ["rstest: report: no run history yet (.rstest_cache/history.msgpack is written by every run)"]
    );
    push(&mut h, None, 3, 1.0);
    push(&mut h, None, 3, 1.0);
    assert_eq!(
        render(&gather(&h)),
        ["rstest: report: all 2 recorded runs predate cost data; the next run records it"]
    );
}

#[test]
fn secs_rounds_into_the_next_minute() {
    assert_eq!(secs(5.04), "5.0s");
    assert_eq!(secs(59.97), "1m00s");
    assert_eq!(secs(119.7), "2m00s");
    assert_eq!(secs(200.0), "3m20s");
}
