//! End-to-end test for SIGTERM on a parallel run: a CI job killed by its
//! timeout must still get a summary naming the hung test, a replay journal and
//! the requested reports, and must leave no worker running.
//!
//! Needs a python with pytest and the rstest worker; skips cleanly otherwise.
//! Local: `RSTEST_TEST_VENV=/path/to/venv cargo test -p rstest-cli --test interrupt`
#![cfg(unix)]

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

mod common;

fn pytest_env() -> Option<Option<PathBuf>> {
    common::pytest_env("pytest, rstest_worker")
}

fn fresh_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rstest-interrupt-it-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Poll `cond` until it holds or `limit` passes.
fn wait_for(limit: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + limit;
    while Instant::now() < end {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

fn alive(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn sigterm_stops_the_pool(tag: &str, extra: &[&str]) {
    let Some(venv) = pytest_env() else { return };
    let dir = fresh_dir(tag);
    // The hung test writes its worker's pid, so the test can both wait for it
    // to be running and check the worker is gone afterwards.
    std::fs::write(
        dir.join("test_hang.py"),
        "import os, time\n\ndef test_hang():\n    \
         open('hang.pid', 'w').write(str(os.getpid()))\n    time.sleep(300)\n",
    )
    .unwrap();
    std::fs::write(dir.join("test_ok.py"), "def test_ok():\n    pass\n").unwrap();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rstest"));
    cmd.args([
        "-n",
        "2",
        "-q",
        "--junitxml",
        "j.xml",
        "--report-json",
        "r.json",
    ])
    .args(extra)
    .current_dir(&dir)
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    if let Some(v) = &venv {
        let path = std::env::var("PATH").unwrap_or_default();
        cmd.env("VIRTUAL_ENV", v)
            .env("PATH", format!("{}:{path}", v.join("bin").display()));
    }
    let mut child = cmd.spawn().expect("spawn rstest");
    let pidfile = dir.join("hang.pid");
    let started = wait_for(Duration::from_secs(60), || {
        std::fs::read_to_string(&pidfile).is_ok_and(|s| !s.is_empty())
    });
    if !started {
        let _ = child.kill();
        panic!("the hanging test never started");
    }
    let worker_pid = std::fs::read_to_string(&pidfile).unwrap();
    Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    let exited = wait_for(Duration::from_secs(20), || {
        child.try_wait().is_ok_and(|s| s.is_some())
    });
    if !exited {
        let _ = child.kill();
        let _ = Command::new("kill").args(["-9", &worker_pid]).status();
        panic!("rstest did not exit after SIGTERM");
    }
    let out = child.wait_with_output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let worker_gone = wait_for(Duration::from_secs(5), || !alive(&worker_pid));
    if !worker_gone {
        let _ = Command::new("kill").args(["-9", &worker_pid]).status();
    }
    let journal = dir.join(".rstest_cache/replay/latest.json").is_file();
    let junit = std::fs::read_to_string(dir.join("j.xml")).unwrap_or_default();
    let report = dir.join("r.json").is_file();
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(out.status.code(), Some(2), "{text}");
    assert!(text.contains("interrupted by SIGTERM"), "{text}");
    assert!(text.contains("test_hang.py::test_hang"), "{text}");
    assert!(worker_gone, "worker {worker_pid} outlived rstest\n{text}");
    assert!(journal, "no replay journal written\n{text}");
    assert!(junit.contains("interrupted by SIGTERM"), "{junit}");
    assert!(report, "no --report-json written\n{text}");
}

#[test]
fn sigterm_stops_the_eager_pool_and_keeps_the_artifacts() {
    sigterm_stops_the_pool("eager", &["--collect", "full"]);
}

#[test]
fn sigterm_stops_the_lazy_pool_and_keeps_the_artifacts() {
    sigterm_stops_the_pool("lazy", &["--collect", "lazy"]);
}

/// `-n 0` (the byte-exact single session): the orchestrator must outlive the
/// signal so pytest prints its KeyboardInterrupt summary and the reports are
/// written with pytest's INTERRUPTED (2). `group` sends `sig` to the whole
/// process group (Ctrl-C, a CI cancel); otherwise it goes to rstest's pid
/// alone and must be passed on to the session, even while a test hangs. The
/// hung test's slow teardown must finish either way: the session gets exactly
/// one SIGINT, and a second would cut it short.
fn signal_stops_the_single_session(tag: &str, sig: &str, group: bool) {
    use std::os::unix::process::CommandExt;
    let Some(venv) = pytest_env() else { return };
    let dir = fresh_dir(tag);
    std::fs::write(
        dir.join("test_hang.py"),
        "import os, time, pytest\n\n@pytest.fixture\ndef slow_teardown():\n    \
         yield\n    time.sleep(1.5)\n    open('torn_down', 'w').close()\n\n\
         def test_ok():\n    pass\n\ndef test_hang(slow_teardown):\n    \
         open('hang.pid', 'w').write(str(os.getpid()))\n    time.sleep(300)\n",
    )
    .unwrap();
    // A slow KeyboardInterrupt hook ahead of the worker's (pytest's terminal
    // reporter formatting the traceback on a loaded CI runner) must not delay
    // the session telling rstest it got the SIGINT past `SIGINT_GRACE`: a
    // second SIGINT would cut this hook short.
    std::fs::write(
        dir.join("conftest.py"),
        "import time\n\ndef pytest_keyboard_interrupt(excinfo):\n    \
         time.sleep(1)\n    open('hook_done', 'w').close()\n",
    )
    .unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rstest"));
    cmd.args(["-n", "0", "--junitxml", "j.xml", "--report-json", "r.json"])
        .current_dir(&dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    if let Some(v) = &venv {
        let path = std::env::var("PATH").unwrap_or_default();
        cmd.env("VIRTUAL_ENV", v)
            .env("PATH", format!("{}:{path}", v.join("bin").display()));
    }
    let mut child = cmd.spawn().expect("spawn rstest");
    let pgid = format!("-{}", child.id());
    let pidfile = dir.join("hang.pid");
    let started = wait_for(Duration::from_secs(60), || {
        std::fs::read_to_string(&pidfile).is_ok_and(|s| !s.is_empty())
    });
    if !started {
        let _ = Command::new("kill").args(["-9", "--", &pgid]).status();
        panic!("the hanging test never started");
    }
    let worker_pid = std::fs::read_to_string(&pidfile).unwrap();
    let target = if group {
        pgid.clone()
    } else {
        child.id().to_string()
    };
    Command::new("kill")
        .args([sig, "--", &target])
        .status()
        .unwrap();
    let exited = wait_for(Duration::from_secs(20), || {
        child.try_wait().is_ok_and(|s| s.is_some())
    });
    if !exited {
        let _ = Command::new("kill").args(["-9", "--", &pgid]).status();
        panic!("rstest did not exit after the signal");
    }
    let out = child.wait_with_output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let worker_gone = wait_for(Duration::from_secs(5), || !alive(&worker_pid));
    if !worker_gone {
        let _ = Command::new("kill").args(["-9", &worker_pid]).status();
    }
    let junit = std::fs::read_to_string(dir.join("j.xml")).unwrap_or_default();
    let report = std::fs::read_to_string(dir.join("r.json")).unwrap_or_default();
    let torn_down = dir.join("torn_down").is_file();
    let hook_done = dir.join("hook_done").is_file();
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(out.status.code(), Some(2), "{text}");
    assert!(text.contains("KeyboardInterrupt"), "{text}");
    assert!(worker_gone, "worker {worker_pid} outlived rstest\n{text}");
    assert!(torn_down, "a second SIGINT cut the teardown short\n{text}");
    assert!(
        hook_done,
        "a second SIGINT cut the interrupt hooks short\n{text}"
    );
    assert!(junit.contains("test_ok"), "{junit}");
    let report: serde_json::Value = serde_json::from_str(&report).expect("--report-json");
    assert_eq!(report["meta"]["exitstatus"], 2, "{report}");
}

#[test]
fn sigint_to_the_group_lets_the_single_session_finish_and_report() {
    signal_stops_the_single_session("n0-sigint", "-INT", true);
}

#[test]
fn sigterm_to_rstest_is_passed_on_to_the_single_session() {
    signal_stops_the_single_session("n0-sigterm", "-TERM", false);
}

/// `-n 0`, SIGINT to rstest's pid alone (`kill -INT PID`) while a test hangs:
/// the session never reports a SIGINT of its own, so it is passed on.
#[test]
fn sigint_to_rstest_alone_stops_a_hung_single_session() {
    signal_stops_the_single_session("n0-sigint-pid-hang", "-INT", false);
}

/// `--deadline`: with nobody sending a signal, a hung run still stops when the
/// deadline passes, names the hung test and writes its reports. `hang` is the
/// hung test's body; `journal` whether a replay journal is expected (a pool
/// run); `from_settings` sets it in `[tool.rstest]` instead of the flag.
/// Returns the combined output.
fn deadline_stops(
    tag: &str,
    extra: &[&str],
    hang: &str,
    journal: bool,
    from_settings: bool,
) -> Option<String> {
    let venv = pytest_env()?;
    let dir = fresh_dir(tag);
    std::fs::write(
        dir.join("test_hang.py"),
        format!("import signal, time\n\ndef test_hang():\n    {hang}\n"),
    )
    .unwrap();
    // Sorts first, so `-n 0` runs it before the hang.
    std::fs::write(dir.join("test_a_ok.py"), "def test_ok():\n    pass\n").unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rstest"));
    if from_settings {
        std::fs::write(
            dir.join("pyproject.toml"),
            "[tool.rstest]\ndeadline = \"4s\"\n",
        )
        .unwrap();
    } else {
        cmd.args(["--deadline", "4s"]);
    }
    cmd.args(["--junitxml", "j.xml", "--report-json", "r.json"])
        .args(extra)
        .current_dir(&dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(v) = &venv {
        let path = std::env::var("PATH").unwrap_or_default();
        cmd.env("VIRTUAL_ENV", v)
            .env("PATH", format!("{}:{path}", v.join("bin").display()));
    }
    let start = Instant::now();
    let mut child = cmd.spawn().expect("spawn rstest");
    let exited = wait_for(Duration::from_secs(60), || {
        child.try_wait().is_ok_and(|s| s.is_some())
    });
    if !exited {
        let _ = child.kill();
        panic!("rstest did not stop at its --deadline");
    }
    let took = start.elapsed();
    let out = child.wait_with_output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let junit = std::fs::read_to_string(dir.join("j.xml")).unwrap_or_default();
    let report = std::fs::read_to_string(dir.join("r.json")).unwrap_or_default();
    let has_journal = dir.join(".rstest_cache/replay/latest.json").is_file();
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(out.status.code(), Some(2), "{text}");
    assert!(
        took >= Duration::from_secs(4),
        "stopped before the deadline ({took:?})\n{text}"
    );
    assert!(text.contains("interrupted by --deadline 4s"), "{text}");
    assert!(junit.contains("test_ok"), "{junit}");
    let report: serde_json::Value = serde_json::from_str(&report).expect("--report-json");
    assert_eq!(report["meta"]["exitstatus"], 2, "{report}");
    assert_eq!(has_journal, journal, "replay journal\n{text}");
    Some(text)
}

const SLEEP: &str = "time.sleep(300)";

/// [`deadline_stops`] with `--deadline` on the command line.
fn deadline_stops_the_run(tag: &str, extra: &[&str], hang: &str, journal: bool) -> Option<String> {
    deadline_stops(tag, extra, hang, journal, false)
}

#[test]
fn deadline_from_settings_stops_the_pool() {
    if let Some(text) = deadline_stops("dl-settings", &["-n", "2"], SLEEP, true, true) {
        assert!(text.contains("test_hang.py::test_hang"), "{text}");
    }
}

#[test]
fn deadline_stops_the_eager_pool_and_keeps_the_artifacts() {
    if let Some(text) =
        deadline_stops_the_run("dl-eager", &["-n", "2", "--collect", "full"], SLEEP, true)
    {
        assert!(text.contains("test_hang.py::test_hang"), "{text}");
    }
}

#[test]
fn deadline_stops_the_lazy_pool_and_keeps_the_artifacts() {
    if let Some(text) =
        deadline_stops_the_run("dl-lazy", &["-n", "2", "--collect", "lazy"], SLEEP, true)
    {
        assert!(text.contains("test_hang.py::test_hang"), "{text}");
    }
}

/// `-n 0`: the session gets a SIGINT and prints pytest's own summary.
#[test]
fn deadline_interrupts_the_single_session() {
    if let Some(text) = deadline_stops_the_run("dl-n0", &["-n", "0"], SLEEP, false) {
        assert!(text.contains("KeyboardInterrupt"), "{text}");
    }
}

/// `-n 0`, a test that ignores SIGINT (stuck outside Python, in effect): the
/// session is killed after the grace, so the deadline still holds.
#[test]
fn deadline_kills_a_single_session_that_ignores_sigint() {
    deadline_stops_the_run(
        "dl-n0-ignore",
        &["-n", "0"],
        "signal.signal(signal.SIGINT, signal.SIG_IGN); time.sleep(300)",
        false,
    );
}
