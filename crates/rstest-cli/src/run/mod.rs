//! Run orchestration: the single-project pipeline (`execute`) and its helpers.
//! `execute` is the entry point `main` and `watch` call. The monorepo driver
//! lives in [`monorepo`], the post-run gates/reports in [`gates`]
//! (coverage plumbing in [`coverage`], persistence in [`record`]), the closing
//! terminal output in [`summary`], and the `--collect-only` discovery doc in
//! [`discovery`]. Worker-count sizing is in [`workers`], `--incremental` in
//! [`incremental`], the lazy-collection choice in [`lazy`], cache maintenance
//! in [`cache`], the hand-off of a resolved run to its execution path in
//! [`dispatch`], `--quarantine` in [`quarantine`], and `rstest replay` in [`replay`]. Subcommands are routed in
//! [`command`]; `--stress-new`'s extra rounds are in [`stress`]; before a run's
//! config is resolved ([`resolve`]) comes [`preflight`]; `--changed` selection is in [`changed`], and the notes about
//! how a run was asked for in [`warnings`].

mod cache;
mod changed;
mod command;
mod coverage;
pub(crate) mod discovery;
mod dispatch;
pub(crate) mod gates;
mod incremental;
mod lazy;
mod matrix;
mod monorepo;
mod plugin_reports;
mod preflight;
mod quarantine;
mod record;
mod replay;
mod resolve;
mod stress;
mod summary;
mod warnings;
mod workers;

use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::Result;

use crate::cli::Cli;
use crate::incremental::coverage_skip;
use crate::reporting::sink::Sink;
use crate::reporting::{color, progress, report};
use crate::scheduling::{durations, pool, warm, worker};
use crate::session_args::{is_collect_only, passthrough_trigger};
use crate::{config, doctor, select};
use changed::apply_selection;
pub(crate) use changed::{head_to_none, resolve_changed_base};
pub use command::dispatch_command;
use dispatch::{dispatch_with_warm_fallback, DispatchSelection, RunPath};
use incremental::resolve_incremental;
use lazy::DurationCache;
use preflight::preflight;
use resolve::resolve_run_config;
use warnings::{ignored_addopts_warnings, interpreter_hint, passthrough_n_warning, warn_run_modes};
pub(crate) use workers::parse_numprocesses;

/// Run-time context threaded into [`run_post_gates`]: the timing/cache/selection
/// state the post-run gates need that isn't part of the up-front [`RunConfig`]
/// (it depends on the actual run — start time, the resolved cache remote, the
/// incremental snapshot taken around the run).
#[derive(Clone, Copy)]
struct PostRun<'a> {
    start: Instant,
    started_epoch: u64,
    run_uid: &'a str,
    /// Resolved `--cache-remote` (flag or env), already validated non-empty.
    cache_remote: Option<&'a str>,
    shard: Option<(usize, usize)>,
    /// `--changed`/`--changed-strict` diff base, as resolved for selection.
    changed_base: Option<&'a str>,
    /// `--stress-new`, when it applies to this run.
    stress: Option<&'a stress::Plan>,
    since_green: bool,
    /// The user narrowed a `--since-green` run (`-k`/`-m`/a path/`--deselect`/
    /// `--budget`/`--shard`): its green proves nothing about the tests left
    /// out, so no baseline.
    since_green_narrowed: bool,
    head: &'a Option<String>,
    env_fp: &'a str,
    history_commit: Option<&'a str>,
    incremental_active: bool,
    config: &'a coverage_skip::ConfigState,
    /// Coverage index snapshotted BEFORE the run (drives carry-forward after).
    prev_index: &'a select::CoverageIndex,
    baseline: &'a coverage_skip::Baseline,
    /// `rstest replay`: a diagnostic re-run, not a data point. It skips the
    /// duration / wall / flake-history writes (a debugging loop would pile
    /// `failed` counts onto one test, and a forced CI worker count on a smaller
    /// machine skews the duration baseline).
    replay: bool,
}

/// The read-only inputs every post-run gate and record step shares.
#[derive(Clone, Copy)]
struct GateCtx<'a> {
    cfg: &'a RunConfig,
    post: &'a PostRun<'a>,
    args: &'a [String],
}

/// What a run is stamped with: `HEAD` (`--since-green`'s record and the
/// per-test history's commit), the history commit itself (`-dirty` like `git
/// describe --dirty` when the checkout, not just the rootdir, has uncommitted
/// changes; `None` under `replay`, which records no history), and the
/// environment fingerprint (`explain`'s env_changed). The run's own report
/// files (`outputs`: --junitxml, --html), left over from an earlier run, don't
/// count as changes.
struct RunStamp {
    head: Option<String>,
    history_commit: Option<String>,
    env_fp: String,
}

fn run_stamp(scope: &Path, python: &Path, outputs: &[PathBuf], replay: bool) -> RunStamp {
    let head = crate::incremental::head_sha();
    let history_commit = head.as_ref().filter(|_| !replay).map(|h| {
        let outputs: Vec<&Path> = outputs.iter().map(PathBuf::as_path).collect();
        if std::env::current_dir()
            .map_or(true, |d| crate::incremental::checkout_dirty(&d, &outputs))
        {
            format!("{h}-dirty")
        } else {
            h.clone()
        }
    });
    RunStamp {
        head,
        history_commit,
        env_fp: crate::incremental::env_fingerprint(scope, python),
    }
}

/// The resolved run configuration for a single (non-watch) run: everything
/// derived from `cli` + `[tool.rstest]` + the forwarded pytest args, computed
/// once up front and handed to the dispatch and post-run stages. Selection
/// (`--changed`/shard/shuffle) and the incremental skip set are computed later,
/// so they stay out of here.
struct RunConfig {
    /// Raw `--numprocesses` value (e.g. "auto"/"4"), kept for banner text.
    numprocesses: String,
    /// Resolved worker count (forced to 1 for the one-worker pool).
    n: usize,
    /// `--dist`, parsed once.
    dist: pool::Dist,
    /// Resolved `--order` (validated up front like `--dist`).
    order: pool::Order,
    /// Whether `--order` came from the flag or `[tool.rstest]` (vs the auto
    /// pick), so conflicts with an explicit request warn or refuse.
    order_explicit: bool,
    reruns: u32,
    known_flaky: Option<std::collections::HashSet<String>>,
    worker_timeout: Option<u64>,
    /// Where the tests run, resolved once (lazy is set after collection is
    /// chosen, see [`RunPath::with_lazy`]).
    path: RunPath,
    /// The pool has one worker because `--reruns` needs the orchestrator's
    /// rerun loop at `-n <= 1` (`n` is 1, `path` a pool).
    single_worker_reruns: bool,
    very_verbose: bool,
    mode: progress::Mode,
    durations: Option<(usize, f64)>,
    doctor: bool,
    doctor_gate: Vec<doctor::GateCondition>,
    /// `--fail-on-leak` or `[tool.rstest] fail-on-leak = true`.
    fail_on_leak: bool,
    /// `[tool.rstest] xleak-strict`: a stale `xleak` marker fails the gate.
    xleak_strict: bool,
    /// `--xleak` patterns plus `[tool.rstest] xleak`: nodeids whose leaks
    /// are expected.
    xleak: Vec<String>,
    worker_env: worker::WorkerEnv,
    scope: PathBuf,
    python: PathBuf,
    // Raw flags the dispatch and post-run gates read. Kept here so nothing
    // below `resolve_run_config` takes the whole `Cli`.
    /// `--doctor` itself (the terminal summary), apart from `doctor`.
    doctor_summary: bool,
    doctor_json: Option<PathBuf>,
    doctor_md: Option<PathBuf>,
    junitxml: Option<PathBuf>,
    html: Option<PathBuf>,
    report_json: Option<PathBuf>,
    cov_diff_fail_under: Option<f64>,
    cov_diff_json: Option<PathBuf>,
    durations_regress: Option<f64>,
    instrument_workers: bool,
    cache_push: bool,
    cache_compact_threshold: Option<usize>,
    budget: Option<String>,
    watch: bool,
    /// The files this run writes itself ([`Cli::run_outputs`]).
    run_outputs: Vec<PathBuf>,
    /// `--order` given on the command line (`order_explicit` also counts
    /// `[tool.rstest]`).
    order_flag: bool,
    /// `--dist` or `[tool.rstest] dist`, before the default.
    dist_explicit: Option<String>,
    collect: Option<String>,
    fork_pool: Option<crate::scheduling::warm::ForkPool>,
    /// `--only-rerun` patterns, compiled at dispatch.
    only_rerun: Vec<String>,
}

impl RunConfig {
    /// The parallel pool: `-n >= 2`, not passthrough. What dispatch filters
    /// (`--shuffle`, `--shard`, `--budget`, `--incremental`, replay) need.
    fn parallel(&self) -> bool {
        self.path.is_pool() && !self.single_worker_reruns
    }
}

/// Wire up the `--stream-json FILE` side channel: open FILE for truncating
/// write (creating it if absent) and attach it to `sink`, or warn to stderr if
/// it can't be opened. FILE may be a regular file or a named pipe the editor
/// already opened for reading. Open failure is non-fatal — the run continues
/// without the side channel.
/// A fresh run uid in xdist's `testrun_uid` format (`uuid.uuid4().hex`): 32
/// lowercase hex digits with the uuid4 version and variant bits set, so
/// `uuid.UUID(testrun_uid)` parses. The 122 random bits come from std's
/// OS-seeded `RandomState` keys, mixed with the clock and pid (no crate).
pub(crate) fn new_run_uid() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let nanos = crate::time::now_epoch_nanos();
    let half = |salt: u8| {
        let mut h = RandomState::new().build_hasher();
        h.write_u128(nanos);
        h.write_u32(std::process::id());
        h.write_u8(salt);
        h.finish()
    };
    let bits = (u128::from(half(0)) << 64) | u128::from(half(1));
    format_uuid4(bits)
}

/// Format 128 bits as a uuid4 hex string: version nibble 4, RFC 4122 variant.
fn format_uuid4(bits: u128) -> String {
    let bits = (bits & !(0xf << 76) & !(0x3 << 62)) | (0x4 << 76) | (0x2 << 62);
    format!("{bits:032x}")
}

/// `append`: keep what earlier `--watch` cycles wrote (each ends at its
/// `rundone` event) instead of truncating.
fn attach_stream_json(sink: &mut Sink, path: &std::path::Path, append: bool) {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = std::fs::create_dir_all(parent);
    }
    match std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(append)
        .truncate(!append)
        .open(path)
    {
        Ok(f) => sink.attach_stream(Box::new(f)),
        Err(e) => sink.warn(&format!("rstest: --stream-json {}: {e}", path.display())),
    }
}

/// The crate's main entry point for a single (non-watch) run: resolves the
/// run configuration from `cli` + forwarded pytest `args`, dispatches to the
/// worker pool (or the monorepo driver), runs post-run reports and gates
/// (doctor, junit, lastfailed, duration-regression, cache push, report-json),
/// and returns the process exit status.
pub fn execute(cli: &Cli, args: &[String]) -> Result<i32> {
    execute_inner(cli, args, None)
}

/// pytest counts every -v, clustered (`-sv`) or repeated (`-v -v`).
fn verbosity<'a>(opts: impl Iterator<Item = &'a str>) -> usize {
    opts.map(|a| {
        if a == "--verbose" {
            1
        } else {
            crate::session_args::short_switches(a)
                .iter()
                .filter(|&&c| c == 'v')
                .count()
        }
    })
    .sum()
}

/// pytest's effective `--tb` style, `-r` chars and `-v` count: ini
/// `addopts`, then `PYTEST_ADDOPTS`, then the command line, the last one
/// winning (pytest's own order).
fn output_opts(args: &[String]) -> (report::TbStyle, String, usize) {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let project = config::discover(&cwd, &mut std::io::sink());
    let env_addopts = std::env::var("PYTEST_ADDOPTS").unwrap_or_default();
    let opts = || {
        project
            .addopts
            .iter()
            .map(String::as_str)
            .chain(env_addopts.split_whitespace())
            .chain(args.iter().map(String::as_str))
    };
    (
        report::TbStyle::from_opts(opts()),
        report::report_chars(opts()),
        verbosity(opts()),
    )
}

/// The run pipeline, closed by a `rundone` event once every artifact is
/// written. `pinned` is `Some` only under `rstest replay`, carrying the
/// recorded per-worker schedule to re-pin; a normal run passes `None`.
pub(crate) fn execute_inner(
    cli: &Cli,
    args: &[String],
    pinned: Option<&crate::replay::PinnedSchedule>,
) -> Result<i32> {
    // The single output sink for this run: owns stdout/stderr and the resolved
    // palette. Built up front so every diagnostic (cache maintenance,
    // selection, banner) flows through it. `--color` resolution matches
    // `resolve_run_config`'s (both call `Palette::detect`).
    let mut sink = Sink::stdio(color::Palette::detect(args));
    let (tb, report_chars, verbosity) = output_opts(args);
    sink.set_tb_style(tb);
    sink.set_report_chars(report_chars);
    sink.set_very_verbose(verbosity >= 2);
    // `--stream-json FILE`: attach the live per-test NDJSON side channel. FILE
    // may be a regular file or a named pipe the editor already opened for
    // reading (opening a fifo for write blocks until that reader is present).
    if let Some(path) = &cli.stream_json {
        attach_stream_json(&mut sink, path, cli.stream_json_append);
    }
    // CLI > [tool.rstest] > built-in defaults: loaded once per run (each
    // --watch cycle reloads), merged into one `Cli` that everything past the
    // monorepo / matrix check reads.
    let settings = config::rstest_settings(&std::env::current_dir()?, sink.err());
    let mut merged = cli.clone();
    merged.apply_settings(&settings);
    if merged.output.as_deref() == Some("json") {
        sink.buffer_out();
    }
    let code = run_pipeline(cli, &merged, &settings, args, pinned, &mut sink)?;
    emit_rundone(&merged, code, &mut sink);
    Ok(code)
}

/// Close the run with `{"event": "rundone", "exitstatus": N}`, after
/// `sessionfinish` and after the post-run gates wrote `--report-json` /
/// `--doctor-json`, on every return path (an empty selection or a monorepo
/// run included): a client reads those files once it sees this. Under
/// `--watch` it marks each cycle's end. Written to the `--stream-json` side
/// channel and, under `--output json`, to stdout.
fn emit_rundone(cli: &Cli, code: i32, sink: &mut Sink) {
    let event = serde_json::json!({"event": "rundone", "exitstatus": code});
    sink.emit_event(event.clone());
    if cli.output.as_deref() == Some("json") {
        sink.out_line(&event.to_string());
    }
}

/// `unmerged` is the command line alone, for the monorepo and matrix drivers:
/// their children read their own `[tool.rstest]`. `cli` has the settings
/// merged in; `settings` is read only for the monorepo's `projects`.
#[expect(
    clippy::too_many_lines,
    reason = "linear: the phases of a run in order, each its own function"
)]
fn run_pipeline(
    unmerged: &Cli,
    cli: &Cli,
    settings: &config::RstestSettings,
    args: &[String],
    pinned: Option<&crate::replay::PinnedSchedule>,
    sink: &mut Sink,
) -> Result<i32> {
    let args = args.to_vec();
    let start = Instant::now();
    let started_epoch = crate::time::now_epoch_secs();
    // One uid per test run, shared by every worker (xdist's testrun_uid
    // contract). A monorepo child inherits the root's (passed explicitly on the
    // child's command); a top-level run generates one. Held as a typed value and
    // handed to workers via their environment — never process-global set_var.
    let run_uid = std::env::var("RSTEST_RUN_UID").unwrap_or_else(|_| new_run_uid());
    let cache_remote = match preflight(
        unmerged,
        cli,
        settings,
        &args,
        pinned.is_some(),
        &run_uid,
        sink,
    )? {
        ControlFlow::Continue(remote) => remote,
        ControlFlow::Break(code) => return Ok(code),
    };
    let mut cfg = resolve_run_config(cli, &args, &run_uid, sink)?;
    // Lift the resolved config into the local names the rest of the pipeline
    // reads. Copy fields copy; the few owned fields clone once (cheap) so their
    // types match the original locals exactly, leaving `cfg` intact to hand to
    // `dispatch_run` as one bundle. `known_flaky`/`worker_env` are read only via
    // that bundle, so they stay in `cfg`.
    let RunConfig {
        n,
        reruns,
        single_worker_reruns,
        very_verbose,
        mode,
        durations,
        ..
    } = cfg;
    let passthrough = cfg.path.is_passthrough();
    let scope = cfg.scope.clone();
    let python = cfg.python.clone();
    // `--collect-only --report-json <p>` writes a structured discovery doc
    // (nodeid + abs file + 0-based line + markers), the machine-readable
    // surface editors/CI consume. Own single-session path (NOT passthrough).
    if is_collect_only(&args) {
        if let Some(out) = &cli.report_json {
            return discovery::run_collect_discovery(&python, &args, out, &run_uid);
        }
    }
    check_require_baseline(cli, passthrough)?;
    print_run_banner(mode, passthrough, single_worker_reruns, n, sink);
    // Incremental testing: --since-green feeds --changed's selection from the
    // last green run's commit. An explicit --changed always wins. `head` is
    // captured up front (it can't change mid-run) so a green run can record it.
    let since_green = cli.since_green && cli.changed.is_none();
    // The run's stamp (four git calls plus the env fingerprint's site-packages
    // walk) on a thread, overlapping selection and setup. Joined before
    // dispatch so the `-dirty` probe sees the tree before any test writes to
    // it, or early under --since-green, whose selection reads head/env_fp.
    let mut stamp_thread = Some({
        let (scope, python) = (scope.clone(), python.clone());
        let outputs: Vec<PathBuf> = cli.run_outputs().into_iter().map(PathBuf::from).collect();
        let replay = pinned.is_some();
        std::thread::spawn(move || run_stamp(&scope, &python, &outputs, replay))
    });
    let mut join_stamp = || {
        stamp_thread
            .take()
            .map(|t| t.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
    };
    let early_stamp = if since_green { join_stamp() } else { None };
    // Narrow args to the affected test targets. Nothing affected => Break with
    // the sentinel exit code, returned up so main owns the single process::exit.
    // Resolved once: selection and the post-run diff-coverage gate share it, so
    // a base that fails to resolve aborts here, before any test runs.
    let changed_base = resolve_changed_base(cli, sink)?;
    let stress = stress::plan(cli, &cfg, changed_base.as_deref(), sink)?;
    // Judged on the user's args, before selection swaps in the affected paths.
    // A --budget run leaves tests out too.
    let since_green_narrowed = since_green
        && (cli.budget.is_some()
            || crate::incremental::since_green::run_narrows_suite(&args, &scope));
    let args = match apply_selection(
        cli,
        args,
        changed_base.clone(),
        since_green,
        // Read only under --since-green, which joined the stamp above.
        early_stamp.as_ref().map_or(&None, |s| &s.head),
        early_stamp.as_ref().map_or("", |s| &s.env_fp),
        sink,
    )? {
        ControlFlow::Continue(args) => args,
        ControlFlow::Break(code) => return Ok(code),
    };
    warn_run_modes(
        reruns,
        passthrough,
        single_worker_reruns,
        &cfg.numprocesses,
        sink,
    );
    // A replay runs the recorded shape, not the config's: nothing to fix there.
    if pinned.is_none() {
        for line in ignored_addopts_warnings(cli, cfg.n, cfg.path.is_pool(), &scope, &args) {
            sink.warn(&line);
        }
    }
    // An explicit -n that passthrough silently collapses to one process: say
    // so, or `rstest -n 4 -s` looks like a parallel run that isn't.
    let n_explicit = cli.numprocesses.is_some();
    let trigger = if cli.debug.is_some() {
        Some("--debug")
    } else {
        passthrough_trigger(&args)
    };
    if let Some(msg) = passthrough_n_warning(n_explicit, cfg.n, trigger, is_collect_only(&args)) {
        sink.warn(&msg);
    }
    // Resolve dispatch selection (--shuffle/--shard) and the --incremental skip
    // set in one phase.
    let duration_cache = DurationCache::default();
    let inc = resolve_incremental(&cfg, cli, &args, since_green, &duration_cache, sink)?;
    // Collection is chosen: a pool path that collects lazily is the lazy pool.
    cfg.path = cfg.path.with_lazy(inc.lazy);
    // Load the --quarantine list once, before dispatch: fail-fast ordering needs
    // it (a quarantined test must not lead the queue and trip -x), and the
    // post-run demotion reuses it. Inert under passthrough. Replay never
    // auto-quarantines: the flip history would hide the very failure it
    // re-runs to reproduce.
    let mut history = crate::reporting::history::RunHistory::default();
    let quarantine = if passthrough {
        None
    } else {
        quarantine::quarantine_set(
            cli.quarantine.as_deref(),
            if pinned.is_some() {
                0
            } else {
                cli.auto_quarantine
                    .unwrap_or(crate::config::AUTO_QUARANTINE)
            },
            cli.auto_quarantine_max
                .unwrap_or(crate::config::AUTO_QUARANTINE_MAX),
            &mut history,
            sink,
        )?
    };
    // Streamed failures it matches carry `"quarantined": true` (provisional).
    sink.set_quarantine(quarantine.as_ref().map(|q| q.all.clone()));
    // Sessions keep quarantined failures out of their own -x / --maxfail count
    // (the pool's count skips them too), so a quarantined test can't stop the
    // run; auto-quarantined ones count again past the cap, as post-run.
    cfg.worker_env.track_inputs = inc.active;
    cfg.worker_env.quarantine = quarantine.as_ref().and_then(quarantine::worker_quarantine);
    // --budget adds a test's median setup from the run history (which the
    // quarantine set above may already have read) when the duration cache has
    // not measured its own setup.
    let budget = inc.budget.map(|secs| pool::Budget {
        secs: secs as f64,
        label: cli.budget.clone().unwrap_or_default(),
        setup: {
            let measured = durations::setup_measured();
            let mut setup = history.get().median_setup();
            setup.retain(|id, _| !measured.contains(id));
            setup
        },
    });
    let RunStamp {
        head,
        history_commit,
        env_fp,
    } = early_stamp
        .or_else(join_stamp)
        .expect("run stamp joined once");
    // `--fork-pool=app`: only a pool run has a zygote to warm.
    let warm_run = (cli.fork_pool == Some(warm::ForkPool::App) && cfg.path.is_pool())
        .then(|| {
            let key = warm::Key {
                python: python.display().to_string(),
                rstest: env!("CARGO_PKG_VERSION").to_string(),
                env_fp: env_fp.clone(),
                rootdir: scope.display().to_string(),
            };
            warm::prepare(key, &args, sink)
        })
        .flatten();
    cfg.worker_env.warm = warm_run.as_ref().map(|w| w.env.clone());
    let pool = cfg.path.is_pool();
    cfg.worker_env.report_spool = plugin_reports::spool_dir(pool, &scope, &args);
    let controller = plugin_reports::Controller::start(
        &python,
        pool,
        &scope,
        &args,
        n.max(1),
        cfg.worker_env.report_spool.as_deref(),
        sink,
    );
    cfg.worker_env.controller_input = controller.as_ref().map(|c| c.input.clone());
    let selection = DispatchSelection {
        shuffle_seed: inc.shuffle_seed,
        shard: inc.shard,
        budget: budget.as_ref(),
        quarantine: quarantine.as_ref(),
        durations: &duration_cache,
        env_fp: &env_fp,
    };
    let mut outcome =
        dispatch_with_warm_fallback(&mut cfg, &args, &inc.skip_ids, selection, pinned, sink)?;

    quarantine::apply_quarantine(cli, quarantine.as_ref(), &mut outcome, passthrough, sink)?;
    summary::finalize_output(
        &mut outcome,
        passthrough,
        mode,
        durations,
        very_verbose,
        start,
        sink,
    );
    if let Some(w) = warm_run {
        let record = std::mem::take(&mut outcome.warm_record);
        outcome.warm = warm::finish(w, record, sink);
    }
    if !passthrough && cli.python.is_none() {
        if let Some(hint) = interpreter_hint(&outcome.run, &python, &scope) {
            sink.warn(&hint);
        }
    }

    let post = PostRun {
        start,
        started_epoch,
        run_uid: &run_uid,
        cache_remote: cache_remote.as_deref(),
        shard: inc.shard,
        changed_base: changed_base.as_deref(),
        stress: stress.as_ref(),
        since_green,
        // A shard is resolved after selection, so it is folded in here.
        since_green_narrowed: since_green_narrowed || inc.shard.is_some(),
        head: &head,
        env_fp: &env_fp,
        history_commit: history_commit.as_deref(),
        incremental_active: inc.active,
        config: &inc.config,
        prev_index: &inc.prev_index,
        baseline: &inc.baseline,
        replay: pinned.is_some(),
    };
    let session_status = outcome.exitstatus;
    let ctx = GateCtx {
        cfg: &cfg,
        post: &post,
        args: &args,
    };
    if let Some(q) = &quarantine {
        quarantine::warn_unmatched(q, ctx, &outcome, sink);
    }
    let exitstatus = gates::run_post_gates(ctx, &mut outcome, history, sink);
    // Never return before the workers do: a caller (or the next --watch run)
    // may read what they write on exit.
    outcome.reap_workers();
    plugin_reports::finish_plugin_reports(
        controller,
        &cfg,
        &args,
        &outcome.run,
        exitstatus.is_ok(),
        sink,
    );
    // A status an rstest gate raised (coverage, leaks, durations, doctor) is
    // rstest's own and stays; the plugin only rewrites the session's.
    exitstatus.map(|s| {
        if s == session_status {
            custom_exit_status(
                s,
                &crate::incremental::cov_scope::effective_pytest_args(&scope, &args),
            )
        } else {
            s
        }
    })
}

/// pytest-custom-exit-code: its `pytest_sessionfinish` rewrites each worker's
/// status, never the merged one rstest exits with, so apply its two flags
/// here (tests failed 1 -> 0, no tests collected 5 -> 0). The flags parse
/// only with the plugin loaded, so their presence means it is.
fn custom_exit_status(status: i32, args: &[String]) -> i32 {
    let suppressed = match status {
        1 => "--suppress-tests-failed-exit-code",
        5 => "--suppress-no-test-exit-code",
        _ => return status,
    };
    if args.iter().any(|a| a == suppressed) {
        0
    } else {
        status
    }
}

/// require-baseline: with the durations-regress gate active, an absent baseline
/// (cold remote, nothing restored/pulled) is a hard error rather than the silent
/// skip the gate would otherwise do — the dead-gate guard. Gated on
/// `!passthrough`, since the regression gate only runs on a real in-process run;
/// the cache pull has already warmed the baseline it checks.
fn check_require_baseline(cli: &Cli, passthrough: bool) -> Result<()> {
    if cli.require_baseline
        && cli.durations_regress.is_some()
        && !passthrough
        && durations::load_baseline().is_empty()
    {
        anyhow::bail!(
            "--require-baseline: --durations-regress needs a duration baseline in \
             .rstest_cache, but none is present (cold cache — nothing restored or pulled)"
        );
    }
    Ok(())
}

/// The one-line run banner. Json/Tap keep stdout a pure machine stream: no
/// banner (TAP gets its version header instead).
fn print_run_banner(
    mode: progress::Mode,
    passthrough: bool,
    single_worker_reruns: bool,
    n: usize,
    sink: &mut Sink,
) {
    if passthrough {
        return;
    }
    if mode == progress::Mode::Tap {
        sink.out_line("TAP version 13");
        return;
    }
    if matches!(mode, progress::Mode::Json | progress::Mode::Pytest) {
        return;
    }
    let worker_desc = if single_worker_reruns {
        "single worker (one-worker pool; not byte-exact)".to_string()
    } else if n <= 1 {
        "single-worker mode".to_string()
    } else {
        format!("{n} workers (parallel by default; -n 0 for single-worker mode)")
    };
    sink.out_line(&format!(
        "rstest {} — {worker_desc}",
        env!("CARGO_PKG_VERSION")
    ));
}

#[cfg(test)]
mod tests;
