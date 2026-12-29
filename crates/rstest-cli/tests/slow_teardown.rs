//! End-to-end test: a test's own fixture teardown counts as its time, so the
//! default pool spreads tests that are slow to tear down.
//!
//! The duration cache used to hold call and setup time only. Tests with a slow
//! teardown looked instant, went out in one chunk, and that worker ended the
//! run (urllib3's `*_proxy_with_server` tests, 3s each).
//!
//! Needs a python with pytest and the rstest worker; skips cleanly otherwise:
//! `RSTEST_TEST_VENV=/path/to/venv cargo test -p rstest-cli --test slow_teardown`

use std::process::Command;

mod common;

#[test]
fn tests_with_a_slow_own_teardown_run_on_different_workers() {
    let Some(venv) = common::pytest_env("pytest, rstest_worker") else {
        return;
    };
    let d = std::env::temp_dir().join(format!("rstest-slow-teardown-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("pytest.ini"), "[pytest]\n").unwrap();
    std::fs::write(
        d.join("test_it.py"),
        "import os\nimport time\n\nimport pytest\n\n\n\
         @pytest.mark.parametrize('i', range(40))\n\
         def test_instant(i):\n    pass\n\n\n\
         @pytest.fixture\n\
         def server():\n    yield\n    time.sleep(1.5)\n\n\n\
         @pytest.mark.parametrize('i', range(2))\n\
         def test_slow(server, i):\n    with open('ran', 'a') as f:\n        \
         f.write(f'{os.getpid()}\\n')\n",
    )
    .unwrap();
    // The last test of this module tears its fixture down.
    std::fs::write(
        d.join("test_module.py"),
        "import time\n\nimport pytest\n\n\n\
         @pytest.fixture(scope='module', autouse=True)\n\
         def db():\n    yield\n    time.sleep(0.5)\n\n\n\
         def test_last():\n    pass\n",
    )
    .unwrap();
    let run = || {
        let _ = std::fs::remove_file(d.join("ran"));
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rstest"));
        cmd.args(["-n", "2", "--collect", "full"]).current_dir(&d);
        if let Some(v) = &venv {
            let path = std::env::var("PATH").unwrap_or_default();
            cmd.env("VIRTUAL_ENV", v)
                .env("PATH", format!("{}:{}", v.join("bin").display(), path));
        }
        let out = cmd.output().expect("run rstest");
        let text = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{text}");
        assert!(text.contains("43 passed"), "{text}");
    };
    run();
    let cache = std::fs::read(d.join(".rstest_cache/durations.json")).unwrap();
    let cache: serde_json::Value = serde_json::from_slice(&cache).unwrap();
    let teardown = |id: &str| cache["tests"][id]["teardown"].as_f64().unwrap_or(0.0);
    assert!(teardown("test_it.py::test_slow[0]") >= 1.5, "{cache}");
    assert!(teardown("test_module.py::test_last") < 0.25, "{cache}");

    // Only the warm run counts: it schedules by the cached times.
    run();
    let ran = std::fs::read_to_string(d.join("ran")).unwrap();
    let pids: Vec<&str> = ran.lines().collect();
    assert_eq!(pids.len(), 2, "{ran}");
    assert_ne!(pids[0], pids[1], "both slow teardowns on one worker");
    let _ = std::fs::remove_dir_all(&d);
}
