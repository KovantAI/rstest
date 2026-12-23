use super::*;

fn shard(k: usize, n: usize, hash: &str, size: u64, ran: &[&str]) -> Shard {
    Shard {
        label: format!("shard.{k}.json"),
        meta: ShardDoc {
            k,
            n,
            collection_hash: hash.into(),
            collection_size: size,
            budget_skipped: Vec::new(),
        },
        ran: ran.iter().map(|s| s.to_string()).collect(),
    }
}

#[test]
fn parse_report_reads_shard_stamp_and_ran_ids() {
    let body = br#"{
            "meta": {"runner":"rstest","schema":5,
                     "shard":{"k":1,"n":2,"collection_hash":"abc","collection_size":3}},
            "tests": {"t/a.py::x": {"call":"passed"}, "t/a.py::y": {"setup":"skipped"}}
        }"#;
    let s = parse_report("shard.1.json".into(), body).unwrap();
    assert_eq!((s.meta.k, s.meta.n, s.meta.collection_size), (1, 2, 3));
    assert_eq!(s.meta.collection_hash, "abc");
    assert_eq!(
        s.ran,
        ["t/a.py::x", "t/a.py::y"]
            .iter()
            .map(|s| s.to_string())
            .collect()
    );
}

#[test]
fn parse_report_counts_budget_skipped_tests_in_the_bucket() {
    let body = br#"{
            "meta": {"shard":{"k":1,"n":2,"collection_hash":"h","collection_size":4,
                              "budget_skipped":["b"]}},
            "tests": {"a": {"call":"passed"}}
        }"#;
    let s1 = parse_report("shard.1.json".into(), body).unwrap();
    assert_eq!(s1.ran, ["a", "b"].iter().map(|s| s.to_string()).collect());
    // Covered, not dropped: the other shard ran the other half.
    let s2 = shard(2, 2, "h", 4, &["c", "d"]);
    assert!(verify(&[s1, s2]).is_empty());
    // A skipped test is still in exactly one bucket: overlap is caught.
    let body = br#"{"meta":{"shard":{"k":1,"n":2,"collection_hash":"h",
            "collection_size":4,"budget_skipped":["c"]}},"tests":{"a":{},"b":{}}}"#;
    let s1 = parse_report("shard.1.json".into(), body).unwrap();
    let errs = verify(&[s1, shard(2, 2, "h", 4, &["c", "d"])]);
    assert!(
        errs.iter().any(|e| e.contains("more than one shard")),
        "{errs:?}"
    );
}

#[test]
fn run_reports_what_the_budget_left_out() {
    let body = br#"{"meta":{"shard":{"k":1,"n":2,"collection_hash":"h",
            "collection_size":2,"budget_skipped":["b"]}},"tests":{}}"#;
    let dir = std::env::temp_dir().join(format!("rstest-sv-budget-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (p1, p2) = (dir.join("1.json"), dir.join("2.json"));
    std::fs::write(&p1, body).unwrap();
    std::fs::write(
        &p2,
        br#"{"meta":{"shard":{"k":2,"n":2,"collection_hash":"h","collection_size":2}},
                "tests":{"a":{}}}"#,
    )
    .unwrap();
    let (mut sink, out) = Sink::captured();
    assert_eq!(run_shard_verify(&mut sink, &[p1, p2]).unwrap(), 0);
    assert!(out
        .out()
        .contains("cover all 2 collected tests (no drops, no overlap); 1 left out by --budget"));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn parse_report_rejects_a_report_without_shard_meta() {
    // A plain (non-shard) run, or a lazy shard run: no meta.shard stamp.
    let body = br#"{"meta":{"runner":"rstest","schema":5},"tests":{}}"#;
    let err = parse_report("plain.json".into(), body)
        .unwrap_err()
        .to_string();
    assert!(err.contains("no shard metadata"), "{err}");
}

#[test]
fn parse_report_rejects_malformed_json() {
    let err = parse_report("junk.json".into(), b"not json")
        .unwrap_err()
        .to_string();
    assert!(err.contains("parsing junk.json"), "{err}");
}

#[test]
fn parse_report_refuses_a_newer_schema() {
    // A newer rstest's shard stamp may not mean what this one assumes.
    let body = br#"{"meta": {"runner":"rstest","schema":999,
        "shard":{"k":1,"n":1,"collection_hash":"h","collection_size":1}},
        "tests": {"t.py::a": {"call":"passed"}}}"#;
    let err = format!("{:#}", parse_report("new.json".into(), body).unwrap_err());
    assert!(err.contains("schema 999 is newer"), "{err}");
}

#[test]
fn complete_coverage_passes() {
    let s = vec![
        shard(1, 2, "h", 4, &["a", "b"]),
        shard(2, 2, "h", 4, &["c", "d"]),
    ];
    assert!(verify(&s).is_empty());
}

#[test]
fn a_dropped_test_is_caught() {
    // 4 collected, but only 3 ran across the shards: one was dropped.
    let s = vec![
        shard(1, 2, "h", 4, &["a", "b"]),
        shard(2, 2, "h", 4, &["c"]),
    ];
    let errs = verify(&s);
    assert!(errs.iter().any(|e| e.contains("dropped")), "{errs:?}");
}

#[test]
fn an_overlapping_test_is_caught() {
    let s = vec![
        shard(1, 2, "h", 3, &["a", "b"]),
        shard(2, 2, "h", 3, &["b", "c"]),
    ];
    let errs = verify(&s);
    assert!(
        errs.iter().any(|e| e.contains("more than one shard")),
        "{errs:?}"
    );
}

#[test]
fn divergent_collection_is_caught_first() {
    // Same test count, but different collection_hash: shards partitioned
    // different suites/caches. Flagged, and coverage counts suppressed.
    let s = vec![
        shard(1, 2, "h1", 4, &["a", "b"]),
        shard(2, 2, "h2", 4, &["c", "d"]),
    ];
    let errs = verify(&s);
    assert!(
        errs.iter()
            .any(|e| e.contains("disagrees on the collection")),
        "{errs:?}"
    );
    assert!(
        !errs.iter().any(|e| e.contains("dropped")),
        "counts suppressed: {errs:?}"
    );
}

#[test]
fn a_missing_shard_is_caught() {
    let s = vec![shard(1, 2, "h", 4, &["a", "b"])];
    let errs = verify(&s);
    assert!(
        errs.iter().any(|e| e.contains("missing shard 2/2")),
        "{errs:?}"
    );
}

#[test]
fn a_duplicated_shard_is_caught() {
    let s = vec![
        shard(1, 2, "h", 4, &["a", "b"]),
        shard(1, 2, "h", 4, &["a", "b"]),
    ];
    let errs = verify(&s);
    assert!(
        errs.iter().any(|e| e.contains("supplied 2 times")),
        "{errs:?}"
    );
}

#[test]
fn out_of_range_shards_are_caught() {
    // k=0 and k>n are not valid shard numbers; 1/2 and 2/2 are still
    // missing, since nothing supplied them.
    let s = vec![shard(0, 2, "h", 2, &["a"]), shard(3, 2, "h", 2, &["b"])];
    let mut errs = verify(&s);
    errs.sort();
    assert_eq!(
        errs,
        [
            "missing shard 1/2",
            "missing shard 2/2",
            "shard 0/2 is out of range",
            "shard 3/2 is out of range",
        ]
    );
}

#[test]
fn exact_messages_for_overlap_and_drop() {
    // 4 overlapping ids (only 3 sampled, in sorted order) and one drop.
    let s = vec![
        shard(1, 2, "h", 7, &["a", "b", "c", "d"]),
        shard(2, 2, "h", 7, &["a", "b", "c", "d", "e"]),
    ];
    assert_eq!(
        verify(&s),
        [
            "4 test(s) ran on more than one shard, e.g. a, b, c",
            "shards ran 5 of 7 collected tests; 2 were dropped (ran on no shard)",
        ]
    );
    assert_eq!(sample(std::iter::empty()), "");
}

#[test]
fn each_mismatched_meta_field_flags_divergence() {
    // n, size and hash each independently break agreement.
    for other in [
        shard(2, 3, "h", 4, &["c", "d"]),
        shard(2, 2, "h", 5, &["c", "d"]),
        shard(2, 2, "x", 4, &["c", "d"]),
    ] {
        let errs = verify(&[shard(1, 2, "h", 4, &["a", "b"]), other]);
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(
            errs[0].starts_with("shard.2.json: disagrees on the collection")
                && errs[0].contains("differ from shard.1.json"),
            "{errs:?}"
        );
    }
}

fn write_report(dir: &std::path::Path, k: usize, ids: &[&str]) -> PathBuf {
    let tests: serde_json::Map<String, serde_json::Value> = ids
        .iter()
        .map(|id| (id.to_string(), serde_json::json!({"call": "passed"})))
        .collect();
    let doc = serde_json::json!({
        "meta": {"shard": {"k": k, "n": 2, "collection_hash": "h", "collection_size": 3}},
        "tests": tests,
    });
    let p = dir.join(format!("shard{k}.json"));
    std::fs::write(&p, doc.to_string()).unwrap();
    p
}

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "rstest-shardverify-{tag}-{}-{}",
        std::process::id(),
        crate::time::now_epoch_nanos()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn run_shard_verify_reports_complete_coverage_and_exits_zero() {
    let dir = temp_dir("ok");
    let reports = [
        write_report(&dir, 2, &["c"]),
        write_report(&dir, 1, &["a", "b"]),
    ];
    let (mut sink, cap) = Sink::captured();
    let code = run_shard_verify(&mut sink, &reports).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(code, 0);
    assert_eq!(
        cap.out(),
        "ok shard-verify: 2 shards cover all 3 collected tests (no drops, no overlap)\n"
    );
    assert_eq!(cap.err(), "");
}

#[test]
fn run_shard_verify_lists_problems_on_stderr_and_exits_one() {
    let dir = temp_dir("bad");
    let reports = [write_report(&dir, 1, &["a"])];
    let (mut sink, cap) = Sink::captured();
    let code = run_shard_verify(&mut sink, &reports).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(code, 1);
    assert_eq!(cap.out(), "FAILED shard-verify: coverage is INCOMPLETE\n");
    assert_eq!(
            cap.err(),
            "  - missing shard 2/2\n  - shards ran 1 of 3 collected tests; 2 were dropped (ran on no shard)\n"
        );
}

#[test]
fn run_shard_verify_fails_loudly_on_unreadable_or_unstamped_files() {
    let dir = temp_dir("err");
    let missing = dir.join("nope.json");
    let (mut sink, _cap) = Sink::captured();
    let err = format!(
        "{:#}",
        run_shard_verify(&mut sink, std::slice::from_ref(&missing)).unwrap_err()
    );
    assert!(
        err.starts_with(&format!("reading {}", missing.display())),
        "{err}"
    );
    let plain = dir.join("plain.json");
    std::fs::write(&plain, r#"{"tests":{}}"#).unwrap();
    let err = run_shard_verify(&mut sink, std::slice::from_ref(&plain))
        .unwrap_err()
        .to_string();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        err.starts_with(&format!("{}: no shard metadata", plain.display())),
        "{err}"
    );
}
