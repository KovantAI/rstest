//! Report plugins that write from the xdist controller only (pytest-html,
//! pytest-json-report, pytest-json-ctrf, pytest-reportlog, pytest-md,
//! pytest-nunit, pytest-csv, pytest-azurepipelines). Under the pool each worker
//! spools its reports (`rstest_worker._internal.reportreplay`); once the
//! workers are gone, one controller-side session replays them, so each plugin
//! writes its whole-suite file as it does under xdist.

use std::path::{Path, PathBuf};

use crate::reporting::report::Run;
use crate::reporting::sink::Sink;

/// The flags that switch those plugins on. rstest's own `--html` never reaches
/// the session, so an `--html` here is pytest-html's (ini `addopts`, or after
/// `--`). pytest-azurepipelines has no flag: it is on whenever installed, and
/// matters only under Azure Pipelines (`TF_BUILD`).
const FLAGS: &[&str] = &[
    "--json-report",
    "--report-log",
    "--ctrf",
    "--nunit-xml",
    "--md",
    "--csv",
    "--html",
];

/// The run's spool folder, emptied, when this pool run needs a replay: the
/// pytest args (with ini `addopts` and `PYTEST_ADDOPTS`) carry one of
/// [`FLAGS`], or the run is on Azure Pipelines. A worker spools only when one
/// of the plugins is loaded, so an Azure run without them spools nothing.
pub(super) fn spool_dir(pool: bool, scope: &Path, args: &[String]) -> Option<PathBuf> {
    if !pool
        || !wanted(
            &crate::cov_scope::effective_pytest_args(scope, args),
            on_azure(),
        )
    {
        return None;
    }
    let dir = crate::scratch::dir().join("report-spool");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

fn on_azure() -> bool {
    std::env::var_os("TF_BUILD").is_some()
}

fn wanted(effective_args: &[String], azure: bool) -> bool {
    azure
        || FLAGS
            .iter()
            .any(|flag| super::session_flag_present(effective_args, flag))
}

/// Replay the spool into one plain session, after the workers exited (pytest-md
/// and pytest-csv write a per-worker file at each worker's sessionfinish; the
/// replay's is written last). Tests the orchestrator reported failed for a dead
/// worker go in as failed reports, as xdist's controller does. The session's
/// output (each plugin's "generated ... file" line, azurepipelines' `##vso`
/// lines) follows rstest's summary on stdout, or on stderr when stdout is a
/// machine-read stream. Never changes the run's exit code.
pub(super) fn replay(
    python: &Path,
    spool: &Path,
    run: &Run,
    args: &[String],
    to_stderr: bool,
    sink: &mut Sink,
) {
    if !has_worker_spool(spool) {
        return;
    }
    if let Err(e) = write_crashes(spool, run) {
        sink.warn(&format!(
            "rstest: report plugins: could not record crashed tests: {e}"
        ));
    }
    let _ = sink.out().flush();
    let mut command = crate::scheduling::worker::replay_command(python, spool, args);
    if to_stderr {
        command.stdout(std::io::stderr());
    }
    match command.status() {
        // 1: the run had failures; 5: nothing ran.
        Ok(s) if matches!(s.code(), Some(0 | 1 | 5)) => {}
        Ok(s) => sink.warn(&format!(
            "rstest: report plugins' session (pytest-html, --json-report, ...) exited \
             {s}; their files may be missing or incomplete"
        )),
        Err(e) => sink.warn(&format!(
            "rstest: could not start the report plugins' session: {e}"
        )),
    }
}

fn has_worker_spool(spool: &Path) -> bool {
    std::fs::read_dir(spool).is_ok_and(|entries| {
        entries.flatten().any(|e| {
            e.path().extension().is_some_and(|x| x == "jsonl")
                && e.metadata().is_ok_and(|m| m.len() > 0)
        })
    })
}

/// One `crash` event per test whose failure the orchestrator fabricated (its
/// worker crashed, was killed, or never got to run it), in the spool's line
/// format. Named so it sorts after the workers' files.
fn write_crashes(spool: &Path, run: &Run) -> std::io::Result<()> {
    let lines: String = run
        .tests()
        .iter()
        .filter(|(_, e)| e.crashed)
        .map(|(id, e)| {
            let when = if e.call.is_some() { "call" } else { "setup" };
            let longrepr = run.failure_text(id).unwrap_or("worker crashed");
            let event = serde_json::json!({
                "kind": "crash",
                "data": {"nodeid": id, "when": when, "longrepr": longrepr},
            });
            format!("{event}\n")
        })
        .collect();
    if lines.is_empty() {
        return Ok(());
    }
    std::fs::write(spool.join("~crashed.jsonl"), lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sv(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn replay_wanted_for_plugin_flags_or_azure() {
        assert!(wanted(&sv(&["--ctrf=r.json", "tests"]), false));
        assert!(wanted(&sv(&["--report-log", "r.jsonl"]), false));
        // pytest-html's flag from ini addopts (rstest's own never gets here).
        assert!(wanted(&sv(&["--html=plugin.html"]), false));
        assert!(wanted(&sv(&["tests"]), true));
        assert!(!wanted(&sv(&["tests", "-v"]), false));
        assert!(!wanted(&sv(&["--mdx"]), false));
    }

    #[test]
    fn spool_detection_ignores_empty_files() {
        let dir = std::env::temp_dir().join(format!("rstest-spool-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!has_worker_spool(&dir));
        std::fs::write(dir.join("gw0-1.jsonl"), "").unwrap();
        assert!(!has_worker_spool(&dir));
        std::fs::write(dir.join("gw1-2.jsonl"), "{}\n").unwrap();
        assert!(has_worker_spool(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
