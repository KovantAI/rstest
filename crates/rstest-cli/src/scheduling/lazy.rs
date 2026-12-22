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
use std::sync::mpsc;

use anyhow::Result;

use crate::proto::{self, Event};
use crate::reporting::progress::Progress;
use crate::reporting::report::Run;
use crate::reporting::sink::Sink;
use crate::scheduling::orchestrator::{self, Dedup, PoolCtl};
use crate::scheduling::pool::PoolOutcome;
use crate::scheduling::pool_run::{spawn_reader, Next, PoolRun, Tagged};
use crate::scheduling::reruns::Reruns;
use crate::scheduling::worker::Worker;

struct WorkerState {
    worker: Worker,
    ready: bool,
    finishing: bool,
    ended: bool,
    dead: bool,
    /// File paths assigned and not yet collected (reclaimed on crash).
    uncollected_files: Vec<String>,
    /// Ids collected by this worker, not yet dispatched anywhere
    /// (dispatch prefers the owner - items are cached there).
    own_queue: VecDeque<String>,
    /// How many of `own_queue`'s ids another worker may steal (see
    /// [`stealable`]), kept as ids come and go: picking a victim must not
    /// scan every queue on every event (packaging: 50k-id queues, 730s).
    stealable: usize,
    /// Nodeids dispatched here (RunIds) and not done.
    outstanding: Vec<String>,
    running: Option<String>,
    running_since: Option<std::time::Instant>,
    running_watchdog: Option<orchestrator::Watchdog>,
    timeout_killed: bool,
    attempt: Vec<proto::Report>,
    attempt_failed: bool,
}

impl orchestrator::Slot for WorkerState {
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
    fn running_since(&self) -> Option<std::time::Instant> {
        self.running_since
    }
    fn running_watchdog(&self) -> Option<orchestrator::Watchdog> {
        self.running_watchdog
    }
    fn kill_worker(&mut self) {
        self.worker.kill();
    }
    fn send_stop_run(&mut self) {
        let _ = self.worker.send(&proto::Command::StopRun);
    }
    fn reap_dead(&mut self) {
        self.worker.reap();
        self.dead = true;
    }
}

impl WorkerState {
    fn fresh(worker: Worker) -> Self {
        Self {
            worker,
            ready: false,
            finishing: false,
            ended: false,
            dead: false,
            uncollected_files: Vec::new(),
            own_queue: VecDeque::new(),
            stealable: 0,
            outstanding: Vec::new(),
            running: None,
            running_since: None,
            running_watchdog: None,
            timeout_killed: false,
            attempt: Vec::new(),
            attempt_failed: false,
        }
    }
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
        .filter(|&(_, t)| t - share >= OVER_SHARE_MIN_EXCESS_SECS)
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
    // The run's duration cache (orders files, longest first).
    duration_cache: &HashMap<String, f64>,
    // `--durations N` asked for: record per-phase timings for the report.
    track_durations: bool,
    // Which files an idle worker may split off another worker's queue.
    steal: Steal,
    // `--dist` name to record in the replay journal, or `None` to write none
    // (a shard: partial suite, same rule as the full pool).
    journal_dist: Option<&str>,
    sink: &mut Sink,
) -> Result<PoolOutcome> {
    let &crate::scheduling::pool::PoolConfig {
        python,
        n,
        args,
        maxfail,
        reruns,
        only_rerun,
        worker_timeout,
        known_flaky,
        worker_env,
        // Lazy never reorders by flake history; quarantine only shapes the
        // -x / --maxfail count.
        quarantine,
        ..
    } = cfg;
    let (mut pr, mut states) = PoolRun::start(cfg, track_durations, sink, |w, idx, tx| {
        Ok(WorkerState::fresh(start_into(w, idx, args, tx)?))
    })?;

    let cwd = std::env::current_dir()?;
    let (file_order, file_weights, over_share) =
        order_files(files, duration_cache, &cwd, &crate::cache::base_dir(), n);
    let mut file_queue: VecDeque<String> = file_order.into();

    let continue_on_collect_errors = args.iter().any(|a| a == "--continue-on-collection-errors");

    let mut requeued: VecDeque<String> = VecDeque::new();
    let mut serial: VecDeque<String> = VecDeque::new();
    // Nodeid file -> the worker that collected it first (see CollectError).
    let mut owner: HashMap<String, usize> = HashMap::new();
    let mut serial_active = false;
    let mut retry: Reruns<String> = Reruns::new(reruns, only_rerun, known_flaky);
    let mut ctl = PoolCtl::new(maxfail, quarantine);
    let mut collect_aborted = false;
    // Replay journaling, as in run_pool: each worker's ordered item starts,
    // keyed by nodeid, so `rstest replay` can re-pin this schedule on the
    // eager pool. A one-worker run has no parallel schedule to reproduce.
    let journaling = journal_dist.is_some() && n >= 2 && crate::replay::journaling_enabled();
    let mut recorder =
        crate::timeline::Recorder::new(if journaling { n } else { 0 }, pr.spawn_start);
    // Keep only the FIRST attempt of a rerun/redistributed id: replay runs
    // with reruns off, so a duplicate entry would run the test twice.
    let mut journaled: HashSet<String> = HashSet::new();
    let mut collect_skipped: HashSet<String> = HashSet::new();

    // SIGINT/SIGTERM: stop the workers and fall through to the wind-down, as
    // in run_pool.
    let _interrupt = crate::scheduling::interrupt::Guard::install();
    loop {
        let (idx, event) = match pr.next(
            std::time::Duration::from_millis(500),
            sink,
            &mut states,
            |_, s| s.running.clone(),
        ) {
            Next::Event(idx, event) => {
                recorder.seen(idx);
                // A crash or pytest.exit() ends the test in flight.
                if matches!(event, Err(_) | Ok(Event::SessionExit { .. })) {
                    recorder.done(idx);
                }
                (idx, event)
            }
            Next::Timeout => {
                pr.tick(sink, &mut states);
                continue;
            }
            Next::Stop => break,
        };
        match event {
            Ok(Event::Report(r)) => {
                if let Some(id) = &states[idx].running {
                    if retry.budget(id) > 0 {
                        states[idx].attempt_failed |= r.outcome == "failed";
                        states[idx].attempt.push(r);
                        continue;
                    }
                }
                pr.report(&mut ctl, &mut states, idx, r, sink, || {});
            }
            Ok(Event::CollectError { path, longrepr })
                if states[idx].outstanding.contains(&path) =>
            {
                // A dispatched id its worker did not find when it collected
                // the file again (steal / redistribution): the file
                // parametrizes on run-time state (urllib3's test_wait.py, on
                // whether `select.poll` exists). Left in `outstanding` it
                // never resolved and the run hung; as a collect error it
                // aborted the run. Its first collector has it cached: run it
                // there.
                let s = &mut states[idx];
                s.outstanding.retain(|x| *x != path);
                let home = owner
                    .get(crate::text::nodeid_file(&path))
                    .copied()
                    .filter(|&o| o != idx && !states[o].dead && !states[o].ended);
                match home {
                    Some(o) if !ctl.stopping => {
                        let s = &mut states[o];
                        s.outstanding.push(path.clone());
                        let _ = s.worker.send(&proto::Command::RunIds { ids: vec![path] });
                        s.finishing = false;
                    }
                    _ => pr.collect_error(path, longrepr, sink),
                }
            }
            Ok(Event::CollectError { path, longrepr }) => {
                // A file collected again elsewhere (steal / redistribution)
                // reports the same error: shown once.
                // A `<session: X>` error escaped a worker's whole session
                // (e.g. at unconfigure): recorded, not a collection abort,
                // as in the eager pool (the worker's exit status 1 rides on).
                let session_error = path.starts_with("<session: ");
                pr.collect_error(path, longrepr, sink);
                if !continue_on_collect_errors && !ctl.stopping && !session_error {
                    // pytest aborts on collection errors; in lazy mode the
                    // error can surface mid-run - stop dispatching and wind
                    // down (already-final outcomes stay reported).
                    collect_aborted = true;
                    ctl.stopping = true;
                    orchestrator::stop_all(&mut states);
                }
            }
            Ok(e @ (Event::DoctorFixtures { .. }
            | Event::ScopeCosts { .. }
            | Event::FixtureTimes { .. }
            | Event::FixtureLeaks { .. }
            | Event::TerminalSummary { .. }
            | Event::JunitCase { .. }
            | Event::JunitSuite { .. }
            | Event::Warnings { .. }
            | Event::CollectSkip { .. }
            | Event::LfRecollected { .. })) => orchestrator::fold_bookkeeping(
                e,
                Dedup::Lazy {
                    idx,
                    skipped: &mut collect_skipped,
                },
                &mut pr.run,
                &mut pr.fixtures,
                &mut pr.warnings,
            ),
            Ok(Event::LazyReady {
                cache_dir: cd,
                rootdir,
                maxfail: reported_maxfail,
            }) => {
                // pytest's own `-x`/`--maxfail` resolution (argv + ini
                // `addopts` / PYTEST_ADDOPTS) is authoritative; every worker
                // reports the same value before its first RunFiles.
                if reported_maxfail.is_some() {
                    ctl.maxfail = reported_maxfail;
                }
                if let Some(cd) = cd {
                    pr.cache_dir.get_or_insert(cd);
                }
                if let Some(rd) = &rootdir {
                    pr.sources.set_rootdir(rd);
                }
                states[idx].ready = true;
            }
            Ok(Event::FileCollected {
                path,
                ids,
                serial: ser,
                flaky,
                deselected,
            }) => {
                pr.run.deselected += deselected;
                ctl.total_items += ids.len();
                pr.prog.set_total(ctl.total_items);
                pr.sources.record(&ids);
                if let Some(id) = ids.first() {
                    owner
                        .entry(crate::text::nodeid_file(id).to_string())
                        .or_insert(idx);
                }
                let s = &mut states[idx];
                if let Some(pos) = s.uncollected_files.iter().position(|f| *f == path) {
                    s.uncollected_files.remove(pos);
                }
                // Serial items run on the designate, post-parallel; the
                // rest queue for dispatch (owner-preferred).
                let ser_set: std::collections::HashSet<&String> = ser.iter().collect();
                let queued = ids.iter().filter(|i| !ser_set.contains(i));
                s.stealable += queued
                    .clone()
                    .filter(|i| stealable(steal, &over_share, i))
                    .count();
                s.own_queue.extend(queued.cloned());
                serial.extend(ser);
                retry.marked.extend(flaky);
                // Every file collected: the run's test count is final, so the
                // auto-quarantine cap can settle the held failures.
                if file_queue.is_empty() && states.iter().all(|s| s.uncollected_files.is_empty()) {
                    ctl.fail_count.set_total(ctl.total_items);
                    ctl.trip_maxfail(&mut pr.run, &mut states);
                }
            }
            Ok(Event::ItemStartId { id, timeout }) => {
                states[idx].running = Some(id.clone());
                states[idx].running_since = Some(std::time::Instant::now());
                states[idx].running_watchdog = orchestrator::watchdog_for(worker_timeout, timeout);
                if journaling {
                    if journaled.insert(id.clone()) {
                        recorder.start(idx, id.clone());
                    } else {
                        recorder.untracked();
                    }
                }
                pr.prog.item_started(sink, idx, id);
            }
            Ok(Event::ItemDoneId { id }) => {
                recorder.done(idx);
                on_item_done_id(
                    idx,
                    id,
                    &mut states,
                    &mut ctl,
                    &mut retry,
                    &mut requeued,
                    &mut pr.run,
                    &mut pr.prog,
                    sink,
                );
            }
            Ok(Event::StoppedIds { unrun }) => {
                let s = &mut states[idx];
                s.finishing = true;
                for id in &unrun {
                    if let Some(pos) = s.outstanding.iter().position(|x| x == id) {
                        s.outstanding.remove(pos);
                    }
                }
                if !ctl.stopping {
                    // The worker's own session stopped (not a global stop):
                    // it left its run loop and takes no more ids or files.
                    // What it still had comes back at its Done.
                    s.ended = true;
                    requeued.extend(unrun);
                }
            }
            Ok(Event::SessionExit { reason, returncode }) => {
                // pytest.exit() in a test ends the whole run (see the full
                // pool): stop every worker; the calling test has no outcome.
                let s = &mut states[idx];
                s.attempt.clear();
                s.attempt_failed = false;
                s.running_since = None;
                s.running_watchdog = None;
                if let Some(id) = s.running.take() {
                    pr.run.forget_unfinished(&id);
                }
                pr.run
                    .session_exit
                    .get_or_insert(crate::reporting::report::SessionExit { reason, returncode });
                if !ctl.stopping {
                    ctl.stopping = true;
                    orchestrator::stop_all(&mut states);
                }
            }
            Ok(done @ Event::Done { .. }) => {
                let all_done = pr.on_done(done);
                let s = &mut states[idx];
                s.dead = true;
                // A session that ended on its own never ran what reached it
                // after it left its loop. Hand it to the live workers, unless
                // the run is stopping (as the crash path does).
                let left = std::mem::take(&mut s.outstanding);
                let own: Vec<String> = s.own_queue.drain(..).collect();
                s.stealable = 0;
                let files = std::mem::take(&mut s.uncollected_files);
                if !ctl.stopping {
                    requeued.extend(left);
                    requeued.extend(own);
                    for f in files.into_iter().rev() {
                        file_queue.push_front(f);
                    }
                }
                if all_done {
                    break;
                }
            }
            // Index-keyed events belong to the full pool mode; a lazy
            // session never emits them.
            Ok(Event::CollectionDone { .. })
            | Ok(Event::NodeInput { .. })
            | Ok(Event::ItemStart { .. })
            | Ok(Event::ItemDone { .. })
            | Ok(Event::Stopped { .. })
            // Single-session only.
            | Ok(Event::Interrupted {}) => {}
            Err(e) => {
                // Name the cause (exit status, stderr tail) before anything below
                // reaps the worker, which kills first and would hide it.
                let e = states[idx].worker.explain_failure(e);
                // The limit that killed it, when the watchdog did (names it in the
                // fabricated failure).
                let killed_by = if states[idx].timeout_killed {
                    states[idx].running_watchdog
                } else {
                    None
                };
                let crashed = states[idx].running.take();
                states[idx].attempt.clear();
                states[idx].attempt_failed = false;
                let mut orphaned: Vec<String> = std::mem::take(&mut states[idx].outstanding);
                // Collected-but-undispatched ids die with their owner's
                // item cache; survivors re-collect the files.
                orphaned.extend(states[idx].own_queue.drain(..));
                states[idx].stealable = 0;
                // The crashed id is in `outstanding` too; drop it by identity
                // so it never runs twice (retried below or reported failed).
                orphaned.retain(|id| Some(id) != crashed.as_ref());
                // Assigned-but-uncollected files go back to the queue.
                for f in states[idx].uncollected_files.drain(..) {
                    file_queue.push_front(f);
                }
                let restartable = pr.restartable(states[idx].ready);
                let report_crash = retry_crashed(crashed, restartable, &mut retry, &mut requeued);
                if let Some(id) = report_crash {
                    let fab = orchestrator::fabricate_crash_report(id, killed_by, idx, &e);
                    orchestrator::record_fabricated(sink, &mut pr.run, &mut pr.prog, Some(idx), fab);
                }
                // With or without a replacement, the rest is redistributed by
                // the dispatch below; if no worker is left to run it, it is
                // swept up as not run after the loop.
                requeued.extend(orphaned);
                if restartable {
                    pr.respawn(idx, &mut states, sink, |tx| {
                        Ok(WorkerState::fresh(spawn_into(python, idx, n, args, tx, worker_env)?))
                    })?;
                } else if pr.retire(idx, &e, &mut states, &mut ctl.designate, |s| {
                    !s.dead && !s.ended
                }) {
                    break;
                }
            }
        }

        let chunk = crate::scheduling::pool::chunk_size(ctl.total_items.max(1), states.len());

        // File assignment: a worker takes a batch of files (see
        // `file_batch`) when `wants_files`.
        if !ctl.stopping {
            assign_files(&mut states, &mut file_queue, &file_weights, chunk);
        }

        // Id dispatch: top up any worker below the refill threshold. Sources
        // in order: requeued (reruns/redistribution), the worker's own
        // queue, then STEAL from the longest queue (only when no files left).
        if !ctl.stopping {
            dispatch_ids(
                &mut states,
                &mut requeued,
                &file_queue,
                steal,
                &over_share,
                chunk,
            );
        }

        release_or_end(
            &mut states,
            &ctl,
            &mut serial,
            &mut serial_active,
            &requeued,
            &file_queue,
        );
    }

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
        let unrun: Vec<String> = requeued
            .drain(..)
            .chain(states.iter_mut().flat_map(|s| s.own_queue.drain(..)))
            .chain(serial.drain(..))
            .collect();
        for id in unrun {
            let fab = orchestrator::fabricate_lost_report(id, reason);
            orchestrator::record_fabricated(sink, &mut pr.run, &mut pr.prog, None, fab);
        }
        let uncollected: Vec<String> = file_queue
            .iter()
            .cloned()
            .chain(
                states
                    .iter()
                    .flat_map(|s| s.uncollected_files.iter().cloned()),
            )
            .collect();
        for f in uncollected {
            pr.run.collect_error(f, format!("not collected: {reason}"));
        }
    }
    // Files left uncollected (-x/--maxfail or a collection error stopped the
    // run) make `total_items` a partial count; record 0 then, which skips
    // replay's size-drift check instead of flagging a suite change.
    let fully_collected =
        file_queue.is_empty() && states.iter().all(|s| s.uncollected_files.is_empty());
    // -x can stop the run before every file is collected, leaving the count
    // unsettled: the collected files still bound it better than what reported.
    pr.run.cap_total = Some(ctl.fail_count.total.unwrap_or(ctl.total_items));
    // Persist the schedule for `rstest replay`. Best-effort, like run_pool. No
    // collection hash: lazy never agrees on one ordered nodeid list, so replay's
    // drift check falls back to the collected count (when it is complete).
    if let (true, Some(dist)) = (journaling, journal_dist) {
        let (recorder, timeline) = recorder.finish();
        let mut journal = crate::replay::Journal::record(
            worker_env.run_uid.clone(),
            n,
            dist.to_string(),
            None,
            args.to_vec(),
            None,
            if fully_collected {
                ctl.total_items as u64
            } else {
                0
            },
            recorder,
        );
        journal.timeline = Some(timeline);
        crate::replay::write(&journal);
    }
    let workers = states.into_iter().map(|s| s.worker).collect();
    let mut out = pr.finish(workers, reruns, collect_aborted);
    // Lazy collection shards at file granularity with no global nodeid hash,
    // so shard-verify does not cover lazy runs (no collection hash), and it
    // records no `collect_seconds`: per-file collection timed under every
    // worker's contention sums to far more than one eager worker's collection
    // (2x on pandas at -n 14), and lazy runs refreshing it would ratchet the
    // auto-lazy budget up. Only eager runs measure what lazy saves.
    out.lazy = true;
    Ok(out)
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
    for s in states.iter_mut().filter(|s| s.ready && !s.dead && !s.ended) {
        if wants_files(
            s.uncollected_files.len(),
            s.own_queue.len(),
            s.outstanding.len(),
            chunk,
        ) {
            let take = file_batch(file_queue, file_weights, workers);
            let paths: Vec<String> = file_queue.drain(..take).collect();
            if !paths.is_empty() {
                s.uncollected_files.extend(paths.iter().cloned());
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
        if !states[i].ready || states[i].dead || states[i].ended {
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
                if let Some(id) = states[i].own_queue.front() {
                    if single(steal, over_share, id)
                        && (!ids.is_empty() || states[i].outstanding.len() >= SINGLE_IN_FLIGHT)
                    {
                        break; // goes out alone, once a slot frees
                    }
                    let alone = single(steal, over_share, id);
                    let id = states[i].own_queue.pop_front().unwrap();
                    if stealable(steal, over_share, &id) {
                        states[i].stealable -= 1;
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
                    .map(|j| (j, states[j].stealable))
                    .max_by_key(|&(_, c)| c);
                match victim {
                    Some((j, c)) if c > 0 => {
                        let take = (c / 2).max(chunk.min(c));
                        let queue = std::mem::take(&mut states[j].own_queue);
                        let mut stolen = Vec::with_capacity(take);
                        for id in queue.into_iter().rev() {
                            if stolen.len() < take && stealable(steal, over_share, &id) {
                                stolen.push(id);
                            } else {
                                states[j].own_queue.push_front(id);
                            }
                        }
                        states[j].stealable -= stolen.len();
                        // Into the thief's own queue: dispatched from there
                        // one at a time, and stealable again in turn.
                        states[i].stealable += stolen.len();
                        states[i].own_queue.extend(stolen.into_iter().rev());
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

/// A worker finished `id`: retry it if its attempt failed with budget left
/// (and the `--only-rerun` / known-flaky gates allow), else record the final
/// attempt.
#[allow(clippy::too_many_arguments)]
fn on_item_done_id(
    idx: usize,
    id: String,
    states: &mut [WorkerState],
    ctl: &mut PoolCtl,
    retry: &mut Reruns<String>,
    requeued: &mut VecDeque<String>,
    run: &mut Run,
    prog: &mut Progress,
    sink: &mut Sink,
) {
    prog.item_finished(sink, idx);
    let s = &mut states[idx];
    s.running = None;
    s.running_since = None;
    s.running_watchdog = None;
    if let Some(pos) = s.outstanding.iter().position(|x| *x == id) {
        s.outstanding.remove(pos);
    }
    let item_budget = retry.budget(&id);
    if item_budget > 0 {
        let rerun_allowed = orchestrator::rerun_allowed(retry.only_rerun, &s.attempt);
        // --reruns-only-known-flaky: id IS the nodeid in lazy mode.
        let known_flaky_ok = retry.known_flaky_ok(&id, Some(&id));
        let used = retry.used.entry(id.clone()).or_insert(0);
        if s.attempt_failed && *used < item_budget && rerun_allowed && known_flaky_ok {
            *used += 1;
            s.attempt.clear();
            s.attempt_failed = false;
            requeued.push_back(id);
        } else {
            let attempts = *used;
            let failed_now = s.attempt_failed;
            let attempt = std::mem::take(&mut s.attempt);
            s.attempt_failed = false;
            orchestrator::finalize_attempt(
                sink,
                run,
                prog,
                &mut ctl.fail_count,
                idx,
                orchestrator::FinishedAttempt {
                    attempts_used: attempts,
                    reports: attempt,
                    failed: failed_now,
                    flaky_key: Some(id),
                },
            );
            ctl.trip_maxfail(run, states);
        }
    }
}

/// The crashed id retries only when BOTH the rerun and the restart budgets
/// allow (segfault-loop guard). Returns the id to report as crashed, if any.
fn retry_crashed(
    crashed: Option<String>,
    restartable: bool,
    retry: &mut Reruns<String>,
    requeued: &mut VecDeque<String>,
) -> Option<String> {
    let mut report_crash = crashed;
    if let (true, Some(id)) = (restartable, &report_crash) {
        let known_ok = retry.known_flaky_ok(id, Some(id));
        let budget = retry.budget(id);
        let used = retry.used.entry(id.clone()).or_insert(0);
        if *used < budget && known_ok {
            *used += 1;
            requeued.push_back(id.clone());
            report_crash = None;
        }
    }
    report_crash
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
) {
    let ids_left = !requeued.is_empty() || states.iter().any(|s| !s.own_queue.is_empty());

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

    // Release workers whose queue is exhausted FOR NOW. A collection in
    // flight ANYWHERE blocks release: its ids may be stolen by a drained
    // worker whose fixtures were torn down (premature NoMoreItems = re-setup).
    let collecting = states
        .iter()
        .any(|s| !s.dead && !s.uncollected_files.is_empty());
    let queue_empty = file_queue.is_empty() && !ids_left && !collecting;
    if queue_empty || ctl.stopping {
        for s in states
            .iter_mut()
            .filter(|s| s.ready && !s.dead && !s.finishing && s.uncollected_files.is_empty())
        {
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
                .all(|s| s.dead || s.uncollected_files.is_empty())
    };
    if parallel_resolved {
        let serial_pending = !ctl.stopping && (!serial.is_empty() || *serial_active && in_flight);
        for (i, s) in states.iter_mut().enumerate() {
            // Gate on `ready` (sent LazyReady), NOT "was assigned a file":
            // a collection error can trip `stopping` before a ready worker
            // gets one, and skipping it hangs the run (done_workers < n).
            if s.dead || s.ended || !s.ready {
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

/// Respawn path: one fresh, independently spawned lazy worker. The initial pool
/// uses [`Worker::spawn_pool`] + [`start_into`] so it can fork-prewarm.
fn spawn_into(
    python: &Path,
    idx: usize,
    n: usize,
    args: &[String],
    tx: &mpsc::Sender<Tagged>,
    env: &crate::scheduling::worker::WorkerEnv,
) -> Result<Worker> {
    let worker = Worker::spawn(python, Some((idx, n)), env)?;
    start_into(worker, idx, args, tx)
}

/// Send the lazy-session command to an already-spawned worker and start its
/// reader thread. Shared by [`spawn_into`] and the fork-prewarmed initial pool.
fn start_into(
    mut worker: Worker,
    idx: usize,
    args: &[String],
    tx: &mpsc::Sender<Tagged>,
) -> Result<Worker> {
    worker.send(&proto::Command::RunLazySession {
        args: args.to_vec(),
    })?;
    spawn_reader(worker.take_reader()?, idx, tx);
    Ok(worker)
}

#[cfg(test)]
mod tests;
