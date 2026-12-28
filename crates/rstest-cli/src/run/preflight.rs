//! What happens before a run's config is resolved: the shared cache, refused
//! flags, and the hand-off to the monorepo and `--python` matrix drivers.

use std::ops::ControlFlow;

use anyhow::Result;

use super::cache::{preflight_cache, pull_shared_cache};
use super::{gates, matrix};
use crate::cli::Cli;
use crate::reporting::sink::Sink;
use crate::scheduling::pool;
use crate::{config, discover, mono};

/// Everything that can end or redirect a run before its config is resolved.
/// `Break(code)`: the monorepo or matrix driver ran it. `Continue` carries the
/// resolved shared-cache remote. `unmerged` is the command line alone (see
/// [`super::run_pipeline`]); `replay` is a `rstest replay` run.
pub(super) fn preflight(
    unmerged: &Cli,
    cli: &Cli,
    settings: &config::RstestSettings,
    args: &[String],
    replay: bool,
    run_uid: &str,
    sink: &mut Sink,
) -> Result<ControlFlow<i32, Option<String>>> {
    // Shared-cache backend: resolve the remote (flag or env) and, if asked,
    // run maintenance / warm the local cache BEFORE anything reads it.
    let cache_remote = cli
        .cache_remote
        .clone()
        .or_else(|| std::env::var("RSTEST_CACHE_REMOTE").ok())
        .filter(|s| !s.is_empty());
    preflight_cache(cli, &cache_remote, sink)?;
    reject_looponfail(args)?;

    // Monorepo: cwd has no pytest config of its own but subdirectories do —
    // dispatch to the per-project driver and return its exit code.
    if let ControlFlow::Break(code) =
        maybe_dispatch_monorepo(unmerged, args, settings, run_uid, sink)?
    {
        return Ok(ControlFlow::Break(code));
    }
    // `--python 3.10,3.12,3.13t`: one child run per interpreter. A replay pins
    // one recorded schedule, so it keeps the single-interpreter refusal.
    if let Some(entries) = cli.python.as_deref().and_then(discover::split_matrix) {
        if !replay {
            return matrix::execute_matrix(unmerged, args, &entries, run_uid, sink)
                .map(ControlFlow::Break);
        }
    }
    // A replay re-runs a recorded schedule; it never had a deadline.
    if !replay {
        arm_deadline(cli)?;
    }
    // --cache-pull: warm the local cache from the remote BEFORE anything reads
    // it (scheduling, selection, the regression baseline). Placed after the
    // monorepo guard so a monorepo run is rejected rather than pulling into the
    // wrong (root) cache and printing a misleading success line first.
    pull_shared_cache(cli, &cache_remote, sink)?;
    Ok(ControlFlow::Continue(cache_remote))
}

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
    match anyhow::Context::context(crate::time::parse_duration_secs(spec), "--deadline")? {
        0 => anyhow::bail!("--deadline must be more than 0"),
        secs => Ok(secs),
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
    super::monorepo::execute_monorepo(cli, args, &cwd, projects, run_uid, sink)
        .map(ControlFlow::Break)
}

/// Do the session args name tests explicitly? An existing path does, and so
/// does a pytest `@argsfile` (its lines are the selection, e.g. `bisect`'s
/// child runs): either keeps the run single-project instead of fanning out
/// over every subproject and ignoring what was asked for.
pub(super) fn names_a_selection(args: &[String]) -> bool {
    !crate::session_args::path_args(args).is_empty()
}

/// pytest-xdist's `--looponfail` / `-f` (alone or clustered, e.g. `-fv`)
/// would reach every worker session, where xdist's loop-on-fail mode takes
/// the session over and the run hangs. Refuse it up front and point at
/// `--watch`. (The same flag from ini `addopts` is switched off in the worker.)
fn reject_looponfail(args: &[String]) -> Result<()> {
    let flagged = args
        .iter()
        .zip(crate::session_args::positional_mask(args))
        .find(|(a, positional)| {
            !positional && (a.as_str() == "--looponfail" || crate::session_args::has_short(a, 'f'))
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
