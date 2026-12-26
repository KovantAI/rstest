//! What the eager (`pool::run_pool`) and lazy (`pool::lazy::run_lazy_pool`)
//! event loops share: spawning the pool, the event handling that does not depend on
//! how items are named (an index there, a nodeid here), worker death, and the
//! wind-down into a [`PoolOutcome`]. Per-worker state is a shared
//! [`InFlight`](crate::scheduling::inflight::InFlight) with each loop's own
//! extras; dispatch and item bookkeeping stay in the loops.

use std::collections::HashSet;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::proto::{self, Event};
use crate::reporting::progress::{Mode, Progress};
use crate::reporting::report::Run;
use crate::reporting::sink::Sink;
use crate::scheduling::inflight::Finish;
use crate::scheduling::orchestrator::{self, PoolCtl, Slot};
use crate::scheduling::pool::{PoolConfig, PoolOutcome};
use crate::scheduling::worker::{EventReader, Worker};

/// One worker's events from one reader wakeup, tagged with its slot.
pub(crate) type Tagged = (usize, Vec<Result<Event>>);

/// Send the session command (`RunItemsSession` / `RunLazySession`) to an
/// already-spawned worker and start its reader thread for slot `idx`. Used for
/// the initial pool (spawned by [`Worker::spawn_pool`], fork-prewarmed when
/// asked) and by [`spawn_session`].
pub(crate) fn start_session(
    mut worker: Worker,
    idx: usize,
    session: &proto::Command,
    tx: &mpsc::Sender<Tagged>,
) -> Result<Worker> {
    worker.send(session)?;
    spawn_reader(worker.take_reader()?, idx, tx);
    Ok(worker)
}

/// Crash respawn: one fresh, independently spawned worker for slot `idx`.
pub(crate) fn spawn_session(
    python: &std::path::Path,
    idx: usize,
    n: usize,
    env: &crate::scheduling::worker::WorkerEnv,
    session: &proto::Command,
    tx: &mpsc::Sender<Tagged>,
) -> Result<Worker> {
    start_session(
        Worker::spawn(python, Some((idx, n)), env)?,
        idx,
        session,
        tx,
    )
}

/// Start slot `idx`'s reader thread: one channel send per wakeup, carrying
/// every event already read off the pipe (see [`EventReader::recv_batch`]).
/// Ends after `Done` or an error, or once the loop is gone.
pub(crate) fn spawn_reader(mut reader: EventReader, idx: usize, tx: &mpsc::Sender<Tagged>) {
    let tx = tx.clone();
    std::thread::spawn(move || loop {
        let batch = reader.recv_batch();
        let done = matches!(batch.last(), Some(Ok(Event::Done { .. }) | Err(_)));
        if tx.send((idx, batch)).is_err() || done {
            break;
        }
    });
}

/// What [`PoolRun::next`] got. Lives one loop turn; boxing the event would
/// cost an allocation per report on the hot path.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Next {
    Event(usize, Result<Event>),
    /// Nothing arrived within the wait.
    Timeout,
    /// Interrupted (already handled) or every reader gone: leave the loop.
    Stop,
}

/// The state both loops carry, and the steps they share.
pub(crate) struct PoolRun {
    /// Kept alive for respawns: a loop ends on its own `Done` count, never on
    /// channel disconnect.
    pub(crate) tx: mpsc::Sender<Tagged>,
    rx: mpsc::Receiver<Tagged>,
    /// The rest of the last batch received, handed out one per [`next`].
    pending: (usize, std::vec::IntoIter<Result<Event>>),
    pub(crate) run: Run,
    pub(crate) prog: Progress,
    pub(crate) fixtures: Vec<proto::FixtureStat>,
    pub(crate) warnings: Vec<proto::WarningEntry>,
    pub(crate) statuses: Vec<i32>,
    /// pytest's cache dir, from the first worker to report it.
    pub(crate) cache_dir: Option<String>,
    pub(crate) sources: crate::scheduling::durations::Collected,
    pub(crate) spawn_start: Instant,
    /// A worker died with the restart budget spent: its items moved to
    /// survivors, and anything left unrun at the end is reported as not run.
    pub(crate) lost_worker: bool,
    restarts_left: usize,
    done_workers: usize,
    peak_rss: Option<u64>,
    warm_record: crate::scheduling::warm::Record,
    /// "Pool ready" = every initial worker has emitted its first event
    /// (imported its core and started collecting): the startup window
    /// `--fork-pool` shrinks. Timing the spawn call instead would be unfair:
    /// the plain path returns before its workers import (paid off-thread),
    /// while the zygote blocks on the shared import.
    ready_workers: HashSet<usize>,
    startup_seconds: f64,
    fork_prewarmed: bool,
    n: usize,
}

impl PoolRun {
    /// Spawn the pool (fork-prewarmed off one zygote when asked, on Unix) and
    /// start each worker's session with `start`.
    pub(crate) fn start<S>(
        cfg: &PoolConfig,
        track_durations: bool,
        sink: &mut Sink,
        start: impl Fn(Worker, usize, &mpsc::Sender<Tagged>) -> Result<S>,
    ) -> Result<(Self, Vec<S>)> {
        let (tx, rx) = mpsc::channel::<Tagged>();
        let spawn_start = Instant::now();
        let workers = Worker::spawn_pool(cfg.python, cfg.n, cfg.worker_env, cfg.fork_prewarm)?;
        // What actually happened, not what was asked: spawn_pool falls back to
        // plain spawns when the zygote can't get its fds.
        let fork_prewarmed = workers.first().is_some_and(Worker::is_forked);
        let mut states = Vec::new();
        for (idx, worker) in workers.into_iter().enumerate() {
            states.push(start(worker, idx, &tx)?);
        }
        let mut run = Run::default();
        run.track_phase_durations = track_durations;
        let mut prog = Progress::default();
        // Json mode keeps stdout pure NDJSON: the footer's ANSI repaint would
        // corrupt the stream on a TTY, so skip it.
        if cfg.mode != Mode::Json {
            prog.enable_footer(cfg.n, sink.palette().live());
        }
        prog.set_mode(cfg.mode);
        let pr = Self {
            tx,
            rx,
            pending: (0, Vec::new().into_iter()),
            run,
            prog,
            fixtures: Vec::new(),
            warnings: Vec::new(),
            statuses: Vec::new(),
            cache_dir: None,
            sources: Default::default(),
            spawn_start,
            lost_worker: false,
            restarts_left: cfg.n.max(4),
            done_workers: 0,
            peak_rss: None,
            warm_record: Default::default(),
            ready_workers: HashSet::new(),
            startup_seconds: 0.0,
            fork_prewarmed,
            n: cfg.n,
        };
        Ok((pr, states))
    }

    /// Wait up to `wait` for the next event. SIGINT/SIGTERM is checked before
    /// the event is handled (the signal usually reached the workers too, and
    /// their dying must not read as crashes to respawn): the workers are
    /// stopped, exit status 2 (pytest's INTERRUPTED) recorded, and `Stop`
    /// returned for the normal wind-down. `running` names slot i's in-flight
    /// test.
    pub(crate) fn next<S: Slot>(
        &mut self,
        wait: Duration,
        sink: &mut Sink,
        states: &mut [S],
        running: impl Fn(usize, &S) -> Option<String>,
    ) -> Next {
        let received = match self.pending.1.next() {
            Some(event) => Ok(event),
            None => self.rx.recv_timeout(wait).map(|(idx, batch)| {
                // First response from an initial worker (an event or a startup
                // crash): once all n have responded the pool is warm.
                if self.ready_workers.len() < self.n
                    && self.ready_workers.insert(idx)
                    && self.ready_workers.len() == self.n
                {
                    self.startup_seconds = self.spawn_start.elapsed().as_secs_f64();
                }
                self.pending = (idx, batch.into_iter());
                // A reader never sends an empty batch.
                self.pending.1.next().expect("non-empty event batch")
            }),
        };
        if let Some(sig) = crate::scheduling::interrupt::requested() {
            orchestrator::interrupt_all(sink, &mut self.run, &mut self.prog, states, running, sig);
            self.statuses.push(2);
            return Next::Stop;
        }
        match received {
            Ok(event) => Next::Event(self.pending.0, event),
            Err(mpsc::RecvTimeoutError::Timeout) => Next::Timeout,
            Err(mpsc::RecvTimeoutError::Disconnected) => Next::Stop,
        }
    }

    /// Idle tick: repaint the footer and kill workers stuck on one item too
    /// long.
    pub(crate) fn tick(&mut self, sink: &mut Sink, states: &mut [impl Slot]) {
        self.prog.tick(sink);
        orchestrator::watchdog_tick(sink, states);
    }

    /// A final report (not one buffered for a rerun): count it toward
    /// `-x`/`--maxfail`, show it, record it, and stop the run once the limit
    /// is reached. `on_new_failure` runs when it counted as a new failure.
    pub(crate) fn report(
        &mut self,
        ctl: &mut PoolCtl,
        states: &mut [impl Slot],
        idx: usize,
        r: proto::Report,
        sink: &mut Sink,
        on_new_failure: impl FnOnce(),
    ) {
        let counted = ctl.fail_count.n;
        ctl.fail_count.record(&r);
        if ctl.fail_count.n > counted {
            on_new_failure();
        }
        self.prog.on_report(sink, Some(idx), &r);
        sink.emit_report(Some(idx), &r);
        self.run.record(Some(idx), r);
        ctl.trip_maxfail(&mut self.run, states);
    }

    /// Settle a done item's attempt ([`InFlight::finish`]): record a final one
    /// (its failure counts toward `-x`/`--maxfail`, which may stop the run).
    /// Returns the item when it must run again, for the caller to requeue.
    ///
    /// [`InFlight::finish`]: crate::scheduling::inflight::InFlight::finish
    pub(crate) fn settle<K>(
        &mut self,
        ctl: &mut PoolCtl,
        states: &mut [impl Slot],
        idx: usize,
        finish: Option<Finish<K>>,
        sink: &mut Sink,
    ) -> Option<K> {
        match finish? {
            Finish::Requeue(key) => Some(key),
            Finish::Finalize(attempt) => {
                orchestrator::finalize_attempt(
                    sink,
                    &mut self.run,
                    &mut self.prog,
                    &mut ctl.fail_count,
                    idx,
                    attempt,
                );
                ctl.trip_maxfail(&mut self.run, states);
                None
            }
        }
    }

    /// A collection error. Every worker that collects the file reports it;
    /// it is shown once.
    pub(crate) fn collect_error(&mut self, path: String, longrepr: String, sink: &mut Sink) {
        if self.run.collect_error(path.clone(), longrepr.clone()) {
            self.prog.on_collect_error(sink, &path, &longrepr);
            sink.emit_collect_error(&path, &longrepr);
        }
    }

    /// A worker's session ended (`Event::Done`): fold its exit status and
    /// what it imported. Returns whether every worker is now done. The caller
    /// marks the slot dead and re-homes what it still held.
    pub(crate) fn on_done(&mut self, done: Event) -> bool {
        let Event::Done {
            exitstatus,
            peak_rss,
            imported,
            sys_path,
            coverage,
            rewrite,
            env,
        } = done
        else {
            unreachable!("on_done takes a Done event")
        };
        self.statuses.push(exitstatus);
        self.peak_rss = self.peak_rss.max(peak_rss);
        self.warm_record.merge(imported, sys_path, coverage);
        self.warm_record.rewrite.extend(rewrite);
        self.warm_record.env.extend(env);
        self.worker_finished()
    }

    fn worker_finished(&mut self) -> bool {
        self.done_workers += 1;
        self.done_workers == self.n
    }

    /// Whether a dead worker gets a replacement: it got far enough to have a
    /// session (`started`), and the restart budget lasts.
    pub(crate) fn restartable(&self, started: bool) -> bool {
        started && self.restarts_left > 0
    }

    /// Replace dead worker `idx` with `respawn`'s, after the caller re-homed
    /// its items.
    pub(crate) fn respawn<S: Slot>(
        &mut self,
        idx: usize,
        states: &mut [S],
        sink: &mut Sink,
        respawn: impl FnOnce(&mpsc::Sender<Tagged>) -> Result<S>,
    ) -> Result<()> {
        self.restarts_left -= 1;
        sink.warn(&format!(
            "rstest: worker gw{idx} crashed; respawning ({} restarts left)",
            self.restarts_left
        ));
        // Reap the old worker in place BEFORE spawning its replacement. A
        // death also fires on a decode error (the child may still be alive,
        // running tests against a closed pipe) and on watchdog kills; `Child`'s
        // drop neither kills nor waits, so an alive child would orphan and an
        // exited one become a `<defunct>` zombie. Reaping first means a spawn
        // error `?`-returning can't leave the old child un-reaped.
        states[idx].reap_dead();
        states[idx] = respawn(&self.tx)?;
        Ok(())
    }

    /// Retire dead worker `idx` for good (restart budget spent), after the
    /// caller re-homed its items: it counts as pytest's INTERNAL_ERROR, and a
    /// lost serial designate passes to the lowest slot still `listening`
    /// (with none left the serial items are swept up as not run after the
    /// loop). Returns whether every worker is now done.
    pub(crate) fn retire<S: Slot>(
        &mut self,
        idx: usize,
        e: &anyhow::Error,
        states: &mut [S],
        designate: &mut usize,
        listening: impl Fn(&S) -> bool,
    ) -> bool {
        self.lost_worker = true;
        self.run.collect_error(
            format!("<worker gw{idx}>"),
            format!("worker terminated unexpectedly: {e:#}"),
        );
        self.statuses.push(3);
        // Reap now (a decode error can leave the child alive) rather than let
        // it linger as a zombie until the end-of-run wait. The slot stays.
        states[idx].reap_dead();
        if idx == *designate {
            if let Some(next) = states.iter().position(&listening) {
                *designate = next;
            }
        }
        self.worker_finished()
    }

    /// Wind down: send every worker `Shutdown` (the caller reaps them after
    /// the post-run saves, so N interpreter teardowns overlap that work) and
    /// settle the exit status. Mode-specific outcome fields are left empty
    /// for the caller to fill.
    pub(crate) fn finish(
        self,
        mut workers: Vec<Worker>,
        reruns: u32,
        collect_aborted: bool,
    ) -> PoolOutcome {
        for w in &mut workers {
            let _ = w.send(&proto::Command::Shutdown);
        }
        let retried = reruns > 0 || !self.run.flaky.is_empty();
        let exitstatus = orchestrator::finalize_exit(
            &self.statuses,
            self.run.all_passed(),
            retried,
            collect_aborted,
            self.run.stopped_after.is_some(),
        );
        // pytest.exit(): its returncode is the run's exit code, as under pytest.
        let exitstatus = self
            .run
            .session_exit
            .as_ref()
            .map_or(exitstatus, |x| x.returncode);
        PoolOutcome {
            run: self.run,
            prog: self.prog,
            fixtures: self.fixtures,
            fixture_groups: Vec::new(),
            warnings: self.warnings,
            cache_dir: self.cache_dir,
            exitstatus,
            collection_hash: None,
            collection_size: 0,
            startup_seconds: self.startup_seconds,
            peak_rss: self.peak_rss,
            fork_prewarmed: self.fork_prewarmed,
            warm_record: self.warm_record,
            warm: None,
            sources: self.sources,
            collect_seconds: None,
            lazy: false,
            exiting: workers,
        }
    }
}
