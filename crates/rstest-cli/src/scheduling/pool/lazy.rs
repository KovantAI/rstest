//! Lazy-collection pool (D5 single-point collection, `--collect lazy`).
//!
//! Workers run sessions with NO initial collection pass; the orchestrator
//! orders FILES by cached duration and assigns them, each collected on
//! demand by EXACTLY ONE process (no mismatch class, no per-worker collect).
//!
//! Item identity on the wire is the NODEID: lazy workers share no index
//! space. Reruns, crash redistribution, and the serial phase travel as
//! RunIds; a worker re-collects the relevant FILE for an unseen nodeid.
//!
//! DISPATCH: chunks go back via RunIds, normally to the owner (items cached
//! there). Once files run out an idle worker STEALS from the longest queue
//! (one re-collection; see [`Steal`]); else giant parametrize-heavy files pin
//! single workers.
//!
//! --dist loadscope/loadgroup need cross-file consolidation over a global
//! id list, which lazy mode never builds; they are rejected at the CLI.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::proto::{self, Event};
use crate::reporting::sink::Sink;
use crate::scheduling::inflight::InFlight;
use crate::scheduling::orchestrator::{self, Dedup, PoolCtl};
use crate::scheduling::ordering::SLOW_THRESHOLD_SECS;
use crate::scheduling::pool::PoolOutcome;
use crate::scheduling::pool_run::{spawn_session, start_session, Next, PoolRun};
use crate::scheduling::reruns::Reruns;

type WorkerState = InFlight<String, Lazy>;

/// What only the lazy pool tracks per worker, beside the shared [`InFlight`].
#[derive(Default)]
struct Lazy {
    /// Sent LazyReady.
    ready: bool,
    /// File paths assigned and not yet collected (reclaimed on crash).
    uncollected_files: Vec<String>,
    /// Ids collected by this worker, not yet dispatched anywhere
    /// (dispatch prefers the owner - items are cached there).
    own_queue: VecDeque<String>,
    /// How many of `own_queue`'s ids another worker may steal (see
    /// [`stealable`]), kept as ids come and go: picking a victim must not
    /// scan every queue on every event (packaging: 50k-id queues, 730s).
    stealable: usize,
}

/// A file at least `1 / POLE_SHARE` of a worker's share of the cached time is
/// a long pole and goes first. Measured 2026-11-17, warm cache, against the
/// all-by-weight order: 16 kept pandas (`-n 8`) at 35.5s against 36.2s and cut
/// agent-platform-backend (14 workers) from 65.1s to 52.7s; 4 cut that suite
/// to 49.3s but cost pandas 2.6s (only 2 of its files counted as poles, so its
/// many medium files started late), 8 sat in between.
const POLE_SHARE: usize = 16;

/// Order files for dispatch: the long poles first, biggest first, so they
/// can't end the run late; every other file in path order (the walk's), so
/// neighbouring files, which tend to share imports and fixtures, reach the
/// same worker. A long pole is a file whose cached total is at least
/// `total / (POLE_SHARE * workers)`. Sorting every file by weight scattered
/// related files over all workers, so each paid their one-time setup.
/// Returns cwd-relative paths (what workers are sent), the known totals by
/// path, and the over-share files (see [`Steal::OverShare`]) as nodeid file
/// parts (rootdir-relative, what the ids workers collect start with).
fn order_files(
    files: Vec<PathBuf>,
    cache: &HashMap<String, f64>,
    cwd: &Path,
    root: &Path,
    workers: usize,
) -> (Vec<String>, HashMap<String, f64>, HashSet<String>) {
    // The duration cache keys on nodeids relative to the rootdir; group
    // totals by the file prefix.
    let mut totals: HashMap<String, f64> = HashMap::new();
    for (id, secs) in cache {
        let file = crate::text::nodeid_file(id);
        *totals.entry(file.to_string()).or_insert(0.0) += secs;
    }
    let mut weights: HashMap<String, f64> = HashMap::new();
    let mut walked: Vec<String> = Vec::new();
    let mut by_key: Vec<(String, f64)> = Vec::new();
    for f in files {
        let rel = crate::scheduling::durations::file_key(&f, cwd, cwd);
        let key = crate::scheduling::durations::file_key(&f, cwd, root);
        if let Some(&t) = totals.get(&key) {
            weights.insert(rel.clone(), t);
            by_key.push((key, t));
        }
        walked.push(rel);
    }
    let share = by_key.iter().map(|(_, c)| c).sum::<f64>() / workers.max(1) as f64;
    let over_share = by_key
        .into_iter()
        .filter(|&(_, t)| is_over_share(t, share))
        .map(|(key, _)| key)
        .collect();
    let cut = weights.values().sum::<f64>() / (POLE_SHARE * workers.max(1)) as f64;
    let is_pole = |f: &String| weights.get(f).is_some_and(|&w| w > 0.0 && w >= cut);
    let mut poles: Vec<String> = walked.iter().filter(|f| is_pole(f)).cloned().collect();
    poles.sort_by(|a, b| weights[b].total_cmp(&weights[a]));
    let rest = walked.into_iter().filter(|f| !is_pole(f));
    let order = poles.into_iter().chain(rest).collect();
    (order, weights, over_share)
}

/// How far over the fair share a file's cached call time must be before
/// [`Steal::OverShare`] splits it: a fast suite's millisecond timings are
/// noise, and splitting a file costs one more collection of it. Call time
/// only, not the untimed per-test cost: a file of many sub-millisecond tests
/// is collection-bound, and every worker that takes part of it collects the
/// whole file again (packaging's 52k-test file at `-n 8`: 17s whole, 33s
/// split, 5.6s under full collection).
pub(crate) const OVER_SHARE_MIN_EXCESS_SECS: f64 = 1.0;

/// Whether a file of `secs` cached call time is over the fair share `share`.
fn is_over_share(secs: f64, share: f64) -> bool {
    secs - share >= OVER_SHARE_MIN_EXCESS_SECS
}

/// How many of `n` workers a lazy run can keep busy. A file occupies one
/// worker, unless it is over the fair share and may be split: then as many as
/// its time holds of its longest test, since more would only wait for that
/// one. Capping at the file count alone ran langgraph's libs/checkpoint (6
/// files, one with 16 tests of 8s) on 6 of its 8 workers, 25s against 18s.
pub fn usable_workers(
    n: usize,
    files: &[PathBuf],
    cache: &HashMap<String, f64>,
    cwd: &Path,
    root: &Path,
    steal: Steal,
) -> usize {
    let cap = files.len().max(1);
    if n <= cap || steal == Steal::None {
        return n.min(cap);
    }
    let (_, _, over_share) = order_files(files.to_vec(), cache, cwd, root, n);
    // Over-share file -> (total, longest test) seconds.
    let mut heavy: HashMap<&str, (f64, f64)> = HashMap::new();
    for (id, &secs) in cache {
        let file = crate::text::nodeid_file(id);
        if over_share.contains(file) {
            let (total, longest) = heavy.entry(file).or_default();
            *total += secs;
            *longest = longest.max(secs);
        }
    }
    let extra: usize = heavy
        .values()
        .map(|(total, longest)| (total / longest).ceil() as usize - 1)
        .sum();
    n.min(cap + extra)
}

/// An over-share file's ids for dispatch: its long tests first, longest
/// first, each followed by one of the others; what is left keeps its order.
/// In file order a long test late in the file started late and ended the run
/// alone (aiohttp: a 55s test in a 150s file, lazy 81s against full 67s). The
/// test in between is the worker's lookahead (see [`SINGLE_IN_FLIGHT`]): a
/// second long test there would wait out the first while other workers idle.
fn longest_first(ids: Vec<String>, durations: &HashMap<String, f64>) -> Vec<String> {
    let secs = |id: &String| durations.get(id).copied().unwrap_or(0.0);
    let (mut long, rest): (Vec<String>, Vec<String>) = ids
        .into_iter()
        .partition(|id| secs(id) >= SLOW_THRESHOLD_SECS);
    long.sort_by(|a, b| secs(b).total_cmp(&secs(a)));
    let mut rest = rest.into_iter();
    let mut out = Vec::with_capacity(long.len() + rest.len());
    for id in long {
        out.push(id);
        out.extend(rest.next());
    }
    out.extend(rest);
    out
}

/// When an idle worker may take collected ids from another worker's queue
/// (only once no files are left to assign). Taking ids moves part of a file
/// to a worker that collects it again, which breaks file affinity for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Steal {
    /// Any file (explicit `--dist load`).
    All,
    /// Only files whose cached time is over the fair share (total / workers)
    /// by at least [`OVER_SHARE_MIN_EXCESS_SECS`], the default: one such file
    /// would otherwise set the run's wall time on the worker that collected
    /// it, while every other file keeps strict affinity.
    OverShare,
    /// Never (explicit `--dist loadfile`): strict file affinity, the remedy
    /// for order-dependent suites.
    None,
}

/// Files per RunFiles: a quarter of a fair share of what's left, by cached
/// seconds where known, else by count (the cap either way). By count alone,
/// heaviest-first order gave the first worker to ask the heaviest files in
/// one batch (pandas: 28 files, 40% of the tests). The worker collects a
/// batch in one `perform_collect`, which lists every directory on the way,
/// so one file per call is quadratic in files per directory; the shrinking
/// batches keep the tail balanced.
fn file_batch(queue: &VecDeque<String>, weights: &HashMap<String, f64>, workers: usize) -> usize {
    let parts = workers.max(1) * 4;
    let share = queue.iter().filter_map(|f| weights.get(f)).sum::<f64>() / parts as f64;
    let mut take = 0;
    let mut acc = 0.0;
    for f in queue.iter().take(queue.len().div_ceil(parts)) {
        if take > 0 && share > 0.0 && acc >= share {
            break;
        }
        acc += weights.get(f).copied().unwrap_or(0.0);
        take += 1;
    }
    take
}

/// Whether a worker takes another file batch: nothing left to collect and
/// little left to run, counting its collected-but-undispatched ids. A busy
/// worker must not hoard files an idle one could collect: lazy keeps file
/// affinity for all but over-share files, so nothing moves them later (pandas: one worker sat
/// on 78k queued ids and kept taking files).
fn wants_files(uncollected: usize, own_queue: usize, outstanding: usize, chunk: usize) -> bool {
    uncollected == 0 && own_queue <= chunk && outstanding <= chunk
}

pub fn run_lazy_pool(
    cfg: &crate::scheduling::pool::PoolConfig,
    files: Vec<PathBuf>,
    // The run's duration cache (orders files, and an over-share file's tests,
    // longest first).
    duration_cache: &HashMap<String, f64>,
    // `--durations N` asked for: record per-phase timings for the report.
    track_durations: bool,
    // Which files an idle worker may split off another worker's queue.
    steal: Steal,
    // `--dist` name and `--shard` to record in the replay journal (`files` is
    // already the shard's).
    recorded_as: (&str, Option<(usize, usize)>),
    sink: &mut Sink,
) -> Result<PoolOutcome> {
    LazyLoop::start(
        cfg,
        files,
        duration_cache,
        track_durations,
        steal,
        recorded_as,
        sink,
    )?
    .run(sink)
}

/// What the loop does after an event.
enum Step {
    /// Run the after-event pass (file assignment, dispatch, release).
    Next,
    /// Wait for the next event straight away (a buffered rerun report).
    Skip,
    /// Every worker is done, or none is left to run the rest.
    Stop,
}

/// The lazy pool's event loop: what `run_lazy_pool` used to keep in locals,
/// with each worker event handled in its own method.
struct LazyLoop<'a> {
    cfg: &'a crate::scheduling::pool::PoolConfig<'a>,
    steal: Steal,
    recorded_as: (&'a str, Option<(usize, usize)>),
    session: proto::Command,
    pr: PoolRun,
    states: Vec<WorkerState>,
    file_queue: VecDeque<String>,
    file_weights: HashMap<String, f64>,
    over_share: HashSet<String>,
    durations: &'a HashMap<String, f64>,
    continue_on_collect_errors: bool,
    requeued: VecDeque<String>,
    serial: VecDeque<String>,
    /// Nodeid file -> the worker that collected it first (see CollectError).
    owner: HashMap<String, usize>,
    serial_active: bool,
    retry: Reruns<'a, String>,
    ctl: PoolCtl<'a>,
    collect_aborted: bool,
    /// Replay journaling, as in the eager pool: each worker's ordered item
    /// starts, keyed by nodeid, so `rstest replay` can re-pin this schedule
    /// on the eager pool. A one-worker run has no parallel schedule to
    /// reproduce.
    journaling: bool,
    recorder: crate::timeline::Recorder,
    /// Keep only the FIRST attempt of a rerun/redistributed id: replay runs
    /// with reruns off, so a duplicate entry would run the test twice.
    journaled: HashSet<String>,
    collect_skipped: HashSet<String>,
    /// Files no worker has reported collected yet. `file_queue` and the
    /// workers' own lists can't say: a stopping run drops what they held.
    uncollected: HashSet<String>,
    /// Distinct tests collected, for `shard-verify`.
    collected: u64,
}

impl<'a> LazyLoop<'a> {
    fn start(
        cfg: &'a crate::scheduling::pool::PoolConfig<'a>,
        files: Vec<PathBuf>,
        duration_cache: &'a HashMap<String, f64>,
        track_durations: bool,
        steal: Steal,
        recorded_as: (&'a str, Option<(usize, usize)>),
        sink: &mut Sink,
    ) -> Result<Self> {
        let n = cfg.n;
        let session = proto::Command::RunLazySession {
            args: cfg.args.to_vec(),
        };
        let (pr, states) = PoolRun::start(cfg, track_durations, sink, |w, idx, tx| {
            Ok(WorkerState::fresh(
                start_session(w, idx, &session, tx)?,
                Lazy::default(),
            ))
        })?;
        let cwd = std::env::current_dir()?;
        let (file_order, file_weights, over_share) =
            order_files(files, duration_cache, &cwd, &crate::cache::base_dir(), n);
        let journaling = n >= 2 && crate::replay::journaling_enabled();
        let recorder =
            crate::timeline::Recorder::new(if journaling { n } else { 0 }, pr.spawn_start);
        Ok(Self {
            uncollected: file_order.iter().cloned().collect(),
            collected: 0,
            cfg,
            steal,
            recorded_as,
            session,
            pr,
            states,
            file_queue: file_order.into(),
            file_weights,
            over_share,
            durations: duration_cache,
            continue_on_collect_errors: cfg
                .args
                .iter()
                .any(|a| a == "--continue-on-collection-errors"),
            requeued: VecDeque::new(),
            serial: VecDeque::new(),
            owner: HashMap::new(),
            serial_active: false,
            retry: Reruns::new(cfg.reruns, cfg.only_rerun, cfg.known_flaky),
            // Lazy never reorders by flake history; quarantine only shapes
            // the -x / --maxfail count.
            ctl: PoolCtl::new(cfg.maxfail, cfg.quarantine),
            collect_aborted: false,
            journaling,
            recorder,
            journaled: HashSet::new(),
            collect_skipped: HashSet::new(),
        })
    }

    fn run(mut self, sink: &mut Sink) -> Result<PoolOutcome> {
        // SIGINT/SIGTERM: stop the workers and fall through to the wind-down,
        // as in the eager pool.
        let _interrupt = crate::scheduling::interrupt::Guard::install();
        loop {
            let Some((idx, event)) = self.next_event(sink) else {
                break;
            };
            let step = match event {
                Ok(Event::Report(r)) => self.on_report(idx, r, sink),
                Ok(Event::CollectError { path, longrepr }) => {
                    self.on_collect_error(idx, path, longrepr, sink)
                }
                Ok(e @ (Event::DoctorFixtures { .. }
                | Event::ScopeCosts { .. }
                | Event::FixtureTimes { .. }
                | Event::FixtureLeaks { .. }
                | Event::TerminalSummary { .. }
                | Event::Plugins { .. }
                | Event::JunitCase { .. }
                | Event::JunitSuite { .. }
                | Event::Warnings { .. }
                | Event::CollectSkip { .. }
                | Event::LfRecollected { .. })) => {
                    orchestrator::fold_bookkeeping(
                        e,
                        Dedup::Lazy {
                            idx,
                            skipped: &mut self.collect_skipped,
                        },
                        &mut self.pr.run,
                        &mut self.pr.fixtures,
                        &mut self.pr.warnings,
                    );
                    Step::Next
                }
                Ok(Event::LazyReady {
                    cache_dir,
                    rootdir,
                    maxfail,
                }) => self.on_ready(idx, cache_dir, rootdir, maxfail),
                Ok(Event::FileCollected {
                    path,
                    ids,
                    serial,
                    flaky,
                    deselected,
                }) => self.on_file_collected(idx, path, ids, serial, flaky, deselected),
                Ok(Event::ItemStartId { id, timeout }) => self.on_item_start(idx, id, timeout, sink),
                Ok(Event::ItemDoneId { id }) => self.on_item_done(idx, id, sink),
                Ok(Event::StoppedIds { unrun }) => self.on_stopped(idx, unrun),
                Ok(Event::SessionExit { reason, returncode }) => {
                    self.on_session_exit(idx, reason, returncode)
                }
                Ok(done @ Event::Done { .. }) => self.on_done(idx, done),
                // Index-keyed events belong to the full pool mode; a lazy
                // session never emits them.
                Ok(Event::CollectionDone { .. })
                | Ok(Event::NodeInput { .. })
                | Ok(Event::ItemStart { .. })
                | Ok(Event::ItemDone { .. })
                | Ok(Event::Stopped { .. })
                // Single-session only.
                | Ok(Event::Interrupted {}) => Step::Next,
                Err(e) => self.on_crash(idx, e, sink)?,
            };
            match step {
                Step::Next => self.after_event(),
                Step::Skip => {}
                Step::Stop => break,
            }
        }
        Ok(self.finish(sink))
    }

    /// Wait for the next worker event, running the watchdog tick on each
    /// timeout. `None` = stop (interrupted).
    fn next_event(&mut self, sink: &mut Sink) -> Option<(usize, Result<Event>)> {
        loop {
            match self.pr.next(
                std::time::Duration::from_millis(500),
                sink,
                &mut self.states,
                |_, s| s.running.clone(),
            ) {
                Next::Event(idx, event) => {
                    self.recorder.seen(idx);
                    // A crash or pytest.exit() ends the test in flight.
                    if matches!(event, Err(_) | Ok(Event::SessionExit { .. })) {
                        self.recorder.done(idx);
                    }
                    return Some((idx, event));
                }
                Next::Timeout => self.pr.tick(sink, &mut self.states),
                Next::Stop => return None,
            }
        }
    }

    fn on_report(&mut self, idx: usize, r: proto::Report, sink: &mut Sink) -> Step {
        let s = &mut self.states[idx];
        if let Some(id) = &s.running {
            if self.retry.budget(id) > 0 {
                s.attempt_failed |= r.outcome == "failed";
                s.attempt.push(r);
                return Step::Skip;
            }
        }
        self.pr
            .report(&mut self.ctl, &mut self.states, idx, r, sink, || {});
        Step::Next
    }

    fn on_collect_error(
        &mut self,
        idx: usize,
        path: String,
        longrepr: String,
        sink: &mut Sink,
    ) -> Step {
        if self.states[idx].outstanding.contains(&path) {
            // A dispatched id its worker did not find when it collected
            // the file again (steal / redistribution): the file
            // parametrizes on run-time state (urllib3's test_wait.py, on
            // whether `select.poll` exists). Left in `outstanding` it
            // never resolved and the run hung; as a collect error it
            // aborted the run. Its first collector has it cached: run it
            // there.
            let states = &mut self.states;
            states[idx].outstanding.retain(|x| *x != path);
            let home = self
                .owner
                .get(crate::text::nodeid_file(&path))
                .copied()
                .filter(|&o| o != idx && !states[o].dead && !states[o].ended);
            match home {
                Some(o) if !self.ctl.stopping => {
                    let s = &mut states[o];
                    s.outstanding.push_back(path.clone());
                    let _ = s.worker.send(&proto::Command::RunIds { ids: vec![path] });
                    s.finishing = false;
                }
                _ => self.pr.collect_error(path, longrepr, sink),
            }
            return Step::Next;
        }
        // A file collected again elsewhere (steal / redistribution)
        // reports the same error: shown once.
        // A `<session: X>` error escaped a worker's whole session
        // (e.g. at unconfigure): recorded, not a collection abort,
        // as in the eager pool (the worker's exit status 1 rides on).
        let session_error = path.starts_with("<session: ");
        self.pr.collect_error(path, longrepr, sink);
        if !self.continue_on_collect_errors && !self.ctl.stopping && !session_error {
            // pytest aborts on collection errors; in lazy mode the
            // error can surface mid-run - stop dispatching and wind
            // down (already-final outcomes stay reported).
            self.collect_aborted = true;
            self.ctl.stopping = true;
            orchestrator::stop_all(&mut self.states);
        }
        Step::Next
    }

    fn on_ready(
        &mut self,
        idx: usize,
        cache_dir: Option<String>,
        rootdir: Option<String>,
        reported_maxfail: Option<u64>,
    ) -> Step {
        // pytest's own `-x`/`--maxfail` resolution (argv + ini
        // `addopts` / PYTEST_ADDOPTS) is authoritative; every worker
        // reports the same value before its first RunFiles.
        if reported_maxfail.is_some() {
            self.ctl.maxfail = reported_maxfail;
        }
        if let Some(cd) = cache_dir {
            self.pr.cache_dir.get_or_insert(cd);
        }
        if let Some(rd) = &rootdir {
            self.pr.sources.set_rootdir(rd);
        }
        self.states[idx].extra.ready = true;
        Step::Next
    }

    fn on_file_collected(
        &mut self,
        idx: usize,
        path: String,
        ids: Vec<String>,
        ser: Vec<String>,
        flaky: HashMap<String, u32>,
        deselected: u64,
    ) -> Step {
        let (pr, ctl) = (&mut self.pr, &mut self.ctl);
        pr.run.deselected += deselected;
        ctl.total_items += ids.len();
        self.uncollected.remove(&path);
        self.collected += ids.iter().collect::<HashSet<_>>().len() as u64;
        pr.prog.set_total(ctl.total_items);
        pr.sources.record(&ids);
        if let Some(id) = ids.first() {
            self.owner
                .entry(crate::text::nodeid_file(id).to_string())
                .or_insert(idx);
        }
        let s = &mut self.states[idx];
        if let Some(pos) = s.extra.uncollected_files.iter().position(|f| *f == path) {
            s.extra.uncollected_files.remove(pos);
        }
        // Serial items run on the designate, post-parallel; the
        // rest queue for dispatch (owner-preferred).
        let ser_set: HashSet<&String> = ser.iter().collect();
        let mut queued: Vec<String> = ids
            .iter()
            .filter(|i| !ser_set.contains(i))
            .cloned()
            .collect();
        s.extra.stealable += queued
            .iter()
            .filter(|i| stealable(self.steal, &self.over_share, i))
            .count();
        // One file, so one id answers for all of them.
        if queued
            .first()
            .is_some_and(|i| single(self.steal, &self.over_share, i))
        {
            queued = longest_first(queued, self.durations);
        }
        s.extra.own_queue.extend(queued);
        self.serial.extend(ser);
        self.retry.marked.extend(flaky);
        // Every file collected: the run's test count is final, so the
        // auto-quarantine cap can settle the held failures.
        if self.file_queue.is_empty()
            && self
                .states
                .iter()
                .all(|s| s.extra.uncollected_files.is_empty())
        {
            ctl.fail_count.set_total(ctl.total_items);
            ctl.trip_maxfail(&mut pr.run, &mut self.states);
        }
        Step::Next
    }

    fn on_item_start(
        &mut self,
        idx: usize,
        id: String,
        timeout: Option<f64>,
        sink: &mut Sink,
    ) -> Step {
        self.states[idx].start(
            id.clone(),
            orchestrator::watchdog_for(self.cfg.worker_timeout, timeout),
        );
        if self.journaling {
            if self.journaled.insert(id.clone()) {
                self.recorder.start(idx, id.clone());
            } else {
                self.recorder.untracked();
            }
        }
        self.pr.prog.item_started(sink, idx, id);
        Step::Next
    }

    /// A worker finished `id`: requeue it for a rerun, or record it.
    fn on_item_done(&mut self, idx: usize, id: String, sink: &mut Sink) -> Step {
        self.recorder.done(idx);
        self.pr.prog.item_finished(sink, idx);
        let s = &mut self.states[idx];
        s.done(&id);
        // The id IS the nodeid for the known-flaky gate.
        let finish = s.finish(id.clone(), Some(&id), &mut self.retry);
        let rerun = self
            .pr
            .settle(&mut self.ctl, &mut self.states, idx, finish, sink);
        self.requeued.extend(rerun);
        Step::Next
    }

    fn on_stopped(&mut self, idx: usize, unrun: Vec<String>) -> Step {
        let s = &mut self.states[idx];
        s.finishing = true;
        for id in &unrun {
            s.forget(id);
        }
        if !self.ctl.stopping {
            // The worker's own session stopped (not a global stop):
            // it left its run loop and takes no more ids or files.
            // What it still had comes back at its Done.
            s.ended = true;
            self.requeued.extend(unrun);
        }
        Step::Next
    }

    fn on_session_exit(&mut self, idx: usize, reason: String, returncode: i32) -> Step {
        // pytest.exit() in a test ends the whole run (see the full
        // pool): stop every worker; the calling test has no outcome.
        if let Some(id) = self.states[idx].session_exit() {
            self.pr.run.forget_unfinished(&id);
        }
        self.pr
            .run
            .session_exit
            .get_or_insert(crate::reporting::report::SessionExit { reason, returncode });
        if !self.ctl.stopping {
            self.ctl.stopping = true;
            orchestrator::stop_all(&mut self.states);
        }
        Step::Next
    }

    fn on_done(&mut self, idx: usize, done: Event) -> Step {
        let all_done = self.pr.on_done(done);
        let s = &mut self.states[idx];
        s.dead = true;
        // A session that ended on its own never ran what reached it
        // after it left its loop. Hand it to the live workers, unless
        // the run is stopping (as the crash path does).
        let left = std::mem::take(&mut s.outstanding);
        let own: Vec<String> = s.extra.own_queue.drain(..).collect();
        s.extra.stealable = 0;
        let files = std::mem::take(&mut s.extra.uncollected_files);
        if !self.ctl.stopping {
            self.requeued.extend(left);
            self.requeued.extend(own);
            for f in files.into_iter().rev() {
                self.file_queue.push_front(f);
            }
        }
        if all_done {
            Step::Stop
        } else {
            Step::Next
        }
    }

    fn on_crash(&mut self, idx: usize, e: anyhow::Error, sink: &mut Sink) -> Result<Step> {
        // Name the cause (exit status, stderr tail) before anything below
        // reaps the worker, which kills first and would hide it.
        let e = self.states[idx].worker.explain_failure(e);
        // The limit that killed it, when the watchdog did (names it in the
        // fabricated failure).
        let killed_by = if self.states[idx].timeout_killed {
            self.states[idx].running_watchdog
        } else {
            None
        };
        let restartable = self.pr.restartable(self.states[idx].extra.ready);
        // The id IS the nodeid for the known-flaky gate.
        let crash = self.states[idx].crash(restartable, &mut self.retry, |id| Some(id.clone()));
        let mut orphaned = crash.rest;
        self.requeued.extend(crash.retry);
        let x = &mut self.states[idx].extra;
        // Collected-but-undispatched ids die with their owner's
        // item cache; survivors re-collect the files.
        orphaned.extend(x.own_queue.drain(..));
        x.stealable = 0;
        // Assigned-but-uncollected files go back to the queue.
        for f in x.uncollected_files.drain(..) {
            self.file_queue.push_front(f);
        }
        if let Some(id) = crash.report {
            let fab = orchestrator::fabricate_crash_report(id, killed_by, idx, &e);
            orchestrator::record_fabricated(
                sink,
                &mut self.pr.run,
                &mut self.pr.prog,
                Some(idx),
                fab,
            );
        }
        // With or without a replacement, the rest is redistributed by
        // the dispatch below; if no worker is left to run it, it is
        // swept up as not run after the loop.
        self.requeued.extend(orphaned);
        if restartable {
            let (cfg, session) = (self.cfg, &self.session);
            self.pr.respawn(idx, &mut self.states, sink, |tx| {
                Ok(WorkerState::fresh(
                    spawn_session(cfg.python, idx, cfg.n, cfg.worker_env, session, tx)?,
                    Lazy::default(),
                ))
            })?;
            return Ok(Step::Next);
        }
        let gone = self
            .pr
            .retire(idx, &e, &mut self.states, &mut self.ctl.designate, |s| {
                !s.dead && !s.ended
            });
        Ok(if gone { Step::Stop } else { Step::Next })
    }

    /// After each handled event: hand out files, top up ids, then release or
    /// end sessions.
    fn after_event(&mut self) {
        let chunk =
            crate::scheduling::pool::chunk_size(self.ctl.total_items.max(1), self.states.len());

        // File assignment: a worker takes a batch of files (see
        // `file_batch`) when `wants_files`.
        if !self.ctl.stopping {
            assign_files(
                &mut self.states,
                &mut self.file_queue,
                &self.file_weights,
                chunk,
            );
        }

        // Id dispatch: top up any worker below the refill threshold. Sources
        // in order: requeued (reruns/redistribution), the worker's own
        // queue, then STEAL from the longest queue (only when no files left).
        if !self.ctl.stopping {
            dispatch_ids(
                &mut self.states,
                &mut self.requeued,
                &self.file_queue,
                self.steal,
                &self.over_share,
                chunk,
            );
        }

        let more_may_come = work_may_move(
            &self.states,
            &self.requeued,
            &self.file_queue,
            self.steal,
            &self.file_weights,
        );
        release_or_end(
            &mut self.states,
            &self.ctl,
            &mut self.serial,
            &mut self.serial_active,
            &self.requeued,
            &self.file_queue,
            more_may_come,
        );
    }

    /// Wind-down: report what no worker was left to run, write the replay
    /// journal, and build the outcome.
    fn finish(mut self, sink: &mut Sink) -> PoolOutcome {
        let pr = &mut self.pr;
        let states = &mut self.states;
        let ctl = &self.ctl;
        // Work left after the last worker ended (every worker able to run it died
        // for good, or a session ended on its own with ids still handed to it):
        // report what never ran instead of dropping it from the artifacts. Ids
        // are known for collected files; a file nobody collected can only be
        // named as a collection error. Not after a -x/--maxfail or
        // collection-error stop, where unrun is expected. On a clean finish
        // every queue is empty and this records nothing.
        if !ctl.stopping {
            let reason = if pr.lost_worker {
                orchestrator::LOST_NO_WORKER
            } else {
                orchestrator::LOST_SESSION_ENDED
            };
            let unrun: Vec<String> = self
                .requeued
                .drain(..)
                .chain(states.iter_mut().flat_map(|s| s.extra.own_queue.drain(..)))
                .chain(self.serial.drain(..))
                .collect();
            for id in unrun {
                let fab = orchestrator::fabricate_lost_report(id, reason);
                orchestrator::record_fabricated(sink, &mut pr.run, &mut pr.prog, None, fab);
            }
            let uncollected: Vec<String> = self
                .file_queue
                .iter()
                .cloned()
                .chain(
                    states
                        .iter()
                        .flat_map(|s| s.extra.uncollected_files.iter().cloned()),
                )
                .collect();
            for f in uncollected {
                pr.run.collect_error(f, format!("not collected: {reason}"));
            }
        }
        // Files left uncollected (-x/--maxfail or a collection error stopped the
        // run) make `total_items` a partial count; record 0 then, which skips
        // replay's size-drift check instead of flagging a suite change. Same for
        // a shard: it collects only its own files, replay the whole suite.
        let fully_collected = self.uncollected.is_empty();
        // -x can stop the run before every file is collected, leaving the count
        // unsettled: the collected files still bound it better than what reported.
        pr.run.cap_total = Some(ctl.fail_count.total.unwrap_or(ctl.total_items));
        // Persist the schedule for `rstest replay`. Best-effort, like the eager
        // pool. No collection hash: lazy never agrees on one ordered nodeid
        // list, so replay's drift check falls back to the collected count (when
        // it is complete).
        if self.journaling {
            let (dist, shard) = self.recorded_as;
            let (recorder, timeline) = self.recorder.finish();
            let mut journal = crate::replay::Journal::record(
                self.cfg.worker_env.run_uid.clone(),
                self.cfg.n,
                dist.to_string(),
                None,
                self.cfg.args.to_vec(),
                None,
                if fully_collected && shard.is_none() {
                    ctl.total_items as u64
                } else {
                    0
                },
                recorder,
            );
            journal.timeline = Some(timeline);
            journal.shard = shard.map(|(k, n)| format!("{k}/{n}"));
            crate::replay::write(&journal);
        }
        let workers = self.states.into_iter().map(|s| s.worker).collect();
        let mut out = self
            .pr
            .finish(workers, self.cfg.reruns, self.collect_aborted);
        // What `shard-verify` needs from the pool; the dispatch adds the shard's
        // files, or drops it all when the run is no shard.
        let mut uncollected: Vec<String> = self.uncollected.into_iter().collect();
        uncollected.sort_unstable();
        out.run.shard_files = Some(crate::reporting::report::ShardFiles {
            collected: self.collected,
            uncollected,
            ..Default::default()
        });
        // Lazy records no `collect_seconds`: per-file collection timed under every
        // worker's contention sums to far more than one eager worker's collection
        // (2x on pandas at -n 14), and lazy runs refreshing it would ratchet the
        // auto-lazy budget up. Only eager runs measure what lazy saves.
        out.lazy = true;
        out
    }
}

/// File assignment: a worker takes a batch of files (see
/// `file_batch`) when `wants_files`.
fn assign_files(
    states: &mut [WorkerState],
    file_queue: &mut VecDeque<String>,
    file_weights: &HashMap<String, f64>,
    chunk: usize,
) {
    let workers = states.len();
    for s in states
        .iter_mut()
        .filter(|s| s.extra.ready && !s.dead && !s.ended)
    {
        if wants_files(
            s.extra.uncollected_files.len(),
            s.extra.own_queue.len(),
            s.outstanding.len(),
            chunk,
        ) {
            let take = file_batch(file_queue, file_weights, workers);
            let paths: Vec<String> = file_queue.drain(..take).collect();
            if !paths.is_empty() {
                s.extra.uncollected_files.extend(paths.iter().cloned());
                // Best-effort, as in the eager pool: a worker that died
                // (EPIPE) is handled by its reader's error, which puts
                // the files back on the queue.
                let _ = s.worker.send(&proto::Command::RunFiles { paths });
                s.finishing = false;
            }
        }
    }
}

/// Whether another worker may take `id` from its owner's queue.
fn stealable(steal: Steal, over_share: &HashSet<String>, id: &str) -> bool {
    match steal {
        Steal::All => true,
        Steal::OverShare => over_share.contains(crate::text::nodeid_file(id)),
        Steal::None => false,
    }
}

/// Whether `id` goes out alone: an over-share file's ids, whenever anyone may
/// steal them. Sent in count-sized chunks, a file with fewer tests than the
/// chunk reached its owner whole, leaving nothing to steal (aiohttp: 31
/// proxy tests, 153s, against a chunk of 34; lazy took 158s, full 67s).
fn single(steal: Steal, over_share: &HashSet<String>, id: &str) -> bool {
    steal != Steal::None && over_share.contains(crate::text::nodeid_file(id))
}

/// In flight per worker while its next id goes out alone: the one running
/// plus the one held back for the nextitem lookahead.
const SINGLE_IN_FLIGHT: usize = 2;

/// Id dispatch: top up any worker below the refill threshold. Sources
/// in order: requeued (reruns/redistribution), the worker's own
/// queue, then STEAL from the longest queue (only when no files left; under
/// [`Steal::OverShare`] only ids of `over_share` files). Over-share ids go
/// out one at a time (see [`single`]) so the rest stay stealable.
fn dispatch_ids(
    states: &mut [WorkerState],
    requeued: &mut VecDeque<String>,
    file_queue: &VecDeque<String>,
    steal: Steal,
    over_share: &HashSet<String>,
    chunk: usize,
) {
    for i in 0..states.len() {
        if !states[i].extra.ready || states[i].dead || states[i].ended {
            continue;
        }
        // Top up safely above the hold threshold: the worker holds
        // its last item (nextitem lookahead) and no event triggers a
        // refill, so an under-threshold dispatch deadlocks it alone.
        loop {
            if states[i].outstanding.len() > (chunk / 2).max(1) {
                break;
            }
            let mut ids: Vec<String> = Vec::new();
            while ids.len() < chunk {
                if let Some(id) = requeued.pop_front() {
                    ids.push(id);
                    continue;
                }
                if let Some(id) = states[i].extra.own_queue.front() {
                    if single(steal, over_share, id)
                        && (!ids.is_empty() || states[i].outstanding.len() >= SINGLE_IN_FLIGHT)
                    {
                        break; // goes out alone, once a slot frees
                    }
                    let alone = single(steal, over_share, id);
                    let id = states[i].extra.own_queue.pop_front().unwrap();
                    if stealable(steal, over_share, &id) {
                        states[i].extra.stealable -= 1;
                    }
                    ids.push(id);
                    if alone {
                        break;
                    }
                    continue;
                }
                if steal == Steal::None || !file_queue.is_empty() {
                    break; // affinity mode, or more files coming
                }
                // Steal HALF the longest stealable remainder, from its tail:
                // one re-collection buys sustained balance, whereas tiny
                // steals would re-collect the file per chunk.
                let victim = (0..states.len())
                    .filter(|&j| j != i)
                    .map(|j| (j, states[j].extra.stealable))
                    .max_by_key(|&(_, c)| c);
                match victim {
                    Some((j, c)) if c > 0 => {
                        let take = (c / 2).max(chunk.min(c));
                        let queue = std::mem::take(&mut states[j].extra.own_queue);
                        let mut stolen = Vec::with_capacity(take);
                        for id in queue.into_iter().rev() {
                            if stolen.len() < take && stealable(steal, over_share, &id) {
                                stolen.push(id);
                            } else {
                                states[j].extra.own_queue.push_front(id);
                            }
                        }
                        states[j].extra.stealable -= stolen.len();
                        // Into the thief's own queue: dispatched from there
                        // one at a time, and stealable again in turn.
                        states[i].extra.stealable += stolen.len();
                        states[i].extra.own_queue.extend(stolen.into_iter().rev());
                        continue;
                    }
                    _ => break,
                }
            }
            if ids.is_empty() {
                break;
            }
            let s = &mut states[i];
            s.outstanding.extend(ids.iter().cloned());
            // Best-effort: a dead worker's `outstanding` is requeued
            // when its reader reports the death.
            let _ = s.worker.send(&proto::Command::RunIds { ids });
            s.finishing = false;
        }
    }
}

/// Whether a worker with nothing queued may still be handed work: files or
/// requeued ids left, ids another worker may give up, or a file being
/// collected whose ids it could steal.
fn work_may_move(
    states: &[WorkerState],
    requeued: &VecDeque<String>,
    file_queue: &VecDeque<String>,
    steal: Steal,
    file_weights: &HashMap<String, f64>,
) -> bool {
    if !file_queue.is_empty() || !requeued.is_empty() {
        return true;
    }
    let live = || states.iter().filter(|s| !s.dead);
    if live().any(|s| s.extra.stealable > 0) {
        return true;
    }
    let mut collecting = live().flat_map(|s| &s.extra.uncollected_files).peekable();
    if collecting.peek().is_none() {
        return false;
    }
    match steal {
        Steal::All => true,
        Steal::OverShare => {
            let share = file_weights.values().sum::<f64>() / states.len() as f64;
            collecting.any(|f| {
                file_weights
                    .get(f)
                    .is_some_and(|&t| is_over_share(t, share))
            })
        }
        Steal::None => false,
    }
}

/// After each event: start the serial phase once only the designate is left,
/// release workers whose queue is exhausted for now (NoMoreItems), and end
/// every session once the parallel portion is resolved.
fn release_or_end(
    states: &mut [WorkerState],
    ctl: &PoolCtl,
    serial: &mut VecDeque<String>,
    serial_active: &mut bool,
    requeued: &VecDeque<String>,
    file_queue: &VecDeque<String>,
    more_may_come: bool,
) {
    let ids_left = !requeued.is_empty() || states.iter().any(|s| !s.extra.own_queue.is_empty());

    // Serial phase: once every non-designate worker is Done, the held
    // designate runs the serial ids exclusively.
    if !ctl.stopping
        && !*serial_active
        && !serial.is_empty()
        && file_queue.is_empty()
        && !ids_left
        && states
            .iter()
            .enumerate()
            .all(|(i, s)| i == ctl.designate || s.dead)
        && !states[ctl.designate].dead
    {
        *serial_active = true;
        let ids: Vec<String> = serial.drain(..).collect();
        let s = &mut states[ctl.designate];
        s.outstanding.extend(ids.iter().cloned());
        // Best-effort, as above.
        let _ = s.worker.send(&proto::Command::RunIds { ids });
        s.finishing = false;
    }

    // Release workers whose queue is exhausted FOR NOW: until then a worker
    // holds its last item. Not while ids could still reach it
    // (`work_may_move`): its fixtures would be torn down and set up again. A
    // busy worker's own queue or collection that nobody may steal from does
    // not hold the others back (aiohttp: they sat out 10-19s, one holding a
    // 55s test, while the proxy file's owner had one more small file).
    let collecting = states
        .iter()
        .any(|s| !s.dead && !s.extra.uncollected_files.is_empty());
    let queue_empty = file_queue.is_empty() && !ids_left && !collecting;
    if !more_may_come || ctl.stopping {
        for s in states.iter_mut().filter(|s| {
            s.extra.ready
                && !s.dead
                && !s.finishing
                && s.extra.uncollected_files.is_empty()
                && (s.extra.own_queue.is_empty() || ctl.stopping)
        }) {
            s.finishing = true;
            let _ = s.worker.send(&proto::Command::NoMoreItems);
        }
    }
    let in_flight = states.iter().any(|s| !s.dead && !s.outstanding.is_empty());
    let parallel_resolved = if ctl.stopping {
        !in_flight
    } else {
        queue_empty
            && !in_flight
            && states
                .iter()
                .all(|s| s.dead || s.extra.uncollected_files.is_empty())
    };
    if parallel_resolved {
        let serial_pending = !ctl.stopping && (!serial.is_empty() || *serial_active && in_flight);
        for (i, s) in states.iter_mut().enumerate() {
            // Gate on `ready` (sent LazyReady), NOT "was assigned a file":
            // a collection error can trip `stopping` before a ready worker
            // gets one, and skipping it hangs the run (done_workers < n).
            if s.dead || s.ended || !s.extra.ready {
                continue;
            }
            if serial_pending && i == ctl.designate {
                continue;
            }
            let _ = s.worker.send(&proto::Command::EndSession);
            s.ended = true;
        }
    }
}

#[cfg(test)]
mod tests;
