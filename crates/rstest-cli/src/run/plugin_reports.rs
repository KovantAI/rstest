//! Report plugins that write from the xdist controller only (pytest-html,
//! pytest-json-report, pytest-json-ctrf, pytest-reportlog, pytest-md,
//! pytest-nunit, pytest-csv, pytest-azurepipelines). Under the pool each worker
//! spools its reports (`rstest_worker._internal.reportreplay`); once the
//! workers are gone, one controller-side session replays them, so each plugin
//! writes its whole-suite file as it does under xdist. pytest-profiling's
//! per-test profiles are merged there too.
//!
//! pytest-reportportal needs the controller alive before the workers start
//! ([`Controller`]): that session also does the replay.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};

use super::RunConfig;
use crate::reporting::progress::Mode;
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
    "--profile",
    "--profile-svg",
];

/// The run's spool folder, emptied, when this pool run needs a replay: the
/// pytest args (with ini `addopts` and `PYTEST_ADDOPTS`) carry one of
/// [`FLAGS`], or the run is on Azure Pipelines. A worker spools only when one
/// of the plugins is loaded, so an Azure run without them spools nothing.
pub(super) fn spool_dir(pool: bool, scope: &Path, args: &[String]) -> Option<PathBuf> {
    if !pool
        || !wanted(
            &crate::incremental::cov_scope::effective_pytest_args(scope, args),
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
            .any(|flag| session_flag_present(effective_args, flag))
}

/// True when `flag` appears in `args` as a bare token (`--report-log out.x`) or
/// its `=`-joined form (`--report-log=out.x`).
pub(super) fn session_flag_present(args: &[String], flag: &str) -> bool {
    let eq = format!("{flag}=");
    args.iter().any(|a| a == flag || a.starts_with(&eq))
}

/// The run is over and its workers gone: let the report plugins write, through
/// the live `controller` when there is one, else through a fresh session.
/// `replay` is false when the post-run gates failed to run: the controller
/// still ends its session, nothing is replayed.
pub(super) fn finish_plugin_reports(
    controller: Option<Controller>,
    cfg: &RunConfig,
    args: &[String],
    run: &Run,
    replay: bool,
    sink: &mut Sink,
) {
    let machine_stdout = matches!(cfg.mode, Mode::Json | Mode::Tap);
    let spool = cfg.worker_env.report_spool.as_deref();
    match (controller, spool) {
        (Some(c), _) => c.finish(spool, replay, run, machine_stdout, sink),
        (None, Some(spool)) if replay => {
            replay_spool(&cfg.python, spool, run, args, machine_stdout, sink);
        }
        _ => {}
    }
}

/// Replay the spool into one plain session, after the workers exited (pytest-md
/// and pytest-csv write a per-worker file at each worker's sessionfinish; the
/// replay's is written last). Tests the orchestrator reported failed for a dead
/// worker go in as failed reports, as xdist's controller does. The session's
/// output (each plugin's "generated ... file" line, azurepipelines' `##vso`
/// lines) follows rstest's summary on stdout, or on stderr when stdout is a
/// machine-read stream. Never changes the run's exit code.
fn replay_spool(
    python: &Path,
    spool: &Path,
    run: &Run,
    args: &[String],
    to_stderr: bool,
    sink: &mut Sink,
) {
    if !ready_to_replay(spool, run, sink) {
        return;
    }
    let mut command = crate::scheduling::worker::replay_command(python, spool, args);
    if to_stderr {
        command.stdout(std::io::stderr());
    }
    warn_on_exit(command.status(), sink);
}

/// The spool has reports to replay; crashed tests are added to it.
fn ready_to_replay(spool: &Path, run: &Run, sink: &mut Sink) -> bool {
    if !has_worker_spool(spool) {
        return false;
    }
    if let Err(e) = write_crashes(spool, run) {
        sink.warn(&format!(
            "rstest: report plugins: could not record crashed tests: {e}"
        ));
    }
    let _ = sink.out().flush();
    true
}

fn warn_on_exit(status: std::io::Result<std::process::ExitStatus>, sink: &mut Sink) {
    match status {
        // 1: the run had failures; 5: nothing ran.
        Ok(s) if matches!(s.code(), Some(0 | 1 | 5)) => {}
        Ok(s) => sink.warn(&format!(
            "rstest: report plugins' session (pytest-html, --json-report, \
             --reportportal, ...) exited {s}; their files may be missing or incomplete"
        )),
        Err(e) => sink.warn(&format!(
            "rstest: could not start the report plugins' session: {e}"
        )),
    }
}

/// The line the controller writes once the workers' input is ready
/// (`reportreplay.READY`).
const READY: &str = "rstest-controller-ready";

/// The plugins that need a controller are on:
/// - pytest-reportportal (`--reportportal`): its controller starts the launch
///   and pickles its service into each worker's `workerinput`
///   (`pytest_configure_node`); without one every worker KeyErrors at
///   configure.
/// - pytest-pytestrail (`--pytestrail`, or ini `pytestrail = true`): every
///   process that configures it creates and closes its own TestRail run; the
///   controller does both once.
fn controller_wanted(effective_args: &[String], ini: &[(String, Vec<String>)]) -> bool {
    ["--reportportal", "--pytestrail"]
        .iter()
        .any(|flag| session_flag_present(effective_args, flag))
        || ini.iter().any(|(key, value)| {
            key == "pytestrail"
                && value.first().is_some_and(|v| {
                    matches!(v.to_ascii_lowercase().as_str(), "true" | "1" | "yes" | "on")
                })
        })
}

/// A controller-side session alive for the whole pool run, as xdist's
/// controller is: it runs `pytest_configure` and `pytest_sessionstart`
/// without `workerinput` before any worker starts, then
/// `pytest_configure_node` per worker (the keys go to the workers through
/// [`Controller::input`]), and at [`Controller::finish`] replays the spool
/// and runs `pytest_sessionfinish`. Dropped unfinished (an error return),
/// it still ends its session, without the replay.
pub(super) struct Controller {
    child: Child,
    stdin: Option<ChildStdin>,
    /// The controller's stdout after its ready line, printed at the end.
    output: Option<std::thread::JoinHandle<Vec<u8>>>,
    pub(super) input: PathBuf,
}

impl Controller {
    /// Started and ready, when this pool run needs one. A controller that
    /// fails before it is ready is warned about; the run goes on without it.
    pub(super) fn start(
        python: &Path,
        pool: bool,
        scope: &Path,
        args: &[String],
        workers: usize,
        spool: Option<&Path>,
        sink: &mut Sink,
    ) -> Option<Self> {
        if !pool
            || !controller_wanted(
                &crate::incremental::cov_scope::effective_pytest_args(scope, args),
                &crate::config::discover(scope, &mut std::io::sink()).extra,
            )
        {
            return None;
        }
        let dir = crate::scratch::dir().join("controller");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).ok()?;
        let input = dir.join("workerinput.json");
        let mut command =
            crate::scheduling::worker::controller_command(python, &input, workers, spool, args);
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = match command.spawn() {
            Ok(c) => c,
            Err(e) => {
                sink.warn(&format!(
                    "rstest: could not start the controller session (--reportportal, --pytestrail): {e}"
                ));
                return None;
            }
        };
        let stdin = child.stdin.take();
        let mut stdout = BufReader::new(child.stdout.take()?);
        let mut line = String::new();
        loop {
            line.clear();
            match stdout.read_line(&mut line) {
                Ok(0) | Err(_) => {
                    drop(stdin);
                    let status = child.wait();
                    sink.warn(&format!(
                        "rstest: the controller session (--reportportal, --pytestrail) ended \
                         before the run ({}); workers start without it",
                        status.map_or_else(|e| e.to_string(), |s| s.to_string())
                    ));
                    return None;
                }
                Ok(_) if line.trim_end() == READY => break,
                // Output before the ready line (pytest's own is off).
                Ok(_) => sink.warn(line.trim_end()),
            }
        }
        let output = std::thread::spawn(move || {
            let mut rest = Vec::new();
            let _ = stdout.read_to_end(&mut rest);
            rest
        });
        Some(Self {
            child,
            stdin,
            output: Some(output),
            input,
        })
    }

    /// The run is over: replay `spool` into the session (when it has
    /// reports and `replay` holds), let it finish, and print its output after
    /// rstest's (on stderr when stdout is machine-read).
    fn finish(
        mut self,
        spool: Option<&Path>,
        replay: bool,
        run: &Run,
        to_stderr: bool,
        sink: &mut Sink,
    ) {
        let replay = replay && spool.is_some_and(|s| ready_to_replay(s, run, sink));
        if let Some(mut stdin) = self.stdin.take() {
            if replay {
                let _ = stdin.write_all(b"replay\n");
            }
        }
        let status = self.child.wait();
        let out = self
            .output
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        if to_stderr {
            let _ = std::io::stderr().write_all(&out);
        } else {
            let _ = sink.out().write_all(&out);
        }
        warn_on_exit(status, sink);
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        if self.output.is_some() {
            drop(self.stdin.take());
            let _ = self.child.wait();
            let _ = self.output.take().map(std::thread::JoinHandle::join);
        }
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
        // pytest-profiling: either flag alone turns it on.
        assert!(wanted(&sv(&["--profile"]), false));
        assert!(wanted(&sv(&["--profile-svg"]), false));
        assert!(wanted(&sv(&["tests"]), true));
        assert!(!wanted(&sv(&["tests", "-v"]), false));
        assert!(!wanted(&sv(&["--mdx"]), false));
    }

    #[test]
    fn controller_wanted_for_reportportal_and_pytestrail() {
        assert!(controller_wanted(&sv(&["--reportportal", "tests"]), &[]));
        assert!(controller_wanted(&sv(&["--pytestrail"]), &[]));
        assert!(!controller_wanted(&sv(&["--ctrf=r.json", "tests"]), &[]));
        assert!(!controller_wanted(&sv(&["--reportportalx"]), &[]));
        let ini = |v: &str| vec![("pytestrail".to_string(), sv(&[v]))];
        assert!(controller_wanted(&[], &ini("True")));
        assert!(!controller_wanted(&[], &ini("false")));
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
