//! The eager pool's event loop: [`EagerLoop`] holds what `run_pool` used to
//! keep in ~20 locals, and handles each worker event in its own method.

use std::collections::{HashMap, HashSet, VecDeque};

use anyhow::{bail, Result};

use crate::proto::{self, Event};
use crate::reporting::sink::Sink;
use crate::scheduling::orchestrator::{self, Dedup, PoolCtl};
use crate::scheduling::pool_run::{spawn_session, start_session, Next, PoolRun};
use crate::scheduling::reruns::Reruns;

use super::dispatch::{build_dispatch, chunk_size, Dispatch};
use super::io::{dispatch_to, seed_each};
use super::replay::{seed_replay, ReplayState};
use super::state::{Eager, WorkerState};
use super::*;

/// What the loop does after an event.
pub(super) enum Step {
    /// Run the after-event pass (node-down hand-off, seeding, dispatch).
    Next,
    /// Wait for the next event straight away (a buffered rerun report).
    Skip,
    /// Every worker is done, or none is left to run the rest.
    Stop,
}

pub(super) struct EagerLoop<'a> {
    cfg: &'a PoolConfig<'a>,
    dist: Dist,
    order: Order,
    shuffle: Option<u64>,
    shard: Option<(usize, usize)>,
    skip_ids: &'a HashSet<String>,
    budget: Option<&'a Budget>,
    pinned: Option<&'a crate::replay::PinnedSchedule>,
    session: proto::Command,
    pr: PoolRun,
    states: Vec<WorkerState>,
    ctl: PoolCtl<'a>,
    retry: Reruns<'a, u64>,
    /// Each worker's collection phase (seconds), for `PoolOutcome::collect_seconds`.
    collect_times: Vec<f64>,
    duration_cache: HashMap<String, f64>,
    scope_costs: HashMap<String, f64>,
    /// Fail-fast ranks on flake records, proximity to changes and co-failure
    /// partners; --budget ranks on the first two. All empty (and untouched)
    /// under the throughput default so a cold cache costs nothing.
    signals: crate::scheduling::ordering::FailFastSignals,
    /// The run history behind co-failure can be big (tens of MB), so it loads
    /// on a thread while workers spawn and collect, and is joined only when
    /// the queue is built.
    cofail_job: Option<std::thread::JoinHandle<crate::reporting::history::CoFail>>,
    /// Reference collection: (count, hash) from whichever worker reports first.
    reference: Option<(u64, String)>,
    /// Designate's id list, retained for crash-report nodeids.
    ids_store: Option<Vec<String>>,
    dispatch: Option<Dispatch>,
    /// Each-mode: a crash replacement runs only the dead worker's
    /// REMAINING items (xdist semantics), stashed here per slot.
    each_remnant: Vec<Option<Vec<u64>>>,
    /// testnodedown payloads of CRASHED workers, awaiting a surviving
    /// worker to run the cleanup hooks (xdist's master does this natively;
    /// rstest routes it to a sibling).
    pending_downs: VecDeque<(serde_json::Value, String)>,
    /// --incremental: nodeids collected but skipped (unchanged since last
    /// green), injected as cached passes once the run finishes.
    cached_ids: Vec<String>,
    /// Initial seeding round: a worker whose second (lookahead) dispatch would
    /// take work a not-yet-seeded worker needs (a long pole, an affinity group,
    /// or the last items of a tiny suite) gets ONE dispatch as it collects; its
    /// second goes out once every worker has its first, or after
    /// SEED_ROUND_WAIT so a slow or respawning collector can't stall the rest.
    /// Otherwise, and after the round closes, both go out at once.
    seed_round_open: bool,
    seed_round_deadline: Option<std::time::Instant>,
    /// Replay journaling: record each worker's ordered item_starts so the
    /// schedule can be re-pinned later. Off during a replay (don't
    /// re-journal), for --dist each (every worker runs everything — nothing
    /// to replay), for a shard (partial suite), or when opted out. Nodeid, not
    /// index, so the journal survives a machine hop (CI -> local).
    /// Also off for a one-worker pool (`-n 1 --reruns N` runs through here):
    /// it has no parallel schedule to reproduce, replay rejects it, and
    /// writing it would clobber the last parallel run's latest.json.
    journaling: bool,
    recorder: crate::timeline::Recorder,
    /// Indices already journaled: a --reruns retry (same or another worker)
    /// re-announces item_start, but the journal keeps only the FIRST attempt,
    /// the one whose schedule produced the failure. Replay runs with reruns
    /// off, so a duplicate entry would just run the test twice.
    journaled: HashSet<u64>,
    replay: ReplayState,
}

impl<'a> EagerLoop<'a> {
    pub(super) fn start(
        cfg: &'a PoolConfig<'a>,
        plan: PoolPlan<'a>,
        sink: &mut Sink,
    ) -> Result<Self> {
        let PoolPlan {
            dist,
            order,
            track_durations,
            shuffle,
            shard,
            skip_ids,
            near_changes,
            budget,
            pinned,
        } = plan;
        let n = cfg.n;
        let session = proto::Command::RunItemsSession {
            args: cfg.args.to_vec(),
        };
        let (pr, states) = PoolRun::start(cfg, track_durations, sink, |w, idx, tx| {
            Ok(WorkerState::fresh(
                start_session(w, idx, &session, tx)?,
                Eager::default(),
            ))
        })?;
        let mut signals = crate::scheduling::ordering::FailFastSignals::default();
        let mut cofail_job = None;
        if order == Order::FailFast || budget.is_some() {
            let q = cfg.quarantine.map(|q| q.all.clone());
            signals.flakes = without_quarantined(crate::reporting::flakes::load(), q.as_ref());
            signals.near = near_changes;
            if order == Order::FailFast {
                cofail_job = Some(std::thread::spawn(move || {
                    without_quarantined_partners(
                        crate::reporting::history::load().cofail(),
                        q.as_ref(),
                    )
                }));
            }
        }
        let journaling = pinned.is_none()
            && n >= 2
            && dist != Dist::Each
            && shard.is_none()
            && crate::replay::journaling_enabled();
        let recorder =
            crate::timeline::Recorder::new(if journaling { n } else { 0 }, pr.spawn_start);
        Ok(Self {
            cfg,
            dist,
            order,
            shuffle,
            shard,
            skip_ids,
            budget,
            pinned,
            session,
            pr,
            states,
            ctl: PoolCtl::new(cfg.maxfail, cfg.quarantine),
            retry: Reruns::new(cfg.reruns, cfg.only_rerun, cfg.known_flaky),
            collect_times: Vec::new(),
            duration_cache: crate::scheduling::durations::load_costs(),
            scope_costs: crate::scheduling::scope_costs::load_scope_costs(),
            signals,
            cofail_job,
            reference: None,
            ids_store: None,
            dispatch: None,
            each_remnant: vec![None; n],
            pending_downs: VecDeque::new(),
            cached_ids: Vec::new(),
            seed_round_open: true,
            seed_round_deadline: None,
            journaling,
            recorder,
            journaled: HashSet::new(),
            replay: ReplayState::new(n),
        })
    }

    pub(super) fn run(mut self, sink: &mut Sink) -> Result<PoolOutcome> {
        // SIGINT/SIGTERM: stop the workers and fall through to the wind-down
        // below, so the journal and reports are still written.
        let _interrupt = crate::scheduling::interrupt::Guard::install();
        loop {
            let Some((idx, event)) = self.next_event(sink)? else {
                break;
            };
            let step = match event {
                Ok(Event::Report(r)) => self.on_report(idx, r, sink),
                Ok(Event::CollectError { path, longrepr }) => {
                    // Every worker collects the whole suite: shown once.
                    self.pr.collect_error(path, longrepr, sink);
                    Step::Next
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
                        Dedup::Eager { idx },
                        &mut self.pr.run,
                        &mut self.pr.fixtures,
                        &mut self.pr.warnings,
                    );
                    Step::Next
                }
                Ok(e @ Event::CollectionDone { .. }) => self.on_collection_done(idx, e, sink)?,
                Ok(Event::NodeInput { workerinput }) => {
                    self.states[idx].extra.node_input = Some(workerinput);
                    Step::Next
                }
                Ok(Event::ItemStart { index, timeout }) => self.on_item_start(idx, index, timeout, sink),
                Ok(Event::Stopped { unrun }) => self.on_stopped(idx, unrun),
                Ok(Event::ItemDone { index }) => self.on_item_done(idx, index, sink)?,
                Ok(Event::SessionExit { reason, returncode }) => {
                    self.on_session_exit(idx, reason, returncode)
                }
                Ok(done @ Event::Done { .. }) => self.on_done(idx, done),
                // Lazy-mode events; a full-collection pool never emits them.
                Ok(Event::LazyReady { .. })
                | Ok(Event::FileCollected { .. })
                | Ok(Event::ItemStartId { .. })
                | Ok(Event::ItemDoneId { .. })
                | Ok(Event::StoppedIds { .. })
                // Single-session only.
                | Ok(Event::Interrupted {}) => Step::Next,
                Err(e) => self.on_crash(idx, e, sink)?,
            };
            match step {
                Step::Next => self.after_event(sink)?,
                Step::Skip => {}
                Step::Stop => break,
            }
        }
        Ok(self.finish(sink))
    }

    /// Wait for the next worker event. Timeouts close a due seeding round and
    /// run the watchdog tick, then wait again. `None` = stop (interrupted).
    fn next_event(&mut self, sink: &mut Sink) -> Result<Option<(usize, Result<Event>)>> {
        loop {
            let tick = std::time::Duration::from_millis(500);
            let wait = match self.seed_round_deadline.filter(|_| self.seed_round_open) {
                Some(t) => t
                    .saturating_duration_since(std::time::Instant::now())
                    .min(tick),
                None => tick,
            };
            let (dist, ids_store) = (self.dist, &self.ids_store);
            match self.pr.next(wait, sink, &mut self.states, |w, s| {
                s.running.map(|i| report_nodeid(ids_store, dist, w, i))
            }) {
                Next::Event(idx, event) => {
                    self.recorder.seen(idx);
                    // A crash or pytest.exit() ends the test in flight.
                    if matches!(event, Err(_) | Ok(Event::SessionExit { .. })) {
                        self.recorder.done(idx);
                    }
                    return Ok(Some((idx, event)));
                }
                Next::Timeout => {
                    if self.seed_round_open
                        && seed_round_due(
                            self.states.iter().map(|s| s.extra.seeded || s.dead),
                            self.seed_round_deadline,
                            std::time::Instant::now(),
                        )
                    {
                        if let Some(d) = self.dispatch.as_mut() {
                            self.seed_round_open = false;
                            let chunk = d.chunk;
                            release_lookahead(
                                &mut self.states,
                                d,
                                chunk,
                                self.ctl.designate,
                                self.ctl.stopping,
                            )?;
                        }
                    }
                    self.pr.tick(sink, &mut self.states);
                }
                Next::Stop => return Ok(None),
            }
        }
    }

    fn on_report(&mut self, idx: usize, mut r: proto::Report, sink: &mut Sink) -> Step {
        if self.dist == Dist::Each {
            // The run legitimately holds every test once PER
            // WORKER; the keyed Run needs distinct ids.
            r.nodeid.push_str(&format!(" [gw{idx}]"));
        }
        // With reruns on, reports of an in-flight item are buffered:
        // a failed attempt may be discarded and retried, and only
        // the FINAL attempt reaches the user/output/exit code.
        let s = &mut self.states[idx];
        if let Some(i) = s.running {
            if self.retry.budget(&i) > 0 {
                s.attempt_failed |= r.outcome == "failed";
                s.attempt.push(r);
                return Step::Skip;
            }
        }
        let running = s.running;
        let dispatch = &mut self.dispatch;
        self.pr
            .report(&mut self.ctl, &mut self.states, idx, r, sink, || {
                promote_partners(dispatch, running)
            });
        Step::Next
    }

    fn on_collection_done(&mut self, idx: usize, done: Event, sink: &mut Sink) -> Result<Step> {
        let Event::CollectionDone {
            count,
            hash,
            ids,
            serial,
            cache_dir: cd,
            flaky,
            groups,
            chains,
            locations: _,
            marks: _,
            rootdir,
            args_source: _,
            root_args: _,
            inifile: _,
            order_flags: _,
            confcutdir: _,
            maxfail: reported_maxfail,
            deselected,
            collect_seconds,
        } = done
        else {
            unreachable!("on_collection_done takes CollectionDone");
        };
        let dist = self.dist;
        let pr = &mut self.pr;
        self.collect_times.extend(collect_seconds);
        pr.run.deselected = pr.run.deselected.max(deselected);
        // pytest's own resolution (argv + addopts, last wins) is
        // authoritative; it arrives before any item is dispatched.
        if reported_maxfail.is_some() {
            self.ctl.maxfail = reported_maxfail;
        }
        if let Some(cd) = cd {
            pr.cache_dir.get_or_insert(cd);
        }
        if let Some(rd) = &rootdir {
            pr.sources.set_rootdir(rd);
        }
        if let Some(ids) = &ids {
            pr.sources.record(ids);
            pr.run.junit.set_collection_order(ids);
        }
        // Replay runs with reruns off, @mark.flaky included: a retried
        // attempt would be requeued onto a dispatch queue replay never
        // builds, silently dropping the failure being reproduced.
        let chains: HashMap<u64, u64> = chains
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(k, root)| Some((k.parse().ok()?, root)))
            .collect();
        if dist != Dist::Each && self.pinned.is_none() {
            if let Some(f) = flaky {
                for (k, v) in f {
                    if let Ok(i) = k.parse::<u64>() {
                        self.retry.marked.insert(i, v);
                    }
                }
            }
            // A chain member is never rerun: the retry could land on
            // another worker, where the chain's earlier outcomes are
            // unknown (pytest-dependency skips instead of reporting
            // the failure) or its order doesn't hold (pytest-order).
            for &i in chains.keys() {
                self.retry.marked.insert(i, 0);
            }
        }
        // Under loadgroup a chain is one more xdist_group (a member's
        // own group wins).
        let mut groups = groups;
        if dist == Dist::Loadgroup && !chains.is_empty() {
            let g = groups.get_or_insert_with(HashMap::new);
            for (&i, &root) in &chains {
                g.entry(i.to_string())
                    .or_insert_with(|| format!("\u{0}dependency-{root}"));
            }
        }
        match &self.reference {
            None => {
                self.reference = Some((count, hash));
                self.ctl.total_items = count as usize;
                pr.prog.set_total(if dist == Dist::Each {
                    self.ctl.total_items * self.states.len()
                } else {
                    self.ctl.total_items
                });
            }
            Some((ref_count, ref_hash)) => {
                if *ref_count != count || *ref_hash != hash {
                    // Same args should collect identically; divergence
                    // means nondeterministic collection (random-order
                    // plugins etc.), so refuse rather than misassign.
                    for s in &mut self.states {
                        let _ = s.worker.send(&proto::Command::Shutdown);
                    }
                    bail!(
                        "workers collected different test sets \
                         ({ref_count} vs {count} items); cannot dispatch safely. \
                         Workers must collect the same ids in the same order. \
                         Common causes: pytest-randomly without a fixed seed, \
                         parametrize IDs derived from time/randomness, or \
                         parametrize over a set (set/dict iteration order of \
                         strings changes with PYTHONHASHSEED, random per process). \
                         Workarounds: -p no:randomly, stable parametrize ids, \
                         a list or sorted(...) instead of a set, a fixed \
                         PYTHONHASHSEED for the run, or -n 0. \
                         `rstest migrate-check` names the unstable sites"
                    );
                }
            }
        }
        if let Some(ids) = &ids {
            note_cross_file_chains(ids, &chains);
        }
        if let Some(ids) = ids {
            // The auto-quarantine cap is a share of the tests this run
            // reports: the collected suite, or a shard's bucket below.
            self.ctl.fail_count.set_total(ids.len());
            if self.pinned.is_some() {
                self.replay.serial.extend(serial.iter().flatten().copied());
            }
            // Replay pins the exact per-worker lists, so the dynamic
            // dispatch queue is never built; seeding happens below.
            if self.dispatch.is_none() && dist != Dist::Each && self.pinned.is_none() {
                self.build_queue(&ids, serial, groups, &chains, sink);
            }
            self.ids_store.get_or_insert(ids);
        }
        self.states[idx].extra.collected = true;
        Ok(Step::Next)
    }

    /// The first full id list: pick what runs (shard, incremental, budget) and
    /// build the dispatch queue.
    fn build_queue(
        &mut self,
        ids: &[String],
        serial: Option<Vec<u64>>,
        groups: Option<HashMap<String, String>>,
        chains: &HashMap<u64, u64>,
        sink: &mut Sink,
    ) {
        let dist = self.dist;
        let keep = select_keep(
            ids,
            groups.as_ref(),
            chains,
            dist,
            self.shard,
            self.skip_ids,
            self.budget,
            &self.duration_cache,
            &self.scope_costs,
            &self.signals,
            self.states.len(),
            &mut self.ctl,
            &mut self.pr,
            &mut self.cached_ids,
            sink,
        );
        if let Some(job) = self.cofail_job.take() {
            self.signals.cofail = job.join().unwrap_or_default();
        }
        self.dispatch = build_dispatch(
            ids,
            serial.unwrap_or_default(),
            groups.unwrap_or_default(),
            &self.duration_cache,
            &self.signals,
            &self.scope_costs,
            self.states.len(),
            dist,
            self.order,
            self.shuffle,
            keep.as_ref(),
            chains,
        );
        // Shuffle sets its own order; the affinity modes
        // keep a group's order.
        if dist == Dist::Load && self.shuffle.is_none() {
            if let Some(d) = self.dispatch.as_mut() {
                let known = crate::reporting::absorbed::load_culprits();
                let last: HashSet<u64> = (0..ids.len() as u64)
                    .filter(|&i| known.contains_key(&ids[i as usize]))
                    .collect();
                d.defer(&last);
            }
        }
        if self.cfg.mode == crate::reporting::progress::Mode::Verbose {
            if let Some(l) = self.dispatch.as_ref().and_then(|d| d.failfast) {
                sink.warn(&failfast_note(l));
            }
        }
    }

    fn on_item_start(
        &mut self,
        idx: usize,
        index: u64,
        timeout: Option<f64>,
        sink: &mut Sink,
    ) -> Step {
        self.states[idx].start(
            index,
            orchestrator::watchdog_for(self.cfg.worker_timeout, timeout),
        );
        let resolved = nodeid_at(&self.ids_store, index).map(str::to_string);
        // Journal the emergent schedule: worker `idx` started this
        // nodeid, in order. Recorded per worker so replay can re-pin it.
        if self.journaling {
            match &resolved {
                Some(id) if self.journaled.insert(index) => self.recorder.start(idx, id.clone()),
                Some(_) => self.recorder.untracked(),
                None => {}
            }
        }
        let nodeid = resolved.unwrap_or_else(|| format!("<item #{index}>"));
        self.pr.prog.item_started(sink, idx, nodeid);
        Step::Next
    }

    /// A worker finished item `index`: requeue it for a rerun, or record it;
    /// then refill the worker once it is half-drained.
    fn on_item_done(&mut self, idx: usize, index: u64, sink: &mut Sink) -> Result<Step> {
        self.recorder.done(idx);
        self.pr.prog.item_finished(sink, idx);
        let chunk = self.dispatch.as_ref().map_or_else(
            || chunk_size(self.ctl.total_items, self.states.len()),
            |d| d.chunk,
        );
        let s = &mut self.states[idx];
        s.done(&index);
        // --dist each / replay: top up from the unsent backlog. Before the
        // attempt settles: a maxfail trip there must not change this feed.
        feed(s, self.ctl.stopping);
        // Match the known-flaky gate on the CLEAN nodeid from ids_store, not the
        // report's: under Dist::Each that carries a ` [gwN]` suffix and would
        // never match the history set. The crash path uses the same lookup.
        let nodeid = nodeid_at(&self.ids_store, index);
        let finish = s.finish(index, nodeid, &mut self.retry);
        let counted = self.ctl.fail_count.n;
        let rerun = self
            .pr
            .settle(&mut self.ctl, &mut self.states, idx, finish, sink);
        if self.ctl.fail_count.n > counted {
            promote_partners(&mut self.dispatch, Some(index));
        }
        let Some(d) = self.dispatch.as_mut() else {
            return Ok(Step::Next);
        };
        d.requeued.extend(rerun);
        let s = &mut self.states[idx];
        // Refill when half-drained. Threshold must never be 0: the
        // worker HOLDS its last pending item (nextitem lookahead), so
        // outstanding floors at 1 until refilled; a 0 threshold deadlocks.
        if !self.ctl.stopping && s.outstanding.len() <= (chunk / 2).max(1) {
            // An idle worker holds a lone new item (a rerun, the
            // serial phase) for its successor: dispatch again, as
            // when seeding, to send one or release it.
            let idle = s.outstanding.is_empty();
            dispatch_to(s, d, chunk, idx == self.ctl.designate)?;
            if idle {
                dispatch_to(s, d, chunk, idx == self.ctl.designate)?;
            }
        }
        Ok(Step::Next)
    }

    fn on_stopped(&mut self, idx: usize, unrun: Vec<u64>) -> Step {
        // Either the reply to stop_run (the run is stopping), or the
        // worker's own session stopped (`session.shouldstop`, e.g.
        // --sw): those items never ran there.
        let s = &mut self.states[idx];
        s.finishing = true;
        s.extra.stopped = true;
        for i in &unrun {
            s.forget(i);
        }
        if !self.ctl.stopping {
            // Not a global stop: the worker left its run loop, so it
            // takes no more items (anything already sent comes back
            // at its Done). Redistribute to the other workers.
            s.ended = true;
            if let Some(d) = self.dispatch.as_mut() {
                d.requeued.extend(unrun);
            }
        }
        Step::Next
    }

    fn on_session_exit(&mut self, idx: usize, reason: String, returncode: i32) -> Step {
        // pytest.exit() in a test ends the whole run, as under pytest:
        // every worker finishes its test in flight and starts nothing
        // more. The calling test never finished, so (like pytest) it
        // has no outcome. The worker's Done follows.
        if let Some(i) = self.states[idx].session_exit() {
            if let Some(id) = nodeid_at(&self.ids_store, i) {
                let id = if self.dist == Dist::Each {
                    format!("{id} [gw{idx}]")
                } else {
                    id.to_string()
                };
                self.pr.run.forget_unfinished(&id);
            }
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
        // A session that ended on its own (see Stopped) never ran what
        // reached it after it left its loop: a refill or a rerun.
        // Requeue it for the live workers, unless the run is stopping.
        let left: Vec<u64> = s.outstanding.drain(..).collect();
        if !self.ctl.stopping {
            if let Some(d) = self.dispatch.as_mut() {
                d.requeued.extend(left);
            }
        }
        if all_done {
            Step::Stop
        } else {
            Step::Next
        }
    }

    fn on_crash(&mut self, idx: usize, e: anyhow::Error, sink: &mut Sink) -> Result<Step> {
        let dist = self.dist;
        // Name the cause (exit status, stderr tail) before anything below
        // reaps the worker, which kills first and would hide it.
        let e = self.states[idx].worker.explain_failure(e);
        if let Some(winput) = self.states[idx].extra.node_input.take() {
            self.pending_downs.push_back((winput, format!("{e:#}")));
        }
        // The limit that killed it, when the watchdog did (names it in the
        // fabricated failure).
        let killed_by = if self.states[idx].timeout_killed {
            self.states[idx].running_watchdog
        } else {
            None
        };
        let restartable = self.pr.restartable(self.states[idx].extra.collected);
        // Same known-flaky gate as the ItemDone path, on the clean nodeid.
        let ids_store = &self.ids_store;
        let crash = self.states[idx].crash(restartable, &mut self.retry, |&i| {
            nodeid_at(ids_store, i).map(str::to_string)
        });
        let rest = crash.rest;
        if let (Some(i), Some(d)) = (crash.retry, self.dispatch.as_mut()) {
            d.requeued.push_back(i);
        }
        if let Some(i) = crash.report {
            let fab = orchestrator::fabricate_crash_report(
                report_nodeid(&self.ids_store, dist, idx, i),
                killed_by,
                idx,
                &e,
            );
            orchestrator::record_fabricated(
                sink,
                &mut self.pr.run,
                &mut self.pr.prog,
                Some(idx),
                fab,
            );
        }
        if restartable {
            if dist == Dist::Each {
                self.each_remnant[idx] = Some(rest);
            } else if self.pinned.is_some() && self.states[idx].extra.seeded {
                // Replay: the replacement runs only what this worker
                // had left, in order. Without this it would be seeded
                // with the full recorded list and re-run tests that
                // already finished (including the crasher, in a loop
                // until the restart budget ran out). A worker that died
                // before it was seeded ran nothing, so its replacement
                // takes the full recorded list (no remnant).
                self.replay.remnant[idx] = Some(rest);
            } else if let Some(d) = self.dispatch.as_mut() {
                d.requeued.extend(rest);
            }
            let (cfg, session) = (self.cfg, &self.session);
            self.pr.respawn(idx, &mut self.states, sink, |tx| {
                Ok(WorkerState::fresh(
                    spawn_session(cfg.python, idx, cfg.n, cfg.worker_env, session, tx)?,
                    Eager::default(),
                ))
            })?;
            return Ok(Step::Next);
        }
        // No replacement. Under --dist each and replay the items
        // are bound to this slot (each worker runs its own copy;
        // replay pins the recorded worker), so they cannot move:
        // report them as not run. Otherwise survivors take them
        // over (the idle-survivor kick below), and whatever no
        // survivor is left to run is swept up after the loop.
        if dist == Dist::Each || self.pinned.is_some() {
            let held = self.replay.serial_held[idx].take().unwrap_or_default();
            report_slot_lost(
                idx,
                rest.into_iter().chain(held),
                dist,
                &self.ids_store,
                &mut self.pr.run,
                &mut self.pr.prog,
                sink,
            );
        } else if let Some(d) = self.dispatch.as_mut() {
            d.requeued.extend(rest);
        }
        // A finishing worker keeps listening, as for reruns.
        let gone = self
            .pr
            .retire(idx, &e, &mut self.states, &mut self.ctl.designate, |s| {
                !s.dead && !s.ended && !s.extra.stopped
            });
        Ok(if gone { Step::Stop } else { Step::Next })
    }

    /// After each handled event: route crashed workers' node-downs, fall back
    /// when the id carrier died, start the serial phase, then seed and
    /// dispatch (replay, `--dist each`, or the shared queue).
    fn after_event(&mut self, sink: &mut Sink) -> Result<()> {
        let dist = self.dist;
        let states = &mut self.states;
        let ctl = &self.ctl;
        hand_off_node_downs(&mut self.pending_downs, states, sink);

        // If the designated id-carrier died before delivering ids, fall
        // back to identity order rather than stalling. Serial marks are
        // unknown in that case, so warn. Not under replay: its `dispatch` is
        // always None by design (the pinned lists replace the queue), so a
        // gw0 that simply finished would otherwise trip this and hand the
        // whole suite to whichever workers are still open.
        if dist != Dist::Each
            && self.pinned.is_none()
            && self.dispatch.is_none()
            && self.reference.is_some()
            && states[0].dead
        {
            sink.warn(
                "rstest: id-carrier worker died before reporting; \
                 falling back to collection order (serial marks unknown)",
            );
            self.dispatch = Some(Dispatch {
                chunk: chunk_size(ctl.total_items, states.len()),
                order: (0..ctl.total_items as u64).collect(),
                slow_count: 0,
                lead_ends: Vec::new(),
                long: HashSet::new(),
                fixture_groups: Vec::new(),
                failfast: None,
                partners: Default::default(),
                units: Default::default(),
                hidden: 0,
                cursor: 0,
                group_ends: None,
                requeued: VecDeque::new(),
                serial: VecDeque::new(),
                serial_active: false,
            });
        }

        // Activate the serial phase once every non-designate worker has
        // fully finished its session (Done = fixtures torn down).
        if let Some(d) = self.dispatch.as_mut() {
            if !ctl.stopping
                && !d.serial_active
                && !d.serial.is_empty()
                && states
                    .iter()
                    .enumerate()
                    .all(|(i, s)| i == ctl.designate || s.dead)
                && !states[ctl.designate].dead
            {
                d.serial_active = true;
                let chunk = d.chunk;
                // Kick the (idle, held-open) designate: two dispatches so
                // the first serial item has a known successor.
                let s = &mut states[ctl.designate];
                dispatch_to(s, d, chunk, true)?;
                dispatch_to(s, d, chunk, true)?;
            }
        }

        // Replay: seed each worker with its recorded nodeids (resolved to this
        // run's indices), in the recorded order. Bypasses the dynamic queue
        // entirely, so like --dist each it drains and EndSessions on its own.
        if let Some(pin) = self.pinned {
            seed_replay(
                pin,
                &mut self.replay,
                states,
                &self.ids_store,
                &self.reference,
                ctl.stopping,
                sink,
            );
            return Ok(());
        }

        // Each-mode: a verified worker is seeded with the FULL suite (or a
        // crash replacement's remainder) and released immediately. No shared
        // queue and no reruns, so it drains then EndSessions independently.
        if dist == Dist::Each {
            // Wait for the designate's id list (unless it died without one):
            // a crash report needs it to name the test, and the id list can
            // lag another worker's CollectionDone.
            let ids_ready =
                self.reference.is_some() && (self.ids_store.is_some() || states[0].dead);
            seed_each(
                states,
                &mut self.each_remnant,
                ctl.total_items,
                ids_ready,
                ctl.stopping,
            );
            return Ok(());
        }

        if let Some(d) = self.dispatch.as_mut() {
            seed_new_workers(
                d,
                states,
                ctl.designate,
                ctl.stopping,
                &mut self.seed_round_open,
                &mut self.seed_round_deadline,
            )?;
        }

        if let Some(d) = self.dispatch.as_mut().filter(|_| !ctl.stopping) {
            kick_idle_for_requeued(d, states, ctl.designate)?;
        }

        if let Some(d) = self.dispatch.as_ref() {
            end_drained_sessions(d, states, ctl.designate, ctl.stopping);
        }
        Ok(())
    }

    /// Wind-down: report what no worker was left to run, carry forward the
    /// incremental skips, write the replay journal, and build the outcome.
    fn finish(mut self, sink: &mut Sink) -> PoolOutcome {
        let dist = self.dist;
        let pr = &mut self.pr;
        // Every worker able to run the rest died for good: report what never ran
        // (reclaimed, never dispatched, or serial) instead of dropping it from the
        // artifacts. Not after a -x/--maxfail stop, where unrun tests are expected.
        if pr.lost_worker && !self.ctl.stopping {
            if let Some(d) = self.dispatch.as_mut() {
                let unrun: Vec<u64> = d
                    .requeued
                    .drain(..)
                    .chain(d.order.drain(d.cursor..))
                    .chain(d.serial.drain(..))
                    .collect();
                for i in unrun {
                    let fab = orchestrator::fabricate_lost_report(
                        report_nodeid(&self.ids_store, dist, 0, i),
                        orchestrator::LOST_NO_WORKER,
                    );
                    orchestrator::record_fabricated(sink, &mut pr.run, &mut pr.prog, None, fab);
                }
            }
        }
        // --incremental: carry forward the skipped tests as cached passes so every
        // artifact reflects the whole suite. They passed last run and their source
        // is unchanged, so they never affect the exit status.
        for id in &self.cached_ids {
            pr.run.record_cached(id.clone());
        }
        pr.run.cap_total = self.ctl.fail_count.total;
        let (collection_size, collection_hash) = match self.reference {
            Some((count, hash)) => (count, Some(hash)),
            None => (0, None),
        };
        // Persist the schedule for `rstest replay`. Best-effort; a write failure
        // never affects the run's outcome.
        if self.journaling {
            let (assignment, timeline) = self.recorder.finish();
            let mut journal = crate::replay::Journal::record(
                self.cfg.worker_env.run_uid.clone(),
                self.cfg.n,
                dist_name(dist).to_string(),
                self.shuffle,
                self.cfg.args.to_vec(),
                collection_hash.clone(),
                collection_size,
                assignment,
            );
            journal.timeline = Some(timeline);
            crate::replay::write(&journal);
        }
        let workers = self.states.into_iter().map(|s| s.worker).collect();
        let mut out = self.pr.finish(workers, self.cfg.reruns, false);
        out.collection_hash = collection_hash;
        out.collection_size = collection_size;
        out.fixture_groups = self
            .dispatch
            .as_mut()
            .map(|d| std::mem::take(&mut d.fixture_groups))
            .unwrap_or_default();
        self.collect_times.sort_by(f64::total_cmp);
        out.collect_seconds = crate::reporting::history::median(&self.collect_times);
        out
    }
}
