use super::*;

#[test]
fn shared_cache_guide_names_the_current_history_schema() {
    // An older build can't read a newer history schema and drops or
    // fails to pull it, so every machine sharing a cache upgrades
    // together. 0.11.0's schema 2 shipped with no word of that in the docs;
    // a bump fails here until ci-shared-cache.md says which release.
    let page = crate::doc_pages::pages()
        .into_iter()
        .find(|(p, _)| p == "docs/guides/ci-shared-cache.md")
        .expect("ci-shared-cache.md not found")
        .1;
    assert!(
        page.contains(&format!("(schema {SCHEMA})")),
        "docs/guides/ci-shared-cache.md must name history schema {SCHEMA} \
             in its upgrade-together note"
    );
}

fn meta(epoch: u64) -> RunMeta {
    RunMeta {
        seq: 0,
        id: format!("r{epoch}"),
        epoch,
        commit: Some(format!("c{epoch}")),
        env: "fp".into(),
        fixtures: Vec::new(),
        cost: None,
    }
}

fn entry(outcome: &str) -> Entry {
    Entry {
        run: 0,
        outcome: outcome_code(outcome).unwrap(),
        call: Some(0.5),
        setup: 0.1,
    }
}

#[test]
fn median_setup_is_per_test_over_its_runs() {
    let mut h = History::default();
    for (i, setup) in [0.25f32, 4.0, 0.5].into_iter().enumerate() {
        let e = Entry {
            setup,
            ..entry("passed")
        };
        h.append(meta(i as u64), vec![("a".to_string(), e)], 10);
    }
    // One slow outlier run doesn't move the median.
    assert_eq!(h.median_setup(), HashMap::from([("a".to_string(), 0.5)]));
}

#[test]
fn append_trims_each_test_to_cap_and_drops_orphan_runs() {
    let mut h = History::default();
    for i in 0..5u64 {
        let mut es = vec![("a".to_string(), entry("passed"))];
        // `b` only in the first run: its run must survive while referenced.
        if i == 0 {
            es.push(("b".to_string(), entry("failed")));
        }
        h.append(meta(i), es, 3);
    }
    let a = h.series("a");
    assert_eq!(a.len(), 3);
    assert_eq!(
        a.iter().map(|(r, _)| r.epoch).collect::<Vec<_>>(),
        vec![2, 3, 4]
    );
    // Run 0 still held by `b`; run 1 referenced by nobody -> gone.
    let epochs: Vec<u64> = h.runs.iter().map(|r| r.epoch).collect();
    assert_eq!(epochs, vec![0, 2, 3, 4]);
    assert_eq!(h.series("b")[0].1.outcome_name(), "failed");
}

/// One run per row: (test, outcome) pairs.
fn history_of(runs: &[&[(&str, &str)]]) -> History {
    let mut h = History::default();
    for (i, run) in runs.iter().enumerate() {
        let es = run
            .iter()
            .map(|(id, o)| (id.to_string(), entry(o)))
            .collect();
        h.append(meta(i as u64), es, 50);
    }
    h
}

#[test]
fn cofail_links_tests_that_fail_together() {
    let h = history_of(&[
        &[("a", "failed"), ("b", "failed"), ("c", "passed")],
        &[("a", "errors"), ("b", "failed"), ("c", "failed")],
        // b passed while a failed: P(b|a) = 2/3, P(a|b) = 1.
        &[("a", "failed"), ("b", "passed"), ("c", "passed")],
        // b and c absent (deselected): not counted against them.
        &[("a", "failed")],
    ]);
    let cf = h.cofail();
    assert_eq!(cf["a"], vec![("b".to_string(), 2.0 / 3.0)]);
    assert_eq!(cf["b"], vec![("a".to_string(), 1.0)]);
    // a and c shared only one failing run.
    assert!(!cf.contains_key("c"));
}

#[test]
fn cofail_ignores_flakes_crashes_and_mass_failures() {
    let mass: Vec<(String, &str)> = (0..11).map(|i| (format!("m{i}"), "failed")).collect();
    let mass: Vec<(&str, &str)> = mass.iter().map(|(id, o)| (id.as_str(), *o)).collect();
    let mut with_ab = mass.clone();
    with_ab.extend([("a", "failed"), ("b", "failed")]);
    let h = history_of(&[
        &[("a", "failed"), ("b", "flaky")],
        &[("a", "failed"), ("b", "crashed")],
        // 13 of 13 failed: a mass failure, so a/b's second shared run
        // (and every m-pair) is left out.
        &with_ab,
        &mass,
        &[("a", "failed"), ("b", "failed")],
    ]);
    assert!(h.cofail().is_empty(), "{:?}", h.cofail());
    // Past the absolute cap, even a small share of a big run is mass.
    let big: Vec<String> = (0..101).map(|i| format!("m{i}")).collect();
    let pad: Vec<String> = (0..10_000).map(|i| format!("ok{i}")).collect();
    let run: Vec<(&str, &str)> = big
        .iter()
        .map(|id| (id.as_str(), "failed"))
        .chain(pad.iter().map(|id| (id.as_str(), "passed")))
        .collect();
    let h = history_of(&[&run, &run]);
    assert!(h.cofail().is_empty(), "{:?}", h.cofail());
}

#[test]
fn cofail_keeps_the_best_partners() {
    // a fails with 40 tests in two runs; z fails with a only once more.
    let ids: Vec<String> = (0..40).map(|i| format!("p{i:02}")).collect();
    let mut run: Vec<(&str, &str)> = ids.iter().map(|id| (id.as_str(), "failed")).collect();
    run.push(("a", "failed"));
    // Pad with passes so 41 failures stay under 5% of the run.
    let pad: Vec<String> = (0..1000).map(|i| format!("ok{i}")).collect();
    run.extend(pad.iter().map(|id| (id.as_str(), "passed")));
    let mut h = history_of(&[&run, &run]);
    assert_eq!(h.cofail()["a"].len(), COFAIL_MAX_PARTNERS);
    // A partner with a better score ranks first: a fails a third time,
    // with p39 only (the rest pass).
    let mut third: Vec<(&str, &str)> = ids
        .iter()
        .map(|id| (id.as_str(), if id == "p39" { "failed" } else { "passed" }))
        .collect();
    third.push(("a", "failed"));
    h = history_of(&[&run, &run, &third]);
    let best = &h.cofail()["a"][0];
    assert_eq!(best.0, "p39");
}

#[test]
fn seq_stays_monotonic_after_gc() {
    let mut h = History::default();
    h.append(meta(1), vec![("a".into(), entry("passed"))], 1);
    h.append(meta(2), vec![("a".into(), entry("passed"))], 1);
    assert_eq!(h.runs.len(), 1);
    assert_eq!(h.runs[0].seq, 1);
    h.append(meta(3), vec![("a".into(), entry("failed"))], 1);
    assert_eq!(h.runs[0].seq, 2);
    assert_eq!(h.series("a")[0].0.epoch, 3);
}

#[test]
fn seq_past_u32_does_not_collide_with_live_run() {
    let mut h = History::default();
    h.append(meta(1), vec![("b".into(), entry("passed"))], 50);
    h.runs.push(RunMeta {
        seq: u64::from(u32::MAX),
        ..meta(2)
    });
    h.tests.entry("a".into()).or_default().push_back(Entry {
        run: u64::from(u32::MAX),
        ..entry("passed")
    });
    h.append(meta(3), vec![("a".into(), entry("failed"))], 50);
    // A wrapped seq would be 0, already owned by `b`'s run (epoch 1).
    assert_eq!(h.series("a").last().unwrap().0.epoch, 3);
    assert_eq!(h.series("b")[0].0.epoch, 1);
}

/// The file holds tests x runs entries and is rewritten every run, so an
/// entry must stay small (a 10k-test suite at 50 runs is 500k entries).
#[test]
fn entries_encode_compactly() {
    let mut h = History::default();
    let tests: Vec<String> = (0..100).map(|i| format!("t{i}")).collect();
    for r in 0..50u64 {
        let es = tests.iter().map(|t| (t.clone(), entry("passed"))).collect();
        h.append(meta(r), es, 50);
    }
    let bytes = rmp_serde::to_vec(&h).unwrap().len();
    let per_entry = bytes / (100 * 50);
    assert!(per_entry <= 14, "{per_entry} bytes/entry");
}

#[test]
fn age_drops_old_runs_and_empty_tests() {
    let mut h = History::default();
    h.append(meta(100), vec![("old".into(), entry("passed"))], 50);
    h.append(
        meta(1000),
        vec![
            ("old".into(), entry("passed")),
            ("new".into(), entry("passed")),
        ],
        50,
    );
    h.append(meta(10), vec![("gone".into(), entry("passed"))], 50);
    // Exactly max_age old is still in the window.
    h.append(meta(500), vec![("edge".into(), entry("passed"))], 50);
    h.age(1000, 500);
    assert_eq!(h.series("old").len(), 1);
    assert_eq!(h.series("new").len(), 1);
    assert_eq!(h.series("edge").len(), 1);
    assert!(!h.tests.contains_key("gone"));
    assert_eq!(h.runs.len(), 2);
    // 0 disables aging.
    let mut h2 = History::default();
    h2.append(meta(1), vec![("a".into(), entry("passed"))], 50);
    h2.age(u64::MAX, 0);
    assert_eq!(h2.runs.len(), 1);
}

#[test]
fn entry_for_skips_unreal_outcomes_and_tags_flaky_crashed() {
    let base = || TestEntry {
        call: Some("passed".into()),
        duration: Some(0.25),
        setup_seconds: 0.5,
        ..Default::default()
    };
    assert!(entry_for(&TestEntry {
        interrupted: true,
        ..base()
    })
    .is_none());
    assert!(entry_for(&TestEntry {
        cached: true,
        ..base()
    })
    .is_none());
    let e = entry_for(&base()).unwrap();
    assert_eq!(e.outcome_name(), "passed");
    assert_eq!(e.call, Some(0.25));
    assert_eq!(e.setup, 0.5);
    let f = entry_for(&TestEntry {
        flaky: true,
        ..base()
    })
    .unwrap();
    assert_eq!(f.outcome_name(), "flaky");
    // A --durations-regress flagged run keeps its time out.
    let r = entry_for(&TestEntry {
        duration_regressed: Some(crate::reporting::report::DurationRegression {
            baseline: 0.1,
            new: 1.0,
        }),
        ..base()
    })
    .unwrap();
    assert_eq!((r.outcome_name(), r.call), ("passed", None));
    let c = entry_for(&TestEntry {
        crashed: true,
        call: Some("failed".into()),
        ..base()
    })
    .unwrap();
    assert_eq!(c.outcome_name(), "crashed");
}

#[test]
fn load_roundtrips_and_tolerates_garbage() {
    let dir = std::env::temp_dir().join(format!("rstest-history-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(FILE);
    assert_eq!(load_from(&path), History::default());
    std::fs::write(&path, b"not msgpack").unwrap();
    assert_eq!(load_from(&path), History::default());

    let mut h = History::default();
    let now = crate::time::now_epoch_secs();
    h.append(meta(now), vec![("a".into(), entry("passed"))], 50);
    std::fs::write(&path, rmp_serde::to_vec(&h).unwrap()).unwrap();
    assert_eq!(load_from(&path), h);

    // A future schema reads as empty, not as garbage data.
    h.schema = SCHEMA + 1;
    std::fs::write(&path, rmp_serde::to_vec(&h).unwrap()).unwrap();
    assert_eq!(load_from(&path), History::default());
    let _ = std::fs::remove_dir_all(&dir);
}

/// What schema 1 wrote: one msgpack value per entry field.
fn v1_bytes(h: &History, named: bool) -> Vec<u8> {
    #[derive(Serialize)]
    struct V1Out<'a> {
        schema: u32,
        runs: &'a [RunMeta],
        tests: &'a HashMap<String, VecDeque<Entry>>,
    }
    let v1 = V1Out {
        schema: 1,
        runs: &h.runs,
        tests: &h.tests,
    };
    if named {
        rmp_serde::to_vec_named(&v1).unwrap()
    } else {
        rmp_serde::to_vec(&v1).unwrap()
    }
}

fn sample(tests: usize, runs: u64) -> History {
    let now = crate::time::now_epoch_secs();
    let mut h = History::default();
    for r in 0..runs {
        let entries = (0..tests)
            .map(|t| {
                let outcome = if (r as usize + t) % 7 == 0 {
                    "failed"
                } else {
                    "passed"
                };
                let call = (t % 5 != 0).then_some(0.01 * t as f32);
                let e = Entry {
                    call,
                    setup: 0.002,
                    ..entry(outcome)
                };
                (format!("tests/test_m{}.py::test_{t}", t % 9), e)
            })
            .collect();
        h.append(meta(now - runs + r), entries, 50);
    }
    h
}

#[test]
fn schema_1_history_converts_on_read() {
    let h = sample(30, 4);
    for named in [false, true] {
        let got = from_msgpack(&v1_bytes(&h, named)).unwrap().unwrap();
        assert_eq!(got, h, "named={named}");
        assert_eq!(got.schema, SCHEMA);
    }
}

#[test]
fn schema_2_history_reads_as_runs_without_fixture_times() {
    // Schema 2 is today's layout minus `RunMeta::fixtures`.
    #[derive(Serialize)]
    struct RunMetaV2<'a> {
        seq: u64,
        id: &'a str,
        epoch: u64,
        commit: Option<&'a str>,
        env: &'a str,
    }
    #[derive(Serialize)]
    struct PackedV2<'a> {
        schema: u32,
        runs: Vec<RunMetaV2<'a>>,
        ids: Vec<String>,
        lens: Blob,
        run: Blob,
        outcome: Blob,
        call: Blob,
        setup: Blob,
    }
    let h = sample(5, 3);
    let p: Packed = rmp_serde::from_slice(&rmp_serde::to_vec(&h).unwrap()).unwrap();
    let v2 = PackedV2 {
        schema: 2,
        runs: h
            .runs
            .iter()
            .map(|r| RunMetaV2 {
                seq: r.seq,
                id: &r.id,
                epoch: r.epoch,
                commit: r.commit.as_deref(),
                env: &r.env,
            })
            .collect(),
        ids: p.ids,
        lens: p.lens,
        run: p.run,
        outcome: p.outcome,
        call: p.call,
        setup: p.setup,
    };
    let got = from_msgpack(&rmp_serde::to_vec(&v2).unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(got.schema, SCHEMA);
    assert_eq!(got.runs, h.runs, "same runs, no fixture times");
    assert_eq!(got.tests, h.tests);
}

#[test]
fn fixture_times_round_trip_and_merge_with_their_run() {
    let mut h = sample(4, 2);
    h.runs[1].fixtures.push(FixtureTiming {
        id: "tests::db".into(),
        scope: "session".into(),
        count: 3,
        setup: 1.5,
        teardown: 0.25,
    });
    let back = from_msgpack(&rmp_serde::to_vec(&h).unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(back, h);
    let merged = History::merged(h.clone().into_slices(), 50);
    let series = merged.fixture_series();
    let s = &series[&("tests::db", "session")];
    assert_eq!(s.len(), 1);
    assert_eq!(s[0].1.count, 3);
    assert!((s[0].1.per_setup() - 0.5833).abs() < 1e-3);
}

#[test]
fn fixture_names_are_stored_once_however_many_runs() {
    let mut h = sample(20, 2);
    for r in &mut h.runs {
        r.fixtures.push(FixtureTiming {
            id: "tests/integration::warehouse_connection".into(),
            scope: "session".into(),
            count: 1,
            setup: 0.5,
            teardown: 0.1,
        });
    }
    for raw in [
        rmp_serde::to_vec(&h).unwrap(),
        rmp_serde::to_vec_named(&h).unwrap(),
    ] {
        let needle = b"warehouse_connection";
        let copies = raw.windows(needle.len()).filter(|w| w == needle).count();
        assert_eq!(copies, 1);
        assert_eq!(from_msgpack(&raw).unwrap().unwrap(), h);
    }
}

#[test]
fn fixture_index_past_its_names_reads_as_corrupt() {
    let mut h = sample(2, 1);
    h.runs[0].fixtures.push(FixtureTiming {
        id: "db".into(),
        scope: "session".into(),
        count: 1,
        setup: 0.5,
        teardown: 0.0,
    });
    let mut p: Packed = rmp_serde::from_slice(&rmp_serde::to_vec(&h).unwrap()).unwrap();
    p.fixtures[0][0].0 = 9;
    assert!(from_msgpack(&rmp_serde::to_vec(&p).unwrap()).is_err());
}

#[test]
fn columns_that_disagree_read_as_corrupt() {
    let h = sample(3, 2);
    let mut p: Packed = rmp_serde::from_slice(&rmp_serde::to_vec(&h).unwrap()).unwrap();
    p.outcome.0.pop();
    assert!(from_msgpack(&rmp_serde::to_vec(&p).unwrap()).is_err());
    let mut p: Packed = rmp_serde::from_slice(&rmp_serde::to_vec(&h).unwrap()).unwrap();
    p.run.0[..4].copy_from_slice(&99u32.to_le_bytes());
    assert!(from_msgpack(&rmp_serde::to_vec(&p).unwrap()).is_err());
}

#[test]
fn schema_is_read_from_either_encoding_and_any_layout() {
    let mut h = sample(3, 2);
    h.schema = SCHEMA + 1;
    let newer = rmp_serde::to_vec(&h).unwrap();
    assert!(from_newer_build(&newer));
    assert_eq!(from_msgpack(&newer).unwrap(), None);
    assert!(from_newer_build(&rmp_serde::to_vec_named(&h).unwrap()));
    h.schema = SCHEMA;
    assert!(!from_newer_build(&rmp_serde::to_vec(&h).unwrap()));
    assert_eq!(msgpack_schema(&v1_bytes(&h, false)), Some(1));
    assert_eq!(msgpack_schema(&v1_bytes(&h, true)), Some(1));
}

#[test]
fn flippers_catch_intermittent_not_steadily_broken() {
    let mut h = History::default();
    let series = |s: &str| {
        s.chars()
            .map(|c| match c {
                'p' => "passed",
                'f' => "failed",
                '~' => "flaky",
                'q' => "quarantined",
                _ => "skipped",
            })
            .collect::<Vec<_>>()
    };
    let tests = [
        ("broke", "ppppffff"),    // 1 flip: a real regression
        ("flap", "pfpfpf"),       // 3 flips
        ("rescued", "p~p~p~"),    // 3 reruns rescued it
        ("skips", "pfsfpsf"),     // skip between fails is stepped over: 2
        ("quar", "pqpqpq"),       // quarantined failures still count
        ("born_red", "ffffffff"), // never passed: 0
    ];
    for i in 0..8 {
        let es = tests
            .iter()
            .filter_map(|(id, s)| series(s).get(i).map(|o| (id.to_string(), entry(o))))
            .collect();
        // One commit throughout: every run tests the same code.
        let m = RunMeta {
            commit: Some("c".into()),
            ..meta(i as u64)
        };
        h.append(m, es, 50);
    }
    assert_eq!(h.flippers(3), ["flap", "quar", "rescued"]);
    assert_eq!(h.flippers(2), ["flap", "quar", "rescued", "skips"]);
    // `broke` flipped once but is failing now: released even at 1.
    assert_eq!(h.flippers(1), ["flap", "quar", "rescued", "skips"]);
}

#[test]
fn flipper_that_broke_for_real_is_released() {
    let mut h = History::default();
    // Flapped 3 times, then 3 straight fails (skips stepped over).
    for (i, o) in "pfpfpffsff".chars().enumerate() {
        let o = if o == 'p' {
            "passed"
        } else if o == 's' {
            "skipped"
        } else {
            "failed"
        };
        let m = RunMeta {
            commit: Some("c".into()),
            ..meta(i as u64)
        };
        h.append(m, vec![("t".into(), entry(o))], 50);
    }
    assert!(h.flippers(3).is_empty());
    // Passing again: flapping, caught again.
    let m = RunMeta {
        commit: Some("c".into()),
        ..meta(10)
    };
    h.append(m, vec![("t".into(), entry("passed"))], 50);
    assert_eq!(h.flippers(3), ["t"]);
}

#[test]
fn flips_need_the_same_env() {
    let mut h = History::default();
    // tox/CI matrix on one commit: passes on py311, always fails on py312.
    for i in 0..8u64 {
        let (env, o) = if i % 2 == 0 {
            ("py311", "passed")
        } else {
            ("py312", "failed")
        };
        let m = RunMeta {
            commit: Some("c".into()),
            env: env.into(),
            ..meta(i)
        };
        h.append(m, vec![("t".into(), entry(o))], 50);
    }
    assert!(h.flippers(1).is_empty());
}

#[test]
fn flips_need_the_same_clean_commit() {
    let mut h = History::default();
    // (commit, flap outcome, rescued outcome) per run.
    let runs = [
        (Some("a"), "passed", "flaky"),
        (Some("b"), "failed", "flaky"), // fail on a new commit: an edit
        (Some("b"), "passed", "flaky"),
        (Some("b-dirty"), "failed", "passed"), // uncommitted edits
        (Some("b-dirty"), "passed", "passed"),
        (Some("b-dirty"), "failed", "passed"), // dirty on both sides
        (None, "passed", "passed"),
        (None, "failed", "passed"), // no git: no commit to compare
    ];
    for (i, (commit, flap, rescued)) in runs.into_iter().enumerate() {
        let m = RunMeta {
            commit: commit.map(str::to_string),
            ..meta(i as u64)
        };
        let es = vec![
            ("flap".to_string(), entry(flap)),
            ("rescued".to_string(), entry(rescued)),
        ];
        h.append(m, es, 50);
    }
    // Reruns rescuing a run is flakiness on any commit; pass->fail isn't.
    assert_eq!(h.flippers(1), ["rescued"]);
    assert_eq!(h.flippers(3), ["rescued"]);
}

fn report(nodeid: &str, outcome: &str) -> crate::proto::Report {
    crate::proto::Report {
        start: None,
        stop: None,
        nodeid: nodeid.into(),
        when: "call".into(),
        outcome: outcome.into(),
        duration: 0.5,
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
        cause: None,
    }
}

fn run_of(tests: &[(&str, &str)]) -> Run {
    let mut run = Run::default();
    for (nodeid, outcome) in tests {
        run.record(None, report(nodeid, outcome));
    }
    run
}

fn one_test_slice(epoch: u64) -> RunSlice {
    RunSlice {
        run: meta(epoch),
        tests: HashMap::from([("t".to_string(), entry("passed"))]),
    }
}

fn fresh_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("rstest-history-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn run_history_record_keeps_a_run_written_since_it_was_read() {
    // Another session records between this run's read and its record:
    // the stale copy must not overwrite that run.
    let dir = fresh_dir("concurrent");
    let now = crate::time::now_epoch_secs();
    let mut mine = RunHistory::default();
    assert!(mine.get_in(&dir).is_empty());
    RunHistory::default().record_in(&dir, one_test_slice(now - 1), 50);
    mine.record_in(&dir, one_test_slice(now), 50);
    let h = load_from(&dir.join(FILE));
    assert_eq!(h.runs.len(), 2, "{:?}", h.runs);
    assert_eq!(h.tests["t"].len(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn run_history_record_reuses_an_unchanged_read() {
    // Unchanged since the read (same length and mtime): record appends to
    // the copy it holds, without decoding the file again. Shown by
    // swapping the bytes for garbage of the same size and restoring the
    // mtime: a re-read would see an empty (corrupt) history.
    let dir = fresh_dir("reuse");
    let now = crate::time::now_epoch_secs();
    RunHistory::default().record_in(&dir, one_test_slice(now - 1), 50);
    let path = dir.join(FILE);
    let mut mine = RunHistory::default();
    assert_eq!(mine.get_in(&dir).runs.len(), 1);
    let (len, mtime) = stamp(&path).unwrap();
    std::fs::write(&path, vec![0xc1; len as usize]).unwrap(); // 0xc1: never valid msgpack
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    mine.record_in(&dir, one_test_slice(now), 50);
    assert_eq!(load_from(&path).runs.len(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn record_appends_each_run_under_the_cap() {
    let dir = std::env::temp_dir().join(format!("rstest-history-rec-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let now = crate::time::now_epoch_secs();
    // A run with no real results writes nothing.
    assert!(super::slice(
        &Run::default(),
        crate::run::new_run_uid(),
        now,
        Some("c1"),
        "fp",
        1,
        0.0,
    )
    .is_none());

    let rec = |run: &Run, at: u64, commit: Option<&str>| {
        RunHistory::default().record_in(
            &dir,
            super::slice(run, crate::run::new_run_uid(), at, commit, "fp", 1, 1.0).unwrap(),
            2,
        );
    };
    rec(&run_of(&[("a", "passed")]), now, Some("c1"));
    rec(&run_of(&[("a", "failed"), ("b", "passed")]), now + 1, None);
    rec(&run_of(&[("a", "passed")]), now + 2, Some("c3"));
    let h = load_from(&dir.join(FILE));
    let a = h.series("a");
    let got: Vec<_> = a
        .iter()
        .map(|(r, e)| (r.epoch, r.commit.as_deref(), e.outcome_name()))
        .collect();
    assert_eq!(
        got,
        [(now + 1, None, "failed"), (now + 2, Some("c3"), "passed")]
    );
    assert_eq!(a[1].1.call, Some(0.5));
    assert_eq!(h.series("b").len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// CI shards (and monorepo projects, and runs under an exported
/// `RSTEST_RUN_UID`) share one run uid; each one's slice must still
/// survive the dedupe in `merged`, or all but one lose their history.
#[test]
fn slices_of_runs_sharing_a_run_uid_all_survive_merge() {
    let now = crate::time::now_epoch_secs();
    let shard1 = super::slice(
        &run_of(&[("a", "passed")]),
        crate::run::new_run_uid(),
        now,
        Some("c1"),
        "fp",
        1,
        1.0,
    )
    .unwrap();
    let shard2 = super::slice(
        &run_of(&[("b", "failed")]),
        crate::run::new_run_uid(),
        now,
        Some("c1"),
        "fp",
        1,
        1.0,
    )
    .unwrap();
    assert_ne!(shard1.run.id, shard2.run.id);
    let h = History::merged([shard1, shard2], 50);
    assert_eq!(h.runs.len(), 2);
    assert_eq!(outcomes(&h, "a"), ["passed"]);
    assert_eq!(outcomes(&h, "b"), ["failed"]);
}

fn slice(id: &str, epoch: u64, tests: &[(&str, &str)]) -> RunSlice {
    RunSlice {
        run: RunMeta {
            id: id.into(),
            ..meta(epoch)
        },
        tests: tests
            .iter()
            .map(|(t, o)| (t.to_string(), entry(o)))
            .collect(),
    }
}

fn outcomes(h: &History, id: &str) -> Vec<String> {
    h.series(id)
        .iter()
        .map(|(_, e)| e.outcome_name().to_string())
        .collect()
}

#[test]
fn merged_dedupes_runs_by_id_and_replays_oldest_first() {
    // Two machines' views: `b` is in both; `c` arrives out of epoch order.
    let mine = [
        slice("a", 1, &[("t", "passed")]),
        slice("b", 2, &[("t", "failed")]),
    ];
    let theirs = [
        slice("c", 3, &[("t", "passed"), ("u", "passed")]),
        // Same run id: the first copy (mine) wins, never counted twice.
        slice("b", 2, &[("t", "passed")]),
    ];
    let h = History::merged(mine.into_iter().chain(theirs), 50);
    assert_eq!(outcomes(&h, "t"), ["passed", "failed", "passed"]);
    assert_eq!(outcomes(&h, "u"), ["passed"]);
    let ids: Vec<&str> = h.runs.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, ["a", "b", "c"]);

    // Same-epoch runs order by id, whatever order they arrive in.
    let x = History::merged(
        [
            slice("z", 5, &[("t", "failed")]),
            slice("y", 5, &[("t", "passed")]),
        ],
        50,
    );
    assert_eq!(outcomes(&x, "t"), ["passed", "failed"]);

    // The cap keeps each test's newest runs.
    let capped = History::merged(
        (0..5).map(|i| slice(&format!("r{i}"), i, &[("t", "passed")])),
        2,
    );
    let kept: Vec<u64> = capped.series("t").iter().map(|(r, _)| r.epoch).collect();
    assert_eq!(kept, [3, 4]);
}

#[test]
fn into_slices_round_trips_through_merged() {
    let mut h = History::default();
    h.append(
        meta(1),
        vec![("a".into(), entry("passed")), ("b".into(), entry("failed"))],
        50,
    );
    h.append(meta(2), vec![("a".into(), entry("flaky"))], 50);
    let back = History::merged(h.clone().into_slices(), 50);
    assert_eq!(back, h);
}

#[test]
fn overlay_in_keeps_local_runs_and_adds_pulled_ones() {
    let dir = std::env::temp_dir().join(format!("rstest-history-overlay-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(FILE);
    let now = crate::time::now_epoch_secs();
    let local = History::merged([slice("mine", now - 10, &[("t", "failed")])], 50);
    save_to(&path, &local);
    // The pull carries this machine's own pushed run plus a CI run.
    let pulled = History::merged(
        [
            slice("mine", now - 10, &[("t", "failed")]),
            slice("ci", now - 5, &[("t", "passed")]),
        ],
        50,
    );
    overlay_in(&path, pulled);
    let h = load_from(&path);
    assert_eq!(outcomes(&h, "t"), ["failed", "passed"]);
    // Empty pull: file untouched.
    overlay_in(&path, History::default());
    assert_eq!(load_from(&path), h);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn parse_cap_defaults_and_floors() {
    assert_eq!(parse_cap(None), 50);
    assert_eq!(parse_cap(Some("junk".into())), 50);
    assert_eq!(parse_cap(Some("7".into())), 7);
    assert_eq!(parse_cap(Some("0".into())), 1);
}

fn cost() -> RunCost {
    RunCost {
        wall: 12.5,
        workers: 2,
        cores: 8,
        busy: vec![10.0, 4.5],
        cpu: Some(9.0),
    }
}

fn fixture(id: &str) -> FixtureTiming {
    FixtureTiming {
        id: id.into(),
        scope: "session".into(),
        count: 1,
        setup: 0.5,
        teardown: 0.25,
    }
}

#[test]
fn run_cost_round_trips_through_the_history_file() {
    let mut h = sample(6, 3);
    // Next to fixture times, which the file stores apart from the run.
    h.runs[1].fixtures = vec![fixture("t::db")];
    h.runs[1].cost = Some(cost());
    for bytes in [rmp_serde::to_vec(&h), rmp_serde::to_vec_named(&h)] {
        let got = from_msgpack(&bytes.unwrap()).unwrap().unwrap();
        assert_eq!(got, h);
    }
}

#[test]
fn schema_3_history_reads_as_runs_without_cost_and_rewrites_as_4() {
    // Schema 3 is today's layout minus `RunMeta::cost`.
    #[derive(Serialize)]
    struct RunMetaV3<'a> {
        seq: u64,
        id: &'a str,
        epoch: u64,
        commit: Option<&'a str>,
        env: &'a str,
    }
    #[derive(Serialize)]
    struct PackedV3<'a> {
        schema: u32,
        runs: Vec<RunMetaV3<'a>>,
        ids: Vec<String>,
        lens: Blob,
        run: Blob,
        outcome: Blob,
        call: Blob,
        setup: Blob,
        fixture_names: Vec<String>,
        fixtures: Vec<Vec<PackedFixture>>,
    }
    let mut h = sample(5, 3);
    h.runs[0].fixtures = vec![fixture("t::db")];
    let p: Packed = rmp_serde::from_slice(&rmp_serde::to_vec(&h).unwrap()).unwrap();
    let v3 = PackedV3 {
        schema: 3,
        runs: h
            .runs
            .iter()
            .map(|r| RunMetaV3 {
                seq: r.seq,
                id: &r.id,
                epoch: r.epoch,
                commit: r.commit.as_deref(),
                env: &r.env,
            })
            .collect(),
        ids: p.ids,
        lens: p.lens,
        run: p.run,
        outcome: p.outcome,
        call: p.call,
        setup: p.setup,
        fixture_names: p.fixture_names,
        fixtures: p.fixtures,
    };
    let got = from_msgpack(&rmp_serde::to_vec(&v3).unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(got.runs, h.runs, "same runs and fixture times, no cost");
    assert_eq!(got.tests, h.tests);
    let rewritten = rmp_serde::to_vec(&got).unwrap();
    assert_eq!(msgpack_schema(&rewritten), Some(4));
}

#[test]
fn slice_records_the_run_cost_per_worker() {
    let mut run = Run::default();
    let measured = crate::proto::Report {
        cpu: Some(0.25),
        ..report("a", "passed")
    };
    run.record(Some(1), measured);
    run.record(Some(1), report("b", "passed"));
    run.record(Some(3), report("c", "failed"));
    let s = super::slice(&run, "r".into(), 1, None, "fp", 4, 2.5).unwrap();
    let cores = std::thread::available_parallelism().map_or(1, usize::from) as u16;
    assert_eq!(
        s.run.cost,
        Some(RunCost {
            wall: 2.5,
            workers: 4,
            cores,
            // gw0 and gw2 ran nothing: still in the pool, busy 0.
            busy: vec![0.0, 1.0, 0.0, 0.5],
            cpu: Some(0.25),
        })
    );
    // In-process (-n 0): one worker; no test measured CPU, so none, not 0.
    let s = super::slice(
        &run_of(&[("a", "passed")]),
        "r".into(),
        1,
        None,
        "fp",
        0,
        1.0,
    )
    .unwrap();
    let c = s.run.cost.unwrap();
    assert_eq!((c.workers, c.busy, c.cpu), (1, vec![0.5], None));
}

#[test]
fn segment_without_run_cost_still_reads() {
    // A segment pushed before schema 4 has no `cost` key.
    let mut v = serde_json::to_value(one_test_slice(5)).unwrap();
    assert!(v["run"].as_object_mut().unwrap().remove("cost").is_some());
    let got: RunSlice = serde_json::from_value(v).unwrap();
    assert_eq!(got, one_test_slice(5));
}
