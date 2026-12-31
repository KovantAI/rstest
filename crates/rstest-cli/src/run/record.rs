//! What a finished run leaves behind: durations, flakes and history,
//! `--cache-push` (and its auto-compaction), report-json, the `--since-green`
//! baseline and green env ([`record_run`]), plus pytest's merged lastfailed
//! cache ([`write_merged_lastfailed`]).

use std::io::Write;

use anyhow::{Context, Result};

use super::coverage::carry_forward_coverage;
use super::gates::build_run_meta;
use super::{GateCtx, PostRun, RunConfig};
use crate::reporting::sink::Sink;
use crate::reporting::{flakes, history, report};
use crate::scheduling::{durations, pool, scope_costs, selection, walls};
use crate::{cache, incremental, remote, select};

/// The merged lastfailed map written into pytest's cache after a pool run.
/// Each mode keys outcomes "nodeid [gwN]"; lastfailed needs the plain nodeids
/// (deduped, since a test may fail on several workers). BTreeMap => stable,
/// deduped keys with no extra pass.
///
/// Merged over `prev` (the file as it was) the way pytest's LFPlugin updates
/// it: a test that failed in any phase is added, one whose call passed or that
/// was skipped is removed, and every other entry is kept, so a subset run
/// leaves the failures of tests it did not run alone. A collection error adds
/// its collector id; a previously failing collector that now collects is
/// replaced by the nodeids it yielded. A test an interrupt stopped mid-run has
/// no real outcome and changes nothing.
fn merged_lastfailed(
    mut prev: std::collections::BTreeMap<String, serde_json::Value>,
    run: &report::Run,
) -> std::collections::BTreeMap<String, serde_json::Value> {
    let plain = |id: &str| {
        id.rsplit_once(" [gw")
            .map(|(p, _)| p)
            .unwrap_or(id)
            .to_string()
    };
    let mut failed = std::collections::BTreeSet::new();
    let mut cleared = std::collections::BTreeSet::new();
    for (id, e) in run.tests() {
        if e.interrupted {
            continue;
        }
        let phases = [&e.setup, &e.call, &e.teardown];
        if e.any_phase_failed() {
            failed.insert(plain(id));
        } else if e.call.as_deref() == Some("passed")
            || phases.iter().any(|p| p.as_deref() == Some("skipped"))
        {
            cleared.insert(plain(id));
        }
    }
    // A collector that failed last time and collected now: pytest swaps its
    // key for the nodeids it yielded, so children this run never ran
    // (deselected, cut by -x) stay recorded as failed.
    for (path, ids) in &run.lf_recollected {
        prev.remove(path);
        prev.extend(
            ids.iter()
                .map(|id| (id.clone(), serde_json::Value::Bool(true))),
        );
    }
    for id in cleared {
        prev.remove(&id);
    }
    for id in failed {
        prev.insert(id, serde_json::Value::Bool(true));
    }
    for (path, _) in run.collect_errors() {
        if !path.starts_with('<') {
            prev.insert(path.clone(), serde_json::Value::Bool(true));
        }
    }
    prev
}

/// Read pytest's `lastfailed` (an object of nodeid -> true); absent or
/// unreadable reads as empty, as pytest's `cache.get(key, {})` does.
fn read_lastfailed(
    path: &std::path::Path,
) -> std::collections::BTreeMap<String, serde_json::Value> {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Report a `--cache-push` outcome (to `w`): a success line with the segment's
/// counts, or a warning on failure. A push failure never fails an otherwise-green
/// run — it is reported, not gated.
fn report_push_result(w: &mut dyn Write, result: Result<()>, seg: &remote::Segment, remote: &str) {
    match result {
        Ok(()) => {
            let _ = writeln!(
                w,
                "rstest: cache: pushed segment ({} duration(s), {} event(s), {} covered file(s)) to {remote}",
                seg.durations.len(),
                seg.flake_events.len(),
                seg.cov_index.files.len()
            );
        }
        Err(e) => {
            let _ = writeln!(w, "rstest: cache: push failed: {e:#}");
        }
    }
}

/// Resolve the auto-compaction threshold: the `--cache-compact-threshold` flag,
/// else `RSTEST_CACHE_COMPACT_THRESHOLD`, else `None` (feature off). An
/// unparseable env is an `Err`, never a silent `None` — matching
/// [`super::cache::resolve_retention_policy`], so a typo'd threshold is surfaced (as a
/// non-fatal warning on the best-effort push path) rather than quietly
/// disabling auto-compaction.
fn resolve_compact_threshold(flag: Option<usize>) -> Result<Option<usize>> {
    if let Some(n) = flag {
        return Ok(Some(n));
    }
    match std::env::var("RSTEST_CACHE_COMPACT_THRESHOLD") {
        Ok(s) if !s.is_empty() => {
            Ok(Some(s.parse::<usize>().with_context(|| {
                format!("invalid RSTEST_CACHE_COMPACT_THRESHOLD {s:?}")
            })?))
        }
        _ => Ok(None),
    }
}

/// Opt-in auto-compaction: after a successful push, if the remote holds more
/// than the threshold loose segments, fold per the env retention window inline.
/// Strictly best-effort — every failure warns and never fails an otherwise-green
/// run. Concurrent auto-compactions don't lose data: `compact_remote_with`
/// gates its deletes on the persisted base's absorbed set, so a race at worst
/// leaves a lingering segment (which `absorbed` de-dupes), never a deleted one.
fn maybe_auto_compact(
    compact_threshold: Option<usize>,
    t: &dyn remote::Transport,
    remote: &str,
    sink: &mut Sink,
) {
    let threshold = match resolve_compact_threshold(compact_threshold) {
        Ok(Some(t)) => t,
        Ok(None) => return,
        Err(e) => {
            sink.warn(&format!(
                "rstest: cache: auto-compact skipped (bad threshold): {e:#}"
            ));
            return;
        }
    };
    let count = match t.list_segment_ids() {
        Ok(ids) => ids.len(),
        Err(e) => {
            sink.warn(&format!(
                "rstest: cache: auto-compact: listing failed (non-fatal): {e:#}"
            ));
            return;
        }
    };
    if count <= threshold {
        return;
    }
    // Retention window comes from env on the push path (no per-run flags).
    let policy = match super::cache::resolve_retention_policy(None, None) {
        Ok(p) => p,
        Err(e) => {
            sink.warn(&format!(
                "rstest: cache: auto-compact skipped (bad retention env): {e:#}"
            ));
            return;
        }
    };
    // A keep-last window at or above the threshold pins the loose set above it,
    // so compaction would fold nothing yet re-list/re-read/re-write the base on
    // every push. Skip rather than thrash; the window itself already bounds the
    // set. (max_age can still thrash under a high enough push rate — that's a
    // genuinely too-small threshold, left to the operator.)
    if let Some(keep) = policy.keep_last {
        if keep >= threshold {
            sink.warn(&format!(
                "rstest: cache: auto-compact skipped: keep-last window ({keep}) >= threshold \
                 ({threshold}); the loose set can't drop below the window, so this would run \
                 every push. Raise --cache-compact-threshold above the retention window."
            ));
            return;
        }
    }
    match remote::compact_remote_with(t, sink, crate::time::now_epoch_secs(), &policy) {
        Ok((folded, retained)) => sink.warn(&format!(
            "rstest: cache: auto-compacted {folded} segment(s) into base at {remote} \
             ({retained} retained; threshold {threshold})"
        )),
        Err(e) => sink.warn(&format!(
            "rstest: cache: auto-compact failed (non-fatal): {e:#}"
        )),
    }
}

/// Write the optional `--report-json` snapshot. Extracted (like
/// [`write_run_reports`]) so the report side-effect is covered in-process.
fn write_report_json(
    path: Option<&std::path::Path>,
    run: &report::Run,
    meta: &report::RunMeta,
) -> Result<()> {
    if let Some(path) = path {
        run.write_snapshot(path, meta)?;
    }
    Ok(())
}

/// Phase 3 of [`run_post_gates`], once `exitstatus` is final. report-json is
/// written between the records, as it always was: failing to write it skips
/// the since-green and green-env records but not the history save.
/// `own_prev_index` is the coverage index snapshot a non-incremental `--cov`
/// run took before covtool rewrote it.
pub(super) fn record_run(
    ctx: GateCtx,
    outcome: &pool::PoolOutcome,
    exitstatus: i32,
    history: history::RunHistory,
    own_prev_index: Option<&select::CoverageIndex>,
    fresh_index: bool,
    sink: &mut Sink,
) -> Result<()> {
    let GateCtx { cfg, post, .. } = ctx;
    let PostRun {
        incremental_active,
        prev_index,
        replay,
        ..
    } = *post;
    // Each-mode ids carry the [gwN] suffix and every test ran N times, so
    // they would poison the duration cache used for LPT scheduling.
    if cfg.dist != pool::Dist::Each && !replay {
        save_run_records(ctx, outcome, exitstatus, history, sink);
    }
    write_final_report_json(ctx, outcome)?;
    record_since_green(ctx, &outcome.run, exitstatus, sink)?;
    // --incremental: persist this run's green set (tests that ran green + the
    // carried-forward cached passes) so the next run skips what stays unchanged.
    // Recorded regardless of exit status: failures simply aren't in the green
    // set, so they re-run next time. Best-effort. Any other --cov run only
    // carries the unrun tests' coverage forward.
    if incremental_active || own_prev_index.is_some() {
        carry_forward_coverage(
            &cfg.scope,
            &cfg.python,
            post,
            &outcome.run,
            own_prev_index.unwrap_or(prev_index),
            fresh_index,
        );
    }
    if !replay {
        record_green_env(ctx, &outcome.run, exitstatus, sink);
    }
    Ok(())
}

/// Merged lastfailed: workers' own writes are blocked in pool mode
/// (each knows only its failures); merge this run's outcomes into
/// pytest's cache so a follow-up `--lf` behaves exactly as after a serial
/// run. Like pytest, the file is written only when its content changes.
pub(super) fn write_merged_lastfailed(cache_dir: &str, run: &report::Run) {
    let dir = std::path::Path::new(cache_dir).join("v/cache");
    let path = dir.join("lastfailed");
    let prev = read_lastfailed(&path);
    let merged = merged_lastfailed(prev.clone(), run);
    // Only write when serialization succeeds: a serialize error must not
    // clobber pytest's lastfailed cache with an empty `{}`.
    if merged != prev {
        if let (Ok(()), Ok(bytes)) = (
            std::fs::create_dir_all(&dir),
            serde_json::to_vec_pretty(&merged),
        ) {
            // pytest's own cache setup makes the dir ignore itself; when
            // the pool's workers never wrote it, rstest is the one creating it.
            cache::write_supporting_files(std::path::Path::new(cache_dir));
            let _ = cache::write_atomic(&path, &bytes);
        }
    }
}

/// Whether the args select tests by what pytest's cache holds, so that the same
/// args select other tests on the next run.
fn selects_by_cache(args: &[String], scope: &std::path::Path) -> bool {
    let project = crate::config::discover(scope, &mut std::io::sink());
    crate::config::session_args(scope, args)
        .iter()
        .chain(&project.addopts)
        .any(|a| {
            matches!(
                a.as_str(),
                "--lf"
                    | "--last-failed"
                    | "--sw"
                    | "--stepwise"
                    | "--sw-skip"
                    | "--stepwise-skip"
                    | "--sw-reset"
                    | "--stepwise-reset"
            )
        })
}

/// Files, and tests of a file, the lost-tests warning names.
const LOSSES_SHOWN: usize = 5;

/// The warning for tests an automatic lazy run no longer found: they did not
/// run, and nothing else in the output says so.
fn lost_tests_warning(losses: &[selection::Loss], run: &report::Run) -> String {
    let total: usize = losses.iter().map(|l| l.before - l.now).sum();
    let mut msg = format!(
        "rstest: warning: {total} test(s) did not run: lazy collection found fewer tests than \
         the run before it, in test files that have not changed"
    );
    // Still cached: the file is unchanged. With other selections' tests cached
    // too there can be more than were lost; then only the count is certain.
    let cached = durations::load();
    for l in losses.iter().take(LOSSES_SHOWN) {
        msg.push_str(&format!("\n  {}: {} of {}", l.file, l.now, l.before));
        let mut gone: Vec<&str> = cached
            .keys()
            .filter(|id| crate::text::nodeid_file(id) == l.file && !run.tests().contains_key(*id))
            .map(|id| {
                id.strip_prefix(&l.file)
                    .unwrap_or(id)
                    .trim_start_matches("::")
            })
            .collect();
        if gone.len() == l.before - l.now {
            gone.sort_unstable();
            let more = gone.len().saturating_sub(LOSSES_SHOWN);
            gone.truncate(LOSSES_SHOWN);
            msg.push_str(&format!(", missing {}", gone.join(", ")));
            if more > 0 {
                msg.push_str(&format!(" and {more} more"));
            }
        }
    }
    if losses.len() > LOSSES_SHOWN {
        msg.push_str(&format!(
            "\n  and {} more file(s)",
            losses.len() - LOSSES_SHOWN
        ));
    }
    msg.push_str(
        "\n  They may exist only once another test file is imported. The next runs with these \
         args use full collection; pass --collect lazy or --collect full to choose yourself",
    );
    msg
}

/// Whether the run reported every test its pytest args select. `--shard`,
/// `--budget` and `--incremental` leave tests out without showing in those
/// args, and `-x`, a signal or `pytest.exit()` stops the run early: recorded,
/// such a run would make the rest look deselected. Pool runs only: a single
/// session stops on `-x` without saying so.
pub(super) fn covers_selection(ctx: GateCtx, outcome: &pool::PoolOutcome) -> bool {
    let run = &outcome.run;
    ctx.cfg.path.is_pool()
        // 2 to 4: a collection error, an internal error or bad usage.
        && matches!(outcome.exitstatus, 0 | 1)
        && ctx.post.shard.is_none()
        && ctx.cfg.budget.is_none()
        && !ctx.post.incremental_active
        && run.stopped_after.is_none()
        && run.interruption.is_none()
        && run.session_exit.is_none()
}

/// Save this run's durations, scope costs, walls, peak RSS, flake and run
/// history, then publish it with `--cache-push`.
fn save_run_records(
    ctx: GateCtx,
    outcome: &pool::PoolOutcome,
    exitstatus: i32,
    history: history::RunHistory,
    sink: &mut Sink,
) {
    let GateCtx { cfg, post, args } = ctx;
    let n = cfg.n;
    let PostRun {
        start,
        started_epoch,
        run_uid,
        history_commit,
        env_fp,
        ..
    } = *post;
    if let Some(anchored) = crate::cache::rootdir() {
        if let Some(real) = outcome.sources.rootdir_mismatch(anchored) {
            sink.warn(&format!(
                "rstest: pytest's rootdir ({}) differs from the one rstest resolved \
                 ({}); cached durations won't match its tests, so scheduling ignores \
                 them. Pass --rootdir to pin it",
                real.display(),
                anchored.display()
            ));
        }
    }
    // Read before this run's timings land: a run with no duration cache
    // dispatched blind, so its wall says nothing about a warm run's.
    let warm = crate::cache::file(durations::FILE).exists();
    durations::save(&outcome.run, &outcome.sources);
    scope_costs::save_scope_costs(&outcome.run);
    // Whole-suite wall and work (fixtures included) for the monorepo planner:
    // a fixture-bound project has near-zero call time in durations.json but
    // real cost here, so weighting by call time alone starves it to one
    // worker on the warm run. See `mono::project_cost`.
    walls::save_wall(start.elapsed().as_secs_f64(), outcome.run.work_seconds());
    // What the automatic lazy choice reads, all of it per selection, so a run
    // of a few files leaves the whole suite's records alone.
    let selection = selection::selection_key(args);
    // Per-worker whole-suite collection, auto-lazy's long-pole budget.
    if let Some(secs) = outcome.collect_seconds {
        walls::save_collect(&selection, secs);
    }
    if covers_selection(ctx, outcome) {
        // The wall per collection mode, so auto-lazy can stop picking lazy
        // where it measured slower. Warm parallel pool runs only.
        if cfg.parallel() && warm {
            walls::save_mode_wall(
                &selection,
                n,
                outcome.lazy,
                start.elapsed().as_secs_f64(),
                outcome.run.tests().len(),
            );
        }
        // What this selection's tests cost per file. `--lf` and `--sw` select
        // by pytest's cache, so fewer tests than last time is no loss.
        let lazy = outcome.lazy && !selects_by_cache(args, &cfg.scope);
        let losses = selection::save_selected_files(&selection, &outcome.run, lazy);
        // An explicit `--collect lazy` is the user's call.
        if cfg.collect.is_none() && !losses.is_empty() {
            sink.warn(&lost_tests_warning(&losses, &outcome.run));
        }
    }
    // The workers' peak RSS, for the next memory-aware `-n auto`.
    if let Some(peak) = outcome.peak_rss {
        crate::scheduling::memory::record(peak);
    }
    // Flake history rides the same cadence (and the same [gwN]-key
    // poisoning concern rules out each-mode).
    flakes::record(&outcome.run);
    // A parent rstest's probe runs (bisect, audit, migrate-check; the only
    // users of --instrument-workers) pass and fail one test on purpose
    // over and over: recorded (or pushed), those are flips that
    // auto-quarantine the very test they found.
    let history_slice = if cfg.instrument_workers {
        None
    } else {
        // Keyed by this run's uid, which also names its replay journal (the
        // doctor's absorbed-wait check pairs the two). A uid handed down
        // through RSTEST_RUN_UID (monorepo children, probe runs) can repeat,
        // and history dedupes runs by id, so those get a fresh one.
        let id = match std::env::var_os("RSTEST_RUN_UID") {
            Some(_) => crate::run::new_run_uid(),
            None => run_uid.to_string(),
        };
        history::slice(
            &outcome.run,
            id,
            started_epoch,
            history_commit,
            env_fp,
            n,
            start.elapsed().as_secs_f64(),
        )
    };
    if let Some(slice) = &history_slice {
        history.record(slice.clone());
    }
    crate::reporting::fixture_uses::record(&outcome.run);
    // --cache-push: publish THIS run's contribution as one immutable
    // segment (from the in-memory Run, not the merged local cache). A push
    // failure warns but never fails an otherwise-green run.
    if cfg.cache_push {
        push_run(ctx, &outcome.run, history_slice, exitstatus, sink);
    }
}

fn push_run(
    ctx: GateCtx,
    run: &report::Run,
    history_slice: Option<history::RunSlice>,
    exitstatus: i32,
    sink: &mut Sink,
) {
    let GateCtx { cfg, post, .. } = ctx;
    let RunConfig {
        ref python,
        ref scope,
        ..
    } = *cfg;
    let PostRun {
        started_epoch,
        run_uid,
        cache_remote,
        shard,
        head,
        history_commit,
        ..
    } = *post;
    let remote = cache_remote.unwrap(); // validated at entry
    let uid = run_uid;
    let shard_suffix = shard.map(|(k, n)| format!("-{k}of{n}")).unwrap_or_default();
    // This run's coverage slice (covtool wrote it just above); empty for
    // non-coverage runs. Published as the segment's cov_index.
    let cov = remote::load_local_cov_index();
    // Green over the whole suite, or over one whole shard (a shard is
    // the only narrowing allowed): the pull side calls a sharded run
    // green once every shard of it has pushed one.
    // A dirty tree's green proves nothing about HEAD (as `after_run`).
    let dirty = history_commit.is_some_and(|c| c.ends_with("-dirty"));
    let green = (exitstatus == 0 && !dirty && whole_suite(ctx, run)).then(|| {
        crate::incremental::since_green::GreenPart {
            snapshot: crate::incremental::since_green::capture(
                scope,
                python,
                head.as_deref(),
                dirty,
                started_epoch,
            ),
            shard,
        }
    });
    let seg = remote::segment_from_run(
        format!("{uid}{shard_suffix}"),
        started_epoch,
        run,
        cov,
        history_slice,
        green,
    );
    // Build the transport once and reuse it for an optional inline
    // auto-compaction after a successful push.
    match remote::transport_for(remote) {
        Ok(t) => {
            let result = remote::push(t.as_ref(), &seg);
            let pushed = result.is_ok();
            report_push_result(sink.err(), result, &seg, remote);
            if pushed {
                maybe_auto_compact(cfg.cache_compact_threshold, t.as_ref(), remote, sink);
            }
        }
        Err(e) => report_push_result(sink.err(), Err(e), &seg, remote),
    }
}

/// Write `--report-json`, stamped with the sharding identity.
fn write_final_report_json(ctx: GateCtx, outcome: &pool::PoolOutcome) -> Result<()> {
    let GateCtx { cfg, post, .. } = ctx;
    let PostRun {
        start,
        started_epoch,
        shard,
        ..
    } = *post;
    let mut run_meta = build_run_meta(start, outcome.exitstatus, started_epoch, cfg.n);
    run_meta.warm = outcome.warm.clone();
    // Stamp the sharding identity so `rstest shard-verify` can reconcile the
    // per-shard reports. Only when we have a full-collection hash (parallel
    // full-collect path); a lazy shard carries `Run::shard_files` instead.
    if let (Some((k, total)), Some(hash)) = (shard, &outcome.collection_hash) {
        run_meta.shard = Some(report::ShardMeta {
            k,
            n: total,
            collection_hash: hash.clone(),
            collection_size: outcome.collection_size,
        });
    }
    write_report_json(cfg.report_json.as_deref(), &outcome.run, &run_meta)?;
    Ok(())
}

/// Incremental testing: a fully green run advances the baseline to the commit
/// we ran at, so the next --since-green run only re-selects changes made after
/// it. Recorded only on green (exitstatus 0) — a failing test keeps being
/// selected until it passes - and only on a clean tree, since a green dirty
/// tree says nothing about HEAD itself. Quarantined failures are recorded with
/// it, to be selected again until they pass.
fn record_since_green(
    ctx: GateCtx,
    run: &report::Run,
    exitstatus: i32,
    sink: &mut Sink,
) -> Result<()> {
    let GateCtx { cfg, post, .. } = ctx;
    let PostRun {
        since_green,
        since_green_narrowed,
        head,
        env_fp,
        ..
    } = *post;
    if since_green && exitstatus == 0 && since_green_narrowed {
        sink.warn(
            "rstest: --since-green: green run was narrowed (-k/-m/path/--deselect/--budget/--shard); \
             baseline not advanced",
        );
    } else if since_green && exitstatus == 0 {
        if let Some(h) = head {
            let quarantined: Vec<String> = run
                .tests()
                .iter()
                .filter(|(_, e)| e.quarantined)
                .map(|(id, _)| id.clone())
                .collect();
            if !incremental::record_green_if_clean(
                &std::env::current_dir()?,
                &cfg.run_outputs
                    .iter()
                    .map(std::path::PathBuf::as_path)
                    .collect::<Vec<_>>(),
                h,
                env_fp,
                &quarantined,
            ) {
                sink.warn(incremental::DIRTY_TREE_NOTICE);
            }
        }
    }
    Ok(())
}

/// The run covered the whole suite, or one whole shard of it: nothing left
/// out by `-k`/`-m`/a path/`--deselect`, `--changed`/`--since-green`,
/// `--incremental` (cached entries), `--budget` or `--watch`. A green marker
/// (local green env, or one pushed by `--cache-push`) needs this; a shard is
/// the caller's call.
pub(super) fn whole_suite(ctx: GateCtx, run: &report::Run) -> bool {
    let GateCtx { cfg, post, args } = ctx;
    !cfg.path.is_passthrough()
        && !post.since_green
        && post.changed_base.is_none()
        && !post.incremental_active
        && cfg.budget.is_none()
        && !cfg.watch
        && run.cached_nodeids().is_empty()
        && !crate::incremental::since_green::run_narrows_suite(args, &cfg.scope)
}

/// What changed since green: a green run records its environment, a red
/// one says what differs from the last green. On the final exit code, so
/// a gate that turned the run red counts. Not on `replay`: a diagnostic
/// re-run of an old schedule is no baseline. Only a whole-suite run may
/// record one: a passing `-k`/shard/cached/--changed/--budget subset proves
/// nothing.
fn record_green_env(ctx: GateCtx, run: &report::Run, exitstatus: i32, sink: &mut Sink) {
    let GateCtx { cfg, post, .. } = ctx;
    let RunConfig {
        ref python,
        ref scope,
        ..
    } = *cfg;
    let PostRun {
        started_epoch,
        shard,
        head,
        history_commit,
        ..
    } = *post;
    let full_suite = shard.is_none() && whole_suite(ctx, run);
    let dirty = history_commit.is_some_and(|c| c.ends_with("-dirty"));
    let now = crate::incremental::since_green::capture(
        scope,
        python,
        head.as_deref(),
        dirty,
        started_epoch,
    );
    crate::incremental::since_green::after_run(sink, exitstatus, full_suite, &now);
}

#[cfg(test)]
mod tests;
