//! End-to-end tests for `rstest xdist-removal-check`: a tiny project in a temp
//! dir, the real binary, asserting the exit code (the CI gate), the report and
//! the JSON document. They need a python with pytest (not pytest-xdist: the
//! scan is static) and skip cleanly otherwise. Local:
//! `RSTEST_TEST_VENV=/path/to/venv cargo test -p rstest-cli --test xdist_removal`

use std::path::{Path, PathBuf};
use std::process::Command;

mod common;

fn python() -> Option<PathBuf> {
    common::python("pytest")
}

fn fresh_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rstest-xr-test-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn run(py: &Path, dir: &Path, extra: &[&str]) -> (i32, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_rstest"))
        .arg("xdist-removal-check")
        .arg("--python")
        .arg(py)
        .args(extra)
        .current_dir(dir)
        .env_remove("PYTEST_ADDOPTS")
        .output()
        .expect("run rstest");
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.code().unwrap_or(-1), s)
}

#[test]
fn clean_project_is_ready() {
    let Some(py) = python() else { return };
    let dir = fresh_dir("clean");
    std::fs::write(dir.join("pytest.ini"), "[pytest]\naddopts = -q\n").unwrap();
    std::fs::write(
        dir.join("test_a.py"),
        "def test_a(worker_id):\n    assert worker_id\n",
    )
    .unwrap();
    let (code, out) = run(&py, &dir, &[]);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("==> ready"), "{out}");
}

#[test]
fn xdist_leftovers_block_and_land_in_json() {
    let Some(py) = python() else { return };
    let dir = fresh_dir("blocked");
    std::fs::write(
        dir.join("pytest.ini"),
        "[pytest]\naddopts = -n 4 --dist loadgroup --tx popen\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("conftest.py"),
        "from xdist import is_xdist_worker\n\ndef pytest_testnodedown(node, error):\n    pass\n",
    )
    .unwrap();
    std::fs::write(dir.join("test_a.py"), "def test_a():\n    pass\n").unwrap();
    let json = dir.join("out.json");
    let (code, out) = run(&py, &dir, &["--xdist-removal-json", json.to_str().unwrap()]);
    let doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&json).unwrap()).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("[BLOCKS] pytest.ini addopts: -n 4"), "{out}");
    assert!(out.contains("dist = \"loadgroup\""), "{out}");
    assert!(out.contains("conftest.py:1"), "{out}");
    assert!(out.contains("unknown hook 'pytest_testnodedown'"), "{out}");
    assert_eq!(doc["meta"]["kind"], "xdist-removal-check");
    assert_eq!(doc["ready"], false);
    // Blocking ones only: installed plugins add environment-dependent gates.
    let kinds: Vec<&str> = doc["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["blocking"] == true)
        .map(|f| f["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        [
            "addopts_ignored",
            "addopts_ignored",
            "addopts_flag",
            "import",
            "hook"
        ],
        "{doc}"
    );
}

#[test]
fn allow_list_passes_the_gate() {
    let Some(py) = python() else { return };
    let dir = fresh_dir("allow");
    std::fs::write(dir.join("pytest.ini"), "[pytest]\naddopts = -n 4\n").unwrap();
    std::fs::write(dir.join("test_a.py"), "def test_a():\n    pass\n").unwrap();
    let (code, out) = run(&py, &dir, &["--migrate-allow", "pytest.ini"]);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("[ALLOWED]"), "{out}");
}

#[test]
fn json_report_creates_its_parent_directory() {
    let Some(py) = python() else { return };
    let dir = fresh_dir("jsondir");
    std::fs::write(dir.join("test_a.py"), "def test_a():\n    pass\n").unwrap();
    let (code, out) = run(&py, &dir, &["--xdist-removal-json", "out/nested/x.json"]);
    let doc = std::fs::read_to_string(dir.join("out/nested/x.json"));
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(code, 0, "{out}");
    let doc: serde_json::Value = serde_json::from_str(&doc.expect("json written")).unwrap();
    assert_eq!(doc["ready"], true);
}

#[test]
fn unwritable_json_report_names_the_path_and_exits_2() {
    let Some(py) = python() else { return };
    let dir = fresh_dir("jsonblocked");
    std::fs::write(dir.join("test_a.py"), "def test_a():\n    pass\n").unwrap();
    // A regular file where the report's parent directory should be.
    std::fs::write(dir.join("blocker"), "").unwrap();
    let (code, out) = run(&py, &dir, &["--xdist-removal-json", "blocker/x.json"]);
    let _ = std::fs::remove_dir_all(&dir);
    // Exit 1 means "not ready"; an rstest error must not read as a finding.
    assert_eq!(code, 2, "{out}");
    assert!(out.contains("blocker"), "{out}");
}

#[test]
fn internal_error_exits_2_and_drops_a_stale_report() {
    // No interpreter needed: the run fails resolving the bogus one.
    let dir = fresh_dir("noipy");
    let json = dir.join("x.json");
    std::fs::write(&json, r#"{"ready": true}"#).unwrap();
    let (code, out) = run(
        Path::new("/nonexistent/rstest-python"),
        &dir,
        &["--xdist-removal-json", json.to_str().unwrap()],
    );
    let stale = json.exists();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(code, 2, "{out}");
    assert!(!stale, "a stale ready report must not survive a failed run");
}

#[test]
fn fix_rewrites_the_config_and_the_trial_passes() {
    let Some(py) = python() else { return };
    let dir = fresh_dir("fix");
    std::fs::write(
        dir.join("pytest.ini"),
        "[pytest]\n# ours\naddopts = -q -n 2 --dist loadfile -p xdist\n",
    )
    .unwrap();
    std::fs::write(dir.join("test_a.py"), "def test_a():\n    pass\n").unwrap();
    let json = dir.join("out.json");
    // PYTEST_ADDOPTS is reported, never rewritten.
    let out = Command::new(env!("CARGO_BIN_EXE_rstest"))
        .args(["xdist-removal-check", "--python"])
        .arg(&py)
        .args(["--fix", "--xdist-trial", "--xdist-removal-json"])
        .arg(&json)
        .current_dir(&dir)
        .env("PYTEST_ADDOPTS", "--maxprocesses 2")
        .output()
        .expect("run rstest");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let ini = std::fs::read_to_string(dir.join("pytest.ini")).unwrap();
    let pyproject = std::fs::read_to_string(dir.join("pyproject.toml")).unwrap_or_default();
    let doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&json).unwrap()).unwrap();
    // Without PYTEST_ADDOPTS: the fixed project is ready, and the trial ran.
    let (code, again) = run(&py, &dir, &["--fix", "--xdist-trial"]);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        out.status.code(),
        Some(1),
        "PYTEST_ADDOPTS still blocks: {text}"
    );
    assert!(
        text.contains("[BLOCKS] PYTEST_ADDOPTS: --maxprocesses 2"),
        "{text}"
    );
    assert_eq!(ini, "[pytest]\n# ours\naddopts = -q\n");
    assert_eq!(
        pyproject,
        "[tool.rstest]\nnumprocesses = 2\ndist = \"loadfile\"\n"
    );
    let fixed: Vec<bool> = doc["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["blocking"] == true)
        .map(|f| f["fixed"].as_bool().unwrap())
        .collect();
    assert_eq!(fixed, [true, true, true, false], "{doc}");
    assert_eq!(code, 0, "{again}");
    assert!(again.contains("--fix: nothing to change"), "{again}");
    assert!(again.contains("TRIAL: 1 test(s) ran"), "{again}");
    assert!(again.contains("==> ready"), "{again}");
}

#[test]
fn migrate_check_fix_points_at_xdist_removal_check() {
    let dir = fresh_dir("mcfix");
    let out = Command::new(env!("CARGO_BIN_EXE_rstest"))
        .args(["migrate-check", "--fix"])
        .current_dir(&dir)
        .output()
        .expect("run rstest");
    let _ = std::fs::remove_dir_all(&dir);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert!(err.contains("xdist-removal-check --fix"), "{err}");
}
