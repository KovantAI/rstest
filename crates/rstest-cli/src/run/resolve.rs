//! Resolution of the up-front [`RunConfig`].

use std::path::{Path, PathBuf};

use anyhow::Result;

use super::dispatch::{resolve_order, RunPath};
use super::warnings::{pool_plugin_warnings, warn_windows_timeout};
use super::workers::parse_numprocesses;
use super::{gates, verbosity, RunConfig};
use crate::cli::Cli;
use crate::reporting::sink::Sink;
use crate::reporting::{flakes, progress};
use crate::scheduling::{pool, worker};
use crate::session_args::{needs_passthrough_io, parse_durations};
use crate::{discover, doctor};

/// Resolve [`RunConfig`] from the CLI, `[tool.rstest]` settings, and forwarded
/// pytest args (CLI > settings > built-in defaults). Validates `--dist` and
/// `--doctor-fail-on` up front and resolves the interpreter, so a bad value or a
/// missing Python aborts before any worker spawns.
pub(super) fn resolve_run_config(
    cli: &Cli,
    args: &[String],
    run_uid: &str,
    sink: &mut Sink,
) -> Result<RunConfig> {
    let numprocesses = cli.numprocesses.clone().unwrap_or_else(|| "auto".into());
    // Parsed once, up front: every run path (byte-exact, lazy, pool) shares
    // it, so an invalid value errors the same way regardless of suite size.
    let dist: pool::Dist = cli
        .dist
        .as_deref()
        .unwrap_or("load")
        .parse()
        .map_err(|e: String| anyhow::anyhow!(e))?;
    let reruns = cli.reruns.unwrap_or(0);
    // Flaky-aware reruns: when on, load the prior flaky set ONCE so the pool
    // can gate rerun eligibility on it. None = feature off (no gating).
    // Gate on `reruns > 0` deliberately: the gate only ever suppresses the
    // global `--reruns` budget. @mark.flaky tests always bypass it (see the
    // pool gate), so a run whose only budget is @mark.flaky needs no set
    // loaded — loading one would change nothing.
    let known_flaky: Option<std::collections::HashSet<String>> =
        if reruns > 0 && cli.reruns_only_known_flaky {
            Some(flakes::known_flaky())
        } else {
            None
        };
    let worker_timeout = cli.worker_timeout;
    warn_windows_timeout(sink.err(), cfg!(windows), cli.timeout, worker_timeout);
    let n = parse_numprocesses(&numprocesses, args)?;
    // `--debug` runs one worker with inherited stdio (like --pdb) so debugpy
    // owns a single process and its console; route it through the passthrough
    // path regardless of the session flags.
    let passthrough = needs_passthrough_io(args) || cli.debug.is_some();
    // A degenerate one-worker pool at -n 0/1, for `--reruns` (the rerun loop is
    // orchestrator-side, rerunfailures neutralized inside) and for `--watch
    // --incremental` (the skip set is applied by the pool; a narrowed watch
    // cycle sizes `-n auto` to 1). The name predates the watch case.
    let single_worker_reruns =
        one_worker_pool(reruns, cli.watch && cli.incremental, n, passthrough);
    let path = RunPath::resolve(passthrough, n, single_worker_reruns);
    // Resolve `--order` here, not at pool dispatch, so a bad value errors on
    // every run path (same rule as `--dist` above).
    let order = resolve_order(cli)?;
    let order_explicit = cli.order.is_some();
    // A one-worker rerun pool is 1 worker everywhere downstream (banner,
    // doctor, report-json meta), never 0.
    let n = if single_worker_reruns { 1 } else { n };
    for warning in pool_plugin_warnings(n, args) {
        sink.warn(&warning);
    }
    let verbosity = verbosity(args.iter().map(String::as_str));
    let verbose = verbosity >= 1;
    // -vv (or more): pytest shows ALL durations, no hidden-cutoff note.
    let very_verbose = verbosity >= 2;
    // Output style: --output > [tool.rstest] output > (byte-exact mode ?
    // pytest's own terminal : -v ? verbose : tty ? bar : dots). Auto-promote
    // to the sugar bar on an interactive terminal (`Palette::live`: a color
    // tty outside CI, not TERM=dumb), stay on plain dots elsewhere so logs
    // stay byte-stable (the live footer self-disables there).
    let mode = match cli.output.as_deref() {
        Some("bar") => progress::Mode::Bar,
        Some("verbose") => progress::Mode::Verbose,
        Some("dots") => progress::Mode::Dots,
        Some("github") => progress::Mode::Github,
        Some("json") => progress::Mode::Json,
        Some("tap") => progress::Mode::Tap,
        Some("teamcity") => progress::Mode::Teamcity,
        Some("gitlab") => progress::Mode::Gitlab,
        Some("buildkite") => progress::Mode::Buildkite,
        Some("azure") => progress::Mode::Azure,
        // Only `[tool.rstest] output` gets here: an unknown `--output` value on
        // the command line is a plugin's flag and went to the session.
        Some(other) => {
            sink.warn(&format!(
                "rstest: unknown [tool.rstest] output '{other}' (use {}); using dots",
                crate::cli::OUTPUT_STYLES.join("|")
            ));
            progress::Mode::Dots
        }
        None if path == RunPath::SingleWorker => progress::Mode::Pytest,
        None if verbose => progress::Mode::Verbose,
        None if sink.palette().live() => progress::Mode::Bar,
        None => progress::Mode::Dots,
    };
    let durations = parse_durations(args);
    // Validate `--doctor-fail-on` conditions up front: a typo'd metric or a
    // missing operator aborts now, never silently as a gate that can't fire.
    let doctor_gate = doctor::parse_conditions(&cli.doctor_fail_on, sink)?;
    // Same for the --durations-regress ratio: refuse it before the suite runs.
    if let Some(ratio) = cli.durations_regress {
        gates::validate_regress_ratio(ratio)?;
    }
    let doctor = cli.doctor
        || cli.doctor_json.is_some()
        || cli.doctor_md.is_some()
        || !doctor_gate.is_empty();
    // Run-wide worker params (testrun uid + doctor instrumentation) travel via
    // each worker's environment at spawn (thread-safe), never this process's
    // global env.
    // Leak measurement runs under doctor OR --fail-on-leak (doctor already
    // instruments; --fail-on-leak needs the deltas without the full report).
    let fail_on_leak = cli.fail_on_leak;
    let leakcheck = doctor || fail_on_leak;
    // A parent rstest (migrate-check's classifier runs) can ask for the worker
    // instrumentation alone via the hidden --instrument-workers flag, without
    // the doctor report. Never read from the environment: an exported
    // RSTEST_DOCTOR in a shell or CI must not switch it on.
    let instrument = doctor || cli.instrument_workers;
    let worker_env = worker::WorkerEnv {
        run_uid: run_uid.to_string(),
        doctor: instrument,
        timeout: cli.timeout,
        leakcheck,
        warm: None,
        dead_master_scan: cli.warn_on_dead_master_path,
        track_inputs: false,
        send_ids: false,
        debug_port: cli.debug.clone(),
        // Ship captured stdout/stderr on every report (not just failures) when a
        // live JSON consumer is attached, so editors get per-passing-test output.
        stream_output: mode == progress::Mode::Json || cli.stream_json.is_some(),
        junitxml: cli.junitxml.as_ref().map(|p| p.display().to_string()),
        reruns: reruns > 0,
        // Filled in once the --quarantine list is loaded (before dispatch).
        quarantine: None,
        network: network_guard(&cli.config.network_allow, instrument),
        shared_fixtures: cli.config.shared_fixtures.clone(),
        // Set in run_pipeline, once the selection settled the args.
        report_spool: None,
        controller_input: None,
    };

    // Session args forward verbatim: the vendored core owns ini semantics
    // (python_files, testpaths, rootdir) and collection, so session
    // behavior is exactly pytest's.
    let scope = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let python = discover::resolve(&scope, cli.python.as_deref())?;
    Ok(RunConfig {
        numprocesses,
        n,
        dist,
        order,
        order_explicit,
        reruns,
        known_flaky,
        worker_timeout,
        path,
        single_worker_reruns,
        very_verbose,
        mode,
        durations,
        doctor,
        doctor_gate,
        fail_on_leak,
        xleak_strict: cli.config.xleak_strict,
        xleak: cli.xleak.clone(),
        worker_env,
        scope,
        python,
        doctor_summary: cli.doctor,
        doctor_json: cli.doctor_json.clone(),
        doctor_md: cli.doctor_md.clone(),
        junitxml: cli.junitxml.clone(),
        html: cli.html.clone(),
        report_json: cli.report_json.clone(),
        cov_diff_fail_under: cli.cov_diff_fail_under,
        cov_diff_json: cli.cov_diff_json.clone(),
        durations_regress: cli.durations_regress,
        instrument_workers: cli.instrument_workers,
        cache_push: cli.cache_push,
        cache_compact_threshold: cli.cache_compact_threshold,
        budget: cli.budget.clone(),
        watch: cli.watch,
        run_outputs: cli
            .run_outputs()
            .into_iter()
            .map(Path::to_path_buf)
            .collect(),
        order_flag: order_explicit && !cli.config.order_from_config,
        dist_explicit: cli.dist.clone(),
        collect: cli.collect.clone(),
        fork_pool: cli.fork_pool,
        only_rerun: cli.only_rerun.clone(),
    })
}

/// Whether an `-n 0/1` run goes through a one-worker pool instead of the
/// in-process session. Passthrough can't be pooled, so it never does.
fn one_worker_pool(reruns: u32, watch_incremental: bool, n: usize, passthrough: bool) -> bool {
    (reruns > 0 || watch_incremental) && n <= 1 && !passthrough
}

/// The outbound-network recorder for this run's workers: on under doctor
/// instrumentation, else off. It never blocks (pytest-socket does that).
fn network_guard(allow: &[String], record: bool) -> Option<worker::NetworkGuard> {
    record.then(|| worker::NetworkGuard {
        allow: allow.to_vec(),
    })
}

#[cfg(test)]
mod tests;
