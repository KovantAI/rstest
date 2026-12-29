use super::*;

#[test]
fn known_flaky_keys_on_flaky_not_failed() {
    let mut log = HashMap::new();
    log.insert(
        "a::flaked".into(),
        FlakeStats {
            flaky: 2,
            failed: 0,
            last_epoch: 1,
            last_failed_epoch: 0,
        },
    );
    // Hard-failure-only history must NOT count as known-flaky — this is
    // what keeps a deterministic mass-failure from burning the budget.
    log.insert(
        "b::failed_only".into(),
        FlakeStats {
            flaky: 0,
            failed: 9,
            last_epoch: 1,
            last_failed_epoch: 0,
        },
    );
    log.insert(
        "c::both".into(),
        FlakeStats {
            flaky: 1,
            failed: 3,
            last_epoch: 1,
            last_failed_epoch: 0,
        },
    );
    let set = filter_known_flaky(log);
    assert!(set.contains("a::flaked"));
    assert!(set.contains("c::both"));
    assert!(!set.contains("b::failed_only"));
    assert_eq!(set.len(), 2);
}

#[test]
fn failed_epoch_prefers_field_and_falls_back_for_old_caches() {
    let e = |failed, last_epoch, last_failed_epoch| FlakeStats {
        failed,
        last_epoch,
        last_failed_epoch,
        ..Default::default()
    };
    assert_eq!(e(1, 900, 100).failed_epoch(), 100);
    // Pre-field cache: no last_failed_epoch, fall back to last_epoch.
    assert_eq!(e(1, 900, 0).failed_epoch(), 900);
    // Never hard-failed.
    assert_eq!(e(0, 900, 0).failed_epoch(), 0);
    // Old JSON without the field still deserializes.
    let old: FlakeStats = serde_json::from_str(r#"{"flaky":0,"failed":2,"last_epoch":5}"#).unwrap();
    assert_eq!(old.failed_epoch(), 5);
}

fn entry(last_epoch: u64) -> FlakeStats {
    FlakeStats {
        flaky: 1,
        failed: 0,
        last_epoch,
        last_failed_epoch: 0,
    }
}

const DAY: u64 = 24 * 60 * 60;

#[test]
fn drops_entries_past_window_keeps_recent() {
    let now = 100 * DAY;
    let mut log = HashMap::from([
        ("stale".to_string(), entry(now - 91 * DAY)), // older than 90d
        ("edge".to_string(), entry(now - 90 * DAY)),  // exactly at window
        ("fresh".to_string(), entry(now - DAY)),
    ]);
    retain_recent(&mut log, now, 90 * DAY);
    assert!(!log.contains_key("stale"), "past-window entry must drop");
    assert!(log.contains_key("edge"), "at-window entry must stay");
    assert!(log.contains_key("fresh"));
}

#[test]
fn max_age_zero_disables_aging() {
    let now = 1_000 * DAY;
    let mut log = HashMap::from([("ancient".to_string(), entry(0))]);
    retain_recent(&mut log, now, 0);
    assert!(log.contains_key("ancient"), "0 window keeps everything");
}

#[test]
fn bad_clock_or_future_epoch_is_retained_not_wiped() {
    // now behind the recorded epoch (skew) -> saturating_sub == 0 -> keep.
    let mut log = HashMap::from([("future".to_string(), entry(500 * DAY))]);
    retain_recent(&mut log, 100 * DAY, 90 * DAY);
    assert!(log.contains_key("future"), "future epoch must not be wiped");
}

fn report(nodeid: &str, outcome: &str) -> crate::proto::Report {
    crate::proto::Report {
        start: None,
        stop: None,
        nodeid: nodeid.into(),
        when: "call".into(),
        outcome: outcome.into(),
        duration: 0.0,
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

/// Run `f` with `RSTEST_CACHE` pointed at a fresh dir and the default
/// retention window, holding the env lock throughout.
fn with_cache<T>(f: impl FnOnce(&std::path::Path) -> T) -> T {
    let held = crate::test_env::lock();
    let base = std::env::temp_dir().join(format!(
        "rstest-flakes-{}-{}",
        std::process::id(),
        crate::time::now_epoch_nanos()
    ));
    std::fs::create_dir_all(&base).unwrap();
    let out = {
        let _c = crate::test_env::set_var(&held, "RSTEST_CACHE", &base);
        let _r = crate::test_env::remove_var(&held, "RSTEST_FLAKE_RETENTION_DAYS");
        f(&base)
    };
    let _ = std::fs::remove_dir_all(&base);
    out
}

#[test]
fn record_accumulates_flaky_and_failed_events_across_runs() {
    with_cache(|dir| {
        let mut run = Run::default();
        run.record(Some(0), report("t.py::flk", "passed"));
        run.mark_flaky("t.py::flk".into(), 2);
        run.record(Some(0), report("t.py::bad", "failed"));
        run.record(Some(0), report("t.py::ok", "passed"));
        let before = crate::time::now_epoch_secs();
        record(&run);
        record(&run);
        let log = load_from(&dir.join(FILE));
        assert_eq!(log, load(), "load() reads the RSTEST_CACHE file");
        assert_eq!(log.len(), 2, "passing tests are not recorded: {log:?}");
        let flk = log["t.py::flk"];
        assert_eq!((flk.flaky, flk.failed, flk.last_failed_epoch), (2, 0, 0));
        assert!(flk.last_epoch >= before);
        let bad = log["t.py::bad"];
        assert_eq!((bad.flaky, bad.failed), (0, 2));
        assert!(bad.last_failed_epoch >= before);
        assert_eq!(bad.last_epoch, bad.last_failed_epoch);
        // Only the flake history makes a test known-flaky.
        assert_eq!(known_flaky(), HashSet::from(["t.py::flk".to_string()]));
    });
}

#[test]
fn record_without_events_writes_nothing() {
    with_cache(|dir| {
        let mut run = Run::default();
        run.record(Some(0), report("t.py::ok", "passed"));
        record(&run);
        assert!(!dir.join(FILE).exists());
    });
}

#[test]
fn load_ages_out_stale_entries_and_tolerates_garbage() {
    with_cache(|dir| {
        let path = dir.join(FILE);
        let now = crate::time::now_epoch_secs();
        let log = HashMap::from([
            ("stale".to_string(), entry(now - 91 * DAY)),
            ("fresh".to_string(), entry(now)),
        ]);
        store_to(&path, log);
        let got = load_from(&path);
        assert_eq!(got.keys().collect::<Vec<_>>(), ["fresh"]);
        std::fs::write(&path, b"{not json").unwrap();
        assert!(load_from(&path).is_empty());
        assert!(load_from(&dir.join("absent.json")).is_empty());
    });
}

#[test]
fn stamped_round_trip_and_an_unstamped_log_reads_empty() {
    with_cache(|dir| {
        let path = dir.join(FILE);
        let now = crate::time::now_epoch_secs();
        let log = HashMap::from([("t.py::a".to_string(), entry(now))]);
        store_to(&path, log.clone());
        assert_eq!(load_from(&path), log);
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(raw["schema"], 1);
        // The pre-schema shape (a bare nodeid -> stats map) starts cold.
        std::fs::write(&path, serde_json::to_vec(&log).unwrap()).unwrap();
        assert!(load_from(&path).is_empty());
    });
}

#[test]
fn retention_parse_override_and_defaults() {
    assert_eq!(parse_retention(Some("7".into())), 7 * DAY);
    assert_eq!(parse_retention(Some("0".into())), 0, "0 -> disabled");
    assert_eq!(parse_retention(None), 90 * DAY, "unset -> 90d default");
    assert_eq!(
        parse_retention(Some("garbage".into())),
        90 * DAY,
        "unparseable -> default"
    );
}
