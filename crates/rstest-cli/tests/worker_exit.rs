//! End-to-end guard: the run's post-run saves overlap worker teardown, yet the
//! run never exits before its workers do.
//!
//! A test registers an `atexit` handler that keeps its worker alive for a
//! while, then writes a marker file. `durations.json` must be written before
//! the marker (the save didn't wait for teardown), and the marker must exist
//! once rstest returns (rstest still waited for the worker).
//!
//! Needs a python with pytest and the rstest worker; skips cleanly otherwise.
//! Local: `RSTEST_TEST_VENV=/path/to/venv cargo test -p rstest-cli --test worker_exit`
#![cfg(unix)]

use std::process::Command;
use std::time::SystemTime;

mod common;

fn mtime(p: &std::path::Path) -> SystemTime {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

/// Run `rstest <args> -q` in `dir` with the test venv; panics unless it passes.
/// None when no python with pytest and the worker is available (skip).
fn run_rstest(
    dir: &std::path::Path,
    args: &[&str],
    envs: &[(&str, &std::path::Path)],
) -> Option<()> {
    let venv = common::pytest_env("pytest, rstest_worker")?;
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rstest"));
    cmd.args(args)
        .arg("-q")
        .current_dir(dir)
        .envs(envs.iter().copied())
        .env("PYTHONPATH", common::pythonpath_with_worker(None));
    if let Some(v) = &venv {
        let mut path = vec![v.join("bin")];
        path.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        cmd.env("PATH", std::env::join_paths(path).unwrap())
            .env("VIRTUAL_ENV", v);
    }
    let out = cmd.output().expect("spawn rstest");
    assert!(
        out.status.success(),
        "rstest failed:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Some(())
}

fn fresh_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("rstest-worker-exit-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn assert_saves_overlap_teardown(tag: &str, args: &[&str]) {
    let dir = fresh_dir(tag);
    let marker = dir.join("worker-exited");
    std::fs::write(
        dir.join("test_a.py"),
        "import atexit, os, time\n\n\
         def _late_exit():\n    \
         time.sleep(1.5)\n    \
         open(os.environ['EXIT_MARKER'], 'w').close()\n\n\
         def test_a():\n    \
         atexit.register(_late_exit)\n",
    )
    .unwrap();
    if run_rstest(&dir, args, &[("EXIT_MARKER", &marker)]).is_none() {
        return;
    }

    assert!(marker.exists(), "rstest returned before its worker exited");
    let durations = dir.join(".rstest_cache").join("durations.json");
    assert!(
        mtime(&durations) < mtime(&marker),
        "durations.json was saved only after the worker finished exiting"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// A worker exits without the interpreter's module teardown and final GC
/// (0.2-0.5s on a 10,000-test session, which rstest waits out), but still
/// joins non-daemon threads (and `concurrent.futures` pools), runs `atexit`
/// handlers and flushes stdio. A module-global object whose `__del__` sleeps
/// stands in for that teardown: only finalization runs it.
fn assert_exit_skips_finalization(tag: &str, args: &[&str]) {
    let dir = fresh_dir(tag);
    let marker = dir.join("exit-steps");
    std::fs::write(
        dir.join("test_a.py"),
        "import atexit, concurrent.futures, os, threading, time\n\n\
         class _SlowTeardown:\n    \
         def __del__(self):\n        \
         time.sleep(10)\n\n\
         _keep = _SlowTeardown()\n\n\
         def _mark(step):\n    \
         with open(os.environ['EXIT_MARKER'], 'a') as f:\n        \
         f.write(step + '\\n')\n\n\
         def _late_thread():\n    \
         time.sleep(0.3)\n    \
         _mark('thread')\n\n\
         def test_a():\n    \
         atexit.register(_mark, 'atexit')\n    \
         threading.Thread(target=_late_thread).start()\n    \
         pool = concurrent.futures.ThreadPoolExecutor(1)\n    \
         pool.submit(lambda: (time.sleep(0.3), _mark('pool')))\n",
    )
    .unwrap();
    let start = std::time::Instant::now();
    if run_rstest(&dir, args, &[("EXIT_MARKER", &marker)]).is_none() {
        return;
    }
    let took = start.elapsed();
    assert!(
        took < std::time::Duration::from_secs(8),
        "rstest waited {took:?} for the worker's interpreter finalization"
    );
    let mut steps: Vec<String> = std::fs::read_to_string(&marker)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect();
    steps.sort();
    assert_eq!(steps, ["atexit", "pool", "thread"], "exit steps that ran");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn single_worker_exit_skips_finalization() {
    assert_exit_skips_finalization("fin-single", &["-n", "1"]);
}

#[test]
fn pool_exit_skips_finalization() {
    assert_exit_skips_finalization("fin-pool", &["-n", "2", "--collect", "full"]);
}

#[test]
fn fork_pool_exit_skips_finalization() {
    assert_exit_skips_finalization("fin-fork", &["-n", "2", "--fork-pool"]);
}

#[test]
fn single_worker_saves_while_the_worker_exits() {
    assert_saves_overlap_teardown("single", &["-n", "1"]);
}

#[test]
fn pool_saves_while_workers_exit() {
    assert_saves_overlap_teardown("pool", &["-n", "2", "--collect", "full"]);
}

#[test]
fn lazy_pool_saves_while_workers_exit() {
    assert_saves_overlap_teardown("lazy", &["-n", "2", "--collect", "lazy"]);
}
