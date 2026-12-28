//! Subcommand routing (`rstest try` / `flaky` / `replay` ...), ahead of a run.

use std::path::PathBuf;

use anyhow::Result;

use super::cache::run_cache_compact;
use crate::cli::Cli;
use crate::reporting::color;
use crate::reporting::sink::Sink;
use crate::{discover, migrate, triage};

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
        Command::Report { out, .. } => {
            crate::dashboard::run_report(&mut sink, out.as_deref(), crate::fleet::repo_history)
        }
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
        } => super::replay::run_replay(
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

#[cfg(test)]
mod tests;
