//! Multi-worker execution: in-worker item dispatch (the xdist model).
//!
//! Every worker runs an IDENTICAL session (same args), preserving pytest's
//! config/conftest/skip semantics. Workers verify by count+hash against the
//! first collection; ids ride the wire from the designated worker only.
//!
//! Seeding is barrier-free except the dispatch queue, which waits for the
//! designated worker's id list. Items flow in contiguous chunks (or whole-file
//! groups under --dist loadfile); cached long-poles go out first, individually.
//!
//! Gotcha: the worker holds its last pending item until it learns the
//! successor (nextitem lookahead), so dispatch thresholds must never reach 0
//! and no_more_items must be sent as soon as a worker's queue truly ends.
//!
//! SERIAL PHASE: @pytest.mark.serial items run on the designated worker
//! (lowest alive index) exclusively, after every other worker's session has
//! finished (Done = fixtures torn down, ports/DBs released).
//!
//! CRASH HANDLING: workers announce item_start before each test, so a dead
//! worker's in-flight item is reported failed and NOT retried (segfault-loop
//! guard); its outstanding items requeue; a capped-budget respawn reuses gwN.

mod dispatch;
pub use dispatch::FixtureGroup;
mod eager;
mod io;
mod replay;
mod state;

pub(crate) use dispatch::chunk_size;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

use anyhow::Result;

use crate::proto;
use crate::reporting::progress::Progress;
use crate::reporting::report::Run;
use crate::reporting::sink::Sink;
use crate::scheduling::orchestrator;

use crate::scheduling::inflight::Finish;
use crate::scheduling::orchestrator::PoolCtl;
use crate::scheduling::pool_run::PoolRun;
use crate::scheduling::reruns::Reruns;
use dispatch::Dispatch;
use io::{dispatch_to, feed, release_lookahead};
use state::WorkerState;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Dist {
    /// Dynamic chunks, duration-aware (default).
    Load,
    /// Whole-file groups: file affinity + in-file order preserved.
    /// The remedy for order-dependent suites (xdist --dist=loadfile).
    Loadfile,
    /// Fixture-scope affinity: a class's tests stay together, module
    /// functions stay with their module (xdist --dist=loadscope).
    Loadscope,
    /// @pytest.mark.xdist_group affinity across files; unmarked tests
    /// distribute individually (xdist --dist=loadgroup).
    Loadgroup,
    /// Every worker runs the FULL suite (xdist --dist=each). No dispatch
    /// queue; a crash replacement gets only the dead worker's remaining
    /// items. Outcomes keyed "nodeid [gwN]" (every test runs N times).
    Each,
}

impl Dist {
    /// The `--dist` name ([`FromStr`](std::str::FromStr)'s inverse).
    pub fn name(self) -> &'static str {
        match self {
            Dist::Load => "load",
            Dist::Loadfile => "loadfile",
            Dist::Loadscope => "loadscope",
            Dist::Loadgroup => "loadgroup",
            Dist::Each => "each",
        }
    }

    /// The affinity group a test belongs to; a dispatch never splits one.
    /// `Loadfile`: the file. `Loadscope`: the fixture scope, the nodeid minus
    /// its last segment (class methods key on `file::Class`, module functions
    /// on the file). Other modes: the test itself.
    pub fn group_key(self, id: &str) -> &str {
        match self {
            Dist::Loadfile => crate::text::nodeid_file(id),
            Dist::Loadscope => id.rsplit_once("::").map_or(id, |(head, _)| head),
            _ => id,
        }
    }
}

impl std::str::FromStr for Dist {
    type Err = String;

    /// The single source of truth for the `--dist` name set, parsed once per
    /// run. `Err` carries the user-facing message.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "load" => Dist::Load,
            "loadfile" => Dist::Loadfile,
            "loadscope" => Dist::Loadscope,
            "loadgroup" => Dist::Loadgroup,
            "each" => Dist::Each,
            other => {
                return Err(format!(
                    "unknown --dist mode: {other} (use load|loadfile|loadscope|loadgroup|each)"
                ))
            }
        })
    }
}

/// Dispatch ordering under `--dist load`. Ignored by the affinity/each modes
/// (their order is the affinity contract, not a tunable).
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum Order {
    /// Slow tests first, to pack workers (best wall-clock throughput).
    #[default]
    Throughput,
    /// Recently failed, then near changed code, then flaky tests first, then
    /// the throughput order for the rest: earliest red signal, for `--watch` and PR CI (compose with
    /// `--maxfail`).
    FailFast,
}

impl std::str::FromStr for Order {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "throughput" => Order::Throughput,
            // Accept the hyphen spelling (the flag/doc form) and the
            // underscore for convenience.
            "fail-fast" | "failfast" | "fail_fast" => Order::FailFast,
            other => {
                return Err(format!(
                    "unknown --order mode: {other} (use throughput|fail-fast)"
                ))
            }
        })
    }
}

/// The `-v` line saying what fail-fast pulled to the front, so a run's order
/// is explainable.
fn failfast_note(l: crate::scheduling::ordering::FailFastLead) -> String {
    if l.len() == 0 {
        return "rstest: fail-fast: no recent failures, changes or flakes; throughput order"
            .to_string();
    }
    format!(
        "rstest: fail-fast: leading with {} recent failures, {} near changes, {} flaky",
        l.failed, l.near, l.flaky
    )
}

/// Drop quarantined ids from the flake history fail-fast ranks on, so they
/// fall into the normal (clean) tail instead of leading the queue.
fn without_quarantined(
    mut history: std::collections::HashMap<String, crate::reporting::flakes::FlakeStats>,
    quarantine: Option<&regex::RegexSet>,
) -> std::collections::HashMap<String, crate::reporting::flakes::FlakeStats> {
    if let Some(q) = quarantine {
        history.retain(|id, _| !q.is_match(id));
    }
    history
}

/// `--budget`: the wall time to fill, and each test's median setup seconds
/// from the run history (its call seconds come from the duration cache).
pub struct Budget {
    pub secs: f64,
    /// As typed (`90s`), for the summary line.
    pub label: String,
    /// Median setup seconds from the run history (which also holds the wider
    /// fixtures a test set up first), for the tests the duration cache has
    /// no measured own setup for.
    pub setup: std::collections::HashMap<String, f64>,
}

/// [`without_quarantined`] for co-failure partners: a quarantined test
/// neither leads nor gets pulled forward by another's failure.
fn without_quarantined_partners(
    mut cofail: crate::reporting::history::CoFail,
    quarantine: Option<&regex::RegexSet>,
) -> crate::reporting::history::CoFail {
    if let Some(q) = quarantine {
        cofail.retain(|id, _| !q.is_match(id));
        for partners in cofail.values_mut() {
            partners.retain(|(b, _)| !q.is_match(b));
        }
    }
    cofail
}

/// A counted failure of queue item `failed`: pull its co-failure partners
/// forward (a no-op unless fail-fast found some).
fn promote_partners(dispatch: &mut Option<Dispatch>, failed: Option<u64>) {
    if let (Some(d), Some(i)) = (dispatch.as_mut(), failed) {
        d.promote(i);
    }
}

/// Worker-pool parameters common to the eager (`run_pool`) and lazy
/// (`run_lazy_pool`) orchestrators. Bundled so each entry point takes a handful
/// of mode-specific args on top rather than one flat ~17-arg list.
pub struct PoolConfig<'a> {
    pub python: &'a Path,
    pub n: usize,
    pub args: &'a [String],
    pub mode: crate::reporting::progress::Mode,
    pub maxfail: Option<u64>,
    pub reruns: u32,
    pub only_rerun: &'a [regex::Regex],
    pub worker_timeout: Option<std::time::Duration>,
    /// Some(set) => --reruns-only-known-flaky: only tests in this set (prior
    /// flaky history) or explicitly @mark.flaky-marked are rerun-eligible.
    pub known_flaky: Option<&'a std::collections::HashSet<String>>,
    pub worker_env: &'a crate::scheduling::worker::WorkerEnv,
    /// `--fork-pool`: fork-prewarm the initial pool off one warm zygote (Unix
    /// only; ignored elsewhere / on the crash-respawn path). Pays the vendored
    /// pytest import once per run instead of once per worker.
    pub fork_prewarm: bool,
    /// The run's quarantine. Fail-fast ordering drops its ids from the suspect
    /// set: a quarantined test fails every run by design, so leading with it
    /// would trip `-x`/`--maxfail` and then be forgiven post-run. The `-x` /
    /// `--maxfail` count skips its failures (see [`orchestrator::MaxfailCount`]).
    pub quarantine: Option<&'a orchestrator::Quarantine>,
}

/// Everything the orchestrator loop produces from one pool run, handed back to
/// `run.rs` for post-run reporting and gates.
pub struct PoolOutcome {
    /// Merged per-test results across all workers.
    pub run: Run,
    /// The live progress renderer, carried out so the caller can print the
    /// closing summary in the same style.
    pub prog: Progress,
    /// Per-fixture setup timings (doctor mode), aggregated across workers.
    pub fixtures: Vec<proto::FixtureStat>,
    /// Modules/classes `--dist load` kept on one worker for their fixture
    /// cost (empty on paths that never group).
    pub fixture_groups: Vec<dispatch::FixtureGroup>,
    /// Deduplicated session/collect/runtest warnings.
    pub warnings: Vec<proto::WarningEntry>,
    /// pytest's cache dir (from the designate worker), where the merged
    /// lastfailed cache is written after the run.
    pub cache_dir: Option<String>,
    /// Reconciled process exit status for the run.
    pub exitstatus: i32,
    /// Full-collection identity for `--shard` verification: sha256 of the
    /// ordered nodeid list, as agreed by every worker. `None` on paths with no
    /// worker collection hash (single-worker / lazy).
    pub collection_hash: Option<String>,
    /// Number of collected tests (the reference count all workers agreed on);
    /// 0 when unknown.
    pub collection_size: u64,
    /// Wall time to spawn the initial worker pool (fork-prewarm zygote or plain
    /// per-worker spawns), for `--doctor` startup reporting. 0.0 on paths that
    /// don't spawn a pool (single-worker).
    pub startup_seconds: f64,
    /// The largest peak RSS any worker reported at its session end (bytes);
    /// `None` on the single-session path and where workers can't measure it.
    pub peak_rss: Option<u64>,
    /// Whether the initial pool was actually fork-prewarmed off a zygote (not
    /// merely requested: `--fork-pool` is a no-op off Unix and on paths that
    /// don't spawn a pool). Feeds the `--doctor` report.
    pub fork_prewarmed: bool,
    /// `--fork-pool=app`: the modules the workers imported, for the manifest.
    pub warm_record: crate::scheduling::warm::Record,
    /// `--fork-pool=app`: what the template imported (set after the run).
    pub warm: Option<crate::reporting::report::WarmStats>,
    /// pytest's rootdir and the collected test files' fingerprints, which the
    /// duration cache tags this run's timings with.
    pub sources: crate::scheduling::durations::Collected,
    /// Seconds one worker spends collecting the whole suite, for auto-lazy's
    /// long-pole budget (see `walls::COLLECT_FILE`). `None` when no worker
    /// reported it (single session, lazy pool).
    pub collect_seconds: Option<f64>,
    /// The run used lazy collection (its wall is recorded per mode, see
    /// `walls::MODE_WALL_FILE`).
    pub lazy: bool,
    /// Workers already sent `Shutdown` but not yet reaped, so their teardown
    /// (atexit handlers, coverage data files) overlaps the post-run saves.
    /// Reap with [`PoolOutcome::reap_workers`] before reading anything they
    /// write on exit, and before the run returns.
    pub exiting: Vec<crate::scheduling::worker::Worker>,
}

impl PoolOutcome {
    /// Wait for every [`PoolOutcome::exiting`] worker to exit.
    pub fn reap_workers(&mut self) {
        for w in self.exiting.drain(..) {
            let _ = w.wait();
        }
    }
}

/// The `--dist` name for a mode, for the replay journal (inverse of the
/// `FromStr` above; kept beside it so the two never drift).
fn dist_name(dist: Dist) -> &'static str {
    match dist {
        Dist::Load => "load",
        Dist::Loadfile => "loadfile",
        Dist::Loadscope => "loadscope",
        Dist::Loadgroup => "loadgroup",
        Dist::Each => "each",
    }
}

/// The clean nodeid for a dispatched index, from the designate's id list.
fn nodeid_at(ids_store: &Option<Vec<String>>, index: u64) -> Option<&str> {
    ids_store
        .as_ref()
        .and_then(|v| v.get(index as usize))
        .map(String::as_str)
}

/// The report nodeid for a dispatched index: the clean nodeid, with the
/// ` [gwN]` suffix under `--dist each` (every worker runs its own copy).
fn report_nodeid(ids_store: &Option<Vec<String>>, dist: Dist, worker: usize, index: u64) -> String {
    let mut nodeid = nodeid_at(ids_store, index)
        .map(str::to_string)
        .unwrap_or_else(|| format!("<collected item #{index}>"));
    if dist == Dist::Each {
        nodeid.push_str(&format!(" [gw{worker}]"));
    }
    nodeid
}

/// How the eager pool shapes its run, on top of the [`PoolConfig`] both pools
/// share.
pub struct PoolPlan<'a> {
    pub dist: Dist,
    pub order: Order,
    /// `--durations N` asked for: record per-phase timings for the report.
    pub track_durations: bool,
    pub shuffle: Option<u64>,
    pub shard: Option<(usize, usize)>,
    /// --incremental: nodeids that were green last run and whose covered
    /// source is unchanged. Collected but never dispatched; carried forward
    /// as cached passes. Empty = feature off.
    pub skip_ids: &'a HashSet<String>,
    /// `--order fail-fast` and `--budget`: tests near changed code (see
    /// `select::near_changes`). Empty under throughput or with no signal.
    pub near_changes: HashMap<String, u8>,
    /// `--budget`: run only what fits, picked after the shard and incremental
    /// filters (see `ordering::budget_select`).
    pub budget: Option<&'a Budget>,
    /// `rstest replay`: a recorded per-worker schedule to re-pin. When Some,
    /// the dynamic dispatch queue is bypassed entirely (each worker runs
    /// exactly its recorded nodeids in order) and no new journal is written.
    pub pinned: Option<&'a crate::replay::PinnedSchedule>,
}

pub fn run_pool(cfg: &PoolConfig, plan: PoolPlan, sink: &mut Sink) -> Result<PoolOutcome> {
    eager::EagerLoop::start(cfg, plan, sink)?.run(sink)
}

/// Which collected indices this run dispatches, in filter order: `--shard`
/// keeps bucket K (whole groups under an affinity mode), `--incremental`
/// moves unchanged-since-green tests to `cached`, then `--budget` keeps what
/// fits (the wall time already spent on pool start and collection comes off
/// it). `None` = every index. Adjusts the `-x` cap total and the progress
/// total to match.
#[allow(clippy::too_many_arguments)]
fn select_keep(
    ids: &[String],
    groups: Option<&HashMap<String, String>>,
    chains: &HashMap<u64, u64>,
    dist: Dist,
    shard: Option<(usize, usize)>,
    skip_ids: &HashSet<String>,
    budget: Option<&Budget>,
    duration_cache: &HashMap<String, f64>,
    scope_costs: &HashMap<String, f64>,
    signals: &crate::scheduling::ordering::FailFastSignals,
    workers: usize,
    ctl: &mut PoolCtl,
    pr: &mut PoolRun,
    cached_ids: &mut Vec<String>,
    sink: &mut Sink,
) -> Option<HashSet<u64>> {
    // --shard: keep only bucket K's node-ids, deselecting
    // the rest. Under an affinity dist mode we partition at
    // group granularity so a group is never split (its contract).
    let keep = shard.map(|(k, total)| {
        let idx = shard_partition(ids, groups, chains, dist, duration_cache, k, total);
        sink.warn(&format!(
            "rstest: shard {k}/{total} -> {} of {} test(s)",
            idx.len(),
            ids.len()
        ));
        ctl.fail_count.set_total(idx.len());
        idx.into_iter().collect::<HashSet<u64>>()
    });
    // --incremental: fold the skip set into `keep` — an index
    // whose nodeid is green+unchanged is deselected. Any such
    // index that would otherwise have run becomes a cached
    // pass. (run.rs guards this off for shard/shuffle, so
    // `keep` here is None unless sharding, which it isn't.)
    let keep = if skip_ids.is_empty() {
        keep
    } else {
        // A chain runs whole or not at all: one changed member reruns the
        // tests it depends on, which pytest-dependency needs in this session.
        let unskip = chain_rerun_ids(ids, chains, skip_ids);
        let narrowed: HashSet<String>;
        let skip_ids = if unskip.is_empty() {
            skip_ids
        } else {
            narrowed = skip_ids.difference(&unskip).cloned().collect();
            &narrowed
        };
        let (run_idx, mut cached, skipped_positions) = partition_skip(ids, keep.as_ref(), skip_ids);
        if !cached.is_empty() {
            // Count skipped POSITIONS, not deduped nodeids: a
            // nodeid at K collected positions removes K test
            // runs. `cached` (deduped) drives carry-forward;
            // `skipped_positions` keeps the message and the
            // progress total honest against `ids.len()`.
            sink.warn(&format!(
                "rstest: --incremental: {} of {} test(s) unchanged since \
                     last green -> skipped (cached)",
                skipped_positions,
                ids.len()
            ));
            // The progress total tracks only tests that run.
            pr.prog
                .set_total(ctl.total_items.saturating_sub(skipped_positions));
        }
        cached_ids.append(&mut cached);
        Some(run_idx)
    };
    // --budget: what fits, from what the shard and the
    // skip set left. Wall time already spent (pool start,
    // collection) comes off the budget.
    match budget {
        None => keep,
        Some(b) => {
            let cost = budget_costs(ids, duration_cache, b);
            let spent = pr.spawn_start.elapsed().as_secs_f64();
            let in_keep = |i: u64| keep.as_ref().is_none_or(|k| k.contains(&i));
            let mut pick = crate::scheduling::ordering::budget_select(
                ids,
                &cost,
                scope_costs,
                &signals.flakes,
                &signals.near,
                b.secs - spent,
                workers,
                in_keep,
            );
            close_chains(&mut pick.keep, chains, in_keep);
            sink.warn(&budget_summary(b, &pick, spent, workers));
            pr.run.budget_skipped = (0..ids.len() as u64)
                .filter(|&i| in_keep(i) && !pick.keep.contains(&i))
                .map(|i| ids[i as usize].clone())
                .collect();
            ctl.fail_count.set_total(pick.keep.len());
            pr.prog.set_total(pick.keep.len());
            Some(pick.keep)
        }
    }
}

/// A worker died for good under `--dist each` or replay: its items are bound
/// to its slot (each worker runs its own copy; replay pins the recorded
/// worker), so they cannot move to a survivor. Report them as not run.
fn report_slot_lost(
    idx: usize,
    items: impl Iterator<Item = u64>,
    dist: Dist,
    ids_store: &Option<Vec<String>>,
    run: &mut Run,
    prog: &mut Progress,
    sink: &mut Sink,
) {
    let reason = format!(
        "worker gw{idx} crashed and the restart budget was spent; \
         under {} its tests cannot move to another worker",
        if dist == Dist::Each {
            "--dist each"
        } else {
            "replay"
        }
    );
    for i in items {
        let fab =
            orchestrator::fabricate_lost_report(report_nodeid(ids_store, dist, idx, i), &reason);
        orchestrator::record_fabricated(sink, run, prog, Some(idx), fab);
    }
}

/// A worker finished item `index`: retry it if its attempt failed with budget
/// left (and the `--only-rerun` / known-flaky gates allow), else record the
/// final attempt; then refill the worker once it is half-drained.
#[allow(clippy::too_many_arguments)]
fn on_item_done(
    idx: usize,
    index: u64,
    states: &mut [WorkerState],
    dispatch: &mut Option<Dispatch>,
    ctl: &mut PoolCtl,
    retry: &mut Reruns<u64>,
    ids_store: &Option<Vec<String>>,
    run: &mut Run,
    prog: &mut Progress,
    sink: &mut Sink,
) -> Result<()> {
    prog.item_finished(sink, idx);
    let chunk = dispatch
        .as_ref()
        .map_or_else(|| chunk_size(ctl.total_items, states.len()), |d| d.chunk);
    let s = &mut states[idx];
    s.done(&index);
    // --dist each / replay: top up from the unsent backlog.
    feed(s, ctl.stopping);
    // Match the known-flaky gate on the CLEAN nodeid from ids_store, not the
    // report's: under Dist::Each that carries a ` [gwN]` suffix and would
    // never match the history set. The crash path uses the same lookup.
    match s.finish(index, nodeid_at(ids_store, index), retry) {
        None => {}
        Some(Finish::Requeue(i)) => {
            if let Some(d) = dispatch.as_mut() {
                d.requeued.push_back(i);
            }
        }
        Some(Finish::Finalize(attempt)) => {
            let counted = ctl.fail_count.n;
            orchestrator::finalize_attempt(sink, run, prog, &mut ctl.fail_count, idx, attempt);
            if ctl.fail_count.n > counted {
                promote_partners(dispatch, Some(index));
            }
            ctl.trip_maxfail(run, states);
        }
    }
    let s = &mut states[idx];
    // Refill when half-drained. Threshold must never be 0: the
    // worker HOLDS its last pending item (nextitem lookahead), so
    // outstanding floors at 1 until refilled; a 0 threshold deadlocks.
    if !ctl.stopping && s.outstanding.len() <= (chunk / 2).max(1) {
        if let Some(d) = dispatch.as_mut() {
            // An idle worker holds a lone new item (a rerun, the
            // serial phase) for its successor: dispatch again, as
            // when seeding, to send one or release it.
            let idle = s.outstanding.is_empty();
            dispatch_to(s, d, chunk, idx == ctl.designate)?;
            if idle {
                dispatch_to(s, d, chunk, idx == ctl.designate)?;
            }
        }
    }
    Ok(())
}

/// Seeding: any verified-collected worker is seeded once the dispatch
/// queue exists. Two dispatches each: a worker only RUNS an item once it
/// knows the successor, so a lone pending item never starts. During the
/// initial round the second may wait until every worker has its first
/// (see `seed_round_open`), so long poles, affinity groups and tiny
/// suites spread one per worker instead of pairing up on the earliest.
fn seed_new_workers(
    d: &mut Dispatch,
    states: &mut [WorkerState],
    designate: usize,
    stopping: bool,
    seed_round_open: &mut bool,
    seed_round_deadline: &mut Option<std::time::Instant>,
) -> Result<()> {
    let chunk = d.chunk;
    let mut unseeded = states.iter().filter(|s| !s.extra.seeded && !s.dead).count();
    for (i, s) in states
        .iter_mut()
        .enumerate()
        .filter(|(_, s)| s.extra.collected && !s.extra.seeded && !s.dead)
    {
        s.extra.seeded = true;
        unseeded -= 1;
        if stopping {
            // Late collector during a global stop: end it cleanly.
            let _ = s.worker.send(&proto::Command::EndSession);
            s.ended = true;
            continue;
        }
        dispatch_to(s, d, chunk, i == designate)?;
        if *seed_round_open {
            seed_round_deadline.get_or_insert_with(|| std::time::Instant::now() + SEED_ROUND_WAIT);
        }
        if *seed_round_open && !s.finishing && seed_defers_lookahead(d, chunk, unseeded) {
            s.extra.awaiting_lookahead = true;
        } else {
            dispatch_to(s, d, chunk, i == designate)?;
        }
    }
    if *seed_round_open
        && seed_round_due(
            states.iter().map(|s| s.extra.seeded || s.dead),
            *seed_round_deadline,
            std::time::Instant::now(),
        )
    {
        *seed_round_open = false;
        release_lookahead(states, d, chunk, designate, stopping)?;
    }
    Ok(())
}

/// Requeued items (a rerun, or a stopped worker's leftovers) must also
/// reach idle workers: a worker with nothing outstanding sends no
/// ItemDone to refill on, so the queue would never drain and the run
/// would hang. Two dispatches, as for the serial phase: the first item
/// needs a successor or a NoMoreItems to start. Callers skip this while the run is stopping.
fn kick_idle_for_requeued(
    d: &mut Dispatch,
    states: &mut [WorkerState],
    designate: usize,
) -> Result<()> {
    let chunk = d.chunk;
    for (i, s) in states.iter_mut().enumerate() {
        if d.requeued.is_empty() {
            break;
        }
        if s.extra.seeded
            && !s.dead
            && !s.ended
            && !s.extra.awaiting_lookahead
            && s.outstanding.is_empty()
        {
            dispatch_to(s, d, chunk, i == designate)?;
            dispatch_to(s, d, chunk, i == designate)?;
        }
    }
    // Items reclaimed from a worker that died for good have no
    // replacement to seed, and an idle survivor sends no ItemDone to
    // trigger a refill: kick it (twice, as when seeding, so a lone
    // item is released). A busy survivor refills on its next ItemDone.
    if !d.requeued.is_empty() {
        for (i, s) in states.iter_mut().enumerate() {
            if d.requeued.is_empty() {
                break;
            }
            if s.extra.seeded && !s.dead && !s.ended && !s.extra.stopped && s.outstanding.is_empty()
            {
                dispatch_to(s, d, chunk, i == designate)?;
                dispatch_to(s, d, chunk, i == designate)?;
            }
        }
    }
    Ok(())
}

/// `--shard K/N`: this bucket's indices. Under an affinity dist mode the
/// partition is at group granularity, so a group is never split (its
/// contract); `--dist load` splits per test.
fn shard_partition(
    ids: &[String],
    groups: Option<&HashMap<String, String>>,
    chains: &HashMap<u64, u64>,
    dist: Dist,
    duration_cache: &HashMap<String, f64>,
    k: usize,
    total: usize,
) -> Vec<u64> {
    match dist {
        Dist::Loadfile | Dist::Loadscope => {
            let keys: Vec<Option<String>> = dispatch::affinity_keys(ids, chains, |i| {
                dist.group_key(&ids[i as usize]).to_string()
            })
            .into_iter()
            .map(Some)
            .collect();
            crate::scheduling::shard::shard_groups(ids, &keys, duration_cache, k, total)
        }
        Dist::Loadgroup => {
            let keys: Vec<Option<String>> = (0..ids.len())
                .map(|i| groups.and_then(|m| m.get(&i.to_string()).cloned()))
                .collect();
            crate::scheduling::shard::shard_groups(ids, &keys, duration_cache, k, total)
        }
        // Load: per test, except that a pytest-dependency chain stays in
        // one shard.
        _ if !chains.is_empty() => {
            let keys: Vec<Option<String>> = (0..ids.len() as u64)
                .map(|i| chains.get(&i).map(|r| r.to_string()))
                .collect();
            crate::scheduling::shard::shard_groups(ids, &keys, duration_cache, k, total)
        }
        _ => crate::scheduling::shard::shard_indices(ids, duration_cache, k, total),
    }
}

/// Cache file: whether the last full collection found a pytest-dependency or
/// pytest-order chain across files (`cross`) or not (`none`). Lazy collection batches one
/// file at a time and would split such a chain, so auto-lazy reads this.
/// (Renamed from `dependency-chains` when ordering chains joined: a `none`
/// from before then didn't look at pytest-order.)
pub(crate) const CROSS_FILE_CHAINS: &str = "test-chains";

/// Records [`CROSS_FILE_CHAINS`] from this full collection's chains (a write
/// only when the verdict changes).
fn note_cross_file_chains(ids: &[String], chains: &HashMap<u64, u64>) {
    let file = |i: u64| ids[i as usize].split("::").next().unwrap_or_default();
    let cross = chains.iter().any(|(&i, &root)| file(i) != file(root));
    record_chain_verdict(cross);
}

pub(crate) fn record_chain_verdict(cross: bool) {
    let verdict = if cross { "cross" } else { "none" };
    let marker = crate::cache::file(CROSS_FILE_CHAINS);
    if std::fs::read_to_string(&marker).ok().as_deref() != Some(verdict) {
        let _ = crate::cache::write_atomic(&marker, verdict.as_bytes());
    }
}

/// Nodeids `--incremental` must run after all: every member of a chain that
/// has a member it doesn't skip.
fn chain_rerun_ids(
    ids: &[String],
    chains: &HashMap<u64, u64>,
    skip_ids: &HashSet<String>,
) -> HashSet<String> {
    let id = |i: u64| &ids[i as usize];
    let runs: HashSet<u64> = chains
        .iter()
        .filter(|(&i, _)| !skip_ids.contains(id(i)))
        .map(|(_, &root)| root)
        .collect();
    chains
        .iter()
        .filter(|(_, root)| runs.contains(root))
        .map(|(&i, _)| id(i).clone())
        .collect()
}

/// `--budget`: a chain with a member in `keep` keeps all its members that
/// `allowed` lets through (a dependent without its dependency only skips).
fn close_chains(
    keep: &mut HashSet<u64>,
    chains: &HashMap<u64, u64>,
    allowed: impl Fn(u64) -> bool,
) {
    let roots: HashSet<u64> = chains
        .iter()
        .filter(|(i, _)| keep.contains(i))
        .map(|(_, &root)| root)
        .collect();
    keep.extend(
        chains
            .iter()
            .filter(|&(&i, root)| roots.contains(root) && allowed(i))
            .map(|(&i, _)| i),
    );
}

/// `--budget`: each test's known cost, its cached time (call plus own setup)
/// plus [`Budget::setup`] (its history setup, when the cache has measured
/// none). Tests with neither are left out (unknown cost).
fn budget_costs(
    ids: &[String],
    duration_cache: &HashMap<String, f64>,
    b: &Budget,
) -> HashMap<String, f64> {
    ids.iter()
        .filter_map(|id| {
            let call = duration_cache.get(id).copied();
            let setup = b.setup.get(id).copied();
            (call.is_some() || setup.is_some())
                .then(|| (id.clone(), call.unwrap_or(0.0) + setup.unwrap_or(0.0)))
        })
        .collect()
}

/// Crash cleanup: hand each dead worker's workerinput to the lowest
/// surviving worker so its conftest's pytest_testnodedown runs with the
/// right idents (best-effort; a second crash mid-pipe loses it).
fn hand_off_node_downs(
    pending_downs: &mut VecDeque<(serde_json::Value, String)>,
    states: &mut [WorkerState],
    sink: &mut Sink,
) {
    while let Some((winput, error)) = pending_downs.pop_front() {
        match states.iter_mut().find(|s| !s.dead && !s.ended) {
            Some(s) => {
                // Best-effort: the chosen worker may itself be dying (crash
                // event not yet processed). Re-queue and retry next event;
                // its death marks it dead and routing moves on.
                if let Err(_e) = s.worker.send(&proto::Command::NodeDown {
                    workerinput: winput.clone(),
                    error: error.clone(),
                }) {
                    pending_downs.push_front((winput, error));
                    break;
                }
            }
            None => {
                sink.warn(
                    "rstest: no surviving worker to run pytest_testnodedown \
                     for a crashed worker; per-worker resources may leak",
                );
                break;
            }
        }
    }
}

/// Session lifecycle: workers stay alive after draining so failed items
/// can rerun anywhere. EndSession goes out only when every outcome is
/// final (or the parallel portion is, for the serial phase wind-down).
fn end_drained_sessions(
    d: &Dispatch,
    states: &mut [WorkerState],
    designate: usize,
    stopping: bool,
) {
    let in_flight = states.iter().any(|s| !s.dead && !s.outstanding.is_empty());
    let parallel_resolved = if stopping {
        !in_flight
    } else {
        d.cursor == d.order.len() && d.requeued.is_empty() && !in_flight
    };
    if parallel_resolved {
        let serial_pending = !stopping && !d.serial.is_empty();
        for (i, s) in states.iter_mut().enumerate() {
            if s.dead || s.ended || !s.extra.seeded {
                continue;
            }
            if serial_pending && i == designate {
                continue; // held open to host the serial phase
            }
            let _ = s.worker.send(&proto::Command::EndSession);
            s.ended = true;
        }
    }
}

/// pytest exit codes: 0 ok, 1 tests failed, 2 interrupted, 3 internal error,
/// 4 usage error, 5 no tests collected. "No tests" in one worker is only
/// meaningful if EVERY worker says so.
pub(crate) fn merge_statuses(statuses: &[i32]) -> i32 {
    let severe = statuses.iter().filter(|&&s| matches!(s, 2..=4)).max();
    if let Some(&s) = severe {
        return s;
    }
    if statuses.contains(&1) {
        return 1;
    }
    if !statuses.is_empty() && statuses.iter().all(|&s| s == 5) {
        return 5;
    }
    0
}

/// Split collected indices into (run, cached, skipped_positions) for
/// The `--budget` line: what was picked and why, against the estimate.
fn budget_summary(
    b: &Budget,
    pick: &crate::scheduling::ordering::BudgetPick,
    spent: f64,
    workers: usize,
) -> String {
    if pick.cold {
        return format!(
            "rstest: --budget {}: no recorded durations yet, running all {} test(s) \
             (this run records them)",
            b.label, pick.candidates
        );
    }
    let est = spent + pick.est_secs;
    let over = if est > b.secs {
        "; over budget: tests in changed test files always run"
    } else {
        ""
    };
    format!(
        "rstest: --budget {} -> {} of {} test(s), est. {est:.0}s on {workers} worker(s) \
         ({} changed-file, {} failed, {} near-change, {} flaky, {} fill){over}",
        b.label,
        pick.keep.len(),
        pick.candidates,
        pick.changed,
        pick.failed,
        pick.near,
        pick.flaky,
        pick.fill,
    )
}

/// `--incremental`: starting from `keep` (None = every index), deselect any
/// index whose nodeid is in `skip_ids` and move it to the cached set instead.
/// Cached nodeids are DEDUPLICATED — parametrized tests can share one nodeid
/// across positions, and carry-forward records each distinct nodeid once.
/// `skipped_positions` counts the actual removed indices (not deduped), so the
/// "N of M" message and the progress total stay honest against `ids.len()`.
fn partition_skip(
    ids: &[String],
    keep: Option<&HashSet<u64>>,
    skip_ids: &HashSet<String>,
) -> (HashSet<u64>, Vec<String>, usize) {
    let mut run_idx = HashSet::new();
    let mut cached = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut skipped_positions = 0usize;
    for i in 0..ids.len() as u64 {
        if !keep.is_none_or(|k| k.contains(&i)) {
            continue;
        }
        let id = ids[i as usize].as_str();
        if skip_ids.contains(id) {
            skipped_positions += 1;
            if seen.insert(id) {
                cached.push(id.to_string());
            }
        } else {
            run_idx.insert(i);
        }
    }
    (run_idx, cached, skipped_positions)
}

/// Longest the initial seeding round holds early workers' lookahead dispatch
/// waiting for the rest of the pool to finish collecting.
const SEED_ROUND_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// Whether a worker just given its first dispatch must wait for its second
/// (lookahead): when that second take would be a long pole or an affinity
/// group, or would leave fewer items than the `unseeded` workers still need
/// one each. Otherwise it gets the next contiguous chunk at once, as before
/// (module locality, and it can start right away). An empty queue never
/// defers: the second dispatch just releases the held item.
fn seed_defers_lookahead(d: &Dispatch, chunk: usize, unseeded: usize) -> bool {
    d.pending() > 0
        && (d.group_ends.is_some() || d.in_slow_zone() || d.pending() < chunk + unseeded)
}

/// The initial seeding round closes once some worker was seeded (a deadline
/// is set) and either every slot is seeded or dead, or the deadline passed.
fn seed_round_due(
    mut settled: impl Iterator<Item = bool>,
    deadline: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    match deadline {
        None => false,
        Some(t) => now >= t || settled.all(|x| x),
    }
}

#[cfg(test)]
mod tests;
