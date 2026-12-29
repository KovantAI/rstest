//! Warnings and hints about how a run was asked for, or why it failed.

use std::path::Path;

use crate::cli::Cli;
use crate::discover;
use crate::incremental::cov_scope::effective_pytest_args;
use crate::migrate::xdist_removal::{scan_addopts_hits, AddoptsEdit};
use crate::reporting::report;
use crate::reporting::sink::Sink;
use crate::session_args::coverage_requested;

use super::plugin_reports::session_flag_present;

/// Pre-run mode warnings: `--reruns` inert under passthrough, and the byte-exact
/// -> one-worker-rerun-pool switch (announced so log scrapers see it).
pub(super) fn warn_run_modes(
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
pub(super) fn passthrough_n_warning(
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

/// A pointer at the interpreter when a run failed on missing imports and
/// discovery passed over the project's `.venv` (pre-commit's `language:
/// python` hooks set `VIRTUAL_ENV` to the hook env, which has rstest and pytest
/// but none of the project's deps). Shown only when both hold, never as a
/// blanket "VIRTUAL_ENV differs from .venv" notice: under tox/nox that
/// difference is the normal, intended setup, and a warning on every green run
/// there would be noise. An import error is the symptom of the wrong env, so
/// that is when naming the two envs pays off.
pub(super) fn interpreter_hint(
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
pub(super) fn warn_windows_timeout(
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

/// Warn when a pool run (`n >= 2`) passes a plugin flag the pool can't fully
/// honor. Pure (returns the lines) so it is unit-tested without a Sink. Report
/// plugins that write from the xdist controller (pytest-html, --json-report,
/// --ctrf, ...) need no warning: the run replays its reports into them
/// (`plugin_reports`).
pub(super) fn pool_plugin_warnings(n: usize, args: &[String]) -> Vec<String> {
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

/// Flags set only in `addopts` / `PYTEST_ADDOPTS` that do nothing in a pool
/// run, one line each. Silent for a flag rstest has its own value for (`cli`
/// has `[tool.rstest]` merged in): keeping the `addopts` copy for a pytest job
/// is what the migration guide recommends. `n` is the resolved worker count,
/// `args` the session args from the command line.
pub(super) fn ignored_addopts_warnings(
    cli: &Cli,
    n: usize,
    pooled: bool,
    scope: &Path,
    args: &[String],
) -> Vec<String> {
    if !pooled {
        return Vec::new();
    }
    // The command line comes last in pytest's order; what is left is `addopts`
    // (or its `-o addopts=` replacement) and `PYTEST_ADDOPTS`.
    let mut addopts = effective_pytest_args(scope, args);
    addopts.truncate(addopts.len() - args.len());

    let mut out = Vec::new();
    let mut ignored = |flag: &str, setting: Option<String>| {
        let setting = setting.map_or(String::new(), |s| format!(" or set [tool.rstest] {s}"));
        out.push(format!(
            "rstest: {flag} in addopts/PYTEST_ADDOPTS has no effect in a parallel run; \
             pass it on the rstest command line{setting}"
        ));
    };
    if cli.junitxml.is_none() {
        if let Some((flag, _)) =
            last_value(&addopts, &["--junitxml", "--junit-xml"]).filter(|(_, v)| !v.is_empty())
        {
            ignored(&flag, None);
        }
    }
    if cli.reruns.is_none() {
        if let Some((flag, v)) = last_value(&addopts, &["--reruns"]) {
            if v.parse::<u32>().is_ok_and(|v| v > 0) {
                ignored(&flag, Some(format!("reruns = {v}")));
            }
        }
    }
    if n >= 2 {
        // The last `-n` and the last `--dist` count, as in pytest.
        let (mut workers, mut dist) = (None, None);
        for hit in scan_addopts_hits(&addopts, "", None) {
            if hit.finding.kind != "addopts_ignored" {
                continue;
            }
            let slot = if hit.finding.text.starts_with("--dist") {
                &mut dist
            } else {
                &mut workers
            };
            *slot = Some((hit.finding.text, hit.edit));
        }
        if let (None, Some((flag, AddoptsEdit::Set(key, v)))) = (&cli.numprocesses, &workers) {
            // `auto` / `logical` is what rstest does anyway.
            if v != "auto" {
                ignored(flag, Some(format!("{key} = {v}")));
            }
        }
        // `load`, `worksteal` and `no` are not a `Set`: no grouping is lost.
        if let (None, Some((flag, AddoptsEdit::Set(key, v)))) = (&cli.dist, &dist) {
            ignored(flag, Some(format!("{key} = \"{v}\"")));
        }
    }
    // pytest-cov measures in every worker, but rstest decides from its own
    // command line whether to combine and report, and the run still exits 0.
    if coverage_requested(&addopts) && !coverage_requested(args) {
        out.push(
            "rstest: --cov is set only in addopts/PYTEST_ADDOPTS: coverage is measured \
             per worker but not combined or reported (no coverage.xml); pass --cov \
             on the rstest command line"
                .to_string(),
        );
    }
    out
}

/// The last `--flag V` / `--flag=V` among `flags`: as written, and its value.
fn last_value(args: &[String], flags: &[&str]) -> Option<(String, String)> {
    args.iter().enumerate().rev().find_map(|(i, a)| {
        if flags.contains(&a.as_str()) {
            let v = args.get(i + 1)?;
            return Some((format!("{a} {v}"), v.clone()));
        }
        let (flag, v) = a.split_once('=')?;
        flags.contains(&flag).then(|| (a.clone(), v.to_string()))
    })
}

#[cfg(test)]
mod tests;
