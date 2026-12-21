//! End-to-end test: auto-lazy judges the files this selection runs, not every
//! file the duration cache timed. One `-m slow` run caching a long-pole file
//! used to keep every later `-m "not slow"` run on full collection.
//!
//! Needs a python with pytest and the rstest worker; skips cleanly otherwise:
//! `RSTEST_TEST_VENV=/path/to/venv cargo test -p rstest-cli --test auto_lazy_selection`

use std::path::{Path, PathBuf};
use std::process::Command;

mod common;

const AUTO_LAZY: &str = "auto-selected lazy collection";

fn run(venv: &Option<PathBuf>, dir: &Path, extra: &[&str]) -> (i32, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rstest"));
    cmd.args(extra).current_dir(dir);
    if let Some(v) = venv {
        let bin = v.join("bin");
        let path = std::env::var("PATH").unwrap_or_default();
        cmd.env("VIRTUAL_ENV", v)
            .env("PATH", format!("{}:{}", bin.display(), path));
    }
    let out = cmd.output().expect("run rstest");
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.code().unwrap_or(-1), s)
}

#[test]
fn auto_lazy_ignores_a_cached_tier_this_selection_deselects() {
    let Some(venv) = common::pytest_env("pytest, rstest_worker") else {
        return;
    };
    let d = std::env::temp_dir().join(format!("rstest-auto-lazy-sel-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("pytest.ini"), "[pytest]\nmarkers =\n    slow\n").unwrap();
    // 4,000 trivial tests over 8 files: past the auto-lazy size floor at -n 4.
    for i in 0..8 {
        std::fs::write(
            d.join(format!("test_cheap_{i}.py")),
            "import pytest\n\n\n\
             @pytest.mark.parametrize(\"i\", range(500))\n\
             def test_cheap(i):\n    pass\n",
        )
        .unwrap();
    }
    // The opt-in tier: one 5s file, a long pole past the slack and any
    // collection saving 4,000 trivial tests record.
    std::fs::write(
        d.join("test_tier.py"),
        "import time\n\nimport pytest\n\n\n\
         @pytest.mark.slow\n\
         def test_tier():\n    time.sleep(5)\n",
    )
    .unwrap();
    let n = ["-n", "4"];
    let (code, out) = run(&venv, &d, &[&n[..], &["-m", "slow"]].concat());
    assert_eq!(code, 0, "{out}");
    let default: Vec<&str> = [&n[..], &["-m", "not slow"]].concat();
    // First run of this selection: nothing recorded for it, the whole cache
    // decides, and the tier's long pole keeps full collection.
    let (code, out) = run(&venv, &d, &default);
    assert_eq!(code, 0, "{out}");
    assert!(!out.contains(AUTO_LAZY), "{out}");
    // Now the selection's files are known: the deselected tier no longer counts.
    let (code, out) = run(&venv, &d, &default);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("4000 passed"), "{out}");
    assert!(out.contains(AUTO_LAZY), "{out}");
    let _ = std::fs::remove_dir_all(&d);
}
