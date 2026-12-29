//! End-to-end test: a test that skips from a slow fixture counts as its time,
//! so lazy collection splits a file of them over the workers.
//!
//! A skip in setup has no call phase, and the duration cache held only tests
//! that had one. Such a file looked free and stayed whole on one worker
//! (langgraph's test_redis_cache.py with no Redis: 16 skips of 8s, 130s).
//!
//! Needs a python with pytest and the rstest worker; skips cleanly otherwise:
//! `RSTEST_TEST_VENV=/path/to/venv cargo test -p rstest-cli --test slow_skip`

use std::process::Command;

mod common;

#[test]
fn lazy_splits_a_file_of_slow_skips() {
    let Some(venv) = common::pytest_env("pytest, rstest_worker") else {
        return;
    };
    let d = std::env::temp_dir().join(format!("rstest-slow-skip-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("pytest.ini"), "[pytest]\n").unwrap();
    std::fs::write(
        d.join("test_db.py"),
        "import os\nimport time\n\nimport pytest\n\n\n\
         @pytest.fixture\n\
         def db():\n    with open('ran', 'a') as f:\n        \
         f.write(f'{os.getpid()}\\n')\n    time.sleep(0.5)\n    \
         pytest.skip('no server')\n\n\n\
         @pytest.mark.parametrize('i', range(8))\n\
         def test_slow(db, i):\n    pass\n\n\n\
         @pytest.mark.skip\n\
         def test_instant():\n    pass\n",
    )
    .unwrap();
    std::fs::write(d.join("test_ok.py"), "def test_ok():\n    pass\n").unwrap();
    let run = || {
        let _ = std::fs::remove_file(d.join("ran"));
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rstest"));
        cmd.args(["-n", "2", "--collect", "lazy"]).current_dir(&d);
        if let Some(v) = &venv {
            let path = std::env::var("PATH").unwrap_or_default();
            cmd.env("VIRTUAL_ENV", v)
                .env("PATH", format!("{}:{}", v.join("bin").display(), path));
        }
        let out = cmd.output().expect("run rstest");
        let text = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{text}");
        assert!(text.contains("1 passed, 9 skipped"), "{text}");
    };
    run();
    // Only the warm run counts: it schedules by the cached times.
    run();
    let ran = std::fs::read_to_string(d.join("ran")).unwrap();
    let pids: std::collections::HashSet<&str> = ran.lines().collect();
    assert_eq!(ran.lines().count(), 8, "{ran}");
    assert_eq!(pids.len(), 2, "all slow skips on one worker");

    let cache = std::fs::read(d.join(".rstest_cache/durations.json")).unwrap();
    let cache: serde_json::Value = serde_json::from_slice(&cache).unwrap();
    let setup = cache["tests"]["test_db.py::test_slow[0]"]["setup"].as_f64();
    assert!(setup.unwrap_or(0.0) >= 0.5, "{cache}");
    // An instant skip costs nothing, and isn't counted as a known test.
    assert!(
        cache["tests"].get("test_db.py::test_instant").is_none(),
        "{cache}"
    );
    let _ = std::fs::remove_dir_all(&d);
}
