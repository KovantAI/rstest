//! End-to-end test: a plugin's `pytest_terminal_summary` output reaches the
//! user under the pool.
//!
//! Pool worker stdout is /dev/null, so whatever a plugin (memray, a conftest)
//! wrote in its terminal summary, or printed at sessionfinish (codspeed), used
//! to be lost. Workers now send
//! each section over the protocol and rstest prints it where pytest would.
//! pytest's own sections stay quiet: rstest renders the run's summary itself.
//!
//! Needs a python with pytest and the rstest worker; skips cleanly otherwise:
//! `RSTEST_TEST_VENV=/path/to/venv cargo test -p rstest-cli --test terminal_summary`

use std::process::Command;

mod common;

#[test]
fn plugin_terminal_summary_is_forwarded_from_pool_workers() {
    let Some(venv) = common::pytest_env("pytest, rstest_worker") else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("rstest-terminal-summary-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("pytest.ini"), "[pytest]\n").unwrap();
    std::fs::write(
        dir.join("conftest.py"),
        "import os\n\n\
         def pytest_terminal_summary(terminalreporter):\n    \
         terminalreporter.write_sep('=', 'plugin section')\n    \
         terminalreporter.write_line('tr-line ' + os.environ['RSTEST_WORKER_ID'])\n    \
         print('printed-line')\n\n\
         class Same:\n    \
         def pytest_terminal_summary(self):\n        \
         print('same-on-every-worker')\n\n\
         def pytest_configure(config):\n    \
         config.pluginmanager.register(Same())\n    \
         import pytest_azurepipelines\n    \
         config.pluginmanager.register(pytest_azurepipelines)\n\n\
         def pytest_sessionfinish(session):\n    \
         print('finish-print')\n",
    )
    .unwrap();
    // Stands in for a report plugin the replay calls once for the whole run:
    // its per-worker sessionfinish output (azurepipelines' ##vso) stays dark.
    std::fs::write(
        dir.join("pytest_azurepipelines.py"),
        "def pytest_sessionfinish(session):\n    print('replayed-vso')\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("test_a.py"),
        "def test_bad():\n    assert False\n\n\
         def test_ok_1():\n    pass\n\ndef test_ok_2():\n    pass\n\n\
         def test_ok_3():\n    pass\n",
    )
    .unwrap();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rstest"));
    cmd.args(["-n", "2"])
        .current_dir(&dir)
        .env("PYTHONPATH", common::pythonpath_with_worker(None));
    if let Some(v) = &venv {
        let path = std::env::var("PATH").unwrap_or_default();
        cmd.env("VIRTUAL_ENV", v)
            .env("PATH", format!("{}:{path}", v.join("bin").display()));
    }
    let out = cmd.output().expect("run rstest");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(out.status.code(), Some(1), "{stdout}{stderr}");
    for needle in [
        "plugin section",
        "tr-line gw",
        "printed-line",
        "finish-print",
    ] {
        assert!(stdout.contains(needle), "missing {needle:?}:\n{stdout}");
    }
    // Where pytest puts it: before the short test summary.
    let at = |s: &str| {
        stdout
            .find(s)
            .unwrap_or_else(|| panic!("no {s:?}:\n{stdout}"))
    };
    assert!(
        at("plugin section") < at("short test summary info"),
        "{stdout}"
    );
    assert!(!stdout.contains("replayed-vso"), "{stdout}");
    // Workers sending the same section show it once, and pytest's own
    // sections (rstest renders those) are never forwarded.
    assert_eq!(
        stdout.matches("same-on-every-worker").count(),
        1,
        "{stdout}"
    );
    assert_eq!(
        stdout.matches("short test summary info").count(),
        1,
        "{stdout}"
    );
}
