use super::*;

#[derive(Default)]
struct MockSlot {
    dead: bool,
    finishing: bool,
    timeout_killed: bool,
    running_since: Option<Instant>,
    watchdog: Option<Watchdog>,
    killed: u32,
    stop_sent: u32,
    reaped: u32,
    // Only read by the unix-only interrupt_all test.
    #[cfg(unix)]
    running: Option<String>,
}

impl Slot for MockSlot {
    fn dead(&self) -> bool {
        self.dead
    }
    fn set_finishing(&mut self, v: bool) {
        self.finishing = v;
    }
    fn timeout_killed(&self) -> bool {
        self.timeout_killed
    }
    fn set_timeout_killed(&mut self) {
        self.timeout_killed = true;
    }
    fn running_since(&self) -> Option<Instant> {
        self.running_since
    }
    fn running_watchdog(&self) -> Option<Watchdog> {
        self.watchdog
    }
    fn kill_worker(&mut self) {
        self.killed += 1;
    }
    fn send_stop_run(&mut self) {
        self.stop_sent += 1;
    }
    fn reap_dead(&mut self) {
        self.reaped += 1;
        self.dead = true;
    }
}

pub(crate) fn rep(outcome: &str, longrepr: Option<&str>) -> proto::Report {
    proto::Report {
        start: None,
        stop: None,
        nodeid: "t.py::x".into(),
        when: "call".into(),
        outcome: outcome.into(),
        duration: 0.0,
        longrepr: longrepr.map(str::to_string),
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

#[test]
fn stop_all_stops_every_live_worker() {
    let mut states = vec![
        MockSlot::default(), // live -> stopped
        MockSlot {
            dead: true,
            ..Default::default()
        }, // dead -> skipped
        MockSlot {
            finishing: true,
            ..Default::default()
        }, // draining -> stopped too (its queue would still run)
        MockSlot::default(), // live -> stopped
    ];
    stop_all(&mut states);
    assert!(states[0].finishing && states[0].stop_sent == 1);
    // A dead worker is never told and never marked finishing.
    assert!(!states[1].finishing && states[1].stop_sent == 0);
    // A draining worker still has queued items to drop.
    assert!(states[2].finishing && states[2].stop_sent == 1);
    assert!(states[3].finishing && states[3].stop_sent == 1);
}

fn wd(secs: u64) -> Option<Watchdog> {
    Some(Watchdog {
        limit: Duration::from_secs(secs),
        explicit: true,
    })
}

#[test]
fn watchdog_kills_only_over_limit_running_workers() {
    let stuck = Instant::now()
        .checked_sub(Duration::from_secs(3600))
        .expect("subtract an hour");
    let mut states = vec![
        MockSlot {
            running_since: Some(stuck),
            watchdog: wd(1),
            ..Default::default()
        }, // over limit -> killed
        MockSlot {
            running_since: None,
            watchdog: wd(1),
            ..Default::default()
        }, // idle -> untouched
        // Over limit but already killed once: not re-killed.
        MockSlot {
            running_since: Some(stuck),
            watchdog: wd(1),
            timeout_killed: true,
            ..Default::default()
        },
        // Over limit but dead: skipped.
        MockSlot {
            running_since: Some(stuck),
            watchdog: wd(1),
            dead: true,
            ..Default::default()
        },
        MockSlot {
            running_since: Some(Instant::now()),
            watchdog: wd(1),
            ..Default::default()
        }, // fresh -> under limit
        // Running for an hour with no limit (no timeout anywhere): kept.
        MockSlot {
            running_since: Some(stuck),
            watchdog: None,
            ..Default::default()
        },
    ];
    let (mut sink, _cap) = Sink::captured();
    watchdog_tick(&mut sink, &mut states);
    assert!(states[0].killed == 1 && states[0].timeout_killed);
    assert_eq!(states[1].killed, 0);
    assert_eq!(states[2].killed, 0);
    assert_eq!(states[3].killed, 0);
    assert_eq!(states[4].killed, 0);
    assert_eq!(states[5].killed, 0);
}

#[test]
fn watchdog_is_per_item_not_global() {
    // Same elapsed time, two workers: one on a --timeout 1 item (limit 13s),
    // one on a @pytest.mark.timeout(300) item (limit 910s). Only the first
    // is over its own limit.
    let started = Instant::now()
        .checked_sub(Duration::from_secs(60))
        .expect("subtract a minute");
    let mut states = vec![
        MockSlot {
            running_since: Some(started),
            watchdog: watchdog_for(None, Some(1.0)),
            ..Default::default()
        },
        MockSlot {
            running_since: Some(started),
            watchdog: watchdog_for(None, Some(300.0)),
            ..Default::default()
        },
    ];
    let (mut sink, cap) = Sink::captured();
    watchdog_tick(&mut sink, &mut states);
    assert_eq!(states[0].killed, 1);
    assert_eq!(states[1].killed, 0);
    assert!(
        cap.err().contains("the hang watchdog (13s"),
        "{}",
        cap.err()
    );
}

#[cfg(unix)]
#[test]
fn interrupt_all_names_and_fails_running_tests_and_reaps_every_worker() {
    let mut states = vec![
        MockSlot {
            running: Some("t.py::hang".into()),
            running_since: Some(Instant::now()),
            ..Default::default()
        },
        MockSlot::default(), // alive, idle
        MockSlot {
            dead: true, // already gone: left alone
            running: Some("t.py::ghost".into()),
            ..Default::default()
        },
    ];
    let (mut sink, cap) = Sink::captured();
    let mut run = Run::default();
    let mut prog = Progress::default();
    interrupt_all(
        &mut sink,
        &mut run,
        &mut prog,
        &mut states,
        |_, s| s.running.clone(),
        libc::SIGTERM,
    );
    assert_eq!(
        states.iter().map(|s| s.reaped).collect::<Vec<_>>(),
        [1, 1, 0]
    );
    assert!(
        cap.err().contains("interrupted by SIGTERM"),
        "{}",
        cap.err()
    );
    assert!(cap.err().contains("gw0  t.py::hang"), "{}", cap.err());
    assert!(!cap.err().contains("ghost"), "{}", cap.err());
    assert_eq!(run.counts()["failed"], 1);
    assert!(run.failure_text("t.py::hang").unwrap().contains("SIGTERM"));
}

#[test]
fn watchdog_for_explicit_worker_timeout_wins() {
    let w = watchdog_for(Some(Duration::from_secs(30)), Some(300.0)).unwrap();
    assert_eq!(w.limit, Duration::from_secs(30));
    assert!(w.explicit);
    assert_eq!(
        watchdog_for(Some(Duration::from_secs(30)), None)
            .unwrap()
            .limit
            .as_secs(),
        30
    );
}

#[test]
fn watchdog_for_derives_from_the_items_timeout() {
    let w = watchdog_for(None, Some(2.0)).unwrap();
    assert_eq!(w.limit, Duration::from_secs(16));
    assert!(!w.explicit);
}

#[test]
fn watchdog_for_disabled_for_non_positive_or_non_finite_timeout() {
    assert_eq!(watchdog_for(None, None), None);
    assert_eq!(watchdog_for(None, Some(0.0)), None);
    assert_eq!(watchdog_for(None, Some(-4.0)), None);
    assert_eq!(watchdog_for(None, Some(f64::NAN)), None);
    assert_eq!(watchdog_for(None, Some(f64::INFINITY)), None);
}

#[test]
fn watchdog_for_clamps_overflowing_timeout_instead_of_panicking() {
    assert_eq!(
        watchdog_for(None, Some(f64::MAX)).unwrap().limit,
        Duration::MAX
    );
}

#[test]
fn crash_report_is_failed_call_with_reason() {
    let e = anyhow::anyhow!("boom");
    let r = fabricate_crash_report("t.py::x [gw2]".into(), None, 2, &e);
    assert_eq!(r.nodeid, "t.py::x [gw2]");
    assert_eq!(r.when, "call");
    assert_eq!(r.outcome, "failed");
    let msg = r.longrepr.unwrap();
    assert!(msg.contains("worker gw2 crashed"), "{msg}");
    assert!(msg.contains("boom"), "{msg}");
}

#[test]
fn crash_report_timeout_variant_names_the_limit() {
    let e = anyhow::anyhow!("eof");
    let r = fabricate_crash_report("t.py::x".into(), wd(30), 0, &e);
    let msg = r.longrepr.unwrap();
    assert!(msg.contains("--worker-timeout (30s)"), "{msg}");
    // Timeout variant must NOT leak the raw decode error.
    assert!(!msg.contains("eof"), "{msg}");
    let derived = watchdog_for(None, Some(5.0));
    let msg = fabricate_crash_report("t.py::x".into(), derived, 0, &e)
        .longrepr
        .unwrap();
    assert!(msg.contains("the hang watchdog (25s"), "{msg}");
}

#[test]
fn rerun_allowed_empty_pattern_always_true() {
    assert!(rerun_allowed(&[], &[rep("passed", None)]));
}

#[test]
fn rerun_allowed_never_when_the_mark_ruled_it_out() {
    let mut ruled_out = rep("failed", Some("Connection reset by peer"));
    ruled_out.no_rerun = true;
    assert!(!rerun_allowed(&[], std::slice::from_ref(&ruled_out)));
    let pat = vec![regex::Regex::new("Connection reset").unwrap()];
    assert!(!rerun_allowed(&pat, &[ruled_out]));
}

#[test]
fn rerun_allowed_matches_failed_longrepr_only() {
    let pat = vec![regex::Regex::new("Connection reset").unwrap()];
    // A failure whose text matches -> eligible.
    assert!(rerun_allowed(
        &pat,
        &[rep("failed", Some("Connection reset by peer"))]
    ));
    // Matching text but a passing report -> not eligible.
    assert!(!rerun_allowed(
        &pat,
        &[rep("passed", Some("Connection reset by peer"))]
    ));
    // A failure whose text doesn't match -> not eligible.
    assert!(!rerun_allowed(
        &pat,
        &[rep("failed", Some("assert 1 == 2"))]
    ));
}

#[test]
fn finalize_exit_recorded_outcomes_win() {
    // Clean sessions but a recorded failure (fabricated crash) -> 1.
    assert_eq!(finalize_exit(&[0, 0], false, false, false, false), 1);
    // Session says failed (1) but everything ultimately passed after a
    // retry (--reruns or a lone @mark.flaky) -> flaky pass, downgrade to 0.
    assert_eq!(finalize_exit(&[1], true, true, false, false), 0);
    // Same with no retry in play stays failed.
    assert_eq!(finalize_exit(&[1], true, false, false, false), 1);
    // All green -> 0.
    assert_eq!(finalize_exit(&[0, 0], true, false, false, false), 0);
}

#[test]
fn finalize_exit_never_passes_a_run_maxfail_stopped() {
    // -x / --maxfail tripped: a retried run is not demoted to 0 even when
    // every recorded outcome passed...
    assert_eq!(finalize_exit(&[1, 0], true, true, false, true), 1);
    // ...and clean session codes still read failed.
    assert_eq!(finalize_exit(&[0, 0], true, true, false, true), 1);
    // Severe codes are kept.
    assert_eq!(finalize_exit(&[2], true, true, false, true), 2);
}

fn quarantine_of(file: &[&str], auto: &[&str], max_pct: u32) -> Quarantine {
    Quarantine {
        all: regex::RegexSet::empty(),
        file: regex::RegexSet::new(file).unwrap(),
        entries: file.iter().map(|s| s.to_string()).collect(),
        auto: auto.iter().map(|s| s.to_string()).collect(),
        max_pct,
    }
}

fn failed_at(nodeid: &str) -> proto::Report {
    proto::Report {
        nodeid: nodeid.into(),
        ..rep("failed", Some("assert"))
    }
}

#[test]
fn quarantined_failures_do_not_count_toward_maxfail() {
    let q = quarantine_of(&[r"^t\.py::x$"], &[], 5);
    let mut mf = MaxfailCount::new(Some(&q));
    mf.record(&failed_at("t.py::x"));
    mf.record(&rep("passed", None));
    assert_eq!(mf.n, 0);
    mf.record(&failed_at("t.py::y"));
    assert_eq!(mf.n, 1);
    let mut plain = MaxfailCount::new(None);
    plain.record(&failed_at("t.py::x"));
    assert_eq!(plain.n, 1);

    let mut run = Run::default();
    let mut prog = Progress::default();
    let mut fail_count = MaxfailCount::new(Some(&q));
    let (mut sink, _cap) = Sink::captured();
    finalize_attempt(
        &mut sink,
        &mut run,
        &mut prog,
        &mut fail_count,
        0,
        FinishedAttempt {
            attempts_used: 1,
            reports: vec![failed_at("t.py::x")],
            failed: true,
            flaky_key: None,
        },
    );
    // Recorded (the quarantine demotes it after the run), not counted.
    assert_eq!(fail_count.n, 0);
    assert!(!run.all_passed());
}

#[test]
fn auto_quarantined_failures_count_once_over_the_cap() {
    // 10% of 20 tests: a cap of 2 auto failures.
    let q = quarantine_of(&[], &["a", "b", "c"], 10);
    let mut mf = MaxfailCount::new(Some(&q));
    mf.set_total(20);
    mf.record(&failed_at("a"));
    mf.record(&failed_at("a")); // a second failed phase of the same test
    mf.record(&failed_at("b"));
    assert_eq!(mf.n, 0, "at the cap: still quarantined, still held");
    mf.record(&failed_at("c"));
    assert_eq!(mf.n, 4, "over the cap: every held failure counts");
    mf.record(&failed_at("a"));
    assert_eq!(mf.n, 5);

    // Total not known yet (lazy collection): hold, then settle on it.
    let mut mf = MaxfailCount::new(Some(&q));
    for id in ["a", "b", "c"] {
        mf.record(&failed_at(id));
    }
    assert_eq!(mf.n, 0);
    mf.set_total(100); // cap 10: still under
    assert_eq!(mf.n, 0);
    mf.set_total(20);
    assert_eq!(mf.n, 3);
}

#[test]
fn auto_quarantine_cap_rounds_up_to_at_least_one() {
    assert_eq!(auto_quarantine_cap(0, 5), 1);
    assert_eq!(auto_quarantine_cap(2, 10), 1);
    assert_eq!(auto_quarantine_cap(21, 10), 3);
    assert_eq!(auto_quarantine_cap(100, 5), 5);
}

#[test]
fn finalize_exit_collect_abort_forces_interrupted() {
    // collect_aborted floors at 2 even when sessions were clean...
    assert_eq!(finalize_exit(&[0], true, false, true, false), 2);
    // ...and never downgrades a more severe code.
    assert_eq!(finalize_exit(&[3], false, false, true, false), 3);
}

#[test]
fn lost_report_records_as_crash_fabricated_error() {
    // A test no worker was left to run is an error (it could not run),
    // flagged crash-fabricated, with the reason in its text.
    let mut run = Run::default();
    let mut prog = Progress::default();
    let (mut sink, _cap) = Sink::captured();
    let fab = fabricate_lost_report("t.py::lost".into(), LOST_NO_WORKER);
    record_fabricated(&mut sink, &mut run, &mut prog, None, fab);
    let e = &run.tests()["t.py::lost"];
    assert_eq!(e.outcome(), "errors");
    assert!(e.crashed);
    assert!(e
        .longrepr
        .as_deref()
        .is_some_and(|t| t.starts_with("not run: ")));
    assert!(!run.all_passed());
}

#[test]
fn finalize_attempt_records_and_marks_flaky() {
    let mut run = Run::default();
    let mut prog = Progress::default();
    let mut fail_count = MaxfailCount::new(None);
    let (mut sink, _cap) = Sink::captured();
    // Two failed attempts already counted elsewhere; the FINAL buffered
    // attempt passed after 2 retries -> recorded, no new failures, flaky.
    finalize_attempt(
        &mut sink,
        &mut run,
        &mut prog,
        &mut fail_count,
        0,
        FinishedAttempt {
            attempts_used: 2,
            reports: vec![rep("passed", None)],
            failed: false,
            flaky_key: Some("t.py::x".into()),
        },
    );
    assert_eq!(fail_count.n, 0);
    assert!(run.all_passed());
}

#[test]
fn finalize_attempt_counts_failures() {
    let mut run = Run::default();
    let mut prog = Progress::default();
    let mut fail_count = MaxfailCount::new(None);
    let (mut sink, _cap) = Sink::captured();
    finalize_attempt(
        &mut sink,
        &mut run,
        &mut prog,
        &mut fail_count,
        0,
        FinishedAttempt {
            attempts_used: 0,
            reports: vec![rep("failed", Some("assert"))],
            failed: true,
            flaky_key: None,
        },
    );
    assert_eq!(fail_count.n, 1);
    assert!(!run.all_passed());
}

#[test]
fn fold_bookkeeping_dedups_repeats_per_mode() {
    // Two workers each send one warning per phase and skip `pkg` twice;
    // returns the kept warning phases and the collect-skip count.
    fn fold(mode: &str) -> (String, u64) {
        let (mut run, mut fixtures, mut warnings) = (Run::default(), Vec::new(), Vec::new());
        let mut skipped = HashSet::new();
        for idx in 0..2 {
            let entries = ["config", "collect", "runtest"].map(|when| proto::WarningEntry {
                when: when.into(),
                category: "UserWarning".into(),
                message: String::new(),
                filename: "t.py".into(),
                lineno: 1,
                count: 1,
                location: String::new(),
                text: String::new(),
            });
            let events = [
                proto::Event::Warnings {
                    entries: entries.into(),
                },
                proto::Event::CollectSkip { path: "pkg".into() },
                proto::Event::CollectSkip { path: "pkg".into() },
            ];
            for event in events {
                let dedup = match mode {
                    "single" => Dedup::Single,
                    "eager" => Dedup::Eager { idx },
                    _ => Dedup::Lazy {
                        idx,
                        skipped: &mut skipped,
                    },
                };
                fold_bookkeeping(event, dedup, &mut run, &mut fixtures, &mut warnings);
            }
        }
        let whens: Vec<String> = warnings.into_iter().map(|w| w.when).collect();
        (whens.join(","), run.collect_skips)
    }
    assert_eq!(
        fold("single"),
        ("config,collect,runtest,config,collect,runtest".into(), 4)
    );
    // Every eager worker collects everything: config/collect warnings and
    // collect-skips count from gw0 only.
    assert_eq!(fold("eager"), ("config,collect,runtest,runtest".into(), 2));
    // Lazy files are disjoint: only config repeats; skips dedup by path.
    assert_eq!(
        fold("lazy"),
        ("config,collect,runtest,collect,runtest".into(), 1)
    );
}
