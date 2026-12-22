//! End-to-end tests for `rstest plugin-check`: a tiny suite in a temp dir, the
//! real binary, asserting the exit code (the CI gate), the table row and the
//! `--plugin-check-json` document.
//!
//! These need a python with pytest and skip cleanly otherwise. Locally:
//! `RSTEST_TEST_VENV=/path/to/venv cargo test -p rstest-cli --test plugin_check`

use std::path::{Path, PathBuf};
use std::process::Command;

mod common;

fn fresh_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rstest-pc-test-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Run `rstest plugin-check <extra>` in `dir`; returns (exit, stdout, stderr).
fn run(venv: &Option<PathBuf>, dir: &Path, extra: &[&str]) -> (i32, String, String) {
    run_env(venv, dir, extra, &[])
}

fn run_env(
    venv: &Option<PathBuf>,
    dir: &Path,
    extra: &[&str],
    env: &[(&str, &str)],
) -> (i32, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rstest"));
    cmd.arg("plugin-check")
        .args(extra)
        .current_dir(dir)
        .env_remove("PYTEST_DISABLE_PLUGIN_AUTOLOAD")
        .envs(env.iter().copied());
    if let Some(v) = venv {
        let path = std::env::var("PATH").unwrap_or_default();
        cmd.env("VIRTUAL_ENV", v)
            .env("PATH", format!("{}:{path}", v.join("bin").display()));
    }
    let out = cmd.output().expect("run rstest");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// A suite named by `pyproject.toml`, with `tests` written to `test_p.py`.
fn suite(tag: &str, tests: &str) -> PathBuf {
    let dir = fresh_dir(tag);
    std::fs::write(
        dir.join("pyproject.toml"),
        "[project]\nname = \"pytest-pcdemo\"\nversion = \"0\"\n",
    )
    .unwrap();
    std::fs::write(dir.join("test_p.py"), tests).unwrap();
    dir
}

fn json(path: &Path) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn clean_suite_works_and_writes_json() {
    let Some(venv) = common::pytest_env("pytest") else {
        return;
    };
    let dir = suite(
        "works",
        "def test_a():\n    pass\n\ndef test_b():\n    pass\n",
    );
    let out_json = dir.join("pc.json");
    let (code, out, err) = run(
        &venv,
        &dir,
        &["--plugin-check-json", out_json.to_str().unwrap()],
    );
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(out.starts_with("| # | Plugin |"), "header first:\n{out}");
    assert!(
        out.contains("| – | pytest-pcdemo | – | ✅ Works | V | Own suite: 2 tests identical"),
        "{out}"
    );
    assert!(err.contains("3/3 rstest -n 0 skipped"), "{err}");
    // Not an installed distribution: rstest says workers can't auto-load it.
    assert!(
        err.contains("pytest-pcdemo is not installed with a pytest11 entry point"),
        "{err}"
    );
    let doc = json(&out_json);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(doc["meta"]["kind"], "plugin-check");
    assert_eq!(doc["verdict"], "works");
    assert_eq!(doc["plugin"]["name"], "pytest-pcdemo");
    assert!(doc["plugin"].get("version").is_none(), "{doc}");
    let legs = doc["legs"].as_array().unwrap();
    assert_eq!(legs.len(), 2, "{doc}");
    assert_eq!(legs[0]["label"], "pytest");
    assert!(legs[0].get("differ").is_none(), "{doc}");
    assert_eq!(
        (legs[1]["tests"].as_u64(), legs[1]["differ"].as_u64()),
        (Some(2), Some(0))
    );
    assert_eq!(doc["row"].as_str().unwrap(), out.lines().nth(2).unwrap());
}

#[test]
fn autoload_disabled_and_red_baseline_get_notes() {
    let Some(venv) = common::pytest_env("pytest") else {
        return;
    };
    let dir = suite(
        "red",
        "def test_a():\n    pass\n\ndef test_red():\n    assert False\n",
    );
    let (code, out, err) = run_env(&venv, &dir, &[], &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")]);
    let _ = std::fs::remove_dir_all(&dir);
    // Same failure on both sides is identical, so still ✅ Works.
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(
        err.contains("PYTEST_DISABLE_PLUGIN_AUTOLOAD is set"),
        "{err}"
    );
    assert!(
        err.contains("your pytest run was already red (1 failing)"),
        "{err}"
    );
}

#[test]
fn plugin_installed_from_cwd_is_found_without_pyproject_name() {
    let Some(venv) = common::pytest_env("pytest") else {
        return;
    };
    // A setup.py-only checkout whose directory isn't the distribution's name
    // (python-pytest-cases, a CI workspace): the plugin is the distribution
    // installed from this directory, found through its PEP 610 direct_url.json.
    let dir = fresh_dir("setuppy");
    std::fs::write(dir.join("setup.py"), "").unwrap();
    std::fs::write(dir.join("test_p.py"), "def test_a():\n    pass\n").unwrap();
    let site = fresh_dir("setuppy-site");
    let info = site.join("pytest_pcfake-1.0.dist-info");
    std::fs::create_dir_all(&info).unwrap();
    std::fs::write(
        info.join("METADATA"),
        "Metadata-Version: 2.1\nName: pytest_pcfake\nVersion: 1.0\n",
    )
    .unwrap();
    std::fs::write(
        info.join("entry_points.txt"),
        "[pytest11]\npcfake = pcfake_plugin\n",
    )
    .unwrap();
    std::fs::write(
        info.join("direct_url.json"),
        format!(
            "{{\"url\": \"file://{}\", \"dir_info\": {{\"editable\": true}}}}",
            dir.display()
        ),
    )
    .unwrap();
    std::fs::write(site.join("pcfake_plugin.py"), "").unwrap();
    let out_json = dir.join("pc.json");
    let (code, out, err) = run_env(
        &venv,
        &dir,
        &["--plugin-check-json", out_json.to_str().unwrap()],
        &[("PYTHONPATH", site.to_str().unwrap())],
    );
    let doc = json(&out_json);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&site);
    assert_eq!(code, 0, "{out}\n{err}");
    // Named by the distribution (PEP 503-normalized), not the directory.
    assert!(
        out.contains("| – | pytest-pcfake | – | ✅ Works |"),
        "{out}"
    );
    assert!(
        !err.contains("not installed with a pytest11 entry point"),
        "{err}"
    );
    assert_eq!(doc["plugin"]["name"], "pytest-pcfake");
    assert_eq!(doc["plugin"]["version"], "1.0");
    assert_eq!(doc["plugin"]["entry_points"][0], "pcfake = pcfake_plugin");
}

#[test]
fn pool_only_difference_is_serial_only() {
    let Some(venv) = common::pytest_env("pytest") else {
        return;
    };
    // RSTEST_WORKER_ID is set in pool workers only, never at -n 0.
    let dir = suite(
        "n0",
        "import os\n\
         def test_ok():\n    pass\n\n\
         def test_pool():\n    assert 'RSTEST_WORKER_ID' not in os.environ\n",
    );
    let out_json = dir.join("pc.json");
    let (code, out, err) = run(
        &venv,
        &dir,
        &["--plugin-check-json", out_json.to_str().unwrap()],
    );
    assert_eq!(code, 1, "{out}\n{err}");
    assert!(
        out.contains("| 🔶 `-n 0` | V | Own suite: 1 of 2 tests differ"),
        "{out}"
    );
    assert!(err.contains("3/3 rstest -n 0…"), "{err}");
    let doc = json(&out_json);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(doc["verdict"], "n0");
    let legs = doc["legs"].as_array().unwrap();
    assert_eq!(legs.len(), 3, "{doc}");
    assert_eq!(
        (legs[2]["label"].as_str(), legs[2]["n"].as_str()),
        (Some("rstest -n 0"), Some("0"))
    );
    assert_eq!(legs[2]["differ"], 0);
}

#[test]
fn difference_at_n0_too_differs_serially() {
    let Some(venv) = common::pytest_env("pytest") else {
        return;
    };
    // RSTEST_RUN_UID is set in every rstest worker, -n 0 included.
    let dir = suite(
        "serial",
        "import os\n\
         def test_ok():\n    pass\n\n\
         def test_rs():\n    assert 'RSTEST_RUN_UID' not in os.environ\n",
    );
    let (code, out, err) = run(&venv, &dir, &[]);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(code, 1, "{out}\n{err}");
    assert!(out.contains("| ❓ Differs serially |"), "{out}");
    assert!(out.contains("and at -n 0"), "{out}");
}

#[test]
fn no_tests_is_no_verdict_and_drops_stale_json() {
    let Some(venv) = common::pytest_env("pytest") else {
        return;
    };
    let dir = suite("empty", "x = 1\n");
    let out_json = dir.join("pc.json");
    std::fs::write(&out_json, "{\"stale\": true}").unwrap();
    let (code, out, err) = run(
        &venv,
        &dir,
        &["--plugin-check-json", out_json.to_str().unwrap()],
    );
    let stale = out_json.exists();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(code, 2, "{out}\n{err}");
    assert!(out.contains("rstest plugin-check: no verdict: "), "{out}");
    assert!(
        !out.contains("| # | Plugin |"),
        "no table without a verdict:\n{out}"
    );
    assert!(!stale, "a stale --plugin-check-json must be removed");
}

#[test]
fn collection_error_is_no_verdict() {
    let Some(venv) = common::pytest_env("pytest") else {
        return;
    };
    let dir = suite("collerr", "def test_a():\n    pass\n");
    std::fs::write(dir.join("test_broken.py"), "import no_such_module_pc\n").unwrap();
    let (code, out, err) = run(&venv, &dir, &[]);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(code, 2, "{out}\n{err}");
    assert!(
        out.contains("no verdict: pytest hit 1 collection error"),
        "{out}"
    );
}

#[test]
fn pytest_usage_error_is_no_verdict() {
    let Some(venv) = common::pytest_env("pytest") else {
        return;
    };
    let dir = suite("usage", "def test_a():\n    pass\n");
    let (code, out, err) = run(&venv, &dir, &["--no-such-pytest-flag"]);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(code, 2, "{out}\n{err}");
    assert!(
        out.contains("no verdict: pytest produced no run (exit "),
        "{out}"
    );
}

#[test]
fn rstest_only_collection_error_is_no_verdict() {
    let Some(venv) = common::pytest_env("pytest") else {
        return;
    };
    // Imports cleanly under pytest, fails to import in any rstest worker: the
    // verdict must not bless tests the pool never ran.
    let dir = suite(
        "rscoll",
        "import os\n\
         assert 'RSTEST_RUN_UID' not in os.environ\n\
         def test_a():\n    pass\n",
    );
    let (code, out, err) = run(&venv, &dir, &[]);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(code, 2, "{out}\n{err}");
    assert!(
        out.contains("no verdict: rstest hit 1 collection error"),
        "{out}"
    );
}
