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
    // The opt-in tier: 6s in a file that also holds a test every run selects.
    // Kept whole (--dist loadfile), a long pole past the slack and any
    // collection saving 4,000 trivial tests record.
    std::fs::write(
        d.join("test_tier.py"),
        "import time\n\nimport pytest\n\n\n\
         def test_always():\n    pass\n\n\n\
         @pytest.mark.slow\n\
         @pytest.mark.parametrize(\"i\", range(4))\n\
         def test_tier(i):\n    time.sleep(1.5)\n",
    )
    .unwrap();
    let n = ["-n", "4", "--dist", "loadfile"];
    let (code, out) = run(&venv, &d, &[&n[..], &["-m", "slow"]].concat());
    assert_eq!(code, 0, "{out}");
    let default: Vec<&str> = [&n[..], &["-m", "not slow"]].concat();
    // First run of this selection: nothing recorded for it, the whole cache
    // decides, and the tier's long pole keeps full collection.
    let (code, out) = run(&venv, &d, &default);
    assert_eq!(code, 0, "{out}");
    assert!(!out.contains(AUTO_LAZY), "{out}");
    // Now the selection's tests are known: the deselected ones no longer count,
    // though their file does.
    let (code, out) = run(&venv, &d, &default);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("4001 passed"), "{out}");
    assert!(out.contains(AUTO_LAZY), "{out}");
    let _ = std::fs::remove_dir_all(&d);
}

/// Auto on lazy used to never run full collection again, so with no usable
/// full record the "lazy measured slower" check could not fire. The cold first
/// run is no such record: it dispatched without timings.
#[test]
fn auto_lazy_measures_full_collection_once_to_compare() {
    let Some(venv) = common::pytest_env("pytest, rstest_worker") else {
        return;
    };
    let d = std::env::temp_dir().join(format!("rstest-auto-lazy-cmp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("pytest.ini"), "[pytest]\n").unwrap();
    for i in 0..8 {
        std::fs::write(
            d.join(format!("test_cheap_{i}.py")),
            "import pytest\n\n\n\
             @pytest.mark.parametrize(\"i\", range(500))\n\
             def test_cheap(i):\n    pass\n",
        )
        .unwrap();
    }
    let walls = d.join(".rstest_cache/mode_wall.json");
    let auto_picks_lazy = || {
        let (code, out) = run(&venv, &d, &["-n", "4"]);
        assert_eq!(code, 0, "{out}");
        assert!(out.contains("4000 passed"), "{out}");
        out.contains(AUTO_LAZY)
    };
    let read = || -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(&walls).unwrap()).unwrap()
    };
    // Runs that are not the whole suite, one of them with the same pytest
    // args: neither may replace its records.
    let partial_runs = || {
        for extra in [&["test_cheap_0.py"][..], &["--shard", "1/2"]] {
            let (code, out) = run(&venv, &d, &[&["-n", "4"], extra].concat());
            assert_eq!(code, 0, "{out}");
        }
    };
    assert!(!auto_picks_lazy(), "cold cache: full");
    assert!(!walls.exists(), "a cold run's wall is not comparable");
    assert!(auto_picks_lazy(), "warm: lazy");
    assert!(!auto_picks_lazy(), "no full run to compare with: full once");
    // Settle the outcome, the real walls are too close to call.
    let mut v = read();
    assert_eq!(v["runs"][0][1]["full"]["tests"], 4000, "{v}");
    v["runs"][0][1]["full"]["secs"] = 100.0.into();
    std::fs::write(&walls, v.to_string()).unwrap();
    partial_runs();
    assert!(auto_picks_lazy(), "full measured slower: back to lazy");
    let mut v = read();
    v["runs"][0][1]["lazy"]["secs"] = 1000.0.into();
    std::fs::write(&walls, v.to_string()).unwrap();
    partial_runs();
    assert!(!auto_picks_lazy(), "lazy measured slower: full");
    let _ = std::fs::remove_dir_all(&d);
}

/// Under lazy collection a worker may never import the file that registers a
/// parameter, so its test is not collected and the run is green without it.
#[test]
fn auto_lazy_reports_tests_it_loses_and_goes_back_to_full() {
    let Some(venv) = common::pytest_env("pytest, rstest_worker") else {
        return;
    };
    let d = std::env::temp_dir().join(format!("rstest-auto-lazy-loss-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("pytest.ini"), "[pytest]\n").unwrap();
    std::fs::write(d.join("registry.py"), "NAMES = ['base']\n").unwrap();
    // Lazy hands out the 2s file first, before any other file is imported.
    let uses = "import time\n\nimport pytest\nimport registry\n\n\n\
                @pytest.mark.parametrize(\"name\", registry.NAMES)\n\
                def test_name(name):\n    time.sleep(2 if name == 'base' else 0.01)\n";
    std::fs::write(d.join("test_z_uses.py"), uses).unwrap();
    for i in 0..8 {
        std::fs::write(
            d.join(format!("test_cheap_{i}.py")),
            "import pytest\nimport registry\n\n\
             if 'extra' not in registry.NAMES:\n    registry.NAMES.append('extra')\n\n\n\
             @pytest.mark.parametrize(\"i\", range(500))\n\
             def test_cheap(i):\n    pass\n",
        )
        .unwrap();
    }
    let run = |extra: &[&str]| {
        let (code, out) = run(&venv, &d, &[&["-n", "4"], extra].concat());
        assert_eq!(code, 0, "{out}");
        out
    };
    // Without wall times, which mode was faster has no say: only the loss does.
    let forget_walls = || std::fs::remove_file(d.join(".rstest_cache/mode_wall.json")).unwrap();
    const LOST: &str = "1 test(s) did not run";
    let out = run(&[]);
    assert!(out.contains("4002 passed"), "{out}");
    let out = run(&[]);
    assert!(
        out.contains(AUTO_LAZY) && out.contains("4001 passed"),
        "{out}"
    );
    assert!(out.contains(LOST), "{out}");
    assert!(
        out.contains("test_z_uses.py: 1 of 2, missing test_name[extra]"),
        "{out}"
    );
    // Full from here on, not just for the one run that measures it.
    for _ in 0..3 {
        forget_walls();
        let out = run(&[]);
        assert!(!out.contains(AUTO_LAZY) && !out.contains(LOST), "{out}");
        assert!(out.contains("4002 passed"), "{out}");
    }
    // The user's own choice is honored without the warning.
    let out = run(&["--collect", "lazy"]);
    assert!(out.contains("4001 passed") && !out.contains(LOST), "{out}");
    // The file is edited: auto may try lazy again.
    std::fs::write(d.join("test_z_uses.py"), format!("{uses}\n# edited\n")).unwrap();
    forget_walls();
    let out = run(&[]);
    assert!(out.contains(AUTO_LAZY), "{out}");
    let _ = std::fs::remove_dir_all(&d);
}
