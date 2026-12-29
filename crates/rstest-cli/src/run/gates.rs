//! Post-run gates for a single-project run ([`run_post_gates`]): coverage,
//! doctor, leaks, duration regressions and `--stress-new`, each a flag in
//! [`GateVerdicts`], plus the junit/html reports. Coverage plumbing is in
//! [`super::coverage`], what the run saves in [`super::record`].

use std::io::Write;
use std::time::Instant;

use anyhow::Result;

use super::coverage::{
    apply_diff_cov_gate, build_diff_lines, copy_diff_cov_json, cov_failed, covtool_command,
};
use super::record::{record_run, write_merged_lastfailed};
use super::summary::merge_fixtures;
use super::{stress, GateCtx, PostRun, RunConfig, RunPath};
use crate::reporting::absorbed::{self, AbsorbedWait};
use crate::reporting::sink::Sink;
use crate::reporting::{history, html, junit, progress, report};
use crate::scheduling::{durations, pool, regress};
use crate::{cache, doctor, remote, select};

/// Assemble the report-json run metadata; `duration_seconds`/`argv` are the same
/// for every run path, only exit status / start epoch / worker count vary.
pub(crate) fn build_run_meta(
    start: Instant,
    exitstatus: i32,
    started_at_epoch: u64,
    workers: usize,
) -> report::RunMeta {
    report::RunMeta {
        exitstatus,
        duration_seconds: start.elapsed().as_secs_f64(),
        started_at_epoch,
        workers,
        argv: std::env::args().collect(),
        warm: None,
        shard: None,
    }
}

/// Write the optional junit/html run reports. Extracted from `execute` so the
/// report side-effects are covered by in-process unit tests (rust-unit), not
/// only incidentally by the e2e gate.
fn write_run_reports(
    junitxml: Option<&std::path::Path>,
    html: Option<&std::path::Path>,
    run: &report::Run,
    suite_seconds: f64,
    meta: &report::RunMeta,
    history: &mut history::RunHistory,
) -> Result<()> {
    if let Some(path) = junitxml {
        junit::write(path, run, suite_seconds)?;
    }
    if let Some(path) = html {
        html::write(path, run, meta, history.get())?;
    }
    Ok(())
}

/// Warn (to `w`) that `--doctor-fail-on` can't evaluate under passthrough IO
/// (-s/--pdb/--co): those run a single interactive session with no doctor
/// instrumentation, so the gate would silently pass. Fires only when a gate is
/// set AND the run is passthrough.
fn warn_doctor_gate_passthrough(w: &mut dyn Write, gate_empty: bool, passthrough: bool) {
    if !gate_empty && passthrough {
        let _ = writeln!(
            w,
            "rstest: --doctor-fail-on is ignored under -s/--pdb/--co \
             (no doctor instrumentation in an interactive single session)"
        );
    }
}

/// `--cov` only in `addopts` / `PYTEST_ADDOPTS`: pytest-cov measures in every
/// pool worker but rstest decides from its own command line whether to
/// combine and report, so nothing is combined, no `coverage.xml` is written,
/// and the run still exits 0. Silent until this warning (see coverage.md).
fn warn_cov_only_in_addopts(w: &mut dyn Write, cli_cov: bool, effective_cov: bool, pooled: bool) {
    if pooled && effective_cov && !cli_cov {
        let _ = writeln!(
            w,
            "rstest: --cov is set only in addopts/PYTEST_ADDOPTS: coverage is measured \
             per worker but not combined or reported (no coverage.xml); pass --cov \
             on the rstest command line"
        );
    }
}

/// The `--durations-regress` ratio must be strictly > 1.0: a test is a
/// regression only when it is *slower* than baseline by that factor.
pub(super) fn validate_regress_ratio(ratio: f64) -> Result<()> {
    if ratio <= 1.0 {
        anyhow::bail!("--durations-regress ratio must be > 1.0, got {ratio}");
    }
    Ok(())
}

/// One flag per post-run gate that can fail an otherwise-green run. The gates
/// set them as they are evaluated; [`Self::exit_code`] folds them into the run's
/// exit status in one place, before anything records the run as green.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct GateVerdicts {
    /// covtool exited non-zero (a missed `--cov-fail-under`).
    coverage: bool,
    /// `--cov-diff-fail-under`: diff coverage below the threshold.
    diff_coverage: bool,
    /// `--doctor-fail-on`: a doctor threshold breached.
    doctor: bool,
    /// `--fail-on-leak`: an unexpected leak, or a stale xleak marker under
    /// `xleak-strict`.
    leaks: bool,
    /// `--durations-regress`: at least one test regressed vs the baseline.
    durations_regress: bool,
    /// `--stress-new`: a new or edited test failed in a stress round.
    stress: bool,
}

impl GateVerdicts {
    /// Any breach turns a green run (0) red (1). A non-zero status (failed
    /// tests, interrupted, usage error, nothing collected) is never changed:
    /// a gate only raises a green run, never lowers or rewrites a red one.
    fn exit_code(self, base: i32) -> i32 {
        let Self {
            coverage,
            diff_coverage,
            doctor,
            leaks,
            durations_regress,
            stress,
        } = self;
        let breached = coverage || diff_coverage || doctor || leaks || durations_regress || stress;
        if base == 0 && breached {
            1
        } else {
            base
        }
    }
}

/// Post-run gates and side-effects, in three phases whose order is part of
/// the observable output:
///
/// 1. evaluate: coverage combine/report and `--cov-diff-fail-under`, the
///    doctor report and `--doctor-fail-on`, `--fail-on-leak`
///    ([`evaluate_gates`]);
/// 2. write artifacts: leak marks, junit/html, merged lastfailed
///    ([`write_artifacts`]), then the `--durations-regress` and `--stress-new`
///    gates;
/// 3. record: durations/flakes/history, `--cache-push`, report-json,
///    `--since-green`, coverage carry-forward, the green env ([`record_run`]).
///
/// The split is not clean in two places, kept as they always were: the doctor
/// writes its `--doctor-json`/`--doctor-md` while being evaluated, and the
/// durations gate runs after junit/html (it marks regressed tests on the run,
/// which those reports never carried; report-json, written later, does).
/// Returns the pool's exit status folded with the verdicts
/// ([`GateVerdicts::exit_code`]).
pub(super) fn run_post_gates(
    ctx: GateCtx,
    outcome: &mut pool::PoolOutcome,
    mut history: history::RunHistory,
    sink: &mut Sink,
) -> Result<i32> {
    let GateCtx { cfg, post, args } = ctx;
    let RunConfig {
        ref doctor_gate,
        ref scope,
        ..
    } = *cfg;
    let passthrough = cfg.path.is_passthrough();
    let PostRun {
        start,
        incremental_active,
        ..
    } = *post;
    // A passthrough-IO run (-s/--pdb/--co) skips doctor instrumentation, so the
    // gate can't evaluate; say so instead of a silent false green.
    warn_doctor_gate_passthrough(sink.err(), doctor_gate.is_empty(), passthrough);
    // The doctor and the run reports come after covtool (the doctor needs this
    // run's coverage index), so pin the suite's wall time here: covtool's own
    // time is not test time.
    let suite_wall = start.elapsed().as_secs_f64();
    // Before publishing, drop any coverage index left by --cache-pull: only an
    // index covtool writes for THIS run may be pushed. Unconditional on push (not
    // gated by --cov) so a run that produces no fresh index — no --cov at all, no
    // --cov-context, or an empty shard — pushes an empty slice rather than
    // re-publishing the pulled merged index as its own. Selection already
    // consumed the pulled index earlier, so removing it now is safe.
    if cfg.cache_push {
        let _ = std::fs::remove_file(cache::file(select::COVERAGE_INDEX_FILE));
    }
    // Coverage: workers save suffixed data files (pytest-cov worker mode);
    // the orchestrator plays the xdist-master role, so combine and report.
    // Runs BEFORE the cache-push below so this run's coverage-index slice is
    // materialized (covtool overwrites the local index) in time to be published.
    let has_cov = crate::session_args::coverage_requested(args);
    if !passthrough {
        warn_cov_only_in_addopts(
            sink.err(),
            has_cov,
            crate::session_args::coverage_requested(
                &crate::incremental::cov_scope::effective_pytest_args(scope, args),
            ),
            cfg.path.is_pool(),
        );
    }
    let want_diff = cfg.cov_diff_fail_under.is_some() || cfg.cov_diff_json.is_some();
    if want_diff && !has_cov && !passthrough {
        sink.warn("rstest: diff coverage needs --cov (no coverage data to score); ignoring");
    }
    // covtool rewrites the index from only the tests that ran, so a subset run
    // would erase the rest of the suite's coverage and --changed would skip
    // them. --incremental snapshots the index before the run; snapshot it here
    // otherwise, to fold the unrun tests back in below.
    let own_prev_index =
        (!passthrough && has_cov && !incremental_active).then(remote::load_local_cov_index);
    let (mut verdicts, fresh_index) = evaluate_gates(
        ctx,
        outcome,
        has_cov,
        want_diff,
        suite_wall,
        &mut history,
        sink,
    )?;
    write_artifacts(ctx, outcome, suite_wall, &mut history)?;
    let duration_regressions = match cfg.durations_regress {
        // Validated before the run (run::resolve_run_config).
        Some(ratio) => gate_durations_regress(ratio, &mut outcome.run, &mut history, sink),
        None => 0,
    };
    verdicts.durations_regress = duration_regressions > 0;
    if duration_regressions > 0 {
        sink.warn(&format!(
            "rstest: {duration_regressions} duration regression{} vs baseline (--durations-regress)",
            if duration_regressions > 1 { "s" } else { "" }
        ));
    }
    if verdicts.doctor {
        sink.warn("rstest: --doctor-fail-on: threshold breach (see doctor gate failures above)");
    }
    // The stress rounds are not part of this run: move its start past them, so
    // the walls recorded below don't grow by their time.
    let stress_start = Instant::now();
    match stress::gate_stress(ctx, outcome, sink)? {
        stress::Verdict::Passed => {}
        stress::Verdict::Failed => verdicts.stress = true,
        // Ctrl+C: the run was cut short, whatever its own tests did.
        stress::Verdict::Interrupted => outcome.exitstatus = 2,
    }
    let post = PostRun {
        start: start + stress_start.elapsed(),
        ..*post
    };
    let ctx = GateCtx { post: &post, ..ctx };
    // Every exit-code gate is settled here, before the green records below.
    let exitstatus = verdicts.exit_code(outcome.exitstatus);
    record_run(
        ctx,
        outcome,
        exitstatus,
        history,
        own_prev_index.as_ref(),
        fresh_index,
        sink,
    )?;
    Ok(exitstatus)
}

/// Phase 1 of [`run_post_gates`]: coverage (+ diff coverage), the doctor and
/// the leak gate, in that order. Returns their verdicts (the durations gate
/// is settled later) and whether covtool wrote a fresh coverage index.
fn evaluate_gates(
    ctx: GateCtx,
    outcome: &mut pool::PoolOutcome,
    has_cov: bool,
    want_diff: bool,
    suite_wall: f64,
    history: &mut history::RunHistory,
    sink: &mut Sink,
) -> Result<(GateVerdicts, bool)> {
    let GateCtx { cfg, post, .. } = ctx;
    let passthrough = cfg.path.is_passthrough();
    let want_doctor = cfg.doctor && !passthrough;
    let mut verdicts = GateVerdicts::default();
    let mut fresh_index = false;
    if !passthrough && has_cov {
        fresh_index = gate_coverage(ctx, outcome, want_diff, &mut verdicts, sink);
    }
    let culprits = absorbed_waits(&mut outcome.run, history, post.run_uid, want_doctor);
    verdicts.doctor = want_doctor
        && gate_doctor(
            cfg,
            outcome,
            suite_wall,
            fresh_index,
            history,
            &culprits,
            sink,
        )?;
    verdicts.leaks = gate_leaks(cfg, outcome, sink);
    Ok((verdicts, fresh_index))
}

/// Phase 2 of [`run_post_gates`]: per-test leak marks and cached line numbers
/// onto the run, then the junit/html reports and the merged lastfailed cache.
fn write_artifacts(
    ctx: GateCtx,
    outcome: &mut pool::PoolOutcome,
    suite_wall: f64,
    history: &mut history::RunHistory,
) -> Result<()> {
    let GateCtx { cfg, post, .. } = ctx;
    let PostRun {
        start,
        started_epoch,
        incremental_active,
        baseline,
        ..
    } = *post;
    // Per-test leaks onto the report entries (report-json, HTML). Empty
    // unless leak-check instrumentation ran (`--fail-on-leak` / `--doctor`).
    let mut leaks = doctor::detect_leaks(&outcome.run);
    doctor::apply_xleak_patterns(&mut leaks, &cfg.xleak);
    outcome.run.mark_leaks(&leaks);
    // Restore cached (--incremental, not-run) entries' def line from the
    // baseline before any artifact is written: report-json and the HTML report
    // read it, and coverage_skip::record below carries it to the next run.
    if incremental_active {
        outcome.run.backfill_cached_linenos(&baseline.test_lines);
    }
    // Both reports get the pre-covtool wall, as they did when they ran first.
    let report_meta = report::RunMeta {
        duration_seconds: suite_wall,
        ..build_run_meta(start, outcome.exitstatus, started_epoch, cfg.n)
    };
    write_run_reports(
        cfg.junitxml.as_deref(),
        cfg.html.as_deref(),
        &outcome.run,
        suite_wall,
        &report_meta,
        history,
    )?;
    if let Some(cache_dir) = &outcome.cache_dir {
        write_merged_lastfailed(cache_dir, &outcome.run);
    }
    Ok(())
}

/// Combine and report coverage through covtool, score `--cov-diff-fail-under`
/// (both verdicts into `verdicts`), and return whether covtool wrote a fresh
/// coverage index for this run.
fn gate_coverage(
    ctx: GateCtx,
    outcome: &mut pool::PoolOutcome,
    want_diff: bool,
    verdicts: &mut GateVerdicts,
    sink: &mut Sink,
) -> bool {
    let GateCtx { cfg, post, args } = ctx;
    let RunConfig {
        path,
        mode,
        ref python,
        ..
    } = *cfg;
    let changed_base = post.changed_base;
    // Whether covtool rewrote the coverage index during this run (it does only
    // under per-test contexts): the doctor's coverage-waste input.
    let index_mtime = || {
        std::fs::metadata(cache::file(select::COVERAGE_INDEX_FILE))
            .and_then(|m| m.modified())
            .ok()
    };
    // pytest-cov's workers write their coverage data files on exit.
    outcome.reap_workers();
    let before = index_mtime();
    // JSON and TAP keep stdout a pure machine stream, so covtool's table
    // and notices go to stderr there instead.
    let machine_out = matches!(mode, progress::Mode::Json | progress::Mode::Tap);
    if !machine_out {
        sink.out_line("");
    }
    // Diff-coverage gate: hand covtool the diff's added lines + a result
    // path when --cov-diff-fail-under is set; covtool scores them and we
    // gate on the percentage below.
    let diff_paths = if want_diff {
        build_diff_lines(sink.err(), select::changed_new_lines(changed_base))
    } else {
        None
    };
    // With the ini addopts and PYTEST_ADDOPTS: pytest-cov honors a
    // --cov-fail-under / --cov-report there, so the merged report must too.
    let mut cmd = covtool_command(
        python,
        &crate::incremental::cov_scope::effective_pytest_args(&cfg.scope, args),
    );
    // The in-process session (-n 0/1, pytest's own terminal) ran pytest-cov
    // in its normal mode, which already combined, reported and gated
    // --cov-fail-under; covtool then only builds the index and scores the
    // diff instead of printing the table and FAIL line a second time.
    if path == RunPath::SingleWorker && mode == progress::Mode::Pytest {
        cmd.arg("--rstest-cov-reported");
    }
    // `--fork-pool=app`: the lines the warm template ran importing the app,
    // which no forked worker runs again. Absent when the template ran cold.
    if let Some(data) = cfg
        .worker_env
        .warm
        .as_ref()
        .and_then(|w| w.coverage.as_ref())
        .map(|c| &c.data)
        .filter(|d| d.exists())
    {
        cmd.arg("--rstest-cov-template").arg(data);
    }
    if let Some((lp, op)) = &diff_paths {
        cmd.arg("--rstest-diff-lines")
            .arg(lp)
            .arg("--rstest-diff-out")
            .arg(op);
    }
    let cov_status = if machine_out {
        cmd.stderr(std::process::Stdio::inherit())
            .output()
            .map(|o| {
                let _ = sink.err().write_all(&o.stdout);
                o.status.success()
            })
    } else {
        cmd.status().map(|s| s.success())
    }
    .map_err(|e| e.to_string());
    // Freshness is "covtool replaced the file", not "covtool exited 0": a
    // missed --cov-fail-under exits 1 but still writes this run's index.
    let after = index_mtime();
    let fresh_index = after.is_some() && after != before;
    verdicts.coverage = cov_failed(sink.err(), cov_status);

    if let Some((lp, op)) = diff_paths {
        if let Some(threshold) = cfg.cov_diff_fail_under {
            verdicts.diff_coverage = apply_diff_cov_gate(sink.err(), &op, threshold);
        }
        if let Some(dst) = &cfg.cov_diff_json {
            copy_diff_cov_json(sink.err(), &op, dst);
        }
        let _ = std::fs::remove_file(&lp);
        let _ = std::fs::remove_file(&op);
    }
    fresh_index
}

/// Absorbed-wait culprits from the run history and the replay journals, and
/// the tests in this run that carried one's wait, marked on the run so the
/// duration cache learns their fast time and `--durations-regress` skips them.
/// Read only when the doctor reports them or this run wrote a journal.
fn absorbed_waits(
    run: &mut report::Run,
    history: &mut history::RunHistory,
    run_uid: &str,
    want_doctor: bool,
) -> Vec<AbsorbedWait> {
    let orders = crate::replay::recent_orders();
    let this_run = orders.get(run_uid);
    if this_run.is_none() && !want_doctor {
        return Vec::new();
    }
    // This run's declared fixtures over the cached ones (recorded later).
    let mut uses = crate::reporting::fixture_uses::load();
    uses.extend(run.fixture_uses.iter().map(|(k, v)| (k.clone(), v.clone())));
    let sharing = absorbed::Sharing::new(uses, history.get());
    let culprits = absorbed::absorbed_waits(history.get(), &orders, &sharing);
    if let Some(order) = this_run {
        let calls: std::collections::HashMap<&str, f64> =
            run.durations().map(|(id, d)| (id.as_str(), d)).collect();
        absorbed::record_culprits(history.get(), &culprits, order, &calls, &sharing);
        let carried = absorbed::absorbed_in_run(history.get(), &culprits, order, &calls, &sharing);
        for (test, culprit, fast) in carried {
            run.mark_absorbed(&test, &culprit, fast);
        }
    }
    culprits
}

/// The doctor report (`--doctor`, `--doctor-json`, `--doctor-md`, the CI
/// summary) and the `--doctor-fail-on` gate. Returns whether the gate breached.
fn gate_doctor(
    cfg: &RunConfig,
    outcome: &mut pool::PoolOutcome,
    suite_wall: f64,
    fresh_index: bool,
    history: &mut history::RunHistory,
    culprits: &[AbsorbedWait],
    sink: &mut Sink,
) -> Result<bool> {
    let RunConfig {
        n,
        mode,
        ref doctor_gate,
        ..
    } = *cfg;
    let palette = sink.palette();
    // Coverage waste is judged only from the index covtool wrote for THIS
    // run: an older one (a previous run, a cache restore, --cache-pull) can
    // describe tests or files that have since changed, and a stale "fully
    // shared" verdict would recommend deleting a test that is now unique.
    let coverage_index = fresh_index.then(select::load_coverage_index).flatten();
    // Test-file patterns (`python_files`) tell test code from product code.
    let project = coverage_index.as_ref().map(|_| {
        crate::config::discover(
            &std::env::current_dir().unwrap_or_default(),
            &mut std::io::sink(),
        )
    });
    let mut report = doctor::analyze(
        &outcome.run,
        &merge_fixtures(std::mem::take(&mut outcome.fixtures)),
        suite_wall,
        outcome.startup_seconds,
        outcome.fork_prewarmed,
        n,
        coverage_index.as_ref().zip(project.as_ref()),
    )
    .with_history(&outcome.run, history.get())
    .with_absorbed(&outcome.run, culprits)
    .with_fixture_groups(&outcome.run, &outcome.fixture_groups)
    .with_warm(outcome.warm.clone());
    doctor::apply_xleak_patterns(&mut report.leaks, &cfg.xleak);
    // In json mode stdout is a pure NDJSON stream, so the doctor's human
    // report would corrupt it; --doctor-json still writes to its file.
    if cfg.doctor_summary && mode != progress::Mode::Json {
        doctor::render(sink, &report);
    }
    if let Some(path) = &cfg.doctor_json {
        doctor::write_json(path, &report)?;
    }
    if let Some(path) = &cfg.doctor_md {
        doctor::write_markdown(path, &report)?;
    }
    doctor::append_ci_summary(sink, &report);
    if !doctor_gate.is_empty() {
        let gate = doctor::evaluate(&report, doctor_gate);
        for s in &gate.skipped {
            sink.warn(&format!("rstest: --doctor-fail-on: {s}"));
        }
        if gate.breaches.is_empty() {
            sink.warn(&format!(
                "rstest: --doctor-fail-on: {}",
                gate.pass_summary(doctor_gate.len())
            ));
        } else {
            // stderr, not stdout: --output json/tap keep stdout a pure
            // machine stream, and the failure block must not corrupt it
            // (same reason the human doctor render is gated above).
            sink.warn(&format!(
                "\n{}",
                palette.bold_red("=========== doctor gate failures ===========")
            ));
            for b in &gate.breaches {
                sink.warn(&format!("  {b}"));
            }
            return Ok(true);
        }
    }
    Ok(false)
}

/// --fail-on-leak: gate on any test that leaked a thread/fd. Settled before
/// anything records this run as green (cache push, --since-green baseline).
/// Printed on stderr so --output json/tap keep stdout a pure machine stream.
/// Returns whether a leak breaches the gate.
fn gate_leaks(cfg: &RunConfig, outcome: &pool::PoolOutcome, sink: &mut Sink) -> bool {
    let passthrough = cfg.path.is_passthrough();
    let RunConfig {
        doctor,
        fail_on_leak,
        xleak_strict,
        ref xleak,
        ..
    } = *cfg;
    let palette = sink.palette();
    if fail_on_leak && passthrough {
        // Passthrough (-s/--pdb/--co) has no worker instrumentation, so no
        // deltas are measured. Warn instead of silently exiting 0 (matches the
        // --quarantine passthrough behavior).
        sink.warn(
            "rstest: --fail-on-leak has no effect in passthrough mode \
             (-s/--pdb/--co); ignoring",
        );
    } else if fail_on_leak {
        let mut all = doctor::detect_leaks(&outcome.run);
        doctor::apply_xleak_patterns(&mut all, xleak);
        let (expected, leaks): (Vec<_>, Vec<_>) =
            all.into_iter().partition(|l| l.allowed.is_some());
        // Expected leaks never gate, but stay visible (like xfail in the
        // summary); doctor already lists them, so only count them there.
        if !expected.is_empty() {
            sink.warn(&format!(
                "rstest: --fail-on-leak: {} expected leak(s) not gated (xleaked)",
                expected.len()
            ));
            if !doctor {
                for l in expected.iter().take(20) {
                    sink.warn(&format!("  {}  {}", doctor::leak_delta(l), l.label()));
                }
            }
        }
        // A marker on a test that leaked nothing is stale, like an XPASS:
        // warned, or a failure under `xleak-strict`.
        let stale = doctor::stale_xleaks(&outcome.run);
        if !stale.is_empty() {
            sink.warn(&format!(
                "rstest: --fail-on-leak: {} test(s) marked xleak leaked nothing; \
                 remove the marker{}",
                stale.len(),
                if xleak_strict { " (xleak-strict)" } else { "" }
            ));
            for id in stale.iter().take(20) {
                sink.warn(&format!("  {id}"));
            }
        }
        let stale_fails = xleak_strict && !stale.is_empty();
        if leaks.is_empty() {
            // Note the blind spot: the first test each worker runs is an
            // unchecked warm-up (first-touch imports aren't a per-test leak),
            // so a clean gate does not prove those tests are leak-free.
            let none = if expected.is_empty() {
                "no"
            } else {
                "no unexpected"
            };
            sink.warn(&format!(
                "rstest: --fail-on-leak: {none} thread/fd leaks detected \
                 (first test per worker runs as an unchecked warm-up)"
            ));
            return stale_fails;
        } else {
            // Under --doctor the RESOURCE LEAKS section already listed these;
            // only gate + summarize here to avoid printing the table twice.
            if !doctor {
                sink.warn(&format!(
                    "\n{}",
                    palette.bold_red("=========== resource leaks ===========")
                ));
                for l in leaks.iter().take(20) {
                    sink.warn(&format!("  {}  {}", doctor::leak_delta(l), l.label()));
                }
            }
            sink.warn(&format!(
                "rstest: --fail-on-leak: {} test(s)/fixture(s) leaked threads/fds; close them in \
                 teardown, contain one with @pytest.mark.isolated (runs it in a \
                 forked process), or mark a known one @pytest.mark.xleak",
                leaks.len()
            ));
            return true;
        }
    }
    false
}

/// Duration regression gate: must compare BEFORE durations::save merges
/// this run's times. Flagged tests are kept out of that save (and out of a
/// --cache-push segment), so the baseline they regressed from survives and
/// the gate fires again on the next identical run.
/// Returns the number of regressed tests.
fn gate_durations_regress(
    ratio: f64,
    run: &mut report::Run,
    history: &mut history::RunHistory,
    sink: &mut Sink,
) -> usize {
    let palette = sink.palette();
    let absorbed: Vec<String> = run
        .absorbed()
        .map(|(test, culprit)| format!("{test} (after {culprit})"))
        .collect();
    if !absorbed.is_empty() {
        sink.warn(&format!(
            "rstest: --durations-regress: not judging {} test(s) that waited out work the test \
             before them left running: {}",
            absorbed.len(),
            absorbed.join(", ")
        ));
    }
    let baseline = durations::load_baseline();
    if baseline.is_empty() {
        sink.warn(
            "rstest: --durations-regress: no duration baseline yet \
             (.rstest_cache/durations.json); comparison skipped",
        );
    } else {
        let rows = regress::regressions(run, &baseline, history.get(), ratio);
        if rows.is_empty() {
            sink.warn(&format!(
                "rstest: --durations-regress: no regressions (>= {ratio}x baseline)"
            ));
        } else {
            sink.out_line(&format!(
                "\n{}",
                palette.bold_red(&format!(
                    "=========== duration regressions (>= {ratio}x baseline) ==========="
                ))
            ));
            for r in &rows {
                let basis = match (r.median_runs, r.ceiling) {
                    (Some(n), Some(c)) => {
                        palette.dim(&format!("  (median of {n} runs, normal up to {c:.2}s)"))
                    }
                    (None, Some(c)) => {
                        palette.dim(&format!("  (last recorded, normal up to {c:.2}s)"))
                    }
                    _ => String::new(),
                };
                sink.out_line(&format!(
                    "  {:7.2}s -> {:7.2}s  {}{basis}",
                    r.baseline, r.new, r.nodeid
                ));
                run.mark_duration_regressed(&r.nodeid, r.baseline, r.new);
            }
            return rows.len();
        }
    }
    0
}

#[cfg(test)]
mod tests;
