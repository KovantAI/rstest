//! End-to-end tests for `rstest mcp`: drive the real binary over stdio as an
//! agent would (initialize, list tools, call them, cancel one) and assert the
//! JSON-RPC replies.
//!
//! The protocol and `explain` tests need no python. The `run` and cancel tests
//! need a python with pytest and the rstest worker and skip cleanly otherwise
//! (`RSTEST_TEST_VENV=/path/to/venv cargo test -p rstest-cli --test mcp`).

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

mod common;

struct Server {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Server {
    fn start(dir: &Path, venv: &Option<PathBuf>) -> Server {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rstest"));
        cmd.arg("mcp")
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if let Some(v) = venv {
            let path = std::env::var("PATH").unwrap_or_default();
            cmd.env("VIRTUAL_ENV", v)
                .env("PATH", format!("{}:{path}", v.join("bin").display()));
        }
        cmd.env("PYTHONPATH", common::pythonpath_with_worker(None));
        let mut child = cmd.spawn().expect("start rstest mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut s = Server {
            child,
            stdin,
            stdout,
        };
        let r = s.request(
            0,
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}),
        );
        assert_eq!(r["result"]["protocolVersion"], "2025-06-18", "{r}");
        s.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        s
    }

    fn send(&mut self, msg: Value) {
        writeln!(self.stdin, "{msg}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn recv(&mut self) -> Value {
        let mut line = String::new();
        assert!(
            self.stdout.read_line(&mut line).unwrap() > 0,
            "server closed stdout"
        );
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("not JSON ({e}): {line:?}"))
    }

    fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let r = self.recv();
        assert_eq!(r["id"], id, "{r}");
        r
    }

    fn call(&mut self, id: u64, tool: &str, args: Value) -> Value {
        let r = self.request(id, "tools/call", json!({"name": tool, "arguments": args}));
        r["result"].clone()
    }

    /// Close stdin and wait: the server must exit on its own, with 0.
    fn finish(mut self) {
        drop(self.stdin);
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "rstest mcp exited with {status}");
                return;
            }
            assert!(
                Instant::now() < deadline,
                "rstest mcp did not exit after stdin closed"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn fresh_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rstest-mcp-it-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn protocol_and_cache_only_tools() {
    let dir = fresh_dir("proto");
    let mut s = Server::start(&dir, &None);
    assert_eq!(s.request(1, "ping", json!({}))["result"], json!({}));

    let tools = s.request(2, "tools/list", json!({}));
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["run", "explain", "flaky", "bisect", "replay"]);

    // No cache yet: explain still answers, with found=false, as structured content.
    let r = s.call(3, "explain", json!({"nodeid": "tests/test_x.py::test_y"}));
    assert!(r.get("isError").is_none(), "{r}");
    assert_eq!(r["structuredContent"]["found"], false, "{r}");
    let text: Value = serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(text, r["structuredContent"]);

    // A flag smuggled in as an operand is refused before anything runs.
    let r = s.request(
        4,
        "tools/call",
        json!({"name": "explain", "arguments": {"nodeid": "--help"}}),
    );
    assert_eq!(r["error"]["code"], -32602, "{r}");
    s.finish();
}

#[test]
fn run_returns_failures_with_their_text() {
    let Some(venv) = common::pytest_env("pytest, rstest_worker") else {
        return;
    };
    let dir = fresh_dir("run");
    std::fs::write(
        dir.join("test_mix.py"),
        "def test_ok():\n    pass\n\ndef test_bad():\n    assert 1 == 2, 'one is not two'\n",
    )
    .unwrap();
    let mut s = Server::start(&dir, &venv);
    let r = s.call(1, "run", json!({"workers": 0}));
    assert!(r.get("isError").is_none(), "{r}");
    let doc = &r["structuredContent"];
    assert_eq!(doc["exitstatus"], 1, "{doc}");
    assert_eq!(doc["counts"]["passed"], 1, "{doc}");
    let failures = doc["failures"].as_array().unwrap();
    assert_eq!(failures.len(), 1, "{doc}");
    assert_eq!(failures[0]["nodeid"], "test_mix.py::test_bad");
    assert_eq!(failures[0]["line"], 4);
    assert!(
        failures[0]["longrepr"]
            .as_str()
            .unwrap()
            .contains("one is not two"),
        "{doc}"
    );

    // A selection runs only what it names.
    let r = s.call(
        2,
        "run",
        json!({"paths": ["test_mix.py::test_ok"], "workers": 0}),
    );
    assert_eq!(r["structuredContent"]["exitstatus"], 0, "{r}");
    assert_eq!(r["structuredContent"]["failures"], json!([]));
    s.finish();
}

#[test]
fn cancelled_call_gets_no_reply_and_frees_the_server() {
    let Some(venv) = common::pytest_env("pytest, rstest_worker") else {
        return;
    };
    let dir = fresh_dir("cancel");
    std::fs::write(
        dir.join("test_slow.py"),
        "import time\n\ndef test_slow():\n    time.sleep(120)\n",
    )
    .unwrap();
    let mut s = Server::start(&dir, &venv);
    let started = Instant::now();
    s.send(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                  "params": {"name": "run", "arguments": {"workers": 0}}}));
    std::thread::sleep(Duration::from_secs(2));
    s.send(
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 1}}),
    );
    // The next reply is the ping's: the cancelled call never answers.
    assert_eq!(s.request(2, "ping", json!({}))["id"], 2);
    // And closing stdin returns promptly: the run was stopped, not waited out.
    s.finish();
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "the cancelled run kept going"
    );
}

#[test]
fn run_explains_collect_errors_and_shared_causes() {
    let Some(venv) = common::pytest_env("pytest, rstest_worker") else {
        return;
    };
    // A shared cause: two tests fail through one helper.
    let dir = fresh_dir("causes");
    std::fs::write(
        dir.join("test_shared.py"),
        "def helper():\n    raise KeyError('db')\n\ndef test_a():\n    helper()\n\ndef test_b():\n    helper()\n",
    )
    .unwrap();
    let mut s = Server::start(&dir, &venv);
    let doc = s.call(1, "run", json!({"workers": 0}))["structuredContent"].clone();
    let groups = doc["failure_groups"].as_array().expect("failure_groups");
    assert_eq!(groups[0]["count"], 2, "{doc}");
    assert_eq!(groups[0]["exception"], "KeyError", "{doc}");

    // A module that cannot import: the reason comes back, not just the path.
    std::fs::write(dir.join("test_broken.py"), "import no_such_module_xyz\n").unwrap();
    let doc = s.call(2, "run", json!({"paths": ["test_broken.py"], "workers": 0}))
        ["structuredContent"]
        .clone();
    assert_eq!(doc["collect_errors"], json!(["test_broken.py"]), "{doc}");
    let why = doc["collect_error_reprs"]["test_broken.py"]
        .as_str()
        .unwrap_or_default();
    assert!(why.contains("no_such_module_xyz"), "{doc}");
    s.finish();
}

/// One polluter among clean predecessors: `test_poison` sets an env var the
/// victim asserts is unset. Collection order puts the polluter first.
const POLLUTED: &str = "\
import os

def test_a():
    assert True

def test_poison():
    os.environ['RSTEST_MCP_POISON'] = '1'

def test_victim():
    assert 'RSTEST_MCP_POISON' not in os.environ
";

#[test]
fn bisect_names_the_polluter() {
    let Some(venv) = common::pytest_env("pytest, rstest_worker") else {
        return;
    };
    let dir = fresh_dir("bisect");
    std::fs::write(dir.join("test_pol.py"), POLLUTED).unwrap();
    let mut s = Server::start(&dir, &venv);
    let r = s.call(1, "bisect", json!({"nodeid": "test_pol.py::test_victim"}));
    assert!(r.get("isError").is_none(), "{r}");
    let doc = &r["structuredContent"];
    assert_eq!(doc["order_dependent"], true, "{doc}");
    assert_eq!(
        doc["culprits"],
        json!(["test_pol.py::test_poison"]),
        "{doc}"
    );
    s.finish();
}

#[test]
fn replay_reproduces_a_recorded_schedule() {
    let Some(venv) = common::pytest_env("pytest, rstest_worker") else {
        return;
    };
    let dir = fresh_dir("replay");
    std::fs::write(dir.join("test_pol.py"), POLLUTED).unwrap();
    // A CI-style journal: the polluter ran right before the victim on gw0.
    // Replaying it must reproduce the failure that a fresh run may not.
    let journal = json!({
        "schema": 1, "rstest_version": "test", "run_uid": "ci", "created_epoch": 0,
        "workers": 2, "dist": "load", "shuffle_seed": null, "args": [],
        "collection_hash": null, "collection_size": 3,
        "assignment": [["test_pol.py::test_poison", "test_pol.py::test_victim"], ["test_pol.py::test_a"]],
    });
    std::fs::write(dir.join("ci.json"), journal.to_string()).unwrap();
    let mut s = Server::start(&dir, &venv);
    let r = s.call(1, "replay", json!({"journal": "ci.json"}));
    assert!(r.get("isError").is_none(), "{r}");
    let doc = &r["structuredContent"];
    assert_eq!(doc["exitstatus"], 1, "{doc}");
    assert_eq!(doc["counts"]["passed"], 2, "{doc}");
    assert_eq!(
        doc["failures"][0]["nodeid"], "test_pol.py::test_victim",
        "{doc}"
    );
    // A journal that isn't there is a tool error with rstest's reason, not a hang.
    let r = s.call(2, "replay", json!({"journal": "missing.json"}));
    assert_eq!(r["isError"], true, "{r}");
    assert!(
        r["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("missing.json"),
        "{r}"
    );
    s.finish();
}

#[test]
fn run_with_doctor_returns_the_analysis() {
    let Some(venv) = common::pytest_env("pytest, rstest_worker") else {
        return;
    };
    let dir = fresh_dir("doctor");
    std::fs::write(
        dir.join("test_wait.py"),
        "import time\n\ndef test_sleep():\n    time.sleep(0.3)\n\ndef test_ok():\n    pass\n",
    )
    .unwrap();
    let mut s = Server::start(&dir, &venv);
    let doc = s.call(1, "run", json!({"workers": 2, "doctor": true}))["structuredContent"].clone();
    assert_eq!(doc["exitstatus"], 0, "{doc}");
    let doctor = &doc["doctor"];
    assert!(doctor["schema"].is_number(), "no doctor document: {doc}");
    assert_eq!(
        doctor["slowest_files"][0]["file"], "test_wait.py",
        "{doctor}"
    );
    // Without doctor, no doctor key at all.
    let doc = s.call(2, "run", json!({"workers": 0}))["structuredContent"].clone();
    assert!(doc.get("doctor").is_none(), "{doc}");
    s.finish();
}
