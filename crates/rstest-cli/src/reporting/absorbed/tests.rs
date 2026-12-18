use super::*;
use crate::reporting::history::{outcome_code, Entry, RunMeta};

/// A history of `runs` runs (ids `r0`, `r1`, ...), with `calls[test][run]`
/// as each test's passing call time (`None`: absent from that run).
fn history(runs: usize, calls: &[(&str, &[Option<f64>])]) -> History {
    let mut h = History::default();
    for seq in 0..runs as u64 {
        h.runs.push(RunMeta {
            seq,
            id: format!("r{seq}"),
            epoch: seq,
            commit: None,
            env: String::new(),
            fixtures: Vec::new(),
        });
    }
    for (id, times) in calls {
        h.tests.insert(
            id.to_string(),
            times
                .iter()
                .enumerate()
                .filter_map(|(run, t)| {
                    t.map(|t| Entry {
                        run: run as u64,
                        outcome: outcome_code("passed").unwrap(),
                        call: Some(t as f32),
                        setup: 0.0,
                    })
                })
                .collect(),
        );
    }
    h
}

fn orders(per_run: &[&[&[&str]]]) -> HashMap<String, Vec<Vec<String>>> {
    per_run
        .iter()
        .enumerate()
        .map(|(i, workers)| {
            let w = workers
                .iter()
                .map(|w| w.iter().map(|s| s.to_string()).collect())
                .collect();
            (format!("r{i}"), w)
        })
        .collect()
}

#[test]
fn names_the_test_whose_follower_keeps_waiting() {
    // `timeout` leaves the server busy ~10s; whichever test follows it on
    // its worker (a different one each run) waits that out.
    let h = history(
        4,
        &[
            ("timeout", &[Some(0.1), Some(0.1), Some(0.1), Some(0.1)]),
            ("a", &[Some(10.0), Some(0.02), Some(0.02), Some(0.02)]),
            ("b", &[Some(0.03), Some(9.9), Some(0.03), Some(0.03)]),
            ("c", &[Some(0.02), Some(0.02), Some(10.1), Some(0.02)]),
        ],
    );
    let o = orders(&[
        &[&["timeout", "a", "b"], &["c"]],
        &[&["c", "timeout", "b"], &["a"]],
        &[&["a", "timeout", "c"], &["b"]],
    ]);
    let found = absorbed_waits(&h, &o);
    assert_eq!(found.len(), 1, "{found:?}");
    let w = &found[0];
    assert_eq!(w.culprit, "timeout");
    assert_eq!((w.runs, w.of_runs), (3, 3));
    assert!((w.lump_seconds - 9.98).abs() < 0.01, "{w:?}");
    // Most recent first.
    assert_eq!(w.absorbed_by, ["c", "b", "a"]);
}

#[test]
fn marks_this_runs_test_that_followed_a_culprit() {
    let h = history(
        2,
        &[
            ("timeout", &[Some(0.1), Some(0.1)]),
            ("a", &[Some(0.25), Some(0.25)]),
            ("b", &[Some(0.03), Some(0.03)]),
        ],
    );
    let culprits = [AbsorbedWait {
        culprit: "timeout".into(),
        lump_seconds: 10.0,
        runs: 3,
        of_runs: 3,
        absorbed_by: Vec::new(),
    }];
    let order: Vec<Vec<String>> = vec![
        vec!["timeout".into(), "a".into()],
        vec!["x".into(), "b".into()],
    ];
    // Both slow; only `a` sat right after the culprit.
    let calls = HashMap::from([("a", 10.0), ("b", 10.0), ("timeout", 0.1)]);
    assert_eq!(
        absorbed_in_run(&h, &culprits, &order, &calls),
        [("a".to_string(), "timeout".to_string(), 0.25)]
    );
    // Fast this time: nothing absorbed.
    let calls = HashMap::from([("a", 0.3)]);
    assert_eq!(absorbed_in_run(&h, &culprits, &order, &calls), []);
}

#[test]
fn lists_the_waits_one_test_carried() {
    let h = history(
        3,
        &[
            ("timeout", &[Some(0.1), Some(0.1), Some(0.1)]),
            ("a", &[Some(10.0), Some(0.25), Some(9.0)]),
        ],
    );
    let culprits = [AbsorbedWait {
        culprit: "timeout".into(),
        lump_seconds: 9.5,
        runs: 2,
        of_runs: 2,
        absorbed_by: Vec::new(),
    }];
    let o = orders(&[
        &[&["timeout", "a"]],
        &[&["timeout", "a"]],
        // Slow again, but after another test: not this culprit's wait.
        &[&["x", "a"], &["timeout"]],
    ]);
    let got = absorbed_by(&h, &culprits, &o, "a");
    assert_eq!(
        got,
        [Absorbed {
            culprit: "timeout".into(),
            lump_seconds: 9.75,
            runs: 1,
        }]
    );
    assert_eq!(absorbed_by(&h, &culprits, &o, "timeout"), []);
}

#[test]
fn stays_quiet_on_noise() {
    let h = history(
        4,
        &[
            ("p", &[Some(0.1), Some(0.1), Some(0.1), Some(0.1)]),
            ("q", &[Some(0.1), Some(0.1), Some(0.1), Some(0.1)]),
            // Slow once, after `p`: one run is not a pattern.
            ("a", &[Some(5.0), Some(0.02), Some(0.02), Some(0.02)]),
            // Slow twice, but after different tests each time.
            ("b", &[Some(0.03), Some(6.0), Some(6.0), Some(0.03)]),
            // A test that is just slow: no lump over its own fastest run.
            ("slow", &[Some(8.0), Some(8.1), Some(8.2), Some(8.0)]),
        ],
    );
    let o = orders(&[
        &[&["p", "a"], &["q", "slow"]],
        &[&["p", "b"], &["q", "slow"]],
        &[&["q", "b"], &["p", "slow"]],
        &[&["p", "a"], &["q", "slow"]],
    ]);
    assert_eq!(absorbed_waits(&h, &o), []);
}

#[test]
fn needs_two_thirds_of_the_culprits_runs() {
    // Lumps after `p` in 2 of its 4 runs: under two thirds.
    let h = history(
        4,
        &[
            ("p", &[Some(0.1), Some(0.1), Some(0.1), Some(0.1)]),
            ("a", &[Some(5.0), Some(5.0), Some(0.02), Some(0.02)]),
        ],
    );
    let o = orders(&[
        &[&["p", "a"]],
        &[&["p", "a"]],
        &[&["p", "a"]],
        &[&["p", "a"]],
    ]);
    assert_eq!(absorbed_waits(&h, &o), []);
    // A run without a journal counts for neither side.
    let o = orders(&[&[&["p", "a"]], &[&["p", "a"]], &[&["p", "a"]]]);
    let o: HashMap<_, _> = o.into_iter().filter(|(k, _)| k != "r2").collect();
    assert_eq!(absorbed_waits(&h, &o).len(), 1);
}
