use super::super::tests::{entry, meta};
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
                let outcome = if (r as usize + t).is_multiple_of(7) {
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
