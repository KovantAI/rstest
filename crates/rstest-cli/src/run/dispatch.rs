//! Dispatch of one resolved run to its execution path (pool, lazy pool or a
//! single session), with the order, shuffle and shard resolution it needs.

use anyhow::Result;

use super::lazy::{lazy_roots, lazy_steal, DurationCache};
use super::RunConfig;
use crate::cli::Cli;
use crate::reporting::report::ShardFiles;
use crate::reporting::sink::Sink;
use crate::scheduling::pool::{self, lazy};
use crate::scheduling::{session, shard, worker};
use crate::session_args::parse_maxfail;
use crate::{collect, config, incremental, select};

/// Dispatch-time selection modifiers, bundled so [`dispatch_run`] stays within
/// the argument budget: the resolved `--shuffle` seed, `--shard` bucket,
/// lazy-collection choice, `--quarantine` matcher (fail-fast keeps quarantined
/// tests out of the front), the run's shared duration cache, and the env
/// fingerprint (fail-fast diffs against the last green run recorded under it).
#[derive(Clone, Copy)]
pub(super) struct DispatchSelection<'a> {
    pub(super) shuffle_seed: Option<u64>,
    pub(super) shard: Option<(usize, usize)>,
    pub(super) budget: Option<&'a pool::Budget>,
    pub(super) quarantine: Option<&'a super::quarantine::Quarantine>,
    pub(super) durations: &'a DurationCache,
    pub(super) env_fp: &'a str,
}

/// [`dispatch_run`], run again without the `--fork-pool=app` template when
/// every worker forked from it died before any test reported
/// (agent-platform-backend on macOS: a library's background thread hit the
/// Objective-C fork-safety abort). Nothing ran, so run it again with plain
/// workers instead of failing it; the caller's `warm::finish` still resets the
/// template. Once a test has reported, rerunning would repeat its side
/// effects, so that run fails as before.
pub(super) fn dispatch_with_warm_fallback(
    cfg: &mut RunConfig,
    args: &[String],
    skip_ids: &std::collections::HashSet<String>,
    selection: DispatchSelection<'_>,
    pinned: Option<&crate::replay::PinnedSchedule>,
    sink: &mut Sink,
) -> Result<pool::PoolOutcome> {
    let mut outcome = dispatch_run(cfg, args, skip_ids, selection, pinned, sink)?;
    let warm = cfg.worker_env.warm.as_ref();
    if warm.is_some_and(|w| w.manifest.is_some())
        && outcome.warm_record.imported.is_empty()
        && outcome.run.tests().is_empty()
    {
        sink.warn(
            "rstest: note: --fork-pool=app: every worker failed before any test ran with \
             the warm template; running again without it",
        );
        outcome.reap_workers();
        cfg.worker_env.warm = None;
        outcome = dispatch_run(cfg, args, skip_ids, selection, pinned, sink)?;
    }
    Ok(outcome)
}

#[allow(clippy::too_many_arguments)]
fn dispatch_run(
    cfg: &RunConfig,
    args: &[String],
    skip_ids: &std::collections::HashSet<String>,
    selection: DispatchSelection<'_>,
    pinned: Option<&crate::replay::PinnedSchedule>,
    sink: &mut Sink,
) -> Result<pool::PoolOutcome> {
    let DispatchSelection {
        shuffle_seed,
        shard,
        budget,
        quarantine,
        durations: duration_cache,
        env_fp,
    } = selection;
    let RunConfig {
        n,
        reruns,
        worker_timeout,
        path,
        mode,
        durations,
        order,
        order_explicit,
        dist,
        ref known_flaky,
        ref worker_env,
        ref python,
        ..
    } = *cfg;
    let python = python.as_path();
    let worker_env: &worker::WorkerEnv = worker_env;
    let known_flaky = known_flaky.as_ref();
    // Replay pins a recorded schedule, which only the eager pool can honor.
    // The command layer forces `-n <recorded>` + `--collect full` and no
    // passthrough flags, so this is a guard against a stray incompatible arg.
    if pinned.is_some() && !cfg.parallel() {
        anyhow::bail!(
            "replay needs the parallel pool (-n >= 2, no passthrough flags like -s/--pdb); \
             the journal was recorded from a pool run"
        );
    }
    // Compiled once and shared by both pool paths (a config-struct field, so it
    // must outlive the borrow); the passthrough path below ignores it.
    let only_rerun = cfg
        .only_rerun
        .iter()
        .map(|p| regex::Regex::new(p))
        .collect::<Result<Vec<_>, _>>()?;
    let dist_explicit = cfg.dist_explicit.as_deref();
    let base_cfg = pool::PoolConfig {
        python,
        n,
        args,
        mode,
        maxfail: parse_maxfail(args),
        reruns,
        only_rerun: &only_rerun,
        // Only the explicit cap travels here: without one, the pool sizes each
        // test's watchdog from the timeout the worker reports at item_start.
        worker_timeout: worker_timeout.map(std::time::Duration::from_secs),
        known_flaky,
        worker_env,
        fork_prewarm: cfg.fork_pool.is_some(),
        quarantine,
    };
    if let Some(w) = order_ignored_warning(order, order_explicit, cfg.order_flag, dist.name(), path)
    {
        sink.warn(&w);
    }
    Ok(
        if matches!(path, RunPath::Passthrough | RunPath::SingleWorker) {
            session::run_session(
                &base_cfg,
                path.is_passthrough(),
                durations.is_some(),
                cfg.numprocesses == "auto",
                sink,
            )?
        } else if path == RunPath::Lazy {
            // Auto-picked (neither --collect nor the setting present)? Say so once,
            // here at the single dispatch site, so the choice is observable.
            if cfg.collect.is_none() {
                sink.warn(&format!(
                    "rstest: auto-selected lazy collection ({} known tests x {n} workers); \
                     pass --collect full to force eager collection",
                    duration_cache.get().len()
                ));
            }
            let cwd = std::env::current_dir()?;
            let project = config::discover(&cwd, sink.err());
            // `collect_lazy` already resolved these (memoized), so Some.
            let paths = lazy_roots(python, args).unwrap_or_default();
            let mut files = collect::collect_test_files(&paths, &project)?;
            let root = crate::cache::base_dir();
            let mut stamp = None;
            if let Some((k, total)) = shard {
                let before = files.len();
                let all = shard::file_keys(&files, &cwd, &root);
                files = shard::shard_files(&files, duration_cache.get(), &cwd, &root, k, total);
                stamp = Some(ShardFiles {
                    k,
                    n: total,
                    files_hash: shard::files_hash(&all),
                    files_total: before as u64,
                    files: shard::file_keys(&files, &cwd, &root),
                    ..Default::default()
                });
                sink.warn(&format!(
                    "rstest: shard {k}/{total} -> {} of {before} test file(s)",
                    files.len()
                ));
            }
            // Explicit --dist load splits any file, loadfile none; the
            // default splits only a file over the fair share.
            let steal = lazy_steal(dist_explicit);
            let costs = duration_cache.file_costs(args);
            let cfg = pool::PoolConfig {
                n: lazy::usable_workers(n, &files, costs, &cwd, &root, steal),
                ..base_cfg
            };
            let mut out = lazy::run_lazy_pool(
                &cfg,
                files,
                costs,
                duration_cache.get(),
                durations.is_some(),
                steal,
                // A shard is a partial suite: no journal (same as run_pool).
                shard.is_none().then_some(dist.name()),
                sink,
            )?;
            let pool = out.run.shard_files.take().unwrap_or_default();
            out.run.shard_files = stamp.map(|s| ShardFiles {
                collected: pool.collected,
                uncollected: shard::file_keys(&pool.uncollected, &cwd, &root),
                ..s
            });
            out
        } else {
            if dist == pool::Dist::Each && reruns > 0 {
                anyhow::bail!(
                    "--reruns is not supported with --dist each (every worker runs the \
                 full suite; rerun-on-another-worker semantics do not apply)"
                );
            }
            // Only fail-fast load dispatch and --budget read it; the diff
            // costs git calls and a graph walk, so every other run skips it.
            let near = if pinned.is_none()
                && (budget.is_some() || order == pool::Order::FailFast && dist == pool::Dist::Load)
            {
                near_changes(env_fp)
            } else {
                std::collections::HashMap::new()
            };
            pool::run_pool(
                &base_cfg,
                pool::PoolPlan {
                    dist,
                    order,
                    track_durations: durations.is_some(),
                    shuffle: shuffle_seed,
                    shard,
                    skip_ids,
                    near_changes: near,
                    budget,
                    pinned,
                },
                sink,
            )?
        },
    )
}

/// [`select::near_changes`] for the project at the cwd, diffed against the last
/// green commit when one is recorded under `env_fp` (so the whole branch's
/// work counts, not just uncommitted edits), else HEAD. Same rootdir rule as
/// `--changed`: with no config file, the cache's base dir.
pub(super) fn near_changes(env_fp: &str) -> std::collections::HashMap<String, u8> {
    let Ok(cwd) = std::env::current_dir() else {
        return std::collections::HashMap::new();
    };
    // discover()'s config warnings were already shown by this run.
    let mut project = config::discover(&cwd, &mut std::io::sink());
    if project.inifile.is_none() {
        project.rootdir = crate::cache::base_dir();
    }
    let base = incremental::baseline(&cwd, env_fp);
    select::near_changes(&project.rootdir, &project, base.as_deref())
}

/// Resolve dispatch ordering (CLI > [tool.rstest] > auto). Auto picks
/// fail-fast under `--watch` (surface a red as fast as possible on each save)
/// and `--budget` (what it picks for risk runs first), throughput otherwise. Where the order has no effect is reported once, at
/// dispatch, by [`order_ignored_warning`].
pub(super) fn resolve_order(cli: &Cli) -> Result<pool::Order> {
    Ok(match cli.order.as_deref() {
        Some(s) => s.parse::<pool::Order>().map_err(|e| anyhow::anyhow!(e))?,
        None if cli.watch || cli.budget.is_some() => pool::Order::FailFast,
        None => pool::Order::Throughput,
    })
}

/// Which run path [`dispatch_run`] takes, as far as `--order` cares.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum RunPath {
    /// `-s`/`--pdb`/`--co`/`--debug`: one worker, inherited stdio.
    Passthrough,
    /// `-n <= 1` (explicit, or `auto` capped down on a small suite).
    SingleWorker,
    /// Parallel pool with `--collect lazy`.
    Lazy,
    /// Parallel pool with full collection: the only path that reorders.
    Pool,
}

impl RunPath {
    /// Resolved once per run, in `resolve_run_config`. A pool path turns
    /// [`RunPath::Lazy`] later, once collection is chosen ([`Self::with_lazy`]).
    /// The one-worker rerun pool (`--reruns` at `-n <= 1`) is a pool.
    pub(super) fn resolve(passthrough: bool, n: usize, single_worker_reruns: bool) -> Self {
        if passthrough {
            RunPath::Passthrough
        } else if n <= 1 && !single_worker_reruns {
            RunPath::SingleWorker
        } else {
            RunPath::Pool
        }
    }

    pub(super) fn with_lazy(self, lazy: bool) -> Self {
        if lazy && self == RunPath::Pool {
            RunPath::Lazy
        } else {
            self
        }
    }

    pub(super) fn is_passthrough(self) -> bool {
        self == RunPath::Passthrough
    }

    /// The orchestrator's worker pool (eager or lazy), the rerun pool included.
    pub(super) fn is_pool(self) -> bool {
        matches!(self, RunPath::Pool | RunPath::Lazy)
    }
}

/// Heads-up when an explicit `--order fail-fast` lands on a run path that
/// never builds a `--dist load` dispatch queue. At most ONE warning, and it
/// names the actual cause, so following it enables the reordering. The
/// `--watch` auto-pick stays quiet: it was never asked for. The single-worker
/// paths warn only for an `--order` typed on the command line (`from_cli`): a
/// `[tool.rstest] order` means "when it applies", and `-n auto` legitimately
/// drops to one worker on small suites, so warning there would fire every run.
pub(super) fn order_ignored_warning(
    order: pool::Order,
    explicit: bool,
    from_cli: bool,
    dist_name: &str,
    path: RunPath,
) -> Option<String> {
    if !explicit || order != pool::Order::FailFast {
        return None;
    }
    let msg = if path == RunPath::Passthrough {
        if !from_cli {
            return None;
        }
        "rstest: --order fail-fast has no effect under -s/--pdb/--co/--debug \
         (one worker runs the session in its own order)"
            .to_string()
    } else if path == RunPath::SingleWorker {
        if !from_cli {
            return None;
        }
        "rstest: --order fail-fast needs the parallel pool (-n >= 2); \
         single-worker mode runs in session order"
            .to_string()
    } else if dist_name == "each" {
        // Pool path only: collect_lazy rejects --dist each, so Lazy never
        // reaches here with it.
        "rstest: --order fail-fast has no effect with --dist each (every worker \
         runs the full suite; there is no dispatch queue)"
            .to_string()
    } else if path == RunPath::Lazy {
        let dist_hint = if dist_name == "load" {
            ""
        } else {
            " --dist load"
        };
        format!(
            "rstest: --order fail-fast is ignored under --collect lazy (lazy \
             dispatches whole files); use --collect full{dist_hint}"
        )
    } else if dist_name != "load" {
        format!(
            "rstest: --order fail-fast only reorders --dist load; --dist {dist_name} \
             keeps its affinity order"
        )
    } else {
        return None;
    };
    Some(msg)
}

/// An explicit fail-fast order and `--shuffle` both claim the dispatch queue;
/// refuse rather than let the shuffle silently discard the requested order.
/// The `--watch` auto-pick yields to `--shuffle` without complaint.
pub(super) fn check_order_shuffle(
    order: pool::Order,
    explicit: bool,
    shuffled: bool,
) -> Result<()> {
    if shuffled && explicit && order == pool::Order::FailFast {
        anyhow::bail!(
            "--shuffle cannot be combined with --order fail-fast (the shuffle \
             replaces the dispatch order); drop one of them"
        );
    }
    Ok(())
}

/// Resolve `--shuffle` into an optional dispatch seed. `--shuffle` needs the
/// parallel pool (`-n >= 2`, not passthrough), can't ride the file-affine lazy
/// collector, and is meaningless under `--dist each`; a `random` value stamps a
/// time+pid seed, otherwise the value must parse as `u64`. Prints the resolved
/// seed to `w` so a shuffled run is reproducible.
pub(super) fn resolve_shuffle_seed(
    shuffle: Option<&str>,
    parallel: bool,
    single_worker_reruns: bool,
    is_lazy: bool,
    dist_name: &str,
    sink: &mut Sink,
) -> Result<Option<u64>> {
    let Some(v) = shuffle else { return Ok(None) };
    if !parallel {
        if single_worker_reruns {
            anyhow::bail!(
                "--shuffle is not supported by the one-worker pool \
                 (--reruns or --watch --incremental at -n <= 1); raise -n \
                 to 2+ to combine them"
            );
        }
        anyhow::bail!(
            "--shuffle needs the parallel pool (-n >= 2); in single-worker \
             mode the session owns its own order (use pytest-randomly there)"
        );
    }
    if is_lazy {
        anyhow::bail!("--shuffle is not supported with --collect lazy");
    }
    if dist_name == "each" {
        anyhow::bail!(
            "--shuffle is not supported with --dist each (workers run the \
             full suite in session order)"
        );
    }
    let seed = if v == "random" {
        crate::time::now_epoch_nanos() as u64 ^ u64::from(std::process::id())
    } else {
        v.parse()
            .map_err(|_| anyhow::anyhow!("--shuffle seed must be an unsigned integer, got '{v}'"))?
    };
    sink.warn(&format!(
        "rstest: shuffle seed {seed} (reproduce with --shuffle={seed})"
    ));
    Ok(Some(seed))
}

/// Resolve `--shard K/N` into an optional `(k, total)` dispatch filter. `1/1` is
/// the whole suite (no-op). Otherwise it needs the parallel pool, can't combine
/// with `--shuffle` (shards must partition identically on every machine), and is
/// meaningless under `--dist each`.
pub(super) fn resolve_shard(
    shard: Option<&str>,
    parallel: bool,
    single_worker_reruns: bool,
    has_shuffle: bool,
    dist_name: &str,
) -> Result<Option<(usize, usize)>> {
    let Some(spec) = shard else { return Ok(None) };
    let (k, total) = shard::parse_shard(spec)?;
    if total == 1 {
        return Ok(None); // 1/1 is the whole suite: no-op.
    }
    if !parallel {
        if single_worker_reruns {
            anyhow::bail!(
                "--shard is not supported by the one-worker pool \
                 (--reruns or --watch --incremental at -n <= 1); raise -n \
                 to 2+ to combine them"
            );
        }
        anyhow::bail!(
            "--shard needs the parallel pool (-n >= 2); the single-worker \
             path runs the session's own full suite with no dispatch filter"
        );
    }
    if has_shuffle {
        anyhow::bail!(
            "--shard is not supported with --shuffle: shards must partition \
             the suite identically on every machine, which a per-run shuffle \
             defeats (shuffle within a shard is fine to add later)"
        );
    }
    if dist_name == "each" {
        anyhow::bail!(
            "--shard is not supported with --dist each (every worker runs the \
             full suite; there is no dispatch queue to partition)"
        );
    }
    Ok(Some((k, total)))
}

#[cfg(test)]
mod tests;
