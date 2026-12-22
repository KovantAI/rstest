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
            cost: None,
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
    let found = absorbed_waits(&h, &o, &Sharing::default());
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
        absorbed_in_run(&h, &culprits, &order, &calls, &Sharing::default()),
        [("a".to_string(), "timeout".to_string(), 0.25)]
    );
    // Fast this time: nothing absorbed.
    let calls = HashMap::from([("a", 0.3)]);
    assert_eq!(
        absorbed_in_run(&h, &culprits, &order, &calls, &Sharing::default()),
        []
    );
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
    let got = absorbed_by(&h, &culprits, &o, &Sharing::default(), "a");
    assert_eq!(
        got,
        [Absorbed {
            culprit: "timeout".into(),
            lump_seconds: 9.75,
            runs: 1,
        }]
    );
    assert_eq!(
        absorbed_by(&h, &culprits, &o, &Sharing::default(), "timeout"),
        []
    );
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
    assert_eq!(absorbed_waits(&h, &o, &Sharing::default()), []);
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
    assert_eq!(absorbed_waits(&h, &o, &Sharing::default()), []);
    // A run without a journal counts for neither side.
    let o = orders(&[&[&["p", "a"]], &[&["p", "a"]], &[&["p", "a"]]]);
    let o: HashMap<_, _> = o.into_iter().filter(|(k, _)| k != "r2").collect();
    assert_eq!(absorbed_waits(&h, &o, &Sharing::default()).len(), 1);
}

#[test]
fn names_the_test_that_queued_the_wait_on_a_shared_server() {
    // psf/requests: `read_timeout` leaves a single-threaded session `httpbin`
    // serving `/delay/10` after the client gave up. Two connect-timeout tests
    // that never touch the server run next, so the wait lands on
    // `encoded_methods`, the next test to call `httpbin`, three slots later.
    // Runs alternate: where `encoded_methods` leads its worker, it is fast,
    // and `read_timeout` is followed by `prepares`, which declares `httpbin`
    // but only prepares a request, so it never waits.
    let mut h = history(
        4,
        &[
            ("read_timeout", &[Some(0.1); 4]),
            ("connect_a", &[Some(0.1); 4]),
            ("connect_b", &[Some(0.1); 4]),
            ("encoded", &[Some(19.7), Some(0.01), Some(19.6), Some(0.01)]),
            ("prepares", &[Some(0.02); 4]),
        ],
    );
    h.runs[0]
        .fixtures
        .push(crate::reporting::history::FixtureTiming {
            id: "httpbin".into(),
            scope: "session".into(),
            count: 1,
            setup: 0.01,
            teardown: 0.0,
        });
    let slow: &[&[&str]] = &[&["read_timeout", "connect_a", "connect_b", "encoded"]];
    let fast: &[&[&str]] = &[
        &["encoded"],
        &["read_timeout", "connect_a", "connect_b", "prepares"],
    ];
    let o = orders(&[slow, fast, slow, fast]);
    let fixtures = |ids: &[&str]| ids.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let uses = HashMap::from([
        (
            "read_timeout".to_string(),
            fixtures(&["tests::httpbin", "httpbin"]),
        ),
        (
            "encoded".to_string(),
            fixtures(&["tests::httpbin", "httpbin"]),
        ),
        ("connect_a".to_string(), fixtures(&[])),
        ("connect_b".to_string(), fixtures(&[])),
        (
            "prepares".to_string(),
            fixtures(&["tests::httpbin", "httpbin"]),
        ),
    ]);
    let sharing = Sharing::new(uses, &h);

    let found = absorbed_waits(&h, &o, &sharing);
    assert_eq!(found.len(), 1, "{found:?}");
    let w = &found[0];
    assert_eq!(w.culprit, "read_timeout");
    // Half its runs, but every run `encoded_methods` came next.
    assert_eq!((w.runs, w.of_runs), (2, 4));
    assert_eq!(w.absorbed_by, ["encoded"]);

    // This run's lump goes to the same culprit; explain agrees.
    let order: Vec<Vec<String>> = vec![slow[0].iter().map(|s| s.to_string()).collect()];
    let calls = HashMap::from([("encoded", 19.7)]);
    assert_eq!(
        absorbed_in_run(&h, &found, &order, &calls, &sharing),
        [(
            "encoded".to_string(),
            "read_timeout".to_string(),
            f64::from(0.01f32)
        )]
    );
    assert_eq!(
        absorbed_by(&h, &found, &o, &sharing, "encoded"),
        [Absorbed {
            culprit: "read_timeout".into(),
            lump_seconds: 19.64,
            runs: 2,
        }]
    );

    // Without fixture data only the immediate predecessor is blamed, which
    // missed this case: `connect_b` carried a lump in 2 of its 4 runs.
    assert_eq!(absorbed_waits(&h, &o, &Sharing::default()), []);
}

#[test]
fn a_culprit_stays_known_until_its_victim_runs_after_it_without_waiting() {
    let h = history(
        2,
        &[
            ("timeout", &[Some(0.1), Some(0.1)]),
            ("a", &[Some(10.0), Some(0.02)]),
            ("b", &[Some(0.02), Some(0.02)]),
        ],
    );
    let culprits = [AbsorbedWait {
        culprit: "timeout".into(),
        lump_seconds: 9.98,
        runs: 2,
        of_runs: 2,
        absorbed_by: vec!["a".into()],
    }];
    let none = Sharing::default();
    let order = |w: &[&str]| vec![w.iter().map(|s| s.to_string()).collect::<Vec<_>>()];
    let after = |known, w: &[&str], calls: &[(&str, f64)]| {
        let calls: HashMap<&str, f64> = calls.iter().copied().collect();
        next_known(known, &h, &[], &order(w), &calls, &none)
    };
    let timeout = BTreeMap::from([(
        "timeout".to_string(),
        Known {
            lump_seconds: 9.98,
            victims: vec!["a".into()],
        },
    )]);

    // Learned from the culprit list.
    let known = next_known(
        BTreeMap::new(),
        &h,
        &culprits,
        &order(&["a", "timeout"]),
        &HashMap::new(),
        &none,
    );
    assert_eq!(known, timeout);
    // Sent last (nothing after it), and aged out of the journals: still
    // known, or the next run puts it back in front of a test.
    assert_eq!(
        after(known.clone(), &["a", "b", "timeout"], &[("a", 0.02)]),
        timeout
    );
    // Followed by a test it never slowed: no evidence either way.
    assert_eq!(
        after(known.clone(), &["timeout", "b"], &[("b", 0.02)]),
        timeout
    );
    // Its victim right after it, slow again: still known.
    assert_eq!(
        after(known.clone(), &["timeout", "a"], &[("a", 10.0)]),
        timeout
    );
    // Its victim right after it, fast: the wait is gone, so is the culprit.
    assert_eq!(
        after(known, &["timeout", "a"], &[("a", 0.02)]),
        BTreeMap::new()
    );
}
