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

/// packaging's shape: one file of 20,000 trivial tests, nothing over the
/// fair share by call time, so nothing is stolen. Default lazy must cost what
/// `--dist loadfile` costs: picking a victim used to scan every worker's
/// queue on every event (packaging, 50k-id queues: 730s against 16s).
#[test]
fn lazy_default_costs_nothing_when_no_file_is_over_share() {
    let Some(venv) = common::pytest_env("pytest, rstest_worker") else {
        return;
    };
    let d = std::env::temp_dir().join(format!("rstest-lazy-cheap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("pytest.ini"), "[pytest]\n").unwrap();
    std::fs::write(
        d.join("test_many.py"),
        "import pytest\n\n\n\
         @pytest.mark.parametrize(\"i\", range(20000))\n\
         def test_many(i):\n    pass\n",
    )
    .unwrap();
    for i in 0..3 {
        std::fs::write(
            d.join(format!("test_small_{i}.py")),
            "def test_one():\n    pass\n",
        )
        .unwrap();
    }
    let lazy = ["-n", "4", "--collect", "lazy"];
    let (code, out, _) = run(&venv, &d, &lazy);
    assert_eq!(code, 0, "{out}");
    let strict: Vec<&str> = lazy.iter().copied().chain(["--dist", "loadfile"]).collect();
    let (code, out, affine) = run(&venv, &d, &strict);
    assert_eq!(code, 0, "{out}");
    let (code, out, default) = run(&venv, &d, &lazy);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("20003 passed"), "{out}");
    assert!(
        default.as_secs_f64() < 1.5 * affine.as_secs_f64() + 1.0,
        "default lazy {default:?} costs more than --dist loadfile {affine:?}"
    );
    let _ = std::fs::remove_dir_all(&d);
}

/// aiohttp's shape: the over-share file has fewer tests than a dispatch
/// chunk (31 proxy tests, 153s, against a chunk of 34). Sent in chunks, the
/// owner got the whole file in flight and stealing found nothing in its
/// queue: lazy 158s against full 67s. 16 tests at 0.5s (8s) beside 4096
/// trivial ones (chunk 64 at `-n 4`).
///
/// Checks which workers ran the slow tests, not wall time: startup and the
/// cheap tests take seconds on a busy CI runner, which hid the saving. 8s
/// keeps the slow file going well after the cheap ones are done.
#[test]
fn lazy_splits_an_over_share_file_smaller_than_a_chunk() {
    let Some(venv) = common::pytest_env("pytest, rstest_worker") else {
        return;
    };
    let d = std::env::temp_dir().join(format!("rstest-lazy-few-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("pytest.ini"), "[pytest]\n").unwrap();
    std::fs::write(
        d.join("test_slow.py"),
        "import os\nimport time\n\nimport pytest\n\n\n\
         @pytest.mark.parametrize(\"i\", range(16))\n\
         def test_slow(i):\n    with open(\"slow_pids\", \"a\") as f:\n        \
         f.write(f\"{os.getpid()}\\n\")\n    time.sleep(0.5)\n",
    )
    .unwrap();
    for i in 0..8 {
        std::fs::write(
            d.join(format!("test_cheap_{i}.py")),
            "import pytest\n\n\n\
             @pytest.mark.parametrize(\"i\", range(512))\n\
             def test_cheap(i):\n    pass\n",
        )
        .unwrap();
    }
    let lazy = ["-n", "4", "--collect", "lazy"];
    let (code, out, _) = run(&venv, &d, &lazy);
    assert_eq!(code, 0, "{out}");
    // Only the warm run counts: the split needs the cached times.
    let pids = d.join("slow_pids");
    std::fs::remove_file(&pids).unwrap();
    let (code, out, _) = run(&venv, &d, &lazy);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("4112 passed"), "{out}");
    let ran = std::fs::read_to_string(&pids).unwrap();
    assert_eq!(ran.lines().count(), 16, "{ran}");
    let workers: std::collections::HashSet<&str> = ran.lines().collect();
    assert!(
        workers.len() > 1,
        "one worker ran the whole slow file: nothing was stolen\n{out}"
    );
    let _ = std::fs::remove_dir_all(&d);
}

/// A stolen id the thief can't find when it collects the file again: urllib3's
/// test_wait.py parametrizes on `select.poll`, which earlier tests change.
/// The id stayed in flight forever (the run hung once anything stopped it)
/// and counted as a collection error that aborted the run. It now goes back
/// to the worker that collected the file first. Here the ids come from an env
/// var every cheap test sets, so any worker but the first collector sees
/// other ids.
#[test]
fn lazy_runs_a_stolen_id_its_thief_cannot_recollect_on_its_owner() {
    let Some(venv) = common::pytest_env("pytest, rstest_worker") else {
        return;
    };
    let d = std::env::temp_dir().join(format!("rstest-lazy-shift-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("pytest.ini"), "[pytest]\n").unwrap();
    std::fs::write(
        d.join("test_slow.py"),
        "import os\nimport time\n\nimport pytest\n\n\n\
         @pytest.mark.parametrize(\n    \"i\", range(16), ids=lambda i: os.environ.get(\"SHIFT\", \"a\") + str(i)\n)\n\
         def test_slow(i):\n    time.sleep(0.25)\n",
    )
    .unwrap();
    for i in 0..8 {
        std::fs::write(
            d.join(format!("test_cheap_{i}.py")),
            "import os\n\nimport pytest\n\n\n\
             @pytest.mark.parametrize(\"i\", range(64))\n\
             def test_cheap(i):\n    os.environ[\"SHIFT\"] = \"b\"\n",
        )
        .unwrap();
    }
    let lazy = ["-n", "4", "--collect", "lazy"];
    let (code, out) = run_capped(&venv, &d, &lazy);
    assert_eq!(code, 0, "{out}");
    let (code, out) = run_capped(&venv, &d, &lazy);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("528 passed"), "{out}");
    let _ = std::fs::remove_dir_all(&d);
}

/// Tests append their name to `order` as they start; the log, in order.
fn logged_suite(tag: &str, files: &[(&str, &str)]) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rstest-lazy-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("pytest.ini"), "[pytest]\n").unwrap();
    std::fs::write(
        d.join("logged.py"),
        "import time\n\n\ndef log(name, secs=0):\n    with open(\"order\", \"a\") as f:\n        \
         f.write(name + \"\\n\")\n    time.sleep(secs)\n",
    )
    .unwrap();
    std::fs::write(
        d.join("conftest.py"),
        "import os\nimport sys\n\nsys.path.insert(0, os.path.dirname(__file__))\n",
    )
    .unwrap();
    for (name, body) in files {
        std::fs::write(d.join(name), body).unwrap();
    }
    d
}

fn read_order(dir: &Path) -> Vec<String> {
    let log = std::fs::read_to_string(dir.join("order")).unwrap();
    log.lines().map(str::to_string).collect()
}

/// A worker holds its last test until no more work can reach it. Another
/// worker's own queue, which nobody may steal from, used to count as such
/// work: aiohttp's idle workers sat on their last test, one of them 55s
/// long, until a busy one was through its queue. Here the quick file's only
/// test waited for the slow file's fifth.
#[test]
fn lazy_runs_a_held_test_while_another_worker_works_through_its_file() {
    let Some(venv) = common::pytest_env("pytest, rstest_worker") else {
        return;
    };
    let d = logged_suite(
        "held",
        &[
            (
                "test_a_slow.py",
                "import pytest\nfrom logged import log\n\n\n\
                 @pytest.mark.parametrize(\"i\", range(6))\n\
                 def test_slow(i):\n    log(f\"slow{i}\", 0.75)\n",
            ),
            (
                "test_b_quick.py",
                "from logged import log\n\n\ndef test_quick():\n    log(\"quick\")\n",
            ),
        ],
    );
    let (code, out) = run_capped(&venv, &d, &["-n", "2", "--collect", "lazy"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("7 passed"), "{out}");
    let order = read_order(&d);
    let at = |name: &str| order.iter().position(|n| n == name).unwrap();
    assert!(
        at("quick") < at("slow3"),
        "held until the slow file was nearly done: {order:?}"
    );
    let _ = std::fs::remove_dir_all(&d);
}

/// The longest test of an over-share file sat where the file has it, so it
/// started late and ended the run alone (aiohttp: lazy 81s, full 67s). It
/// goes out first now.
#[test]
fn lazy_starts_an_over_share_files_longest_test_first() {
    let Some(venv) = common::pytest_env("pytest, rstest_worker") else {
        return;
    };
    let d = logged_suite(
        "longest",
        &[
            (
                "test_big.py",
                "import pytest\nfrom logged import log\n\n\n\
                 @pytest.mark.parametrize(\"i\", range(4))\n\
                 def test_short(i):\n    log(\"short\")\n\n\n\
                 @pytest.mark.parametrize(\"i\", range(2))\n\
                 def test_mid(i):\n    log(\"mid\", 1.1)\n\n\n\
                 def test_long():\n    log(\"long\", 2.5)\n",
            ),
            ("test_small.py", "def test_one():\n    pass\n"),
        ],
    );
    let lazy = ["-n", "2", "--collect", "lazy"];
    let (code, out) = run_capped(&venv, &d, &lazy);
    assert_eq!(code, 0, "{out}");
    // Only the warm run counts: the order needs the cached times.
    std::fs::remove_file(d.join("order")).unwrap();
    let (code, out) = run_capped(&venv, &d, &lazy);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("8 passed"), "{out}");
    let order = read_order(&d);
    assert_eq!(order[0], "long", "{order:?}");
    // `--dist loadfile` keeps the file's own order.
    std::fs::remove_file(d.join("order")).unwrap();
    let strict: Vec<&str> = lazy.iter().copied().chain(["--dist", "loadfile"]).collect();
    let (code, out) = run_capped(&venv, &d, &strict);
    assert_eq!(code, 0, "{out}");
    let order = read_order(&d);
    assert_eq!(order.last().unwrap(), "long", "{order:?}");
    let _ = std::fs::remove_dir_all(&d);
}

/// [`run`] killed after 120s: the bug this guards against hung the run.
fn run_capped(venv: &Option<PathBuf>, dir: &Path, extra: &[&str]) -> (i32, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rstest"));
    cmd.args(extra)
        .current_dir(dir)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(v) = venv {
        let path = std::env::var("PATH").unwrap_or_default();
        cmd.env("VIRTUAL_ENV", v)
            .env("PATH", format!("{}:{}", v.join("bin").display(), path));
    }
    let mut child = cmd.spawn().expect("run rstest");
    let deadline = Instant::now() + Duration::from_secs(120);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("rstest hung past 120s in {}", dir.display());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let out = child.wait_with_output().unwrap();
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.code().unwrap_or(-1), s)
}
