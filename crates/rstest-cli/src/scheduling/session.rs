//! The single pytest session: `-n 0/1` (byte-exact, pytest's own terminal) and
//! passthrough (`-s`/`--pdb`/`--co`/`--debug`, inherited stdio). One worker runs
//! the whole session in its own order; the orchestrator folds its events into
//! the same [`pool::PoolOutcome`] the pools return.

use anyhow::Result;

use super::interrupt;
use super::orchestrator::{self, Dedup};
use super::{pool, worker};
use crate::proto;
use crate::reporting::sink::Sink;
use crate::reporting::{progress, report};

/// Run the whole session in one worker. `passthrough` hands the console to the
/// child (no progress, default SIGINT action); otherwise the session survives
/// SIGINT/SIGTERM and the deadline ([`SingleWorkerInterrupts`]).
/// `track_durations` is `--durations`; `record_peak` keeps the worker's peak
/// RSS for the next memory-aware `-n auto`. `cfg` supplies python, args, mode
/// and worker env; its pool-only fields are ignored.
pub(crate) fn run_session(
    cfg: &pool::PoolConfig<'_>,
    passthrough: bool,
    track_durations: bool,
    record_peak: bool,
    sink: &mut Sink,
) -> Result<pool::PoolOutcome> {
    let pool::PoolConfig {
        python,
        args,
        mode,
        worker_env,
        ..
    } = *cfg;
    // Byte-exact output: pytest's own terminal writer prints.
    let io = if passthrough || mode == progress::Mode::Pytest {
        worker::Stdio::Inherit
    } else {
        worker::Stdio::Null
    };
    // A child sharing stdout must not overtake lines still buffered here.
    sink.flush_now();
    let mut w = worker::Worker::spawn_with_io(python, None, io, worker_env)?;
    // Byte-exact session: survive SIGINT/SIGTERM so the reports are
    // still written (see `SingleWorkerInterrupts`). Passthrough (`-s`,
    // `--pdb`) keeps the default action: there the child owns the
    // console and a debugger uses Ctrl-C itself.
    let interrupts = (!passthrough).then(|| SingleWorkerInterrupts::install(w.pid()));
    w.send(&proto::Command::RunTests {
        args: args.to_vec(),
    })?;
    let mut run = report::Run::default();
    run.track_phase_durations = track_durations;
    let mut prog = progress::Progress::default();
    prog.set_mode(mode);
    let mut fixtures: Vec<proto::FixtureStat> = Vec::new();
    let mut warnings: Vec<proto::WarningEntry> = Vec::new();
    let mut session_died = false;
    // Failed attempts of flaky-marked tests the session retried
    // (outcome `rerun`), per nodeid: see `mark_session_flaky`.
    let mut reruns_seen: Vec<String> = Vec::new();
    let mut session_peak: Option<u64> = None;
    let exitstatus = loop {
        // No idle tick here: flush buffered output before blocking, so a
        // reader is not a burst behind while a slow test runs.
        if !w.has_buffered_events() {
            sink.flush_now();
        }
        let event = match w.recv() {
            Ok(event) => event,
            // The session died under the signal (a process-group
            // SIGTERM reaches the child too, and Python's default
            // action kills it): keep what it reported and wind down
            // as INTERRUPTED.
            Err(e) => match interrupt::requested() {
                Some(sig) if interrupts.is_some() => {
                    sink.warn(&format!(
                        "rstest: interrupted by {}; the pytest session stopped \
                         before its summary",
                        interrupt::name(sig)
                    ));
                    session_died = true;
                    break 2; // pytest INTERRUPTED
                }
                _ => return Err(e),
            },
        };
        if let proto::Event::Done {
            peak_rss: Some(p), ..
        } = &event
        {
            session_peak = Some(*p);
        }
        if let (proto::Event::Interrupted {}, Some(i)) = (&event, &interrupts) {
            i.session_got_sigint();
        }
        if let proto::Event::Report(r) = &event {
            if r.outcome == "rerun" {
                // A retried attempt: pytest's own terminal shows it
                // (`R`, `N rerun`); the run record keeps the final one.
                reruns_seen.push(r.nodeid.clone());
                continue;
            }
        }
        if let Some(code) = fold_run_event(
            event,
            passthrough,
            &mut run,
            &mut prog,
            &mut fixtures,
            &mut warnings,
            sink,
        ) {
            break code;
        }
    };
    // The deadline stopped a session that still wound down on its own:
    // say why, as the pools do.
    if !session_died && interrupts.is_some() && interrupt::requested() == Some(interrupt::DEADLINE)
    {
        sink.warn(&format!(
            "rstest: interrupted by {}; stopped the pytest session",
            interrupt::name(interrupt::DEADLINE)
        ));
    }
    // Stop forwarding before the child is reaped (its pid is then free
    // for reuse), and restore the default handlers.
    drop(interrupts);
    mark_session_flaky(&mut run, reruns_seen);
    // Reaped after the post-run saves (see `PoolOutcome::exiting`).
    let exiting = if session_died {
        w.reap();
        Vec::new()
    } else {
        w.send(&proto::Command::Shutdown)?;
        vec![w]
    };
    Ok(pool::PoolOutcome {
        fixture_groups: Vec::new(),
        run,
        prog,
        fixtures,
        warnings,
        cache_dir: None,
        exitstatus,
        // Single-worker path never shards (resolve_shard rejects it).
        collection_hash: None,
        collection_size: 0,
        // A single session reports no collection; the duration cache
        // falls back to its saved rootdir and current file contents.
        sources: Default::default(),
        // No worker pool spawned here (one passthrough worker).
        startup_seconds: 0.0,
        fork_prewarmed: false,
        warm_record: Default::default(),
        warm: None,
        // Recorded only when `-n auto` chose this one session (as when
        // memory capped it at 1): then it is the worker's peak, and a
        // later run on more memory can size up from it. An explicit
        // `-n 0` runs the whole suite in one process, a peak that
        // would undersize the next parallel run.
        peak_rss: session_peak.filter(|_| record_peak),
        // One session collects once; nothing a lazy pool would save.
        collect_seconds: None,
        lazy: false,
        exiting,
    })
}

/// SIGINT/SIGTERM during the byte-exact single-worker session. With the
/// default action the orchestrator died on Ctrl-C while pytest, in the same
/// process group, was still printing its KeyboardInterrupt summary: exit by
/// signal, output cut off, no `--report-json`/`--junitxml`.
///
/// While installed, the signal is only recorded (see
/// [`crate::scheduling::interrupt`]); the orchestrator keeps reading the
/// session, which ends with pytest's own INTERRUPTED (2), then writes the
/// reports as usual. SIGINT is forwarded only when the session does not say
/// it got one within [`SIGINT_GRACE`]: Ctrl-C and a CI runner's cancel signal
/// the whole process group, so pytest already has it (and reports
/// `Interrupted` from its KeyboardInterrupt hook), and a second SIGINT would
/// abort pytest's teardown and summary. Silence means it went to our pid alone
/// (`kill -INT PID`), even while a test hangs: pass it on. SIGTERM is
/// forwarded to the session as SIGINT: `kill PID` and job timeouts often
/// target only our pid, and Python has no clean SIGTERM unwinding. When the group got SIGTERM
/// too, the child is already gone and the caller winds down from what it
/// reported. A second signal still exits at once.
pub(crate) struct SingleWorkerInterrupts {
    _guard: interrupt::Guard,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The session reported a SIGINT of its own (see
    /// [`Self::session_got_sigint`]).
    got_sigint: std::sync::Arc<std::sync::atomic::AtomicBool>,
    forwarder: Option<std::thread::JoinHandle<()>>,
}

/// How long after our SIGINT the session has to report one of its own (a
/// group-wide signal reaches it at the same time) before it is passed on.
#[cfg(unix)]
const SIGINT_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

/// How long the session has to stop after the deadline's SIGINT before it is
/// killed: enough for pytest's summary, short of a CI job limit.
#[cfg(unix)]
const DEADLINE_KILL_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// Signal the single session. The pid is our unreaped child (the caller drops
/// [`SingleWorkerInterrupts`], joining its thread, before reaping it), so it
/// cannot have been recycled.
#[cfg(unix)]
fn signal_child(pid: u32, sig: libc::c_int) {
    // SAFETY: sending a signal touches no memory.
    unsafe { libc::kill(pid as libc::pid_t, sig) };
}

/// End the single session (Windows has no SIGINT to send it). Same pid
/// guarantee as [`signal_child`].
#[cfg(windows)]
fn terminate_child(pid: u32) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
    // SAFETY: the handle is checked, used once and closed.
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if !h.is_null() {
            TerminateProcess(h, 1);
            CloseHandle(h);
        }
    }
}

impl SingleWorkerInterrupts {
    pub(crate) fn install(child: Option<u32>) -> Self {
        use std::sync::atomic::AtomicBool;
        let guard = interrupt::Guard::install();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let got_sigint = std::sync::Arc::new(AtomicBool::new(false));
        let forwarder = child.map(|pid| {
            let stop = std::sync::Arc::clone(&stop);
            let got_sigint = std::sync::Arc::clone(&got_sigint);
            std::thread::spawn(move || {
                use interrupt::{requested, DEADLINE};
                use std::sync::atomic::Ordering::SeqCst;
                #[cfg(not(unix))]
                let _ = &got_sigint;
                // When our SIGINT was seen; None until one arrives.
                #[cfg(unix)]
                let mut sigint: Option<std::time::Instant> = None;
                // When the deadline's SIGINT went to the session.
                #[cfg(unix)]
                let mut nudged: Option<std::time::Instant> = None;
                while !stop.load(SeqCst) {
                    match requested() {
                        // A test stuck outside Python ignores SIGINT: past the
                        // grace, kill the session so the deadline holds.
                        #[cfg(unix)]
                        Some(DEADLINE) => match nudged {
                            None => {
                                signal_child(pid, libc::SIGINT);
                                nudged = Some(std::time::Instant::now());
                            }
                            Some(at) if at.elapsed() >= DEADLINE_KILL_GRACE => {
                                signal_child(pid, libc::SIGKILL);
                                return;
                            }
                            Some(_) => {}
                        },
                        // No SIGINT to send on Windows: end the session, and
                        // the caller winds down from what it reported.
                        #[cfg(windows)]
                        Some(DEADLINE) => {
                            terminate_child(pid);
                            return;
                        }
                        #[cfg(unix)]
                        Some(libc::SIGTERM) => {
                            signal_child(pid, libc::SIGINT);
                            return;
                        }
                        #[cfg(unix)]
                        Some(libc::SIGINT) => {
                            let at = sigint.get_or_insert_with(std::time::Instant::now);
                            if at.elapsed() >= SIGINT_GRACE && !got_sigint.load(SeqCst) {
                                signal_child(pid, libc::SIGINT);
                                return;
                            }
                        }
                        // Windows Ctrl+C / Ctrl+Break reach the session
                        // through the shared console on their own.
                        _ => {}
                    }
                    // Parked, not slept: Drop unparks so its join returns at once
                    // instead of waiting out the tick after the run.
                    std::thread::park_timeout(std::time::Duration::from_millis(50));
                }
            })
        });
        Self {
            _guard: guard,
            stop,
            got_sigint,
            forwarder,
        }
    }

    /// The session caught a SIGINT itself: never send it another.
    fn session_got_sigint(&self) {
        self.got_sigint
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Drop for SingleWorkerInterrupts {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(t) = self.forwarder.take() {
            t.thread().unpark();
            let _ = t.join();
        }
    }
}

/// Mark the tests a single session retried flaky when their final attempt
/// passed, as the pool does. The session retries `@pytest.mark.flaky` tests
/// itself (rstest's own reruns, or pytest-rerunfailures when installed) and
/// reports each retried attempt with outcome `rerun`; `reruns` holds one
/// nodeid per such attempt.
pub(crate) fn mark_session_flaky(run: &mut report::Run, reruns: Vec<String>) {
    let mut counts: std::collections::BTreeMap<String, u32> = std::collections::BTreeMap::new();
    for id in reruns {
        *counts.entry(id).or_default() += 1;
    }
    for (id, attempts) in counts {
        if run.tests().get(&id).is_some_and(|e| !e.any_phase_failed()) {
            run.mark_flaky(id, attempts);
        }
    }
}

/// Fold one worker event into the single-session accumulators (the byte-exact /
/// passthrough path). Returns `Some(exitstatus)` on `Done`.
/// Reports drive progress (suppressed under passthrough, whose IO is inherited)
/// and the run record; collect errors/skips, doctor fixtures, and warnings
/// accumulate. `CollectionDone` sets the progress total. Other scheduling /
/// lazy events are no-ops in a single session,
/// enumerated (not `_`) so a new event type forces a decision here.
pub(crate) fn fold_run_event(
    event: proto::Event,
    passthrough: bool,
    run: &mut report::Run,
    prog: &mut progress::Progress,
    fixtures: &mut Vec<proto::FixtureStat>,
    warnings: &mut Vec<proto::WarningEntry>,
    sink: &mut Sink,
) -> Option<i32> {
    match event {
        proto::Event::Report(r) => {
            if !passthrough {
                prog.on_report(sink, None, &r);
            }
            sink.emit_report(None, &r);
            run.record(None, r);
            None
        }
        proto::Event::CollectError { path, longrepr } => {
            prog.on_collect_error(sink, &path, &longrepr);
            sink.emit_collect_error(&path, &longrepr);
            run.collect_error(path, longrepr);
            None
        }
        e @ (proto::Event::DoctorFixtures { .. }
        | proto::Event::ScopeCosts { .. }
        | proto::Event::FixtureTimes { .. }
        | proto::Event::FixtureLeaks { .. }
        | proto::Event::TerminalSummary { .. }
        | proto::Event::Plugins { .. }
        | proto::Event::JunitCase { .. }
        | proto::Event::JunitSuite { .. }
        | proto::Event::Warnings { .. }
        | proto::Event::CollectSkip { .. }
        | proto::Event::LfRecollected { .. }) => {
            orchestrator::fold_bookkeeping(e, Dedup::Single, run, fixtures, warnings);
            None
        }
        proto::Event::CollectionDone {
            count, deselected, ..
        } => {
            // The single session reports its collected count so the dots and
            // -v renderers print pytest's `[ NN%]` column.
            prog.set_total(count as usize);
            run.cap_total = Some(count as usize);
            run.deselected = deselected;
            None
        }
        proto::Event::NodeInput { .. }
        | proto::Event::ItemStart { .. }
        | proto::Event::ItemDone { .. }
        | proto::Event::Stopped { .. }
        // Pool-only: a single session runs pytest's own loop, which handles
        // pytest.exit() itself.
        | proto::Event::SessionExit { .. }
        | proto::Event::LazyReady { .. }
        | proto::Event::FileCollected { .. }
        | proto::Event::ItemStartId { .. }
        | proto::Event::ItemDoneId { .. }
        | proto::Event::StoppedIds { .. }
        // Read by the session loop (`SingleWorkerInterrupts`).
        | proto::Event::Interrupted {} => None,
        proto::Event::Done { exitstatus, .. } => Some(exitstatus),
    }
}

#[cfg(test)]
mod tests;
