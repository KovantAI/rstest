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
        handle(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":5}}"#),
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
    let s = summarize_value(&report);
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
    let s = summarize_value(&json!({"meta": {}, "tests": tests}));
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
    let s = summarize_value(&json!({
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
    let s = summarize_value(&json!({"meta": {}, "tests": {}, "collect_error_reprs": {}}));
    assert!(s.get("failure_groups").is_none() && s.get("collect_error_reprs").is_none());
}

fn summarize_value(report: &Value) -> Value {
    summarize(&ReportDoc::parse(report.to_string().as_bytes()).unwrap())
}
