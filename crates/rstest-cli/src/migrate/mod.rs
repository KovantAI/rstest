//! `migrate-check` and `try`: the pytest→rstest onboarding preflights.
//!
//! This file owns the run-snapshot model (`Outcomes`/`Rec`/`Phase`) and the
//! child-session runner shared by both commands. [`classify`] owns the two
//! classifiers (unstable ids, parallel-only failures); [`check`] is the
//! `migrate-check` orchestrator; [`try_cmd`] is the `try` parity+speed run; [`evaluate`] adds
//! the xdist and cold/warm legs and a markdown report;
//! [`xdist_removal`] is the uninstall-pytest-xdist readiness check.

pub(crate) mod audit;
pub(crate) mod bisect;
pub(crate) mod check;
mod classify;
mod evaluate;
pub(crate) mod plugin_check;
mod try_cmd;
mod xdist_fix;
pub(crate) mod xdist_removal;
mod xdist_scan;

pub use audit::{not_run_doc as audit_not_run_doc, run_audit};
pub use bisect::{run_bisect, write_error_json as write_bisect_error_json};
pub use check::run_migrate_check;
pub use evaluate::run_evaluate;
pub use plugin_check::run_plugin_check;
pub use try_cmd::run_try;
pub use xdist_removal::run_xdist_removal_check;

use std::path::Path;
use std::sync::OnceLock;

use anyhow::Result;
use regex::Regex;

use crate::proto;
use crate::scheduling::worker;

/// Per-test record from a run snapshot: pass/fail plus timing (for the
/// wait-bound / wall-clock signal). A test absent from a run isn't in the map.
pub(super) type Outcomes = std::collections::BTreeMap<String, Rec>;

#[derive(Clone, Copy)]
pub(super) struct Rec {
    pub phase: Phase,
    pub wall: f64,        // call-phase wall seconds
    pub cpu: Option<f64>, // call-phase cpu seconds (only with doctor instrumentation)
    /// A shared resource the failure's error text names (see [`Resource`]).
    pub resource: Option<Resource>,
}

/// A resource parallel workers commonly fight over, recognized from a
/// failure's error text, with the established pytest plugin (and the
/// no-plugin fallback) that gives each worker its own.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Resource {
    /// A fixed port another worker already bound.
    Port,
    /// One database (or schema) shared by every worker.
    Database,
    /// One home directory (`~/.config`, `~/.cache`) shared by every worker.
    Home,
}

impl Resource {
    /// The resource a failure's text points at, if any.
    pub(super) fn of(text: &str) -> Option<Resource> {
        static RES: OnceLock<[(Resource, Regex); 3]> = OnceLock::new();
        let res = RES.get_or_init(|| {
            [
                (
                    Resource::Port,
                    Regex::new(r"(?i)address already in use|EADDRINUSE|\[Errno (?:48|98)\]|WinError 10048")
                        .unwrap(),
                ),
                (
                    Resource::Database,
                    Regex::new(
                        r#"(?i)database "?[\w.-]+"? already exists|is being accessed by other users|database is locked|relation "[^"]+" already exists"#,
                    )
                    .unwrap(),
                ),
                (
                    Resource::Home,
                    Regex::new(r"[/\\]\.(?:config|cache|local)[/\\]").unwrap(),
                ),
            ]
        });
        res.iter()
            .find(|(_, re)| re.is_match(text))
            .map(|(r, _)| *r)
    }

    /// One line naming the cause and the fix.
    pub(super) fn hint(self) -> &'static str {
        match self {
            Resource::Port => {
                "a fixed port: workers collide on it; bind port 0 instead \
                 (pytest-asyncio's unused_tcp_port fixture does it)"
            }
            Resource::Database => {
                "one shared database: give each worker its own (pytest-postgresql and \
                 pytest-django do it per worker; or suffix the name with the worker_id fixture)"
            }
            Resource::Home => {
                "one shared home directory: isolate it per test (pytest-home's tmp_home_dir \
                 fixture, or monkeypatch HOME to tmp_path)"
            }
        }
    }
}

impl Rec {
    /// Wait-bound: spent its time blocked, not computing - the signature of a
    /// wall-clock/timeout test. Needs cpu data (doctor) and a non-trivial wall.
    pub(super) fn wait_bound(&self) -> bool {
        matches!(self.cpu, Some(c) if self.wall >= 0.05 && c < 0.5 * self.wall)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Phase {
    Pass,
    Fail, // failed or errored in any phase
    /// Skipped (or xfailed) in some phase, failed in none: it didn't run, so
    /// a skip on one side and a pass on the other is a difference.
    Skip,
}

/// Build the per-test [`Outcomes`] map from a run's `--report-json` document
/// (its top-level `tests` object). `with_cpu` pulls each test's call-phase cpu
/// time (present only under doctor instrumentation, for the wait-bound signal);
/// pass `false` when the run carried none. Returns `None` when the document has
/// no `tests` object.
pub(super) fn parse_outcomes(doc: &serde_json::Value, with_cpu: bool) -> Option<Outcomes> {
    let tests = doc.get("tests")?.as_object()?;
    let mut out = Outcomes::new();
    for (nodeid, entry) in tests {
        out.insert(
            nodeid.clone(),
            Rec {
                phase: if is_fail(entry) {
                    Phase::Fail
                } else if is_skip(entry) {
                    Phase::Skip
                } else {
                    Phase::Pass
                },
                wall: entry
                    .get("duration")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0),
                cpu: with_cpu
                    .then(|| entry.get("cpu").and_then(|v| v.as_f64()))
                    .flatten(),
                resource: entry
                    .get("longrepr")
                    .and_then(|v| v.as_str())
                    .and_then(Resource::of),
            },
        );
    }
    Some(out)
}

/// The tests whose failure text names a shared resource (see [`Resource`]).
pub(super) fn resources(par: &Outcomes) -> std::collections::BTreeMap<String, Resource> {
    par.iter()
        .filter_map(|(id, r)| r.resource.map(|res| (id.clone(), res)))
        .collect()
}

pub(super) fn is_fail(entry: &serde_json::Value) -> bool {
    ["setup", "call", "teardown"].iter().any(|p| {
        matches!(
            entry.get(p).and_then(|v| v.as_str()),
            Some("failed") | Some("error")
        )
    })
}

fn is_skip(entry: &serde_json::Value) -> bool {
    ["setup", "call", "teardown"]
        .iter()
        .any(|p| entry.get(p).and_then(|v| v.as_str()) == Some("skipped"))
}

/// The test file of a nodeid (everything before the first `::`).
pub(super) fn file_of(nodeid: &str) -> &str {
    crate::text::nodeid_file(nodeid)
}

/// `-n` for a check's parallel pass: a real pool of at least 2 workers, never
/// `auto` (which a single-file or short cached suite resolves to 1).
pub(super) fn parallel_n() -> String {
    crate::run::check_workers().to_string()
}

/// Run one full session in a child rstest process with the given config flags
/// (e.g. `["-n","0"]`), capture per-test pass/fail from its `--report-json`.
/// `python` is pinned with `--python`: the child would otherwise re-resolve an
/// interpreter from the environment and could land on a different one than
/// the parent collected with.
///
/// `config` is rstest's own flags; `args` go to pytest verbatim, after `--`, so
/// an rstest flag among them (`--reruns`, `-n`) can't change how the child
/// runs. Reruns are pinned off: a `[tool.rstest] reruns` would route `-n 0`
/// through the one-worker pool (which reorders by the duration cache) and a
/// passing rerun would hide the very failure the preflight is looking for.
pub(super) fn run_session(python: &Path, config: &[&str], args: &[String]) -> Result<Outcomes> {
    Ok(run_session_report(python, config, args)?.unwrap_or_default())
}

/// [`run_session`], but `None` when the child wrote no report at all (it
/// refused to dispatch or crashed), as opposed to `Some` of an empty map for a
/// run that finished with zero tests selected.
pub(super) fn run_session_report(
    python: &Path,
    config: &[&str],
    args: &[String],
) -> Result<Option<Outcomes>> {
    Ok(run_session_capture(python, config, args)?.0)
}

/// [`run_session_report`] plus the child's stderr, for callers that explain a
/// session that never started (a pytest usage error, a plugin validation
/// error) instead of just reporting it produced no outcomes.
pub(super) fn run_session_capture(
    python: &Path,
    config: &[&str],
    args: &[String],
) -> Result<(Option<Outcomes>, String)> {
    let exe = std::env::current_exe()?;
    let seq = run_session_seq();
    let tmp = crate::scratch::dir().join(format!("migrate-{seq}.json"));
    // stderr goes to a file, not a pipe: a pipe is only drained at EOF, which a
    // leaked grandchild (a server a test never stopped) holding the inherited
    // fd would never send, hanging the call after the child itself exited.
    let err_path = crate::scratch::dir().join(format!("migrate-{seq}.stderr"));
    let err_file = std::fs::File::create(&err_path)?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--python")
        .arg(python)
        .args(config)
        .arg("--report-json")
        .arg(&tmp)
        // worker instrumentation adds per-test cpu time (cheap) so the
        // classifier can tell a wait-bound (wall-clock) failure from a real
        // co-location/isolation one. A hidden flag, never an env var, so a
        // user's environment can't turn it on for ordinary runs.
        .arg("--instrument-workers")
        // worker-timeout: a fixed-port / deadlock test (httpx, werkzeug) would
        // otherwise hang the preflight; the stuck test becomes a failure.
        .args(["--worker-timeout", "120"])
        // dots off-tty keeps the child quiet & byte-stable; we discard stdout.
        .args(["--output", "dots"])
        .args(["--reruns", "0"])
        .arg("--")
        .arg("-q")
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(err_file);
    cmd.status()?; // non-zero is expected when tests fail; the snapshot is truth
    let stderr = std::fs::read(&err_path).unwrap_or_default();
    let _ = std::fs::remove_file(&err_path);
    let out = std::fs::read_to_string(&tmp)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|doc| parse_outcomes(&doc, true));
    let _ = std::fs::remove_file(&tmp);
    Ok((out, String::from_utf8_lossy(&stderr).into_owned()))
}

pub(super) fn run_session_seq() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::Relaxed)
}

/// One fresh collect-only session -> the collected nodeids in session order.
pub(super) fn collect_ids(python: &Path, args: &[String]) -> Result<Vec<String>> {
    Ok(collect_session(python, args)?.ids)
}

/// A collect-only session: the nodeids plus pytest's own view of its roots.
pub(super) struct Collected {
    pub ids: Vec<String>,
    /// pytest's rootdir, the base every nodeid is relative to.
    pub rootdir: Option<String>,
    /// `config.args_source`: "args", "invocation_dir" or "testpaths".
    pub args_source: Option<String>,
    /// Absolute roots a no-arg run from the rootdir would collect.
    pub root_args: Vec<String>,
    /// The config file pytest loaded, when any.
    pub inifile: Option<String>,
    /// Active cache-driven order flags (`--nf`, `--ff`, `--lf`, `--sw`, ...).
    pub order_flags: Vec<String>,
    /// The conftest cutoff pytest used (absolute).
    pub confcutdir: Option<String>,
}

/// One fresh collect-only session -> [`Collected`].
pub(super) fn collect_session(python: &Path, args: &[String]) -> Result<Collected> {
    // Full id+location payload from pytest_collection_finish (single session).
    // The lone worker ships ids; params ride its env, not process set_var.
    let env = worker::WorkerEnv {
        run_uid: std::env::var("RSTEST_RUN_UID")
            .unwrap_or_else(|_| format!("migrate-{}", std::process::id())),
        doctor: false,
        timeout: None,
        leakcheck: false,
        warm: None,
        dead_master_scan: false,
        track_inputs: false,
        send_ids: true,
        debug_port: None,
        stream_output: false,
        junitxml: None,
        reruns: false,
        quarantine: None,
        network: None,
        shared_fixtures: Vec::new(),
        report_spool: None,
        controller_input: None,
    };
    let mut collect_args = args.to_vec();
    if !collect_args
        .iter()
        .any(|a| a == "--collect-only" || a == "--co")
    {
        collect_args.push("--collect-only".into());
    }
    let mut w = worker::Worker::spawn_with_io(python, None, worker::Stdio::Null, &env)?;
    w.send(&proto::Command::RunItemsSession { args: collect_args })?;
    let mut out = Collected {
        ids: Vec::new(),
        rootdir: None,
        args_source: None,
        root_args: Vec::new(),
        inifile: None,
        order_flags: Vec::new(),
        confcutdir: None,
    };
    loop {
        match w.recv()? {
            proto::Event::CollectionDone {
                ids: Some(i),
                rootdir,
                args_source,
                root_args,
                inifile,
                order_flags,
                confcutdir,
                ..
            } => {
                out.ids = i;
                out.rootdir = rootdir;
                out.args_source = args_source;
                out.root_args = root_args.unwrap_or_default();
                out.inifile = inifile;
                out.order_flags = order_flags.unwrap_or_default();
                out.confcutdir = confcutdir;
            }
            proto::Event::Done { .. } => break,
            _ => {}
        }
    }
    w.shutdown()?;
    Ok(out)
}

#[cfg(test)]
mod tests;
