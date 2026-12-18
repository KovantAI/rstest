//! `rstest mcp`: a Model Context Protocol server on stdio, so a coding agent
//! calls rstest as tools and gets structured results instead of parsing
//! terminal output. Newline-delimited JSON-RPC 2.0, tools only.
//!
//! Every tool call runs this same binary as a child process with the matching
//! JSON output (`--report-json`, `explain --json`, ...) and returns that
//! document. The child keeps the run pipeline's and pytest's prints off our
//! stdout, which is the protocol channel, and makes cancelling a call a kill.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{json, Map, Value};

/// Protocol revisions this server speaks, newest first. A tools-only server is
/// wire-compatible across them; clients older than 2025-06-18 ignore
/// `structuredContent` and read the text block.
const PROTOCOLS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// Failures returned with their `longrepr`; later ones list the id only, so a
/// suite-wide break doesn't flood the agent's context.
const FAILURES_WITH_TEXT: usize = 20;

/// Bytes of the child's stderr quoted when it produced no JSON.
const STDERR_TAIL: usize = 4000;

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

/// Running tool calls by request id (its JSON text), so a cancel can stop one.
type Inflight = Arc<Mutex<HashMap<String, Arc<Mutex<Child>>>>>;
type Out = Arc<Mutex<std::io::Stdout>>;

/// Serve until the client closes stdin. Returns the process exit code.
pub(crate) fn run_mcp() -> Result<i32> {
    let exe = std::env::current_exe().context("locating the rstest binary")?;
    let out: Out = Arc::new(Mutex::new(std::io::stdout()));
    let inflight: Inflight = Arc::default();
    let mut threads = Vec::new();
    for (seq, line) in std::io::stdin().lock().lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        match handle(&line) {
            Reply::Nothing => {}
            Reply::Now(msg) => send(&out, &msg),
            Reply::Cancel(key) => {
                // Removing it first tells the waiting thread not to reply:
                // the spec says a cancelled request gets no response.
                if let Some(child) = inflight.lock().unwrap().remove(&key) {
                    terminate(&mut child.lock().unwrap());
                }
            }
            Reply::Call { id, name, args } => {
                let work = crate::scratch::dir().join(format!("mcp-{seq}"));
                let call = match std::fs::create_dir_all(&work)
                    .map_err(|e| e.to_string())
                    .and_then(|()| plan(&name, &args, &work))
                {
                    Ok(call) => call,
                    Err(e) => {
                        send(&out, &error(id, INVALID_PARAMS, &e));
                        continue;
                    }
                };
                let (exe, out, inflight) = (exe.clone(), out.clone(), inflight.clone());
                threads.push(std::thread::spawn(move || {
                    let key = id.to_string();
                    if let Some(result) = execute(&exe, &call, &work, &key, &inflight) {
                        send(&out, &json!({"jsonrpc": "2.0", "id": id, "result": result}));
                    }
                    let _ = std::fs::remove_dir_all(&work);
                }));
            }
        }
    }
    // stdin closed: the client is gone. Stop what is still running.
    for (_, child) in inflight.lock().unwrap().drain() {
        terminate(&mut child.lock().unwrap());
    }
    for t in threads {
        let _ = t.join();
    }
    Ok(0)
}

#[derive(Debug, PartialEq)]
enum Reply {
    Nothing,
    Now(Value),
    Cancel(String),
    Call {
        id: Value,
        name: String,
        args: Map<String, Value>,
    },
}

/// One incoming line to what to do about it. Pure, so the protocol surface is
/// unit-tested without a process.
fn handle(line: &str) -> Reply {
    let Ok(msg) = serde_json::from_str::<Value>(line) else {
        return Reply::Now(error(Value::Null, PARSE_ERROR, "parse error"));
    };
    let id = msg.get("id").cloned();
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        // We send no requests, so a client response is never expected; anything
        // else without a method is malformed.
        let is_response = msg.get("result").is_some() || msg.get("error").is_some();
        return match id {
            Some(id) if !is_response => Reply::Now(error(id, INVALID_REQUEST, "missing method")),
            _ if msg.is_object() => Reply::Nothing,
            _ => Reply::Now(error(
                Value::Null,
                INVALID_REQUEST,
                "expected one JSON-RPC object",
            )),
        };
    };
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let Some(id) = id else {
        // A notification: never answered.
        return match (method, params.get("requestId")) {
            ("notifications/cancelled", Some(rid)) => Reply::Cancel(rid.to_string()),
            _ => Reply::Nothing,
        };
    };
    let result = match method {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(Value::as_str);
            let version = asked
                .filter(|v| PROTOCOLS.contains(v))
                .unwrap_or(PROTOCOLS[0]);
            json!({
                "protocolVersion": version,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "rstest", "version": env!("CARGO_PKG_VERSION")},
                "instructions": INSTRUCTIONS,
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({"tools": tools()}),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Reply::Now(error(id, INVALID_PARAMS, "tools/call needs a tool name"));
            };
            let args = match params.get("arguments") {
                None | Some(Value::Null) => Map::new(),
                Some(Value::Object(m)) => m.clone(),
                Some(_) => {
                    return Reply::Now(error(id, INVALID_PARAMS, "arguments must be an object"))
                }
            };
            return Reply::Call {
                id,
                name: name.to_string(),
                args,
            };
        }
        other => {
            return Reply::Now(error(
                id,
                METHOD_NOT_FOUND,
                &format!("unknown method {other}"),
            ))
        }
    };
    Reply::Now(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn send(out: &Out, msg: &Value) {
    // A write error means the client is gone; the read loop ends on its own.
    let mut out = out.lock().unwrap();
    let _ = serde_json::to_writer(&mut *out, msg);
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

const INSTRUCTIONS: &str = "rstest is a fast, parallel, pytest-compatible test runner. \
Use `run` to run tests (it returns counts and only the failures, with tracebacks), \
`explain` for one test's history without running it, `flaky` to rank flaky tests, \
`bisect` to find the earlier test that makes a test fail only after it, and `replay` \
to re-run the last parallel schedule so a parallel-only failure reproduces.";

fn tools() -> Value {
    let nodeid = json!({"type": "string", "description": "pytest nodeid, e.g. tests/test_x.py::test_y[param]"});
    let read_only = json!({"readOnlyHint": true, "openWorldHint": false});
    json!([
        {
            "name": "run",
            "title": "Run tests",
            "description": "Run the test suite or a selection and return the exit status, outcome counts, and \
    the failed tests with their failure text. Passing tests are not listed. Runs in parallel by default.",
            "inputSchema": {"type": "object", "properties": {
                "paths": {"type": "array", "items": {"type": "string"}, "description": "test files, directories or nodeids; omit for the whole suite"},
                "keyword": {"type": "string", "description": "pytest -k expression"},
                "marker": {"type": "string", "description": "pytest -m expression"},
                "last_failed": {"type": "boolean", "description": "re-run only the tests that failed last run (--lf)"},
                "changed": {"type": ["boolean", "string"], "description": "true: only tests affected by uncommitted changes; a git revision: affected by changes since it (--changed)"},
                "workers": {"type": ["integer", "string"], "description": "worker count, 0 for one byte-exact pytest process, or \"auto\" (default)"},
                "doctor": {"type": "boolean", "description": "also return the doctor analysis: wait-bound tests, parallel floor, fixture hotspots"}
            }},
            "annotations": {"readOnlyHint": false, "destructiveHint": false, "openWorldHint": true}
        },
        {
            "name": "explain",
            "title": "Explain a test",
            "description": "One test's dossier from rstest's caches, without running it: last duration, \
    pass/fail and flake history, last-green outcome, and the files it covers.",
            "inputSchema": {"type": "object", "properties": {"nodeid": nodeid}, "required": ["nodeid"]},
            "annotations": read_only
        },
        {
            "name": "flaky",
            "title": "Rank flaky tests",
            "description": "Rank the suite's flaky tests from the run history, without running anything.",
            "inputSchema": {"type": "object", "properties": {
                "top": {"type": "integer", "minimum": 0, "description": "how many to return, 0 for all (default 20)"}
            }},
            "annotations": read_only
        },
        {
            "name": "bisect",
            "title": "Find the polluting test",
            "description": "For a test that fails only when run after other tests, find the minimal set of \
    earlier tests that makes it fail, and a command that reproduces it. Slow: runs the suite many times.",
            "inputSchema": {"type": "object", "properties": {"nodeid": nodeid}, "required": ["nodeid"]},
            "annotations": {"readOnlyHint": false, "destructiveHint": false, "openWorldHint": true}
        },
        {
            "name": "replay",
            "title": "Replay a parallel run",
            "description": "Re-run a recorded parallel schedule (same tests on the same workers in the same \
    order) so a failure that only happens in parallel reproduces. Returns the same shape as run.",
            "inputSchema": {"type": "object", "properties": {
                "run_id": {"type": "string", "description": "recorded run id under .rstest_cache/replay/; omit for the latest"},
                "journal": {"type": "string", "description": "path to a journal file, e.g. a CI artifact's latest.json"}
            }},
            "annotations": {"readOnlyHint": false, "destructiveHint": false, "openWorldHint": true}
        }
    ])
}

/// How to turn a finished child into the tool's result.
#[derive(Debug, PartialEq)]
enum Doc {
    /// The JSON the child printed on stdout.
    Stdout,
    /// A `--report-json` file, summarized; with the doctor JSON when asked.
    Report { doctor: bool },
    /// The `--bisect-json` file as is.
    Bisect,
}

#[derive(Debug, PartialEq)]
struct Call {
    argv: Vec<String>,
    doc: Doc,
}

/// A tool call to the child's argv. Every value is checked here: the argv is
/// built from typed arguments, never passed through, and a value that would
/// parse as a flag is refused.
fn plan(name: &str, args: &Map<String, Value>, work: &Path) -> Result<Call, String> {
    let file = |f: &str| work.join(f).to_string_lossy().into_owned();
    let s = |v: &str| v.to_string();
    let call = match name {
        "explain" => Call {
            argv: vec![
                s("explain"),
                operand(args, "nodeid")?.ok_or("nodeid is required")?,
                s("--json"),
            ],
            doc: Doc::Stdout,
        },
        "flaky" => {
            let top = match args.get("top") {
                None => 20,
                Some(v) => v.as_u64().ok_or("top must be a non-negative integer")?,
            };
            Call {
                argv: vec![s("flaky"), s("--top"), top.to_string(), s("--json")],
                doc: Doc::Stdout,
            }
        }
        "bisect" => Call {
            argv: vec![
                s("bisect"),
                operand(args, "nodeid")?.ok_or("nodeid is required")?,
                s("--bisect-json"),
                file("bisect.json"),
            ],
            doc: Doc::Bisect,
        },
        "replay" => {
            let mut argv = vec![s("--report-json"), file("report.json"), s("replay")];
            if let Some(j) = operand(args, "journal")? {
                argv.extend([s("--journal"), j]);
            } else if let Some(r) = operand(args, "run_id")? {
                argv.push(r);
            }
            Call {
                argv,
                doc: Doc::Report { doctor: false },
            }
        }
        "run" => {
            let mut argv = vec![s("--report-json"), file("report.json")];
            let doctor = flag(args, "doctor")?;
            if doctor {
                argv.extend([s("--doctor-json"), file("doctor.json")]);
            }
            match args.get("workers") {
                None => {}
                Some(v) => {
                    let n = match v {
                        Value::Number(n) => n.to_string(),
                        Value::String(n) => n.clone(),
                        _ => return Err("workers must be an integer or \"auto\"".into()),
                    };
                    if !crate::config::is_valid_numprocesses(&n) {
                        return Err(format!(
                            "workers: expected {}",
                            crate::config::NUMPROCESSES_EXPECTED
                        ));
                    }
                    argv.extend([s("-n"), n]);
                }
            }
            if flag(args, "last_failed")? {
                argv.push(s("--lf"));
            }
            match args.get("changed") {
                None | Some(Value::Bool(false)) => {}
                Some(Value::Bool(true)) => argv.push(s("--changed")),
                Some(_) => argv.push(format!("--changed={}", operand(args, "changed")?.unwrap())),
            }
            if let Some(k) = operand(args, "keyword")? {
                argv.extend([s("-k"), k]);
            }
            if let Some(m) = operand(args, "marker")? {
                argv.extend([s("-m"), m]);
            }
            match args.get("paths") {
                None => {}
                Some(Value::Array(paths)) => {
                    for p in paths {
                        argv.push(checked("paths", p)?);
                    }
                }
                Some(_) => return Err("paths must be an array of strings".into()),
            }
            Call {
                argv,
                doc: Doc::Report { doctor },
            }
        }
        other => return Err(format!("unknown tool {other}")),
    };
    Ok(call)
}

/// An optional string argument used as an operand: refused if it would read
/// as a flag.
fn operand(args: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    args.get(key).map(|v| checked(key, v)).transpose()
}

fn checked(key: &str, v: &Value) -> Result<String, String> {
    match v.as_str() {
        Some("") => Err(format!("{key} must not be empty")),
        Some(s) if s.starts_with('-') => Err(format!("{key} must not start with '-': {s}")),
        Some(s) => Ok(s.to_string()),
        None => Err(format!("{key} must be a string")),
    }
}

fn flag(args: &Map<String, Value>, key: &str) -> Result<bool, String> {
    match args.get(key) {
        None => Ok(false),
        Some(v) => v.as_bool().ok_or(format!("{key} must be a boolean")),
    }
}

/// Run the child and build the `tools/call` result. `None` when the call was
/// cancelled while running (it gets no response).
fn execute(exe: &Path, call: &Call, work: &Path, key: &str, inflight: &Inflight) -> Option<Value> {
    let (stdout, stderr) = (work.join("stdout"), work.join("stderr"));
    let spawned = File::create(&stdout).and_then(|o| {
        let e = File::create(&stderr)?;
        // stdin is the protocol stream: the child must never read it.
        Command::new(exe)
            .args(&call.argv)
            .stdin(Stdio::null())
            .stdout(o)
            .stderr(e)
            .spawn()
    });
    let child = match spawned {
        Ok(c) => Arc::new(Mutex::new(c)),
        Err(e) => return Some(tool_error(&format!("could not start rstest: {e}"))),
    };
    inflight
        .lock()
        .unwrap()
        .insert(key.to_string(), child.clone());
    // ponytail: polls every 50ms so a cancel can take the lock; a pidfd /
    // waitid wait would avoid the wakeups if that ever shows up in a profile.
    let status = loop {
        match child.lock().unwrap().try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {}
            Err(e) => break Err(e),
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    // Gone from the map means a cancel took it: no response.
    inflight.lock().unwrap().remove(key)?;
    let status = match status {
        Ok(s) => s,
        Err(e) => return Some(tool_error(&format!("waiting for rstest: {e}"))),
    };
    let read = |p: &Path| -> Option<Value> { serde_json::from_slice(&std::fs::read(p).ok()?).ok() };
    let doc = match &call.doc {
        Doc::Stdout => read(&stdout),
        Doc::Bisect => read(&work.join("bisect.json")),
        Doc::Report { doctor } => read(&work.join("report.json")).map(|r| {
            let mut v = summarize(&r);
            if *doctor {
                v["doctor"] = read(&work.join("doctor.json")).unwrap_or(Value::Null);
            }
            v
        }),
    };
    Some(match doc {
        Some(doc) => json!({
            "content": [{"type": "text", "text": doc.to_string()}],
            "structuredContent": doc,
        }),
        None => {
            let err = std::fs::read(&stderr).unwrap_or_default();
            let err = String::from_utf8_lossy(&err);
            let mut tail = err.trim_end();
            if tail.len() > STDERR_TAIL {
                let mut at = tail.len() - STDERR_TAIL;
                while !tail.is_char_boundary(at) {
                    at += 1;
                }
                tail = &tail[at..];
            }
            tool_error(&format!(
                "rstest {} exited with {} and wrote no result:\n{tail}",
                call.argv.join(" "),
                status.code().map_or("a signal".into(), |c| c.to_string())
            ))
        }
    })
}

/// A tool that could not do its job. Reported as a result with `isError`, not a
/// JSON-RPC error, so the agent sees the message and can correct the call.
fn tool_error(msg: &str) -> Value {
    json!({"content": [{"type": "text", "text": msg}], "isError": true})
}

/// Ask a running child to stop. SIGTERM on Unix lets rstest stop its workers
/// and clean up; elsewhere the only option is a kill.
fn terminate(child: &mut Child) {
    #[cfg(unix)]
    {
        // SAFETY: plain kill(2) on a pid we spawned and have not reaped.
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill();
    }
}

/// A report-json document cut down to what an agent acts on: the verdict, the
/// counts, and the failures. Passing tests are left out.
fn summarize(report: &Value) -> Value {
    let meta = &report["meta"];
    let mut failures = Vec::new();
    let mut flaky = Vec::new();
    let mut quarantined = Vec::new();
    let tests = report["tests"].as_object().into_iter().flatten();
    for (nodeid, t) in tests {
        if t["flaky"] == true {
            flaky.push(nodeid.clone());
        }
        let failed: Vec<&str> = ["setup", "call", "teardown"]
            .into_iter()
            .filter(|p| t[p] == "failed")
            .collect();
        if failed.is_empty() {
            continue;
        }
        if t["quarantined"] == true {
            quarantined.push(nodeid.clone());
            continue;
        }
        let mut f = json!({"nodeid": nodeid, "when": failed});
        if let Some(line) = t["lineno"].as_u64() {
            f["line"] = json!(line + 1); // report-json is 0-based
        }
        if t["crashed"] == true {
            f["crashed"] = json!(true);
        }
        if failures.len() < FAILURES_WITH_TEXT {
            if let Some(text) = t.get("longrepr") {
                f["longrepr"] = text.clone();
            }
        }
        failures.push(f);
    }
    let truncated = failures.len() > FAILURES_WITH_TEXT;
    let mut out = json!({
        "exitstatus": meta["exitstatus"],
        "counts": meta["counts"],
        "duration_seconds": meta["duration_seconds"],
        "failures": failures,
    });
    if truncated {
        out["note"] = json!(format!(
            "failure text is included for the first {FAILURES_WITH_TEXT} failures only; \
run again with those paths to see the rest"
        ));
    }
    // `failure_groups`: failures sharing one cause, so a broken helper reads as
    // one problem. `collect_error_reprs`: why each `collect_errors` file failed.
    for (key, v) in [
        ("failure_groups", report["failure_groups"].clone()),
        ("collect_errors", report["collect_errors"].clone()),
        ("collect_error_reprs", report["collect_error_reprs"].clone()),
        ("flaky", json!(flaky)),
        ("quarantined", json!(quarantined)),
    ] {
        let present = match &v {
            Value::Array(a) => !a.is_empty(),
            Value::Object(m) => !m.is_empty(),
            _ => false,
        };
        if present {
            out[key] = v;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now(line: &str) -> Value {
        match handle(line) {
            Reply::Now(v) => v,
            other => panic!("expected an immediate reply, got {other:?}"),
        }
    }

    fn args(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn initialize_negotiates_the_version() {
        let r = now(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#,
        );
        assert_eq!(r["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(r["result"]["serverInfo"]["name"], "rstest");
        assert!(r["result"]["capabilities"]["tools"].is_object());
        // An unknown revision gets our newest; the client decides whether to go on.
        let r = now(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#,
        );
        assert_eq!(r["result"]["protocolVersion"], PROTOCOLS[0]);
    }

    #[test]
    fn protocol_errors() {
        assert_eq!(now("{nope")["error"]["code"], PARSE_ERROR);
        assert_eq!(now("[1,2]")["error"]["code"], INVALID_REQUEST);
        assert_eq!(
            now(r#"{"jsonrpc":"2.0","id":7}"#)["error"]["code"],
            INVALID_REQUEST
        );
        let r = now(r#"{"jsonrpc":"2.0","id":"a","method":"resources/list"}"#);
        assert_eq!(
            (r["id"].clone(), r["error"]["code"].clone()),
            (json!("a"), json!(METHOD_NOT_FOUND))
        );
        let r = now(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"run","arguments":[1]}}"#,
        );
        assert_eq!(r["error"]["code"], INVALID_PARAMS);
    }

    #[test]
    fn notifications_and_responses_get_no_reply() {
        assert_eq!(
            handle(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#),
            Reply::Nothing
        );
        assert_eq!(
            handle(r#"{"jsonrpc":"2.0","id":3,"result":{}}"#),
            Reply::Nothing
        );
        assert_eq!(
            handle(
                r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":5}}"#
            ),
            Reply::Cancel("5".into())
        );
        // A string id keys the same way the call's id does (its JSON text).
        assert_eq!(
            handle(
                r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"5"}}"#
            ),
            Reply::Cancel(json!("5").to_string())
        );
    }

    #[test]
    fn tools_list_names_every_planned_tool() {
        let r = now(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#);
        let work = Path::new("/w");
        for t in r["result"]["tools"].as_array().unwrap() {
            let name = t["name"].as_str().unwrap();
            assert_eq!(t["inputSchema"]["type"], "object", "{name}");
            // Every listed tool plans with its required arguments.
            let a = if name == "explain" || name == "bisect" {
                args(json!({"nodeid": "t.py::x"}))
            } else {
                Map::new()
            };
            plan(name, &a, work).unwrap_or_else(|e| panic!("{name}: {e}"));
        }
    }

    #[test]
    fn plan_builds_argv_from_typed_args() {
        let work = Path::new("/w");
        let c = plan(
            "run",
            &args(
                json!({"paths": ["tests/a.py::t"], "keyword": "not slow", "marker": "unit",
                         "last_failed": true, "workers": 0, "changed": "main", "doctor": true}),
            ),
            work,
        )
        .unwrap();
        let w = |f: &str| work.join(f).to_string_lossy().into_owned();
        assert_eq!(
            c.argv,
            [
                "--report-json",
                &w("report.json"),
                "--doctor-json",
                &w("doctor.json"),
                "-n",
                "0",
                "--lf",
                "--changed=main",
                "-k",
                "not slow",
                "-m",
                "unit",
                "tests/a.py::t",
            ]
        );
        assert_eq!(c.doc, Doc::Report { doctor: true });
        assert!(plan("run", &args(json!({"changed": true})), work)
            .unwrap()
            .argv
            .contains(&"--changed".into()));
        let c = plan("replay", &args(json!({"run_id": "r1"})), work).unwrap();
        assert_eq!(c.argv[2..], ["replay", "r1"]);
        let c = plan("explain", &args(json!({"nodeid": "t.py::x[a-b]"})), work).unwrap();
        assert_eq!(c.argv, ["explain", "t.py::x[a-b]", "--json"]);
    }

    #[test]
    fn plan_refuses_flag_injection_and_bad_types() {
        let work = Path::new("/w");
        for (tool, a) in [
            ("explain", json!({"nodeid": "--rootdir=/"})),
            ("explain", json!({})),
            ("bisect", json!({"nodeid": ""})),
            ("run", json!({"paths": ["-p", "evil"]})),
            ("run", json!({"paths": "tests"})),
            ("run", json!({"keyword": "-x"})),
            ("run", json!({"changed": "--upload-pack=x"})),
            ("run", json!({"workers": "lots"})),
            ("run", json!({"last_failed": "yes"})),
            ("replay", json!({"journal": "-x"})),
            ("flaky", json!({"top": -1})),
            ("nope", json!({})),
        ] {
            assert!(
                plan(tool, &args(a.clone()), work).is_err(),
                "{tool} {a} was accepted"
            );
        }
    }

    #[test]
    fn summarize_keeps_failures_and_drops_passes() {
        let report = json!({
            "meta": {"exitstatus": 1, "counts": {"passed": 1, "failed": 2}, "duration_seconds": 1.5},
            "collect_errors": [],
            "tests": {
                "t.py::ok": {"setup": "passed", "call": "passed", "teardown": "passed"},
                "t.py::bad": {"setup": "passed", "call": "failed", "lineno": 3, "longrepr": "assert 1 == 2"},
                "t.py::q": {"call": "failed", "quarantined": true, "longrepr": "x"},
                "t.py::f": {"call": "passed", "flaky": true},
                "t.py::td": {"call": "passed", "teardown": "failed", "crashed": true},
            }
        });
        let s = summarize(&report);
        assert_eq!(s["exitstatus"], 1);
        assert_eq!(s["counts"]["failed"], 2);
        assert_eq!(
            s["failures"],
            json!([
                {"nodeid": "t.py::bad", "when": ["call"], "line": 4, "longrepr": "assert 1 == 2"},
                {"nodeid": "t.py::td", "when": ["teardown"], "crashed": true},
            ])
        );
        assert_eq!(s["quarantined"], json!(["t.py::q"]));
        assert_eq!(s["flaky"], json!(["t.py::f"]));
        assert!(s.get("collect_errors").is_none() && s.get("note").is_none());
    }

    #[test]
    fn summarize_caps_failure_text() {
        let tests: Map<String, Value> = (0..FAILURES_WITH_TEXT + 5)
            .map(|i| {
                (
                    format!("t.py::t{i:03}"),
                    json!({"call": "failed", "longrepr": "boom"}),
                )
            })
            .collect();
        let s = summarize(&json!({"meta": {}, "tests": tests}));
        let f = s["failures"].as_array().unwrap();
        assert_eq!(f.len(), FAILURES_WITH_TEXT + 5);
        assert_eq!(
            f.iter().filter(|f| f.get("longrepr").is_some()).count(),
            FAILURES_WITH_TEXT
        );
        assert!(s["note"].is_string());
    }

    #[test]
    fn summarize_keeps_shared_causes_and_collect_tracebacks() {
        // Dozens of failures from one broken helper read as one cause, and a
        // module that failed to import says why, not just which file.
        let groups = json!([{"exception": "KeyError", "message": "'db'", "at": "conftest.py:9",
                             "count": 2, "nodeids": ["t.py::a", "t.py::b"]}]);
        let reprs = json!({"tests/test_broken.py": "ImportError: no module named nope"});
        let s = summarize(&json!({
            "meta": {"exitstatus": 1},
            "tests": {},
            "collect_errors": ["tests/test_broken.py"],
            "collect_error_reprs": reprs,
            "failure_groups": groups,
        }));
        assert_eq!(s["failure_groups"], groups);
        assert_eq!(s["collect_errors"], json!(["tests/test_broken.py"]));
        assert_eq!(s["collect_error_reprs"], reprs);
        // Absent upstream stays absent, not null.
        let s = summarize(&json!({"meta": {}, "tests": {}, "collect_error_reprs": {}}));
        assert!(s.get("failure_groups").is_none() && s.get("collect_error_reprs").is_none());
    }
}
