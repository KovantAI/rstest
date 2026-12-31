//! Concerns shared by the eager (`pool::run_pool`) and lazy
//! (`pool::lazy::run_lazy_pool`) orchestrator loops. Both loops keep their own
//! (divergent) dispatch model, but the crash/rerun/watchdog/wind-down/exit
//! paths are identical modulo the item-id type, so they live here as pure,
//! unit-testable helpers instead of two hand-kept copies.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use crate::proto;
use crate::reporting::progress::Progress;
use crate::reporting::report::Run;
use crate::reporting::sink::Sink;

/// The per-worker behavior the shared loop mechanics touch.
/// [`InFlight`](crate::scheduling::inflight::InFlight) implements it, so `watchdog_tick` / `stop_all` operate on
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
    /// The file's entries as written, in `file`'s pattern order.
    pub entries: Vec<String>,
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
    /// One session (`session::fold_run_event`): every event counts once.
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
        Event::TerminalSummary { text } => run.add_terminal_summary(text),
        Event::Plugins { dists } => run.plugins.extend(dists),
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
pub(crate) mod tests;
