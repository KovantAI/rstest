//! End-to-end test: lazy collection starts more workers than test files when
//! one of the files is heavy enough to be split.
//!
//! The worker count was capped at the file count, so a splittable file ran on
//! fewer workers than asked for (langgraph's libs/checkpoint: 6 files, 6 of 8
//! workers, 25s against 18s).
//!
//! Needs a python with pytest and the rstest worker; skips cleanly otherwise:
//! `RSTEST_TEST_VENV=/path/to/venv cargo test -p rstest-cli --test lazy_worker_cap`

use std::collections::HashSet;
use std::process::Command;

mod common;

#[test]
fn a_heavy_file_gets_more_workers_than_there_are_files() {
    let Some(venv) = common::pytest_env("pytest, rstest_worker") else {
        return;
    };
    let d = std::env::temp_dir().join(format!("rstest-lazy-cap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("pytest.ini"), "[pytest]\n").unwrap();
    std::fs::write(
        d.join("test_slow.py"),
        "import os\nimport time\n\nimport pytest\n\n\n\
         @pytest.mark.parametrize('i', range(12))\n\
         def test_slow(i):\n    with open('ran', 'a') as f:\n        \
         f.write(f'{os.getpid()}\\n')\n    time.sleep(0.5)\n",
    )
    .unwrap();
    std::fs::write(d.join("test_ok.py"), "def test_ok():\n    pass\n").unwrap();
    // How many processes ran the slow file's tests.
    let run = |extra: &[&str]| {
        let _ = std::fs::remove_file(d.join("ran"));
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rstest"));
        cmd.args(["-n", "4", "--collect", "lazy"])
            .args(extra)
            .current_dir(&d);
        if let Some(v) = &venv {
            let path = std::env::var("PATH").unwrap_or_default();
            cmd.env("VIRTUAL_ENV", v)
                .env("PATH", format!("{}:{}", v.join("bin").display(), path));
        }
        let out = cmd.output().expect("run rstest");
        let text = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{text}");
        assert!(text.contains("13 passed"), "{text}");
        let ran = std::fs::read_to_string(d.join("ran")).unwrap();
        assert_eq!(ran.lines().count(), 12, "{ran}");
        ran.lines().collect::<HashSet<_>>().len()
    };
    // The cold run records the times that make the file splittable.
    run(&[]);
    assert_eq!(run(&[]), 4, "the heavy file should reach every worker");
    // Strict file affinity never splits it.
    assert_eq!(run(&["--dist", "loadfile"]), 1);
    let _ = std::fs::remove_dir_all(&d);
}
