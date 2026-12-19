//! End-to-end test: lazy collection splits a file over the fair share across
//! workers by default, and that saves wall time.
//!
//! Lazy keeps file affinity: a file's tests run on the worker that collected
//! it. One file heavier than total / workers used to set the run's wall time
//! on that one worker. By default an idle worker now takes half the rest of
//! such a file (once no files are left to hand out); `--dist loadfile` keeps
//! strict affinity.
//!
//! Needs a python with pytest and the rstest worker; skips cleanly otherwise:
//! `RSTEST_TEST_VENV=/path/to/venv cargo test -p rstest-cli --test lazy_steal`

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

mod common;

fn run(venv: &Option<PathBuf>, dir: &Path, extra: &[&str]) -> (i32, String, Duration) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rstest"));
    cmd.args(extra).current_dir(dir);
    if let Some(v) = venv {
        let bin = v.join("bin");
        let path = std::env::var("PATH").unwrap_or_default();
        cmd.env("VIRTUAL_ENV", v)
            .env("PATH", format!("{}:{}", bin.display(), path));
    }
    let start = Instant::now();
    let out = cmd.output().expect("run rstest");
    let wall = start.elapsed();
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.code().unwrap_or(-1), s, wall)
}

/// One file of 40 tests at 0.1s (4s) and 12 files of 2 tests at 0.05s
/// (1.2s): 5.2s over 4 workers is a 1.3s share, and the big file is 2.7s
/// over it. Sleeps, not CPU work, so a busy machine moves both runs alike.
fn suite_dir() -> PathBuf {
    let d = std::env::temp_dir().join(format!("rstest-lazy-steal-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("pytest.ini"), "[pytest]\n").unwrap();
    std::fs::write(
        d.join("test_big.py"),
        "import time\n\nimport pytest\n\n\n\
         @pytest.mark.parametrize(\"i\", range(40))\n\
         def test_big(i):\n    time.sleep(0.1)\n",
    )
    .unwrap();
    for i in 0..12 {
        std::fs::write(
            d.join(format!("test_small_{i:02}.py")),
            "import time\n\n\n\
             def test_one():\n    time.sleep(0.05)\n\n\n\
             def test_two():\n    time.sleep(0.05)\n",
        )
        .unwrap();
    }
    d
}

#[test]
fn lazy_splits_an_over_share_file_and_saves_wall_time() {
    let Some(venv) = common::pytest_env("pytest, rstest_worker") else {
        return;
    };
    let dir = suite_dir();
    let lazy = ["-n", "4", "--collect", "lazy"];
    // Warm the duration cache: the split needs each file's cached time.
    let (code, out, _) = run(&venv, &dir, &lazy);
    assert_eq!(code, 0, "{out}");

    let strict: Vec<&str> = lazy.iter().copied().chain(["--dist", "loadfile"]).collect();
    let (code, out, affine) = run(&venv, &dir, &strict);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("64 passed"), "{out}");
    let (code, out, split) = run(&venv, &dir, &lazy);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("64 passed"), "{out}");

    // Strict affinity cannot beat the big file's 4s on one worker; splitting
    // it lands near 2s. 0.75 leaves room for startup and a slow machine.
    assert!(
        split.as_secs_f64() < 0.75 * affine.as_secs_f64(),
        "default lazy {split:?} not well under --dist loadfile {affine:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
