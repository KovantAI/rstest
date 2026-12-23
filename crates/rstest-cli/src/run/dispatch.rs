//! Dispatch of one resolved run to its execution path (pool, lazy pool or a
//! single session), with the order, shuffle and shard resolution it needs.

use anyhow::Result;

use super::lazy::{lazy_roots, lazy_steal, DurationCache};
use super::RunConfig;
use crate::cli::{parse_maxfail, Cli};
use crate::proto;
use crate::reporting::sink::Sink;
use crate::reporting::{progress, report};
use crate::scheduling::orchestrator::{self, Dedup};
use crate::scheduling::{lazy, pool, shard, worker};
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

#[allow(clippy::too_many_arguments)]
pub(super) fn dispatch_run(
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
    // Only the explicit cap travels here: without one, the pool sizes each
    // test's watchdog from the timeout the worker reports at item_start.
    let watchdog = worker_timeout.map(std::time::Duration::from_secs);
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
        worker_timeout: watchdog,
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
            // Byte-exact output: pytest's own terminal writer prints.
            let io = if path.is_passthrough() || mode == progress::Mode::Pytest {
                worker::Stdio::Inherit
            } else {
                worker::Stdio::Null
            };
            let mut w = worker::Worker::spawn_with_io(python, None, io, worker_env)?;
            // Byte-exact session: survive SIGINT/SIGTERM so the reports are
            // still written (see `SingleWorkerInterrupts`). Passthrough (`-s`,
            // `--pdb`) keeps the default action: there the child owns the
            // console and a debugger uses Ctrl-C itself.
            let interrupts =
                (path == RunPath::SingleWorker).then(|| SingleWorkerInterrupts::install(w.pid()));
            w.send(&proto::Command::RunTests {
                args: args.to_vec(),
            })?;
            let mut run = report::Run::default();
            run.track_phase_durations = durations.is_some();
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
                let event = match w.recv() {
                    Ok(event) => event,
                    // The session died under the signal (a process-group
                    // SIGTERM reaches the child too, and Python's default
                    // action kills it): keep what it reported and wind down
                    // as INTERRUPTED.
                    Err(e) => match crate::scheduling::interrupt::requested() {
                        Some(sig) if interrupts.is_some() => {
                            sink.warn(&format!(
                                "rstest: interrupted by {}; the pytest session stopped \
                                 before its summary",
                                crate::scheduling::interrupt::name(sig)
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
                    path.is_passthrough(),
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
            if !session_died
                && interrupts.is_some()
                && crate::scheduling::interrupt::requested()
                    == Some(crate::scheduling::interrupt::DEADLINE)
            {
                sink.warn(&format!(
                    "rstest: interrupted by {}; stopped the pytest session",
                    crate::scheduling::interrupt::name(crate::scheduling::interrupt::DEADLINE)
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
            pool::PoolOutcome {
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
                peak_rss: session_peak.filter(|_| cfg.numprocesses == "auto"),
                // One session collects once; nothing a lazy pool would save.
                collect_seconds: None,
                lazy: false,
                exiting,
            }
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
            if let Some((k, total)) = shard {
                let before = files.len();
                files = shard::shard_files(
                    &files,
                    duration_cache.get(),
                    &cwd,
                    &crate::cache::base_dir(),
                    k,
                    total,
                );
                sink.warn(&format!(
                    "rstest: shard {k}/{total} -> {} of {before} test file(s)",
                    files.len()
                ));
            }
            let cfg = pool::PoolConfig {
                n: n.min(files.len().max(1)),
                ..base_cfg
            };
            lazy::run_lazy_pool(
                &cfg,
                files,
                duration_cache.get(),
                durations.is_some(),
                // Explicit --dist load splits any file, loadfile none; the
                // default splits only a file over the fair share.
                lazy_steal(dist_explicit),
                // A shard is a partial suite: no journal (same as run_pool).
                shard.is_none().then_some(dist.name()),
                sink,
            )?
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
pub(super) struct SingleWorkerInterrupts {
    pub(super) _guard: crate::scheduling::interrupt::Guard,
    pub(super) stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The session reported a SIGINT of its own (see
    /// [`Self::session_got_sigint`]).
    pub(super) got_sigint: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub(super) forwarder: Option<std::thread::JoinHandle<()>>,
}

/// How long after our SIGINT the session has to report one of its own (a
/// group-wide signal reaches it at the same time) before it is passed on.
#[cfg(unix)]
pub(super) const SIGINT_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

/// How long the session has to stop after the deadline's SIGINT before it is
/// killed: enough for pytest's summary, short of a CI job limit.
#[cfg(unix)]
pub(super) const DEADLINE_KILL_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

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
    pub(super) fn install(child: Option<u32>) -> Self {
        use std::sync::atomic::AtomicBool;
        let guard = crate::scheduling::interrupt::Guard::install();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let got_sigint = std::sync::Arc::new(AtomicBool::new(false));
        let forwarder = child.map(|pid| {
            let stop = std::sync::Arc::clone(&stop);
            let got_sigint = std::sync::Arc::clone(&got_sigint);
            std::thread::spawn(move || {
                use crate::scheduling::interrupt::{requested, DEADLINE};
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
    pub(super) fn session_got_sigint(&self) {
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
                "--shuffle is not supported by the one-worker rerun pool \
                 (--reruns at -n <= 1); raise -n to 2+ to combine shuffle \
                 with reruns"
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
                "--shard is not supported by the one-worker rerun pool \
                 (--reruns at -n <= 1); raise -n to 2+ to combine shard \
                 with reruns"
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

/// Mark the tests a single session retried flaky when their final attempt
/// passed, as the pool does. The session retries `@pytest.mark.flaky` tests
/// itself (rstest's own reruns, or pytest-rerunfailures when installed) and
/// reports each retried attempt with outcome `rerun`; `reruns` holds one
/// nodeid per such attempt.
pub(super) fn mark_session_flaky(run: &mut report::Run, reruns: Vec<String>) {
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
/// passthrough / one-worker-rerun path). Returns `Some(exitstatus)` on `Done`.
/// Reports drive progress (suppressed under passthrough, whose IO is inherited)
/// and the run record; collect errors/skips, doctor fixtures, and warnings
/// accumulate. `CollectionDone` sets the progress total. Other scheduling /
/// lazy events are no-ops in a single session,
/// enumerated (not `_`) so a new event type forces a decision here.
pub(super) fn fold_run_event(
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
        // Read by the dispatch loop (`SingleWorkerInterrupts`).
        | proto::Event::Interrupted {} => None,
        proto::Event::Done { exitstatus, .. } => Some(exitstatus),
    }
}
