use super::*;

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
            crate::proto::Report {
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

fn call_report(id: &str, outcome: &str, d: f64) -> crate::proto::Report {
    crate::proto::Report {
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
            cost: None,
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
    let learned: Vec<(&String, f64)> = run.learned_timings().map(|(id, c, ..)| (id, c)).collect();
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
    let learned: Vec<(&String, f64)> = run.learned_timings().map(|(id, c, ..)| (id, c)).collect();
    assert_eq!(learned, vec![(&"t/a.py::next".to_string(), 0.5)]);
    // The report keeps what happened.
    assert_eq!(run.durations().next().map(|(_, d)| d), Some(10.0));
}
