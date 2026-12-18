use super::*;

#[test]
fn resource_of_recognizes_the_classic_collisions() {
    for msg in [
        "OSError: [Errno 98] Address already in use",
        "OSError: [Errno 48] Address already in use",
        "OSError: [WinError 10048] Only one usage of each socket address",
        "socket.error: EADDRINUSE",
    ] {
        assert_eq!(Resource::of(msg), Some(Resource::Port), "{msg}");
    }
    for msg in [
        "psycopg.errors.DuplicateDatabase: database \"app_test\" already exists",
        "database \"app_test\" is being accessed by other users",
        "sqlite3.OperationalError: database is locked",
        "relation \"users\" already exists",
    ] {
        assert_eq!(Resource::of(msg), Some(Resource::Database), "{msg}");
    }
    assert_eq!(
        Resource::of("FileExistsError: '/home/ci/.config/app/settings.toml'"),
        Some(Resource::Home)
    );
    assert_eq!(Resource::of("assert 1 == 2"), None);
    // Each hint names its fixture.
    assert!(Resource::Port.hint().contains("unused_tcp_port"));
    assert!(Resource::Database.hint().contains("pytest-postgresql"));
    assert!(Resource::Database.hint().contains("worker_id"));
    assert!(Resource::Home.hint().contains("tmp_home_dir"));
}

#[test]
fn parse_outcomes_reads_the_resource_from_the_failure_text() {
    let doc = serde_json::json!({"tests": {
        "t.py::srv": {"call": "failed", "longrepr": "E   OSError: [Errno 98] Address already in use"},
        "t.py::ok": {"call": "passed"},
    }});
    let out = parse_outcomes(&doc, false).unwrap();
    assert_eq!(out["t.py::srv"].resource, Some(Resource::Port));
    assert_eq!(out["t.py::ok"].resource, None);
    let r = resources(&out);
    assert_eq!(r.len(), 1);
    assert_eq!(r["t.py::srv"], Resource::Port);
}

#[test]
fn file_of_strips_at_first_colons() {
    assert_eq!(
        file_of("tests/test_x.py::TestC::test_m[param]"),
        "tests/test_x.py"
    );
    assert_eq!(file_of("tests/test_x.py"), "tests/test_x.py");
}

#[test]
fn is_fail_matches_any_failed_or_errored_phase() {
    use serde_json::json;
    // Any of setup/call/teardown failing or erroring counts as a failure.
    assert!(is_fail(&json!({ "call": "failed" })));
    assert!(is_fail(&json!({ "setup": "error" })));
    assert!(is_fail(&json!({ "teardown": "failed" })));
    assert!(is_fail(
        &json!({ "setup": "passed", "call": "error", "teardown": "passed" })
    ));
    // All phases passed (or skipped/absent) -> not a failure.
    assert!(!is_fail(
        &json!({ "setup": "passed", "call": "passed", "teardown": "passed" })
    ));
    assert!(!is_fail(&json!({ "call": "skipped" })));
    assert!(!is_fail(&json!({})));
    // A non-string phase value is ignored, not treated as a failure.
    assert!(!is_fail(&json!({ "call": 1 })));
}

#[test]
fn wait_bound_signal() {
    // 1.0s wall, ~0 cpu -> waiting (wall-clock test).
    let waiting = Rec {
        phase: Phase::Fail,
        wall: 1.0,
        cpu: Some(0.01),
        resource: None,
    };
    assert!(waiting.wait_bound());
    // cpu-bound: most of the wall is compute.
    let computing = Rec {
        phase: Phase::Fail,
        wall: 1.0,
        cpu: Some(0.9),
        resource: None,
    };
    assert!(!computing.wait_bound());
    // no cpu data (doctor off) -> can't claim wait-bound.
    let no_cpu = Rec {
        phase: Phase::Fail,
        wall: 1.0,
        cpu: None,
        resource: None,
    };
    assert!(!no_cpu.wait_bound());
    // trivially short -> not meaningful, don't flag.
    let quick = Rec {
        phase: Phase::Fail,
        wall: 0.001,
        cpu: Some(0.0),
        resource: None,
    };
    assert!(!quick.wait_bound());
}
