//! End-to-end test: the default pool never queues a long test behind another
//! one while other workers could run it.
//!
//! A worker runs a test only once it knows the next one. That slot used to go
//! to the next long test, which then waited out the first (aiohttp at `-n 8`:
//! an 11s test behind the 55s one, 67s against a 55s floor).
//!
//! Needs a python with pytest and the rstest worker; skips cleanly otherwise:
//! `RSTEST_TEST_VENV=/path/to/venv cargo test -p rstest-cli --test long_lookahead`

use std::process::Command;

mod common;

#[test]
fn a_long_test_never_waits_behind_a_longer_one() {
    let Some(venv) = common::pytest_env("pytest, rstest_worker") else {
        return;
    };
    let d = std::env::temp_dir().join(format!("rstest-long-lookahead-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("pytest.ini"), "[pytest]\n").unwrap();
    // Three 1.1s tests fit beside the 4.5s one on the other worker.
    std::fs::write(
        d.join("test_it.py"),
        "import os\nimport time\n\nimport pytest\n\n\n\
         def log(name):\n    with open(\"ran\", \"a\") as f:\n        \
         f.write(f\"{name} {os.getpid()}\\n\")\n\n\n\
         @pytest.mark.parametrize(\"i\", range(10))\n\
         def test_short(i):\n    pass\n\n\n\
         @pytest.mark.parametrize(\"i\", range(3))\n\
         def test_mid(i):\n    log(\"mid\")\n    time.sleep(1.1)\n\n\n\
         def test_long():\n    log(\"long\")\n    time.sleep(4.5)\n",
    )
    .unwrap();
    let run = || {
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
        assert!(text.contains("14 passed"), "{text}");
    };
    run();
    // Only the warm run counts: long tests are known from their cached times.
    std::fs::remove_file(d.join("ran")).unwrap();
    run();
    let ran = std::fs::read_to_string(d.join("ran")).unwrap();
    let pids = |name: &str| -> Vec<&str> {
        ran.lines()
            .filter_map(|l| l.strip_prefix(name)?.strip_prefix(' '))
            .collect()
    };
    let (long, mid) = (pids("long"), pids("mid"));
    assert_eq!((long.len(), mid.len()), (1, 3), "{ran}");
    assert!(
        !mid.contains(&long[0]),
        "a 1.1s test ran on the 4.5s test's worker:\n{ran}"
    );
    let _ = std::fs::remove_dir_all(&d);
}
