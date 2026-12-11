//! Concerns shared by the eager (`pool::run_pool`) and lazy
//! (`lazy::run_lazy_pool`) orchestrator loops. Both loops keep their own
//! (divergent) dispatch model, but the crash/rerun/watchdog/wind-down/exit
//! paths are identical modulo the item-id type, so they live here as pure,
//! unit-testable helpers instead of two hand-kept copies.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use crate::reporting::progress::Progress;
use crate::reporting::report::Run;
use crate::reporting::sink::Sink;
use crate::scheduling::proto;

/// The per-worker behavior the shared loop mechanics touch. Each loop's own
/// `WorkerState` implements it, so `watchdog_tick` / `stop_all` operate on
/// either without knowing the item-id type or the dispatch bookkeeping. The two
/// worker-process pokes (`kill_worker`, `send_stop_run`) are trait methods
/// rather than a raw `&mut Worker` so a mock can stand in — the loop mechanics
/// are testable without spawning a child.
pub(crate) trait Slot {
    fn dead(&self) -> bool;
    fn set_finishing(&mut self, v: bool);
    fn timeout_killed(&self) -> bool;
    fn set_timeout_killed(&mut self);
    fn running_since(&self) -> Option<Instant>;
    /// The hang limit for the in-flight item, set at its `item_start`.
    fn running_watchdog(&self) -> Option<Watchdog>;
    /// Hard-kill the worker process (hang watchdog).
    fn kill_worker(&mut self);
    /// Tell the worker the run is stopping (`StopRun`): it starts nothing
    /// more, reports its queued items unrun, and awaits EndSession.
    fn send_stop_run(&mut self);
    /// Kill (if running) and reap the worker process, marking the slot dead.
    fn reap_dead(&mut self);
}

/// The hang limit for one in-flight item: how long its worker may sit on it
/// before the watchdog kills the worker.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Watchdog {
    pub limit: Duration,
    /// Set by `--worker-timeout` (vs derived from the test's own timeout).
    pub explicit: bool,
}

impl Watchdog {
    /// What the limit is, for the kill warning and the fabricated failure.
    fn describe(&self) -> String {
        let secs = self.limit.as_secs();
        if self.explicit {
            format!("--worker-timeout ({secs}s)")
        } else {
            format!("the hang watchdog ({secs}s: 3x the test's timeout + 10s)")
        }
    }
}

/// The watchdog for one item. An explicit `--worker-timeout` wins for every
/// test. Otherwise it is derived from the item's own effective timeout (its
/// `@pytest.mark.timeout`, else `--timeout`), which the worker reports at
/// `item_start`, at a generous multiple: the worker's in-process interrupt
/// fires first and the watchdog only catches a hang the signal can't reach (a
/// C-extension deadlock, or any test on Windows, which has no SIGALRM). Sizing
/// it per item keeps a marker longer than the global `--timeout` from being
/// killed at the global limit. Only a positive, finite timeout arms it, and the
/// duration is clamped so a huge value can't panic `from_secs_f64`.
pub(crate) fn watchdog_for(
    explicit: Option<Duration>,
    test_timeout: Option<f64>,
) -> Option<Watchdog> {
    if let Some(limit) = explicit {
        return Some(Watchdog {
            limit,
            explicit: true,
        });
    }
    test_timeout
        .filter(|t| t.is_finite() && *t > 0.0)
        .map(|t| Watchdog {
            limit: Duration::try_from_secs_f64(t * 3.0 + 10.0).unwrap_or(Duration::MAX),
            explicit: false,
        })
}

/// Hang watchdog: kill any worker stuck on its in-flight item past that item's
/// limit. The crash machinery (reader thread sees EOF) then reports the item
/// failed. Called on every idle tick; items without a limit are never killed.
pub(crate) fn watchdog_tick(sink: &mut Sink, states: &mut [impl Slot]) {
    for (widx, s) in states.iter_mut().enumerate() {
        if s.dead() || s.timeout_killed() {
            continue;
        }
        if let (Some(since), Some(wd)) = (s.running_since(), s.running_watchdog()) {
            if since.elapsed() > wd.limit {
                sink.warn(&format!(
                    "rstest: worker gw{widx} exceeded {} on one test; killing it",
                    wd.describe()
                ));
                s.set_timeout_killed();
                s.kill_worker();
            }
        }
    }
}

/// Stop the run (maxfail trip or a lazy collection abort): every live worker
/// finishes the test it is running and starts nothing more, its queued items
/// (the held lookahead included) reported unrun. Workers already draining
/// (`finishing`) are told too: a drain still runs everything queued.
pub(crate) fn stop_all(states: &mut [impl Slot]) {
    for s in states.iter_mut().filter(|s| !s.dead()) {
        s.set_finishing(true);
        s.send_stop_run();
    }
}

/// Stop the run on SIGINT/SIGTERM (see [`crate::scheduling::interrupt`]):
/// name each in-flight test, record it failed (a CI job killed by its timeout
/// then shows the hung test in every report), and kill and reap every worker,
/// so none outlives the orchestrator. `running` gives slot i's in-flight nodeid.
/// The caller pushes exit status 2 (pytest's INTERRUPTED) and leaves its loop
/// for the normal wind-down, which writes the journal.
pub(crate) fn interrupt_all<S: Slot>(
    sink: &mut Sink,
    run: &mut Run,
    prog: &mut Progress,
    states: &mut [S],
    running: impl Fn(usize, &S) -> Option<String>,
    sig: i32,
) {
    let sig = crate::scheduling::interrupt::name(sig);
    let in_flight: Vec<(usize, String, f64)> = states
        .iter()
        .enumerate()
        .filter(|(_, s)| !s.dead())
        .filter_map(|(i, s)| {
            let secs = s.running_since().map_or(0.0, |t| t.elapsed().as_secs_f64());
            running(i, s).map(|id| (i, id, secs))
        })
        .collect();
    if in_flight.is_empty() {
        sink.warn(&format!(
            "rstest: interrupted by {sig}; stopping the workers"
        ));
    } else {
        sink.warn(&format!(
            "rstest: interrupted by {sig}; stopping the workers. Running at the time:"
        ));
        for (i, id, secs) in &in_flight {
            sink.warn(&format!("  gw{i}  {id}  ({secs:.1}s)"));
        }
    }
    for (i, id, secs) in in_flight {
        let r = proto::Report {
            longrepr: Some(format!(
                "interrupted by {sig} after {secs:.1}s: worker gw{i} was stopped \
                 while running this test (reported failed)"
            )),
            ..fabricate_crash_report(id, None, i, &anyhow::anyhow!("interrupted"))
        };
        let nodeid = r.nodeid.clone();
        prog.on_report(sink, Some(i), &r);
        sink.emit_report(Some(i), &r);
        run.record(Some(i), r);
        run.mark_crashed(&nodeid);
        run.mark_interrupted(&nodeid);
    }
    // Everything selected that has no entry yet never started.
    let not_run = prog
        .total()
        .map(|total| total.saturating_sub(run.tests().len()) as u64);
    run.interruption = Some(crate::reporting::report::Interruption {
        signal: sig,
        not_run,
    });
    for s in states.iter_mut().filter(|s| !s.dead()) {
        s.reap_dead();
    }
}

/// Build the synthetic "worker crashed while running this test" report. The
/// dead worker announced item_start before the crash, so its in-flight item is
/// reported failed and NOT retried (segfault-loop guard). `nodeid` is assembled
/// by the caller (the full pool appends a ` [gwN]` suffix under `--dist each`;
/// the lazy pool passes the bare nodeid).
pub(crate) fn fabricate_crash_report(
    nodeid: String,
    killed_by: Option<Watchdog>,
    worker_idx: usize,
    error: &anyhow::Error,
) -> proto::Report {
    proto::Report {
        start: None,
        stop: None,
        nodeid,
        when: "call".into(),
        outcome: "failed".into(),
        duration: 0.0,
        longrepr: Some(if let Some(wd) = killed_by {
            format!(
                "test exceeded {}; its worker was killed (reported failed)",
                wd.describe()
            )
        } else {
            format!(
                "worker gw{worker_idx} crashed while running this test \
                 (reported failed, not retried): {error:#}"
            )
        }),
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

/// Build the synthetic report for a test that never started because its worker
/// died for good (restart budget spent) and no surviving worker could take it
/// over. Reported as a setup failure, so it counts as an error: it did not fail,
/// it could not run. Without it the test would vanish from every artifact.
pub(crate) fn fabricate_lost_report(nodeid: String, reason: &str) -> proto::Report {
    proto::Report {
        start: None,
        stop: None,
        nodeid,
        when: "setup".into(),
        outcome: "failed".into(),
        duration: 0.0,
        longrepr: Some(format!("not run: {reason}")),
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

/// Why a swept-up test never ran, for [`fabricate_lost_report`].
pub(crate) const LOST_NO_WORKER: &str =
    "every worker that could run it crashed and the restart budget was spent";

/// Why a swept-up test never ran when its worker's session ended on its own
/// (no crash) with no live worker left to take it.
pub(crate) const LOST_SESSION_ENDED: &str =
    "its worker's session ended before running it and no worker was left to take it";

/// Record an orchestrator-fabricated report (a crash or a lost test) as final:
/// render, emit, record, and flag the entry as crash-fabricated.
pub(crate) fn record_fabricated(
    sink: &mut Sink,
    run: &mut Run,
    prog: &mut Progress,
    worker_idx: Option<usize>,
    report: proto::Report,
) {
    let nodeid = report.nodeid.clone();
    prog.on_report(sink, worker_idx, &report);
    sink.emit_report(worker_idx, &report);
    run.record(worker_idx, report);
    run.mark_crashed(&nodeid);
}

/// Whether a finished item's failed attempt is retry-eligible: never when
/// its flaky mark's `only_rerun` / `rerun_except` ruled a failure out
/// (`no_rerun`); under `--only-rerun`, an empty pattern list always allows,
/// otherwise at least one buffered report must be a failure whose `longrepr`
/// matches a pattern. (The rerun-budget and known-flaky gates are applied
/// separately at the call site.)
pub(crate) fn rerun_allowed(only_rerun: &[regex::Regex], attempt: &[proto::Report]) -> bool {
    if attempt.iter().any(|r| r.no_rerun) {
        return false;
    }
    only_rerun.is_empty()
        || attempt.iter().any(|r| {
            r.outcome == "failed"
                && r.longrepr
                    .as_deref()
                    .is_some_and(|t| only_rerun.iter().any(|re| re.is_match(t)))
        })
}

/// A finished item's buffered rerun attempt, ready to be committed as final.
pub(crate) struct FinishedAttempt {
    /// Retries already spent on this item (0 = ran once, no rerun).
    pub attempts_used: u32,
    /// The buffered reports of the final attempt, recorded as-is.
    pub reports: Vec<proto::Report>,
    /// Whether the final attempt failed (drives the flaky mark).
    pub failed: bool,
    /// Nodeid to mark flaky under, when the item passed after >0 retries.
    pub flaky_key: Option<String>,
}

/// The run's quarantine: the `--quarantine` file plus every test the history
/// shows flipping (`--auto-quarantine`), and the auto set's cap.
pub(crate) struct Quarantine {
    /// File patterns and auto ids together: what dispatch ordering treats as
    /// quarantined.
    pub all: regex::RegexSet,
    pub file: regex::RegexSet,
    pub auto: HashSet<String>,
    /// `--auto-quarantine-max`: percent of the run's tests.
    pub max_pct: u32,
}

/// The most auto-quarantined tests one run may fail and still have them
/// quarantined: `max_pct` percent of the run's `total` tests, rounded up, at
/// least one. Past it the environment is the likelier culprit.
pub(crate) fn auto_quarantine_cap(total: usize, max_pct: u32) -> usize {
    (total * max_pct as usize).div_ceil(100).max(1)
}

/// The run's `-x` / `--maxfail` count. A `--quarantine` file failure never
/// counts: it is demoted after the run and never fails it, so it must not stop
/// the run either. An auto-quarantined failure is held back until more auto
/// tests have failed than the cap allows; then the post-run demotion
/// quarantines none of them, so every held failure counts at once.
#[derive(Default)]
pub(crate) struct MaxfailCount<'a> {
    quarantine: Option<&'a Quarantine>,
    /// The run's test count, once known; auto failures are held until then.
    pub total: Option<usize>,
    auto_failed: HashSet<String>,
    held: u64,
    /// Failures counted so far.
    pub n: u64,
}

impl<'a> MaxfailCount<'a> {
    pub fn new(quarantine: Option<&'a Quarantine>) -> Self {
        Self {
            quarantine,
            ..Self::default()
        }
    }

    pub fn record(&mut self, report: &proto::Report) {
        if report.outcome != "failed" {
            return;
        }
        let Some(q) = self.quarantine else {
            self.n += 1;
            return;
        };
        if q.file.is_match(&report.nodeid) {
            return;
        }
        if !q.auto.contains(&report.nodeid) {
            self.n += 1;
            return;
        }
        self.auto_failed.insert(report.nodeid.clone());
        self.held += 1;
        self.release();
    }

    /// The run's test count is now known (or changed, e.g. by `--shard`).
    pub fn set_total(&mut self, total: usize) {
        self.total = Some(total);
        self.release();
    }

    fn release(&mut self) {
        let (Some(q), Some(total)) = (self.quarantine, self.total) else {
            return;
        };
        if self.auto_failed.len() > auto_quarantine_cap(total, q.max_pct) {
            self.n += std::mem::take(&mut self.held);
        }
    }
}

/// Commit a finished item's buffered attempt reports as final: record each
/// (counting failures toward `fail_count`) and, if
/// the item ultimately passed after >0 retries, mark it flaky under
/// `flaky_key`. Called on the terminal (non-requeued) branch of the ItemDone
/// rerun logic in both loops.
pub(crate) fn finalize_attempt(
    sink: &mut Sink,
    run: &mut Run,
    prog: &mut Progress,
    fail_count: &mut MaxfailCount,
    worker_idx: usize,
    attempt: FinishedAttempt,
) {
    for r in attempt.reports {
        fail_count.record(&r);
        prog.on_report(sink, Some(worker_idx), &r);
        sink.emit_report(Some(worker_idx), &r);
        run.record(Some(worker_idx), r);
    }
    if !attempt.failed && attempt.attempts_used > 0 {
        if let Some(k) = attempt.flaky_key {
            run.mark_flaky(k, attempt.attempts_used);
        }
    }
}

/// Reconcile the process exit status from per-worker session codes and the
/// recorded outcomes. Recorded outcomes win over session codes both ways: a
/// fabricated crash failure never hits a session (codes read 0), and a flaky
/// test's first attempt fails inside a session (code 1) though it finally
/// passed. `retried` says retries were in play (a global `--reruns` budget,
/// or any test marked flaky, which covers `@pytest.mark.flaky` retrying on
/// its own). `collect_aborted` (lazy only) forces at least "interrupted" (2).
/// `stopped`: `-x` / `--maxfail` cut the run short. Only a counted failure
/// trips it, so the run never reads as passed, whatever was recorded.
pub(crate) fn finalize_exit(
    statuses: &[i32],
    all_passed: bool,
    retried: bool,
    collect_aborted: bool,
    stopped: bool,
) -> i32 {
    let mut exitstatus = crate::scheduling::pool::merge_statuses(statuses);
    if collect_aborted {
        exitstatus = exitstatus.max(2);
    }
    if exitstatus == 0 && (!all_passed || stopped) {
        exitstatus = 1;
    }
    if retried && exitstatus == 1 && all_passed && !stopped {
        exitstatus = 0;
    }
    exitstatus
}

/// How repeats of session-wide bookkeeping events are deduplicated.
pub(crate) enum Dedup<'a> {
    /// One session (`run::fold_run_event`): every event counts once.
    Single,
    /// Eager pool: every worker collects the whole suite, so config and
    /// collection warnings and collect-skips repeat on each worker; count those
    /// from gw0 only. Per-test warnings are disjoint across workers.
    Eager { idx: usize },
    /// Lazy pool: files are disjoint across workers, so collect and runtest
    /// warnings are each seen once; only config-phase warnings repeat per
    /// session (counted from gw0). A skipped directory (conftest
    /// `importorskip`) is reported again for every file below it, on whichever
    /// worker collects it: count each collector once, as directory collection
    /// does.
    Lazy {
        idx: usize,
        skipped: &'a mut HashSet<String>,
    },
}

/// Fold an event that only records into the run and moves on, shared by the
/// eager pool, the lazy pool and the single session. Callers route exactly
/// these variants here; a new bookkeeping event is wired once, below, plus
/// one pattern entry at each caller (which the exhaustive matches enforce).
pub(crate) fn fold_bookkeeping(
    event: proto::Event,
    dedup: Dedup,
    run: &mut Run,
    fixtures: &mut Vec<proto::FixtureStat>,
    warnings: &mut Vec<proto::WarningEntry>,
) {
    use proto::Event;
    match event {
        Event::DoctorFixtures { fixtures: fx } => fixtures.extend(fx),
        Event::ScopeCosts { costs } => run.add_scope_costs(costs),
        Event::FixtureTimes { fixtures: fx } => run.add_fixture_times(fx),
        Event::FixtureLeaks { leaks } => run.add_fixture_leaks(leaks),
        Event::JunitCase { nodeid, cases } => run.junit.record_case(nodeid, cases),
        Event::JunitSuite {
            name,
            timestamp,
            hostname,
            properties,
            extra,
        } => run
            .junit
            .record_suite(name, timestamp, hostname, properties, extra),
        // Every worker that collects the same path reports the same ids; the
        // map dedups.
        Event::LfRecollected { path, ids } => {
            run.lf_recollected.insert(path, ids);
        }
        Event::Warnings { entries } => {
            warnings.extend(entries.into_iter().filter(|e| match &dedup {
                Dedup::Single => true,
                Dedup::Eager { idx } => *idx == 0 || e.when == "runtest",
                Dedup::Lazy { idx, .. } => *idx == 0 || e.when != "config",
            }))
        }
        Event::CollectSkip { path } => {
            let count = match dedup {
                Dedup::Single => true,
                Dedup::Eager { idx } => idx == 0,
                Dedup::Lazy { skipped, .. } => skipped.insert(path),
            };
            if count {
                run.collect_skips += 1;
            }
        }
        other => unreachable!("not a bookkeeping event: {other:?}"),
    }
}

/// What every handler of a pool's event loop (eager or lazy) reads or flips.
pub(crate) struct PoolCtl<'a> {
    /// Items collected so far: the reference collection (eager) or the sum
    /// over collected files (lazy).
    pub(crate) total_items: usize,
    /// Serial-phase designate: lowest alive index.
    pub(crate) designate: usize,
    /// Global -x/--maxfail: once tripped, dispatch halts and every alive
    /// worker is told stop_run: it finishes the test in flight and starts
    /// nothing more, its queued items (held lookahead included) unrun.
    pub(crate) stopping: bool,
    /// Widened by the worker's report (CollectionDone / LazyReady) when
    /// `-x`/`--maxfail` comes from ini `addopts` / PYTEST_ADDOPTS, which the
    /// argv parse can't see.
    pub(crate) maxfail: Option<u64>,
    pub(crate) fail_count: MaxfailCount<'a>,
}

impl<'a> PoolCtl<'a> {
    pub(crate) fn new(maxfail: Option<u64>, quarantine: Option<&'a Quarantine>) -> Self {
        Self {
            total_items: 0,
            designate: 0,
            stopping: false,
            maxfail,
            fail_count: MaxfailCount::new(quarantine),
        }
    }

    /// Once `-x` / `--maxfail` is reached, stop the run: every alive worker
    /// finishes its test in flight and starts nothing more.
    pub(crate) fn trip_maxfail(&mut self, run: &mut Run, states: &mut [impl Slot]) {
        if self.maxfail.is_some_and(|limit| self.fail_count.n >= limit) && !self.stopping {
            self.stopping = true;
            run.stopped_after = Some(self.fail_count.n);
            stop_all(states);
        }
    }
}

#[cfg(test)]
mod tests {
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

    fn rep(outcome: &str, longrepr: Option<&str>) -> proto::Report {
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
}
