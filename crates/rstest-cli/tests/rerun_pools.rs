//! End-to-end test: a finished item is settled the same way by both pools
//! (`--collect full` and `--collect lazy`): a failure with budget left runs
//! again, only the final attempt counts, and `-x` trips on a failure only once
//! its reruns are spent.
//!
//! Needs a python with pytest and the rstest worker; skips cleanly otherwise:
//! `RSTEST_TEST_VENV=/path/to/venv cargo test -p rstest-cli --test rerun_pools`

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};

mod common;

const POOLS: [&str; 2] = ["full", "lazy"];

/// Each test appends a line to `<name>.runs` per attempt; `flaky` fails its
/// first attempt, `broken` every one.
fn suite_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rstest-rerun-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("pytest.ini"), "[pytest]\n").unwrap();
    let attempt = "def attempt(name):\n    with open(name + \".runs\", \"a\") as f:\n        \
                   f.write(\"x\\n\")\n    return len(open(name + \".runs\").readlines())\n\n\n";
    for (name, check) in [
        ("flaky", "attempt(\"flaky\") > 1"),
        ("broken", "attempt(\"broken\") < 0"),
        ("ok", "attempt(\"ok\")"),
    ] {
        std::fs::write(
            d.join(format!("test_{name}.py")),
            format!("{attempt}def test_{name}():\n    assert {check}\n"),
        )
        .unwrap();
    }
    d
}

fn run(venv: &Option<PathBuf>, dir: &Path, pool: &str, extra: &[&str]) -> (i32, String, Value) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rstest"));
    cmd.args(["-n", "2", "--reruns", "1", "--auto-quarantine=0"])
        .args(["--report-json", "out.json", "--collect", pool])
        .args(extra)
        .current_dir(dir);
    if let Some(v) = venv {
        let path = std::env::var("PATH").unwrap_or_default();
        cmd.env("VIRTUAL_ENV", v)
            .env("PATH", format!("{}:{}", v.join("bin").display(), path));
    }
    let out = cmd.output().expect("run rstest");
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    let report = std::fs::read(dir.join("out.json")).unwrap_or_else(|e| panic!("{e}: {s}"));
    let report = serde_json::from_slice(&report).unwrap();
    (out.status.code().unwrap_or(-1), s, report)
}

fn attempts(dir: &Path, name: &str) -> usize {
    std::fs::read_to_string(dir.join(format!("{name}.runs"))).map_or(0, |s| s.lines().count())
}

#[test]
fn both_pools_rerun_a_failure_and_count_its_final_attempt() {
    let Some(venv) = common::pytest_env("pytest, rstest_worker") else {
        return;
    };
    for pool in POOLS {
        let d = suite_dir(pool);
        let (code, out, report) = run(&venv, &d, pool, &[]);
        assert_eq!(code, 1, "{pool}: {out}");
        assert_eq!(
            ["flaky", "broken", "ok"].map(|t| attempts(&d, t)),
            [2, 2, 1],
            "{pool}: {out}"
        );
        let got = ["flaky", "broken", "ok"].map(|t| {
            let id = format!("test_{t}.py::test_{t}");
            let e = &report["tests"][&id];
            json!([e["call"], e["flaky"].as_bool().unwrap_or(false)])
        });
        assert_eq!(
            got,
            [
                json!(["passed", true]),
                json!(["failed", false]),
                json!(["passed", false])
            ],
            "{pool}: {report}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[test]
fn both_pools_trip_maxfail_only_once_reruns_are_spent() {
    let Some(venv) = common::pytest_env("pytest, rstest_worker") else {
        return;
    };
    for pool in POOLS {
        let d = suite_dir(&format!("x-{pool}"));
        let (code, out, _) = run(&venv, &d, pool, &["-x"]);
        assert_eq!(code, 1, "{pool}: {out}");
        assert_eq!(attempts(&d, "broken"), 2, "{pool}: {out}");
        assert!(out.contains("stopping after 1 failures"), "{pool}: {out}");
        let _ = std::fs::remove_dir_all(&d);
    }
}
