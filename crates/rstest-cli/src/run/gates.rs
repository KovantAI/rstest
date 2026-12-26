//! Post-run gates, reports, and closing output for a single-project run:
//! the doctor gate, junit/html reports, merged lastfailed cache, duration
//! regression gate, coverage combine, cache push, report-json, incremental
//! green-set record, and leak gate ([`run_post_gates`]), plus the closing
//! summary render ([`finalize_output`]).

use std::io::{IsTerminal, Write};
use std::time::Instant;

use anyhow::{Context, Result};

use super::{PostRun, RunConfig, RunPath};
use crate::incremental::{self, coverage_skip};
use crate::proto;
use crate::reporting::absorbed::{self, AbsorbedWait};
use crate::reporting::ci::{
    buildkite_flaky_annotate, print_azure_annotations, print_github_annotations,
};
use crate::reporting::sink::Sink;
use crate::reporting::{color, flakes, history, html, junit, progress, report, status};
use crate::scheduling::{durations, pool, regress, scope_costs, selection, walls, worker};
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

/// Build the covtool [`std::process::Command`] without spawning it. covtool
/// runs coverage.py, which loads the project's coverage plugins and config, so
/// it gets the same secret scrubbing as a test worker.
fn covtool_command(python: &std::path::Path, args: &[String]) -> std::process::Command {
    let mut cmd = std::process::Command::new(python);
    cmd.args(["-m", "rstest_worker.covtool"])
        .args(args)
        .env("PYTHONPATH", worker::worker_pythonpath())
        // Same cache dir the Rust side reads (cache::dir()) so the index
        // lands where load_coverage_index / --cache-push look for it.
        .env("RSTEST_CACHE", cache::dir())
        // Index keys are relative to the rootdir the cache belongs to (as
        // the nodeids are), so a run from a subdirectory writes the same
        // keys as one from the root.
        .env("RSTEST_ROOTDIR", cache::base_dir())
        // Never reads stdin; inheriting it hangs on Windows under
        // `--watch`, whose `q` listener holds a blocking read on it.
        .stdin(std::process::Stdio::null());
    worker::scrub_secrets(&mut cmd);
    cmd
}

/// Whether the coverage-reporting subprocess breached (exited non-zero, e.g. a
/// missed `--cov-fail-under`). `status` is `Ok(success)` once the child exited,
/// `Err(msg)` if it never ran: a spawn error warns (to `w`) but is no breach.
fn cov_failed(w: &mut dyn Write, status: Result<bool, String>) -> bool {
    match status {
        Ok(ok) => !ok,
        Err(e) => {
            let _ = writeln!(w, "rstest: coverage reporting failed to run: {e}");
            false
        }
    }
}

/// Decide the `--cov-diff-fail-under` outcome from covtool's scored diff
/// coverage. `pct` is the covered-added-lines percentage covtool wrote, or
/// `None` when there was no result to read (nothing scored / covtool produced
/// no output). Returns whether the gate breached and the message to warn.
fn diff_cov_gate(pct: Option<f64>, threshold: f64) -> (bool, String) {
    match pct {
        // The 1e-9 slop keeps a value that rounds to the threshold from failing.
        Some(p) if p + 1e-9 < threshold => (
            true,
            format!("rstest: --cov-diff-fail-under: diff coverage {p:.1}% is below {threshold}%"),
        ),
        Some(p) => (
            false,
            format!("rstest: --cov-diff-fail-under: diff coverage {p:.1}% meets {threshold}%"),
        ),
        None => (
            false,
            "rstest: --cov-diff-fail-under: no added executable lines to score \
             (nothing changed, or the changed files aren't under --cov)"
                .to_string(),
        ),
    }
}

/// Prepare covtool's diff-coverage inputs: on the changed-lines map, write the
/// POSIX-normalized `{path: [lines]}` to a temp file and return that path plus
/// the path covtool will score into. On a git error, warn (to `w`) and return
/// `None` so the run continues without the diff gate.
fn build_diff_lines(
    w: &mut dyn Write,
    changed: Result<std::collections::BTreeMap<std::path::PathBuf, Vec<u32>>>,
) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    match changed {
        Ok(map) => {
            let lines_path = crate::scratch::dir().join("difflines.json");
            let out_path = crate::scratch::dir().join("diffcov.json");
            // JSON object keys are strings; POSIX-normalize the paths.
            let smap: std::collections::BTreeMap<String, Vec<u32>> = map
                .into_iter()
                .map(|(k, v)| (k.to_string_lossy().replace('\\', "/"), v))
                .collect();
            // A string-keyed map always serializes; a failed write just leaves
            // covtool nothing to score, which the gate reports without failing.
            let _ = crate::cache::write_atomic(
                &lines_path,
                &serde_json::to_vec(&smap).unwrap_or_default(),
            );
            Some((lines_path, out_path))
        }
        Err(e) => {
            let _ = writeln!(w, "rstest: --cov-diff-fail-under: {e}");
            None
        }
    }
}

/// Apply the diff-coverage gate: read covtool's scored percentage from `out_path`,
/// gate it against `threshold`, warn the verdict (to `w`), and return whether it
/// breached. A missing/unreadable result scores as `None`, which
/// `diff_cov_gate` reports without failing.
fn apply_diff_cov_gate(w: &mut dyn Write, out_path: &std::path::Path, threshold: f64) -> bool {
    let pct = std::fs::read(out_path)
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v.get("pct").and_then(|p| p.as_f64()));
    let (breached, msg) = diff_cov_gate(pct, threshold);
    let _ = writeln!(w, "{msg}");
    breached
}

/// Copy covtool's scored result at `src` to the `--cov-diff-json` `dst`. A copy
/// failure warns (to `w`) but never gates — the run's verdict already stands.
fn copy_diff_cov_json(w: &mut dyn Write, src: &std::path::Path, dst: &std::path::Path) {
    if let Some(parent) = dst.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(e) = std::fs::copy(src, dst) {
        let _ = writeln!(
            w,
            "rstest: could not write --cov-diff-json {}: {e}",
            dst.display()
        );
    }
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

/// The bar-mode closing "Results (…s): <bar> n/n" line. Pulls the pass/fail/
/// other tallies out of `counts` the way pytest-sugar's segmented bar does
/// (fail = failed+errors+collect_errors; other = skipped+xfailed+xpassed).
fn results_bar_line(
    counts: &std::collections::BTreeMap<&'static str, u64>,
    elapsed: f64,
    palette: &color::Palette,
) -> String {
    let g = counts["passed"];
    let r = counts["failed"] + counts["errors"] + counts["collect_errors"];
    let y = counts["skipped"] + counts["xfailed"] + counts["xpassed"];
    let n = g + r + y;
    format!(
        "\nResults ({elapsed:.2}s):\n  {} {n}/{n}",
        status::summary_bar(g as usize, r as usize, y as usize, palette),
    )
}

/// TeamCity flaky service messages (to `w`), one per flaky test; nothing when no
/// test needed a rerun.
fn write_teamcity_flaky(w: &mut dyn Write, flaky: &[(String, u32)]) {
    let msgs = progress::teamcity_flaky_messages(flaky);
    if !msgs.is_empty() {
        let _ = writeln!(w, "{msgs}");
    }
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
        } = self;
        let breached = coverage || diff_coverage || doctor || leaks || durations_regress;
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
///    ([`write_artifacts`]), then the `--durations-regress` gate;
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
    cfg: &RunConfig,
    outcome: &mut pool::PoolOutcome,
    args: &[String],
    post: &PostRun,
    mut history: history::RunHistory,
    sink: &mut Sink,
) -> Result<i32> {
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
    let has_cov = args.iter().any(|a| a == "--cov" || a.starts_with("--cov="));
    if !passthrough {
        warn_cov_only_in_addopts(
            sink.err(),
            has_cov,
            crate::incremental::coverage_skip::coverage_requested(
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
        cfg,
        post,
        outcome,
        args,
        has_cov,
        want_diff,
        suite_wall,
        &mut history,
        sink,
    )?;
    write_artifacts(cfg, post, outcome, suite_wall, &mut history)?;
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
    // Every exit-code gate is settled here, before the green records below.
    let exitstatus = verdicts.exit_code(outcome.exitstatus);
    record_run(
        cfg,
        post,
        outcome,
        args,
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
#[allow(clippy::too_many_arguments)]
fn evaluate_gates(
    cfg: &RunConfig,
    post: &PostRun,
    outcome: &mut pool::PoolOutcome,
    args: &[String],
    has_cov: bool,
    want_diff: bool,
    suite_wall: f64,
    history: &mut history::RunHistory,
    sink: &mut Sink,
) -> Result<(GateVerdicts, bool)> {
    let passthrough = cfg.path.is_passthrough();
    let want_doctor = cfg.doctor && !passthrough;
    let mut verdicts = GateVerdicts::default();
    let mut fresh_index = false;
    if !passthrough && has_cov {
        fresh_index = gate_coverage(cfg, post, outcome, args, want_diff, &mut verdicts, sink);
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
    cfg: &RunConfig,
    post: &PostRun,
    outcome: &mut pool::PoolOutcome,
    suite_wall: f64,
    history: &mut history::RunHistory,
) -> Result<()> {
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

/// Phase 3 of [`run_post_gates`], once `exitstatus` is final. report-json is
/// written between the records, as it always was: failing to write it skips
/// the since-green and green-env records but not the history save.
/// `own_prev_index` is the coverage index snapshot a non-incremental `--cov`
/// run took before covtool rewrote it.
#[allow(clippy::too_many_arguments)]
fn record_run(
    cfg: &RunConfig,
    post: &PostRun,
    outcome: &pool::PoolOutcome,
    args: &[String],
    exitstatus: i32,
    history: history::RunHistory,
    own_prev_index: Option<&select::CoverageIndex>,
    fresh_index: bool,
    sink: &mut Sink,
) -> Result<()> {
    let PostRun {
        incremental_active,
        prev_index,
        replay,
        ..
    } = *post;
    // Each-mode ids carry the [gwN] suffix and every test ran N times, so
    // they would poison the duration cache used for LPT scheduling.
    if cfg.dist != pool::Dist::Each && !replay {
        save_run_records(cfg, post, outcome, args, exitstatus, history, sink);
    }
    write_final_report_json(cfg, post, outcome, cfg.n)?;
    record_since_green(cfg, post, exitstatus, sink)?;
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
        record_green_env(cfg, post, &outcome.run, args, exitstatus, sink);
    }
    Ok(())
}

/// Combine and report coverage through covtool, score `--cov-diff-fail-under`
/// (both verdicts into `verdicts`), and return whether covtool wrote a fresh
/// coverage index for this run.
fn gate_coverage(
    cfg: &RunConfig,
    post: &PostRun,
    outcome: &mut pool::PoolOutcome,
    args: &[String],
    want_diff: bool,
    verdicts: &mut GateVerdicts,
    sink: &mut Sink,
) -> bool {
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
    let mut cmd = covtool_command(python, args);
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
#[allow(clippy::too_many_arguments)]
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

/// Merged lastfailed: workers' own writes are blocked in pool mode
/// (each knows only its failures); merge this run's outcomes into
/// pytest's cache so a follow-up `--lf` behaves exactly as after a serial
/// run. Like pytest, the file is written only when its content changes.
fn write_merged_lastfailed(cache_dir: &str, run: &report::Run) {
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

/// Save this run's durations, scope costs, walls, peak RSS, flake and run
/// history, then publish it with `--cache-push`.
#[allow(clippy::too_many_arguments)]
fn save_run_records(
    cfg: &RunConfig,
    post: &PostRun,
    outcome: &pool::PoolOutcome,
    args: &[String],
    exitstatus: i32,
    history: history::RunHistory,
    sink: &mut Sink,
) {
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
    durations::save(&outcome.run, &outcome.sources);
    scope_costs::save_scope_costs(&outcome.run);
    // Whole-suite wall (fixtures included) for the monorepo planner: a
    // fixture-bound project has near-zero call time in durations.json but
    // real elapsed cost here, so weighting by call time alone starves it
    // to one worker on the warm run. See `mono::project_cost`.
    walls::save_wall(start.elapsed().as_secs_f64());
    // Per-worker whole-suite collection, auto-lazy's long-pole budget.
    if let Some(secs) = outcome.collect_seconds {
        walls::save_collect(secs);
    }
    // The wall per collection mode, so auto-lazy can stop picking lazy
    // where it measured slower. Parallel pool runs only.
    if cfg.parallel() {
        walls::save_mode_wall(
            outcome.lazy,
            start.elapsed().as_secs_f64(),
            n,
            outcome.run.tests().len(),
        );
    }
    // The files this selection touched, so auto-lazy judges only those.
    selection::save_selected_files(&selection::selection_key(args), &outcome.run);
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
        push_run(
            cfg,
            post,
            &outcome.run,
            history_slice,
            exitstatus,
            args,
            sink,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn push_run(
    cfg: &RunConfig,
    post: &PostRun,
    run: &report::Run,
    history_slice: Option<history::RunSlice>,
    exitstatus: i32,
    args: &[String],
    sink: &mut Sink,
) {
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
    let green = (exitstatus == 0 && !dirty && whole_suite(cfg, post, run, args)).then(|| {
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
fn write_final_report_json(
    cfg: &RunConfig,
    post: &PostRun,
    outcome: &pool::PoolOutcome,
    n: usize,
) -> Result<()> {
    let PostRun {
        start,
        started_epoch,
        shard,
        ..
    } = *post;
    let mut run_meta = build_run_meta(start, outcome.exitstatus, started_epoch, n);
    run_meta.warm = outcome.warm.clone();
    // Stamp the sharding identity so `rstest shard-verify` can reconcile the
    // per-shard reports. Only when we have a full-collection hash (parallel
    // full-collect path); the lazy path carries none.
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
/// tree says nothing about HEAD itself.
fn record_since_green(
    cfg: &RunConfig,
    post: &PostRun,
    exitstatus: i32,
    sink: &mut Sink,
) -> Result<()> {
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
            if !incremental::record_green_if_clean(
                &std::env::current_dir()?,
                &cfg.run_outputs
                    .iter()
                    .map(std::path::PathBuf::as_path)
                    .collect::<Vec<_>>(),
                h,
                env_fp,
            ) {
                sink.warn(incremental::DIRTY_TREE_NOTICE);
            }
        }
    }
    Ok(())
}

/// Fold the prior coverage of every test this run did not execute back into
/// the index, and record the `--incremental` green set.
fn carry_forward_coverage(
    scope: &std::path::Path,
    python: &std::path::Path,
    post: &PostRun,
    run: &report::Run,
    prev_index: &select::CoverageIndex,
    fresh_index: bool,
) {
    let PostRun {
        incremental_active,
        config,
        ..
    } = *post;
    // Fold the prior coverage of every test this run did not execute
    // (cached ones, and the rest of the suite on a subset run) back into
    // the index covtool just rewrote, so they stay skippable / selectable.
    let cached = run.cached_nodeids();
    let ran: std::collections::HashSet<String> = run
        .tests()
        .keys()
        .filter(|id| !cached.contains(*id))
        .cloned()
        .collect();
    if fresh_index || !cached.is_empty() {
        let mut new_index = remote::load_local_cov_index();
        coverage_skip::carry_forward_unrun(prev_index, &mut new_index, &ran);
        if new_index != *prev_index || fresh_index {
            coverage_skip::write_index(&new_index);
        }
    }
    if incremental_active {
        coverage_skip::record(
            scope,
            config,
            run.green_nodeids(),
            run.green_linenos(),
            &ran,
            Some(python),
            &run.inputs,
        );
    }
}

/// The run covered the whole suite, or one whole shard of it: nothing left
/// out by `-k`/`-m`/a path/`--deselect`, `--changed`/`--since-green`,
/// `--incremental` (cached entries), `--budget` or `--watch`. A green marker
/// (local green env, or one pushed by `--cache-push`) needs this; a shard is
/// the caller's call.
fn whole_suite(cfg: &RunConfig, post: &PostRun, run: &report::Run, args: &[String]) -> bool {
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
fn record_green_env(
    cfg: &RunConfig,
    post: &PostRun,
    run: &report::Run,
    args: &[String],
    exitstatus: i32,
    sink: &mut Sink,
) {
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
    let full_suite = shard.is_none() && whole_suite(cfg, post, run, args);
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

pub(super) fn finalize_output(
    outcome: &mut pool::PoolOutcome,
    passthrough: bool,
    mode: progress::Mode,
    durations: Option<(usize, f64)>,
    very_verbose: bool,
    start: Instant,
    sink: &mut Sink,
) {
    let palette = sink.palette();
    // Loaded before this run's events are recorded, so the history
    // annotations say "before this run".
    let flake_history = flakes::load();
    // Close the `--stream-json` side channel (if any) with the same
    // `sessionfinish` envelope shape as `--output json`, in every human output
    // mode. No-op under passthrough (no aggregate run) and when no stream is
    // attached. The Json branch below writes its own copy to stdout.
    if !passthrough {
        let envelope = serde_json::json!({
            "event": "sessionfinish",
            "exitstatus": outcome.exitstatus,
            "duration": (start.elapsed().as_secs_f64() * 100.0).round() / 100.0,
            "counts": outcome.run.counts(),
        });
        sink.emit_event(envelope);
    }
    // Machine-readable stdout has no room for plugins' summary sections.
    if !passthrough && matches!(mode, progress::Mode::Json | progress::Mode::Tap) {
        for text in &outcome.run.terminal_summaries {
            let _ = writeln!(sink.err(), "{text}");
        }
    }
    if !passthrough && mode == progress::Mode::Json {
        // Pure NDJSON: close the stream with a session-finish envelope
        // (counts + duration + exit status). No human summary/failures.
        outcome.prog.finish(sink);
        let envelope = serde_json::json!({
            "event": "sessionfinish",
            "exitstatus": outcome.exitstatus,
            "duration": (start.elapsed().as_secs_f64() * 100.0).round() / 100.0,
            "counts": outcome.run.counts(),
        });
        sink.out_line(&envelope.to_string());
    } else if !passthrough && mode == progress::Mode::Pytest {
        // pytest already printed failures, warnings, durations and the summary
        // line itself. Only rstest's own additions follow.
        outcome.run.print_session_errors(sink);
        outcome.run.print_quarantined(sink, &flake_history);
        // pytest's summary counted them as failed; say what rstest did instead.
        if let Some(note) = quarantine_note(outcome.run.counts()["quarantined"]) {
            sink.out_line(&palette.yellow(&note));
        }
        outcome.run.print_failure_groups(sink);
    } else if !passthrough && mode == progress::Mode::Tap {
        // Pure TAP: close the stream with the trailing plan. Failure text
        // already rode along as `#` diagnostics; no human summary.
        // Collection errors close the stream as `not ok` points so a run
        // that collected nothing never reads as skip-all.
        outcome.prog.finish(sink);
        outcome.prog.tap_plan(sink, outcome.run.collect_errors());
    } else if !passthrough {
        outcome.prog.finish(sink);
        let wrap = match mode {
            progress::Mode::Gitlab => report::FailureWrap::GitlabSection,
            progress::Mode::Buildkite => report::FailureWrap::BuildkiteGroup,
            _ => report::FailureWrap::Plain,
        };
        // Bar mode already inlines each failure as it happens; re-printing
        // the batched block would duplicate it.
        if mode != progress::Mode::Bar {
            outcome.run.print_failures(sink, wrap);
        }
        outcome.run.print_quarantined(sink, &flake_history);
        outcome.run.print_flaky(sink, &flake_history, wrap);
        print_warnings_summary(sink.out(), &outcome.warnings, &palette);
        if let Some((dn, dmin)) = durations {
            outcome.run.print_durations(dn, dmin, very_verbose, sink);
        }
        // Plugins' own summary sections, where pytest prints them: after its
        // built-in sections, before the short test summary.
        for text in &outcome.run.terminal_summaries {
            sink.out_line(text);
        }
        // One line per shared cause, above pytest's short test summary.
        outcome.run.print_failure_groups(sink);
        // pytest prints messages whole on CI and at -vv, else trimmed to the
        // terminal (compat.running_on_ci: CI or BUILD_NUMBER non-empty).
        let on_ci = ["CI", "BUILD_NUMBER"]
            .iter()
            .any(|v| std::env::var_os(v).is_some_and(|x| !x.is_empty()));
        let msg_width = (!very_verbose && !on_ci).then(crate::reporting::status::terminal_width);
        let chars = sink.report_chars().to_string();
        outcome.run.print_short_summary(sink, &chars, msg_width);
        let warn_total: u64 = outcome.warnings.iter().map(|w| w.count).sum();
        let elapsed = start.elapsed().as_secs_f64();
        // Bar mode closes with pytest-sugar's segmented results bar above
        // the stable summary line (which tooling/CI greps, so keep it intact).
        // The bar gives its own visual break; other modes get a blank line.
        if mode == progress::Mode::Bar && std::io::stdout().is_terminal() {
            let line = results_bar_line(&outcome.run.counts(), elapsed, &palette);
            sink.out_line(&line);
        } else {
            sink.out_line("");
        }
        // pytest's -x/--maxfail banner, so a cut-short run says why.
        if let Some(n) = outcome.run.stopped_after {
            sink.out_line(&palette.red(&stopping_banner(n)));
        }
        // pytest.exit() in a test: pytest's Exit banner, with its reason.
        if let Some(exit) = &outcome.run.session_exit {
            sink.out_line(&palette.red(&exit.banner()));
        }
        let cached = outcome.run.cached_count();
        let cached_note = if cached > 0 {
            format!(" ({cached} cached)")
        } else {
            String::new()
        };
        let summary = format!(
            "{} in {elapsed:.2}s{cached_note}",
            outcome.run.summary_line_with(warn_total)
        );
        let summary = if outcome.run.all_passed() {
            palette.green(&summary)
        } else {
            palette.red(&summary)
        };
        // An interrupted run says so above its summary, as pytest does, and
        // how many selected tests never started.
        if let Some(interruption) = &outcome.run.interruption {
            sink.out_line(&palette.red(&interruption.banner()));
        }
        sink.out_line(&summary);
        // CI-native surfaces emitted from the aggregate at end-of-run. Failures
        // already rode along above, so these add each platform's flake signal
        // (GitHub/Azure annotations here; TeamCity as live service messages).
        match mode {
            progress::Mode::Github => print_github_annotations(sink, &outcome.run),
            progress::Mode::Azure => print_azure_annotations(sink, &outcome.run),
            progress::Mode::Buildkite => buildkite_flaky_annotate(sink, &outcome.run),
            progress::Mode::Teamcity => {
                let msgs = progress::teamcity_collect_error_messages(outcome.run.collect_errors());
                if !msgs.is_empty() {
                    sink.out_line(&msgs);
                }
                write_teamcity_flaky(sink.out(), &outcome.run.flaky)
            }
            _ => {}
        }
    }
}

/// pytest's `-x`/`--maxfail` stop banner (`session.shouldfail`), word for word.
fn stopping_banner(failures: u64) -> String {
    format!("!!!!!!!!!! stopping after {failures} failures !!!!!!!!!!")
}

/// Under pytest's own terminal output, the one line that reconciles pytest's
/// "N failed" with rstest not failing the run for quarantined tests.
fn quarantine_note(quarantined: u64) -> Option<String> {
    match quarantined {
        0 => None,
        1 => Some("rstest: 1 failure above is quarantined and does not fail the run".into()),
        n => Some(format!(
            "rstest: {n} failures above are quarantined and do not fail the run"
        )),
    }
}

/// Sum identical fixtures reported by multiple workers.
fn merge_fixtures(all: Vec<proto::FixtureStat>) -> Vec<proto::FixtureStat> {
    use std::collections::BTreeMap;
    let mut merged: BTreeMap<(String, String), proto::FixtureStat> = BTreeMap::new();
    for f in all {
        merged
            .entry((f.name.clone(), f.scope.clone()))
            .and_modify(|m| {
                m.count += f.count;
                m.total += f.total;
                // A promotion candidate only if constant in EVERY worker that
                // ran it: one worker seeing a varying value vetoes the advice.
                // Workers that ran it once report `true`, so they don't veto.
                // Each worker only compares its own calls, so also require
                // every worker to have seen the same value.
                m.constant &= f.constant && m.fingerprint == f.fingerprint;
                m.repeated |= f.repeated;
                m.redundant = m.redundant.max(f.redundant);
            })
            .or_insert(f);
    }
    merged.into_values().collect()
}

/// pytest's warnings summary (`TerminalReporter.summary_warnings`): one
/// block per distinct warning text, headed by the locations that raised it
/// (each test's nodeid, or per-file counts from 10 locations on), the text
/// indented under them. Writes to `w` (stdout at the call site) so the
/// grouping is unit-testable.
fn print_warnings_summary(
    w: &mut dyn Write,
    warnings: &[proto::WarningEntry],
    palette: &color::Palette,
) {
    if warnings.is_empty() {
        return;
    }
    // Text -> locations, one per occurrence as pytest keeps one report each.
    let mut groups: std::collections::BTreeMap<String, Vec<&str>> = Default::default();
    for e in warnings {
        let text = if e.text.is_empty() {
            format!("{}:{}: {}: {}", e.filename, e.lineno, e.category, e.message)
        } else {
            e.text.clone()
        };
        let locations = groups.entry(text).or_default();
        if !e.location.is_empty() {
            locations.extend(std::iter::repeat_n(e.location.as_str(), e.count as usize));
        }
    }
    let _ = writeln!(
        w,
        "\n{}",
        palette.yellow("=========== warnings summary ===========")
    );
    for (text, locations) in &groups {
        if locations.is_empty() {
            let _ = writeln!(w, "{}", text.trim_end());
        } else {
            if locations.len() < 10 {
                for l in locations {
                    let _ = writeln!(w, "{l}");
                }
            } else {
                let mut per_file: Vec<(&str, usize)> = Vec::new();
                for l in locations {
                    let file = crate::text::nodeid_file(l);
                    match per_file.iter_mut().find(|(f, _)| *f == file) {
                        Some((_, n)) => *n += 1,
                        None => per_file.push((file, 1)),
                    }
                }
                for (file, n) in per_file {
                    let _ = writeln!(w, "{file}: {n} warning{}", if n > 1 { "s" } else { "" });
                }
            }
            let indented: Vec<String> = text.lines().map(|l| format!("  {l}")).collect();
            let _ = writeln!(w, "{}", indented.join("\n").trim_end());
        }
        let _ = writeln!(w);
    }
    let _ = writeln!(
        w,
        "{}",
        palette.yellow("-- Docs: https://docs.pytest.org/en/stable/how-to/capture-warnings.html")
    );
}

#[cfg(test)]
mod tests;
