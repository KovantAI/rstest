//! Run orchestration: the single-project pipeline (`execute`) and its helpers.
//! `execute` is the entry point `main` and `watch` call. The monorepo driver
//! lives in [`crate::mono::run`], the post-run gates/reports in [`gates`]
//! (coverage plumbing in [`coverage`], persistence in [`record`]), the closing
//! terminal output in [`summary`], and the `--collect-only` discovery doc in
//! [`discovery`]. Worker-count sizing is in [`workers`], `--incremental` in
//! [`incremental`], the lazy-collection choice in [`lazy`], cache maintenance
//! in [`cache`], the hand-off of a resolved run to its execution path in
//! [`dispatch`], and `--quarantine` in [`quarantine`].

mod cache;
mod coverage;
pub(crate) mod discovery;
mod dispatch;
pub(crate) mod gates;
mod incremental;
mod lazy;
mod matrix;
mod plugin_reports;
mod quarantine;
mod record;
mod summary;
mod workers;

use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::Result;

use crate::cli::{
    is_collect_only, needs_passthrough_io, parse_durations, passthrough_trigger, Cli,
};
use crate::incremental::coverage_skip;
use crate::reporting::sink::Sink;
use crate::reporting::{color, flakes, progress, report};
use crate::scheduling::{durations, pool, warm, worker};
use crate::{config, discover, doctor, migrate, mono, select, triage};
use cache::{preflight_cache, pull_shared_cache, run_cache_compact};
use dispatch::{dispatch_run, resolve_order, DispatchSelection, RunPath};
use incremental::resolve_incremental;
use lazy::DurationCache;
pub(crate) use workers::check_workers;
pub(crate) use workers::parse_numprocesses;

/// Resolve the effective `--changed` base rev: the flag's value, or `HEAD` when
/// `--changed-strict` implies it, run through git rev resolution. `None` = no
/// changed-selection requested.
pub(crate) fn resolve_changed_base(cli: &Cli, sink: &mut Sink) -> Result<Option<String>> {
    cli.changed
        .clone()
        .or_else(|| cli.changed_strict.then(|| "HEAD".to_string()))
        .map(|rev| select::resolve_base_rev(&rev, sink))
        .transpose()
}

/// `HEAD` means "diff the working tree" (no explicit rev); any other rev is the
/// diff base. The git-diff helpers take `Option<&str>` with that convention.
pub(crate) fn head_to_none(rev: &str) -> Option<&str> {
    (rev != "HEAD").then_some(rev)
}

/// `--changed`/`--since-green` selection: resolve the effective diff base
/// (`--since-green`'s last-green baseline overrides the `--changed-strict` HEAD
/// implication), then narrow `args` to the affected test targets.
/// `ControlFlow::Continue(args)` carries the narrowed (or unchanged) args on;
/// `ControlFlow::Break(code)` means nothing is affected — the caller returns
/// `code` as the process exit status (advancing the green baseline first under
/// `--since-green`), so the single `process::exit` stays in `main`.
/// `changed_base` ([`resolve_changed_base`]) and `since_green`/`head`/`env_fp`
/// are computed by the caller (they outlive selection: the base feeds the
/// diff-coverage gate, the rest the post-run green-baseline record).
fn apply_selection(
    cli: &Cli,
    mut args: Vec<String>,
    changed_base: Option<String>,
    since_green: bool,
    head: &Option<String>,
    env_fp: &str,
    sink: &mut Sink,
) -> Result<ControlFlow<i32, Vec<String>>> {
    let mut effective_changed = changed_base;
    if since_green {
        // --since-green owns the diff base: its last-green baseline drives
        // selection, OVERRIDING the "HEAD" base that --changed-strict would
        // otherwise imply (changed_strict is a gating modifier here, not a base;
        // an explicit --changed is already excluded by `since_green`). No
        // baseline yet -> a full run to establish one.
        match crate::incremental::baseline(&std::env::current_dir()?, env_fp) {
            Some(sha) => {
                sink.warn(&format!(
                    "rstest: --since-green: selecting changes since last green run ({})",
                    &sha[..sha.len().min(12)]
                ));
                effective_changed = Some(sha);
            }
            None => {
                sink.warn(
                    "rstest: --since-green: no prior green run recorded; \
                     running everything to establish the baseline",
                );
                effective_changed = None;
            }
        }
    }
    if let Some(rev) = &effective_changed {
        let rev = head_to_none(rev);
        let cwd = std::env::current_dir()?;
        let mut project = config::discover(&cwd, sink.err());
        // With no config file, discover() falls back to the cwd, which from a
        // subdirectory (`cd q && rstest --changed ../tests`) limits the diff
        // to that subtree. Use pytest's rootdir for the args instead, the one
        // the cache is anchored at.
        if project.inifile.is_none() {
            project.rootdir = crate::cache::base_dir();
            // Run from below the repo with no config (`cd tests && rstest
            // --changed`), pytest's rootdir is that subdirectory too and a
            // change outside it is invisible. Say so rather than report a
            // quiet "no tests affected".
            let below_toplevel = select::git_toplevel(&project.rootdir)
                .and_then(|top| crate::cache::relative_to(&project.rootdir, &top))
                .is_some_and(|rel| !rel.as_os_str().is_empty());
            if below_toplevel {
                sink.warn(&format!(
                    "rstest: --changed: no pytest config file, so the rootdir is {} and \
                     changes outside it are not seen; add a pytest.ini or pyproject.toml \
                     at the project root",
                    project.rootdir.display()
                ));
            }
        }
        // Coverage-aware selection: uses the line->test index when it is warm
        // (any --cov-context=test run writes it), else falls back per-file to
        // import-graph reachability, so --changed only ever gets tighter.
        // Paths are rootdir-relative and cover the whole project, whichever
        // subdirectory rstest was started from.
        let changes = select::changed_line_ranges(&project.rootdir, rev)?;
        // Coverage-map health, for the "of K mapped" ratio and the cold-map hint.
        let mapped = select::mapped_test_count(&project.rootdir);
        let selection = select::affected_with_coverage(
            &project.rootdir,
            &project,
            &changes,
            cli.changed_strict,
            rev,
        );
        let selection = selection?;
        // One-line nudge when the map is cold BUT a source (non-test) .py file
        // changed — exactly the case where a warm map would have selected fewer
        // tests than the import graph is about to. Silent when coverage wouldn't
        // help (test-only / config / non-Python changes), so it never nags a
        // user who doesn't run coverage - including when such a change forces
        // a full run alongside a source edit (the graph isn't used then).
        if mapped.is_none()
            && !matches!(selection, select::Selection::FullRun(_))
            && changes.keys().any(|f| {
                f.extension().and_then(|e| e.to_str()) == Some("py")
                    && !crate::collect::is_test_file(&project.rootdir.join(f), &project)
                    // A warm map routes conftest.py to the graph too.
                    && f.file_name().and_then(|n| n.to_str()) != Some("conftest.py")
            })
        {
            sink.warn(
                "rstest: --changed is using the import graph (no coverage map). A prior \
                 `--cov --cov-context=test` run enables coverage-precise selection \
                 (usually fewer tests).",
            );
        }
        match selection {
            select::Selection::FullRun(reason) => {
                sink.warn(&format!(
                    "rstest: --changed falling back to full run ({reason})"
                ));
            }
            select::Selection::Tests(tests) if tests.is_empty() => {
                match mapped {
                    // Keep the cold-map wording as the prefix: scripts grep for it.
                    Some(m) => sink.out_line(&format!(
                        "rstest: no tests affected by {} changed file(s) (0 of {m} mapped)",
                        changes.len()
                    )),
                    None => sink.out_line(&format!(
                        "rstest: no tests affected by {} changed file(s)",
                        changes.len()
                    )),
                }
                // Nothing affected since the last green run is itself a green
                // outcome: advance the baseline to HEAD so unrelated commits
                // don't force a re-run next time. Clean tree only: uncommitted
                // edits can mask a red HEAD (a local revert of a bad commit
                // diffs as "nothing changed" against the old baseline).
                if since_green {
                    if let Some(h) = &head {
                        if !crate::incremental::record_green_if_clean(
                            &cwd,
                            &cli.run_outputs(),
                            h,
                            env_fp,
                        ) {
                            sink.warn(crate::incremental::DIRTY_TREE_NOTICE);
                        }
                    }
                }
                // Strict gating still wins on the exit code: it needs to
                // DISTINGUISH "ran nothing" from "everything passed" (pytest's
                // nothing-collected code), even under --since-green. Break with
                // the sentinel; main owns the actual process::exit.
                return Ok(ControlFlow::Break(if cli.changed_strict { 5 } else { 0 }));
            }
            select::Selection::Tests(tests) => {
                // With a warm map, report the savings ratio (affected of mapped);
                // cold, just the affected-target count. Only `file::test` targets
                // came from the map, so they alone are "of K mapped"; whole-file
                // targets (graph fallback, changed test files) are counted apart.
                match mapped {
                    Some(m) => {
                        let from_map = tests
                            .iter()
                            .filter(|t| t.to_string_lossy().contains("::"))
                            .count();
                        let files = tests.len() - from_map;
                        let extra = if files > 0 {
                            format!(" + {files} whole-file target(s)")
                        } else {
                            String::new()
                        };
                        sink.warn(&format!(
                            "rstest: {} changed file(s) -> {from_map} of {m} mapped test(s) \
                             affected{extra}",
                            changes.len(),
                        ));
                    }
                    None => sink.warn(&format!(
                        "rstest: {} changed file(s) -> {} affected test target(s)",
                        changes.len(),
                        tests.len()
                    )),
                }
                let mut selected = select::targets_as_args(&project.rootdir, &cwd, &tests);
                // Keep the user's flags; drop any explicit path args in
                // favor of the selection.
                selected.extend(crate::cli::without_path_args(&args));
                args = selected;
            }
        }
    }
    Ok(ControlFlow::Continue(args))
}

/// Run-time context threaded into [`run_post_gates`]: the timing/cache/selection
/// state the post-run gates need that isn't part of the up-front [`RunConfig`]
/// (it depends on the actual run — start time, the resolved cache remote, the
/// incremental snapshot taken around the run).
struct PostRun<'a> {
    start: Instant,
    started_epoch: u64,
    run_uid: &'a str,
    /// Resolved `--cache-remote` (flag or env), already validated non-empty.
    cache_remote: Option<&'a str>,
    shard: Option<(usize, usize)>,
    /// `--changed`/`--changed-strict` diff base, as resolved for selection.
    changed_base: Option<&'a str>,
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

/// Resolve [`RunConfig`] from the CLI, `[tool.rstest]` settings, and forwarded
/// pytest args (CLI > settings > built-in defaults). Validates `--dist` and
/// `--doctor-fail-on` up front and resolves the interpreter, so a bad value or a
/// missing Python aborts before any worker spawns.
fn resolve_run_config(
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

pub(crate) use cache::parse_duration_secs;

/// Arm the run's deadline (see [`crate::scheduling::interrupt`]), counted from
/// now, the start of the run: `--deadline`, else `[tool.rstest] deadline`
/// (merged into `cli`, never under `--watch`, which refuses the flag).
fn arm_deadline(cli: &Cli) -> Result<()> {
    let Some(spec) = &cli.deadline else {
        return Ok(());
    };
    let secs = deadline_secs(spec, cli.watch)?;
    crate::scheduling::interrupt::set_deadline(std::time::Duration::from_secs(secs), spec.trim());
    Ok(())
}

fn deadline_secs(spec: &str, watch: bool) -> Result<u64> {
    if watch {
        anyhow::bail!("--deadline is not supported with --watch (it bounds one run)");
    }
    match anyhow::Context::context(cache::parse_duration_secs(spec), "--deadline")? {
        0 => anyhow::bail!("--deadline must be more than 0"),
        secs => Ok(secs),
    }
}

/// pytest counts every -v, clustered (`-sv`) or repeated (`-v -v`).
fn verbosity<'a>(opts: impl Iterator<Item = &'a str>) -> usize {
    opts.map(|a| {
        if a == "--verbose" {
            1
        } else {
            crate::cli::short_switches(a)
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
    // Shared-cache backend: resolve the remote (flag or env) and, if asked,
    // run maintenance / warm the local cache BEFORE anything reads it.
    let cache_remote = cli
        .cache_remote
        .clone()
        .or_else(|| std::env::var("RSTEST_CACHE_REMOTE").ok())
        .filter(|s| !s.is_empty());
    preflight_cache(cli, &cache_remote, sink)?;
    reject_looponfail(&args)?;

    // Monorepo: cwd has no pytest config of its own but subdirectories do —
    // dispatch to the per-project driver and return its exit code.
    if let ControlFlow::Break(code) =
        maybe_dispatch_monorepo(unmerged, &args, settings, &run_uid, sink)?
    {
        return Ok(code);
    }
    // `--python 3.10,3.12,3.13t`: one child run per interpreter. A replay pins
    // one recorded schedule, so it keeps the single-interpreter refusal.
    if let Some(entries) = cli.python.as_deref().and_then(discover::split_matrix) {
        if pinned.is_none() {
            return matrix::execute_matrix(unmerged, &args, &entries, &run_uid, sink);
        }
    }
    // A replay re-runs a recorded schedule; it never had a deadline.
    if pinned.is_none() {
        arm_deadline(cli)?;
    }
    // --cache-pull: warm the local cache from the remote BEFORE anything reads
    // it (scheduling, selection, the regression baseline). Placed after the
    // monorepo guard so a monorepo run is rejected rather than pulling into the
    // wrong (root) cache and printing a misleading success line first.
    pull_shared_cache(cli, &cache_remote, sink)?;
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
                cli.auto_quarantine.unwrap_or(crate::cli::AUTO_QUARANTINE)
            },
            cli.auto_quarantine_max
                .unwrap_or(crate::cli::AUTO_QUARANTINE_MAX),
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
    cfg.worker_env.quarantine =
        quarantine
            .as_ref()
            .filter(|q| !q.all.is_empty())
            .map(|q| worker::WorkerQuarantine {
                file: q.file.patterns().join("\n"),
                auto: q
                    .auto
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join("\n"),
                max_pct: q.max_pct,
            });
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
    let mut outcome = dispatch_run(&cfg, &args, &inc.skip_ids, selection, pinned, sink)?;
    // `--fork-pool=app`: every worker forked from the warm template died
    // before any test reported (agent-platform-backend on macOS: a library's
    // background thread hit the Objective-C fork-safety abort). Nothing ran,
    // so run it again with plain workers instead of failing it; `finish`
    // below still resets the template. Once a test has reported, rerunning
    // would repeat its side effects, so that run fails as before.
    if warm_run.as_ref().is_some_and(|w| w.env.manifest.is_some())
        && outcome.warm_record.imported.is_empty()
        && outcome.run.tests().is_empty()
    {
        sink.warn(
            "rstest: note: --fork-pool=app: every worker failed before any test ran with \
             the warm template; running again without it",
        );
        outcome.reap_workers();
        cfg.worker_env.warm = None;
        outcome = dispatch_run(&cfg, &args, &inc.skip_ids, selection, pinned, sink)?;
    }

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
    let exitstatus = gates::run_post_gates(ctx, &mut outcome, history, sink);
    // Never return before the workers do: a caller (or the next --watch run)
    // may read what they write on exit.
    outcome.reap_workers();
    let machine_stdout = matches!(mode, progress::Mode::Json | progress::Mode::Tap);
    let spool = cfg.worker_env.report_spool.as_deref();
    match controller {
        Some(c) => c.finish(
            spool,
            exitstatus.is_ok(),
            &outcome.run,
            machine_stdout,
            sink,
        ),
        None => {
            if let (Ok(_), Some(spool)) = (&exitstatus, spool) {
                plugin_reports::replay(&python, spool, &outcome.run, &args, machine_stdout, sink);
            }
        }
    }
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

/// Dispatch a subcommand (`rstest verify-vendor` / `try` / `migrate-check` /
/// `cache-compact` / `shard-verify` / `explain` / `flaky` / `install-skills` /
/// `replay`).
/// Returns `Some(exit)` when a subcommand ran, `None` for a normal run (the
/// caller falls through to watch/`execute`). The interpreter-free ones
/// (`cache-compact`, `shard-verify`, `explain`, `flaky`, `install-skills`) return before
/// Python is resolved; `replay` runs the full pipeline (resolving its own
/// interpreter through `execute`) with the recorded schedule pinned; the rest
/// resolve Python here.
pub fn dispatch_command(cli: &Cli, args: &[String]) -> Result<Option<i32>> {
    use crate::cli::Command;
    let Some(command) = &cli.command else {
        return Ok(None);
    };
    let mut sink = Sink::stdio(color::Palette::detect(args));
    // cache-compact, shard-verify and explain are interpreter-free (they only touch
    // cache/report files); the rest resolve Python first, lazily, so the
    // interpreter-free modes never probe one.
    let scope = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let python = || discover::resolve(&scope, cli.python.as_deref());
    // An empty entry (`--migrate-allow "$UNSET"`) is a substring of every id:
    // it would allow every finding, so it allows none.
    let migrate_allow: Vec<String> = cli
        .migrate_allow
        .iter()
        .filter(|p| !p.is_empty())
        .cloned()
        .collect();
    let result = match command {
        Command::CacheCompact { keep_last, max_age } => {
            run_cache_compact(cli, &mut sink, *keep_last, max_age.as_deref())
        }
        Command::ShardVerify { reports } => {
            crate::shardverify::run_shard_verify(&mut sink, reports)
        }
        Command::Explain { nodeid, json } => crate::explain::run_explain(&mut sink, nodeid, *json),
        Command::Flaky { top, json } => crate::flaky::run_flaky(&mut sink, *top, *json),
        Command::Report {
            timeline: true,
            run_id,
            journal,
            json,
            ..
        } => crate::timeline::run_timeline(&mut sink, run_id.as_deref(), journal.as_deref(), *json),
        Command::Report {
            cost: true, json, ..
        } => crate::cost::run_cost(&mut sink, *json),
        Command::Report {
            fleet: Some(fleet),
            sort,
            json,
            out,
            ..
        } => crate::fleet::run_fleet(
            &mut sink,
            fleet,
            sort.as_deref() == Some("regress"),
            *json,
            out.as_deref(),
        ),
        Command::Report { out, .. } => crate::dashboard::run_report(&mut sink, out.as_deref()),
        // Needs the interpreter's path (its venv's packages), not a session.
        Command::SinceGreen { json } => python()
            .and_then(|py| crate::incremental::since_green::run_since_green(&mut sink, &py, *json)),
        Command::InstallSkills {
            user,
            agents,
            dir,
            force,
        } => crate::skills::target_dir(dir.as_deref(), *user, *agents)
            .and_then(|target| crate::skills::run_install(&mut sink, &target, *force)),
        // Agent-facing stdio server; every tool call is a child rstest.
        Command::Mcp => crate::mcp::run_mcp(),
        // Verify the vendored pytest tree against the packaged manifest.
        Command::VerifyVendor => python().and_then(|py| crate::vendor::run_verify(&py)),
        // Zero-config "should I switch?" proof: pytest baseline vs rstest -n auto.
        Command::Try => python().and_then(|py| migrate::run_try(&py, args, &mut sink)),
        // Adoption benchmark: try plus the xdist and cold/warm legs.
        Command::Evaluate => python().and_then(|py| migrate::run_evaluate(&py, args, &mut sink)),
        // A plugin's own suite as a top-100 compatibility row.
        Command::PluginCheck => python().and_then(|py| {
            migrate::run_plugin_check(&py, args, cli.plugin_check_json.as_deref(), &mut sink)
        }),
        // Parallel-readiness preflight: its own collect-twice path, not a run.
        Command::MigrateCheck { fix: true } => Err(anyhow::anyhow!(
            "migrate-check has no --fix: its findings are code changes. The config fixes \
             come from `rstest xdist-removal-check --fix`"
        )),
        Command::MigrateCheck { fix: false } => python().and_then(|py| {
            migrate::run_migrate_check(
                &py,
                args,
                cli.migrate_check_json.as_deref(),
                &migrate_allow,
                &mut sink,
            )
        }),
        // Uninstall-pytest-xdist readiness: static scan, optional trial run.
        Command::XdistRemovalCheck { fix } => python().and_then(|py| {
            migrate::run_xdist_removal_check(
                &py,
                args,
                cli.xdist_removal_json.as_deref(),
                &migrate_allow,
                cli.xdist_trial,
                *fix,
                &mut sink,
            )
        }),
        // Auto parallel-safety audit: repeat -n auto, diff vs -n 0, serial fix-list.
        Command::Audit => python().and_then(|py| {
            triage::run_audit(
                &py,
                args,
                cli.audit_repeat.unwrap_or(1),
                cli.audit_json.as_deref(),
                &mut sink,
            )
        }),
        // Order-dependency bisect: delta-debug the predecessor set at -n 0.
        Command::Bisect {
            nodeid,
            pytest_args,
        } => python().and_then(|py| {
            triage::run_bisect(
                &py,
                cli.python.as_deref(),
                nodeid,
                pytest_args,
                cli.bisect_json.as_deref(),
                &mut sink,
            )
        }),
        // `replay` runs the suite (it resolves its own interpreter through the
        // run pipeline) and returns the run's exit code.
        Command::Replay {
            run_id,
            journal,
            ci,
            leg,
        } => crate::replay::run_replay(
            cli,
            run_id.as_deref(),
            journal.as_deref(),
            ci.as_deref().map(|r| (r, leg.as_deref())),
            &mut sink,
        ),
    };
    // Verdict subcommands spend exit 1 on "found something", so an error
    // inside them (no interpreter, a failed spawn) must not read as a finding:
    // report it the way `main` would and exit 2, their "couldn't run" code.
    let verdict = matches!(
        command,
        Command::Try
            | Command::Evaluate
            | Command::PluginCheck
            | Command::MigrateCheck { .. }
            | Command::XdistRemovalCheck { .. }
            | Command::Audit
            | Command::Bisect { .. }
    );
    let code = match result {
        Err(e) if verdict => {
            eprintln!("Error: {e:?}");
            record_verdict_error(cli, command, &e);
            2
        }
        other => other?,
    };
    Ok(Some(code))
}

/// A verdict subcommand failed before (or outside) its own JSON bookkeeping,
/// e.g. no usable interpreter: leave its `--*-json` document saying so, never a
/// stale result from an earlier run that a CI gate would read as current.
fn record_verdict_error(cli: &Cli, command: &crate::cli::Command, e: &anyhow::Error) {
    use crate::cli::Command;
    match command {
        Command::Bisect { nodeid, .. } => {
            let _ = triage::write_bisect_error_json(
                cli.bisect_json.as_deref(),
                nodeid,
                &format!("{e:#}"),
            );
        }
        Command::Audit => {
            if let Some(path) = cli.audit_json.as_deref() {
                let doc =
                    serde_json::to_string_pretty(&triage::audit_not_run_doc()).unwrap_or_default();
                let _ = crate::reporting::write_output(path, doc);
            }
        }
        // A stale verdict would read as current to a CI gate.
        Command::PluginCheck => {
            if let Some(path) = cli.plugin_check_json.as_deref() {
                let _ = std::fs::remove_file(path);
            }
        }
        Command::MigrateCheck { .. } => {
            if let Some(path) = cli.migrate_check_json.as_deref() {
                let _ = std::fs::remove_file(path);
            }
        }
        // A stale `"ready": true` would let a CI gate uninstall pytest-xdist
        // on the strength of a run that never happened.
        Command::XdistRemovalCheck { .. } => {
            if let Some(path) = cli.xdist_removal_json.as_deref() {
                let _ = std::fs::remove_file(path);
            }
        }
        _ => {}
    }
}

/// Monorepo dispatch: when the cwd has no pytest config of its own but
/// subdirectories do, each subproject runs as its own session group (cwd
/// switched, so rootdir/ini/conftest match pytest-in-that-dir). Explicit paths
/// stay single. Returns `Break(code)` when the per-project driver ran, else
/// `Continue(())` to fall through to the single-project run.
fn maybe_dispatch_monorepo(
    cli: &Cli,
    args: &[String],
    settings: &config::RstestSettings,
    run_uid: &str,
    sink: &mut Sink,
) -> Result<ControlFlow<i32>> {
    if std::env::var_os("RSTEST_MONO_PROJECT").is_some() {
        return Ok(ControlFlow::Continue(()));
    }
    let cwd = std::env::current_dir()?;
    if names_a_selection(args) || config::has_pytest_config(&cwd, sink.err()) {
        return Ok(ControlFlow::Continue(()));
    }
    let projects = mono::discover_projects(&cwd, settings.projects.as_deref());
    let threshold = if settings.projects.is_some() { 1 } else { 2 };
    if projects.len() < threshold {
        return Ok(ControlFlow::Continue(()));
    }
    // Each project keeps its OWN cache dir (cache::mono_override), and the per-run
    // push/pull wiring lives in the single-project path that execute_monorepo
    // bypasses — so a cache flag here would silently no-op (push) or warm the
    // wrong root cache (pull). Fail loud; run rstest per project for shared caching.
    if cli.cache_pull || cli.cache_push {
        anyhow::bail!(
            "--cache-pull/--cache-push are not supported in monorepo mode \
             (each project has its own .rstest_cache); run rstest per project"
        );
    }
    // The root never reaches resolve_run_config, so validate --order here: a
    // bad value errors once, not once per child. Children get it forwarded.
    if let Some(o) = &cli.order {
        o.parse::<pool::Order>().map_err(|e| anyhow::anyhow!(e))?;
    }
    if let Some(ratio) = cli.durations_regress {
        gates::validate_regress_ratio(ratio)?;
    }
    if cli
        .python
        .as_deref()
        .and_then(discover::split_matrix)
        .is_some()
    {
        anyhow::bail!(
            "a --python list at a monorepo root is not supported yet; run it inside \
             one project"
        );
    }
    mono::run::execute_monorepo(cli, args, &cwd, projects, run_uid, sink).map(ControlFlow::Break)
}

/// Do the session args name tests explicitly? An existing path does, and so
/// does a pytest `@argsfile` (its lines are the selection, e.g. `bisect`'s
/// child runs): either keeps the run single-project instead of fanning out
/// over every subproject and ignoring what was asked for.
fn names_a_selection(args: &[String]) -> bool {
    !crate::cli::path_args(args).is_empty()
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
/// Whether an `-n 0/1` run goes through a one-worker pool instead of the
/// in-process session. Passthrough can't be pooled, so it never does.
fn one_worker_pool(reruns: u32, watch_incremental: bool, n: usize, passthrough: bool) -> bool {
    (reruns > 0 || watch_incremental) && n <= 1 && !passthrough
}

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

/// Pre-run mode warnings: `--reruns` inert under passthrough, and the byte-exact
/// -> one-worker-rerun-pool switch (announced so log scrapers see it).
fn warn_run_modes(
    reruns: u32,
    passthrough: bool,
    single_worker_reruns: bool,
    numprocesses: &str,
    sink: &mut Sink,
) {
    if reruns > 0 && passthrough {
        sink.warn(
            "rstest: --reruns is ignored under -s/--pdb/--co \
             (interactive single session); drop those flags to enable reruns",
        );
    }
    // The pool also serves `--watch --incremental`, which has no reruns to
    // announce (and would repeat the note on every cycle).
    if single_worker_reruns && reruns > 0 {
        sink.warn(&format!(
            "rstest: --reruns at -n {numprocesses} runs a one-worker rerun pool \
             (not byte-exact); use -n 0/1 without --reruns for the byte-exact session"
        ));
    }
}

/// `-n N` (N > 1, set on the command line or in `[tool.rstest]`) is ignored when
/// a passthrough flag (`-s`, `--capture=…`, `--pdb`, `--trace`, stepwise,
/// `--debug`) routes the run to one process with pytest's own terminal. Warn,
/// naming the flag. Quiet for the default `-n auto` (plain `rstest -s` is an
/// ordinary request for pytest's `-s`) and for `--co`, which runs no tests.
fn passthrough_n_warning(
    n_explicit: bool,
    n: usize,
    trigger: Option<&str>,
    collect_only: bool,
) -> Option<String> {
    let trigger = trigger?;
    if !n_explicit || n <= 1 || collect_only {
        return None;
    }
    Some(format!(
        "rstest: {trigger} runs the session in a single process with pytest's own \
         output, so -n {n} is ignored (no parallel workers); drop {trigger} to \
         run in parallel"
    ))
}

/// The outbound-network recorder for this run's workers: on under doctor
/// instrumentation, else off. It never blocks (pytest-socket does that).
fn network_guard(allow: &[String], record: bool) -> Option<worker::NetworkGuard> {
    record.then(|| worker::NetworkGuard {
        allow: allow.to_vec(),
    })
}

/// A pointer at the interpreter when a run failed on missing imports and
/// discovery passed over the project's `.venv` (pre-commit's `language:
/// python` hooks set `VIRTUAL_ENV` to the hook env, which has rstest and pytest
/// but none of the project's deps). Shown only when both hold, never as a
/// blanket "VIRTUAL_ENV differs from .venv" notice: under tox/nox that
/// difference is the normal, intended setup, and a warning on every green run
/// there would be noise. An import error is the symptom of the wrong env, so
/// that is when naming the two envs pays off.
fn interpreter_hint(
    run: &report::Run,
    python: &std::path::Path,
    scope: &std::path::Path,
) -> Option<String> {
    let import_failure = |text: &str| {
        text.contains("ModuleNotFoundError") || text.contains("ImportError while importing")
    };
    let failed_on_import = run.collect_errors().iter().any(|(_, t)| import_failure(t))
        || run
            .history_failed_nodeids()
            .filter_map(|id| run.failure_text(id))
            .any(import_failure);
    if !failed_on_import {
        return None;
    }
    let (venv, from_virtual_env) = discover::skipped_project_venv(scope, python)?;
    let source = if from_virtual_env {
        " (from $VIRTUAL_ENV)"
    } else {
        ""
    };
    Some(format!(
        "rstest: hint: imports failed under {}{source}, not the project's virtualenv {}. \
         If the project's dependencies are installed there, pass --python {} \
         (or unset VIRTUAL_ENV).",
        python.display(),
        venv.display(),
        venv.display()
    ))
}

/// Warn (once, to `w`) when `--timeout` is asked for on Windows: interrupting a
/// blocked test in-process needs SIGALRM firing inside the stuck syscall, which
/// Windows lacks, so the per-test deadline can't be enforced. Silent when the
/// user already set `--worker-timeout` (they have an explicit hang backstop) or
/// off Windows. Takes `is_windows` as a param (not `cfg!`) so both branches are
/// exercised under coverage on any host.
fn warn_windows_timeout(
    w: &mut dyn std::io::Write,
    is_windows: bool,
    timeout: Option<f64>,
    worker_timeout: Option<u64>,
) {
    if is_windows && timeout.is_some() && worker_timeout.is_none() {
        let _ = writeln!(
            w,
            "rstest: warning: --timeout can't interrupt a blocked test in-process on Windows \
             (no SIGALRM). Only the coarser per-test hang watchdog applies (3x the test's timeout \
             + 10s), and it kills the whole worker, not just the stuck test; set --worker-timeout \
             SECS for a fixed, tighter cap."
        );
    }
}

/// True when `flag` appears in `args` as a bare token (`--report-log out.x`) or
/// its `=`-joined form (`--report-log=out.x`).
fn session_flag_present(args: &[String], flag: &str) -> bool {
    let eq = format!("{flag}=");
    args.iter().any(|a| a == flag || a.starts_with(&eq))
}

/// Warn when a pool run (`n >= 2`) passes a plugin flag the pool can't fully
/// honor. Pure (returns the lines) so it is unit-tested without a Sink. Report
/// plugins that write from the xdist controller (pytest-html, --json-report,
/// --ctrf, ...) need no warning: the run replays its reports into them
/// (`plugin_reports`).
fn pool_plugin_warnings(n: usize, args: &[String]) -> Vec<String> {
    if n < 2 {
        return Vec::new();
    }
    let mut out = Vec::new();
    // No --benchmark-compare-fail warning: its PerformanceRegression escapes
    // the worker's pytest.main and `_contained` reports it as a session error,
    // which fails the run (e2e: gate_pytest_benchmark_pool).
    // pytest-sugar paints from the process that owns the terminal; pool
    // workers write to /dev/null, so --force-sugar does nothing there.
    if session_flag_present(args, "--force-sugar") {
        out.push(
            "rstest: warning: --force-sugar (pytest-sugar) paints only at -n 0; \
             rstest's --output bar is the parallel equivalent"
                .to_string(),
        );
    }
    out
}

/// pytest-xdist's `--looponfail` / `-f` (alone or clustered, e.g. `-fv`)
/// would reach every worker session, where xdist's loop-on-fail mode takes
/// the session over and the run hangs. Refuse it up front and point at
/// `--watch`. (The same flag from ini `addopts` is switched off in the worker.)
fn reject_looponfail(args: &[String]) -> Result<()> {
    let flagged = args
        .iter()
        .zip(crate::cli::positional_mask(args))
        .find(|(a, positional)| {
            !positional && (a.as_str() == "--looponfail" || crate::cli::has_short(a, 'f'))
        });
    if let Some((a, _)) = flagged {
        anyhow::bail!(
            "{a} is pytest-xdist's loop-on-fail mode, which rstest does not run \
             (it would take over every worker session and hang); use --watch, \
             which reruns on change with import-graph selection"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests;
