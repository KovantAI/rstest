//! End-to-end tests for `--stress-new`: a git repo whose diff adds or edits
//! tests, run through the real binary.
//!
//! These need a python with pytest and msgpack, and skip cleanly otherwise:
//! `RSTEST_TEST_VENV=/path/to/venv cargo test -p rstest-cli --test stress_new`

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

mod common;

struct Repo {
    dir: PathBuf,
    venv: Option<PathBuf>,
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A committed suite: one stable test and one that fails in every process but
/// the first (`old_marker`), so a stress round over it would fail.
const OLD: &str = "\
import os, pathlib

def test_stable():
    assert True

def test_old_flaky():
    marker = pathlib.Path(__file__).with_name('old_marker')
    seen = marker.exists()
    marker.touch()
    assert not seen
";

impl Repo {
    fn new(tag: &str) -> Option<Repo> {
        let venv = common::pytest_env("pytest,msgpack")?;
        let dir =
            std::env::temp_dir().join(format!("rstest-stress-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = Repo { dir, venv };
        repo.write("pytest.ini", "[pytest]\n");
        repo.write(".gitignore", "*_marker\n__pycache__\n");
        repo.write("test_old.py", OLD);
        repo.git(&["init", "-q"]);
        repo.commit();
        Some(repo)
    }

    fn write(&self, name: &str, body: &str) {
        std::fs::write(self.dir.join(name), body).unwrap();
    }

    fn git(&self, args: &[&str]) {
        let ok = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(&self.dir)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }

    fn commit(&self) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-qm", "c"]);
    }

    fn run(&self, args: &[&str]) -> (i32, String) {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rstest"));
        cmd.args(args).current_dir(&self.dir);
        // The PR base must come from this repo, not from the CI job running us.
        for var in [
            "GITHUB_BASE_REF",
            "CI_MERGE_REQUEST_DIFF_BASE_SHA",
            "CI_MERGE_REQUEST_TARGET_BRANCH_NAME",
            "BUILDKITE_PULL_REQUEST_BASE_BRANCH",
            "RSTEST_CACHE",
            "PYTEST_ADDOPTS",
        ] {
            cmd.env_remove(var);
        }
        if let Some(v) = &self.venv {
            let path = std::env::var("PATH").unwrap_or_default();
            cmd.env("VIRTUAL_ENV", v)
                .env("PATH", format!("{}:{path}", v.join("bin").display()));
        }
        let out = cmd.output().expect("run rstest");
        let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
        s.push_str(&String::from_utf8_lossy(&out.stderr));
        (out.status.code().unwrap_or(-1), s)
    }

    /// Every file under the project's caches, by relative path.
    fn caches(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                if e.path().is_dir() {
                    walk(&e.path(), out);
                } else {
                    out.insert(e.path(), std::fs::read(e.path()).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(&self.dir.join(".rstest_cache"), &mut out);
        walk(&self.dir.join(".pytest_cache"), &mut out);
        out
    }

    fn json(&self, name: &str) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(self.dir.join(".rstest_cache").join(name)).unwrap())
            .unwrap()
    }
}

#[test]
fn a_new_test_that_needs_another_file_fails_the_run_and_replays() {
    let Some(repo) = Repo::new("order") else {
        return;
    };
    // Every worker of the main run imports test_old.py; no round does.
    repo.write(
        "test_new.py",
        "import sys\n\ndef test_fine():\n    pass\n\ndef test_leans():\n    \
         assert 'test_old' in sys.modules, 'needs test_old'\n",
    );
    let (code, out) = repo.run(&["-n", "2", "--stress-new", "3"]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("4 passed"), "the main run is green\n{out}");
    assert!(
        out.contains("test_new.py::test_leans  failed 3/3, first in round 1"),
        "{out}"
    );
    assert!(!out.contains("::test_fine  failed"), "{out}");
    assert!(out.contains("needs test_old"), "the traceback shows\n{out}");

    // The kept journal re-runs that round by itself.
    let uid = out
        .split("rstest replay ")
        .nth(1)
        .and_then(|s| s.split_whitespace().next())
        .unwrap_or_else(|| panic!("no replay hint\n{out}"));
    let (code, out) = repo.run(&["replay", uid]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("1 failed, 1 passed"), "{out}");

    // CI uploads it under a fixed name; the next run must not leave it there.
    assert_eq!(repo.json("replay/stress.json")["run_uid"], uid);
    let (code, out) = repo.run(&["-n", "2", "test_new.py", "test_old.py::test_stable"]);
    assert_eq!(code, 0, "{out}");
    assert!(!repo.dir.join(".rstest_cache/replay/stress.json").exists());
}

#[test]
fn a_sharded_run_keeps_the_failing_rounds_journal() {
    let Some(repo) = Repo::new("shard") else {
        return;
    };
    // Every test fails in the rounds, so either shard has one to report.
    let body: String = (0..6)
        .map(|i| {
            format!(
                "def test_{i}():\n    m = pathlib.Path(__file__).with_name('{i}_marker')\n    \
                 seen = m.exists()\n    m.touch()\n    assert not seen\n\n"
            )
        })
        .collect();
    repo.write("test_new.py", &format!("import pathlib\n\n{body}"));
    let (code, out) = repo.run(&["-n", "2", "--shard", "1/2", "--stress-new", "1"]);
    assert_eq!(code, 1, "{out}");
    let replay = repo.dir.join(".rstest_cache/replay");
    assert!(!replay.join("latest.json").exists(), "{out}");
    let (code, out) = repo.run(&["replay", "--journal", ".rstest_cache/replay/stress.json"]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("failed"), "{out}");
}

#[test]
fn loadfile_keeps_a_files_order_in_the_rounds() {
    let Some(repo) = Repo::new("loadfile") else {
        return;
    };
    // Not in alphabetical order, the order nodeids sort in.
    repo.write(
        "test_new.py",
        "S = []\n\ndef test_writes():\n    S.append(1)\n\ndef test_reads():\n    assert S\n",
    );
    let (code, out) = repo.run(&["-n", "2", "--dist", "loadfile", "--stress-new", "2"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("2 tests passed 2 rounds"), "{out}");
}

#[test]
fn coverage_and_a_deadline_carry_over_the_rounds() {
    let Some(repo) = Repo::new("cov") else {
        return;
    };
    if common::pytest_env("pytest_cov").is_none() {
        return;
    }
    repo.write("test_new.py", "def test_new():\n    pass\n");
    let args = [
        "-n",
        "2",
        "--cov=.",
        "--cov-context=test",
        "--cov-report=xml",
        "--deadline",
        "5m",
    ];
    let (code, out) = repo.run(&args);
    assert_eq!(code, 0, "{out}");
    std::fs::remove_file(repo.dir.join("old_marker")).unwrap();
    let index = repo.json("coverage_index.json")["files"].clone();
    let (code, out) = repo.run(&[&args[..], &["--stress-new", "2"]].concat());
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("1 test passed 2 rounds"), "{out}");
    assert_eq!(repo.json("coverage_index.json")["files"], index);
}

#[test]
fn only_new_and_edited_tests_are_stressed_and_nothing_leaks_into_the_cache() {
    let Some(repo) = Repo::new("scope") else {
        return;
    };
    repo.write(
        "test_old.py",
        &OLD.replace("assert True", "assert 1 + 1 == 2"),
    );
    repo.write("test_new.py", "def test_new():\n    pass\n");
    let (code, out) = repo.run(&["-n", "2", "--stress-new", "3"]);
    // test_old_flaky fails in any second process, and shares a changed file.
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("2 new or edited tests x 3 rounds"), "{out}");
    assert!(out.contains("2 tests passed 3 rounds"), "{out}");

    // One run's worth of records, for the whole suite, and one journal.
    let latest = repo.json("replay/latest.json");
    assert_eq!(latest["collection_size"], 3, "{latest}");
    let journals: Vec<_> = repo
        .caches()
        .into_keys()
        .filter(|p| p.to_string_lossy().contains("/replay/"))
        .collect();
    assert_eq!(journals.len(), 2, "latest.json and the run: {journals:?}");
    let (_, flaky) = repo.run(&["explain", "test_new.py::test_new"]);
    assert!(!flaky.contains("4 runs"), "{flaky}");
}

#[test]
fn a_failing_round_leaves_the_project_caches_alone() {
    let Some(repo) = Repo::new("isolated") else {
        return;
    };
    repo.write("test_new.py", OLD.replace("old", "new").as_str());
    let (code, out) = repo.run(&["-n", "2", "--stress-new", "2"]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("::test_new_flaky  failed 2/2"), "{out}");
    let cache = repo.caches();
    let named = |n: &str| cache.keys().any(|p| p.ends_with(n));
    assert!(!named("flakes.json"), "a round's failure was recorded");
    assert!(!named("lastfailed"), "a round's failure reached --lf");
    assert_eq!(repo.json("replay/latest.json")["collection_size"], 4);
}

#[test]
fn an_unchanged_suite_has_nothing_to_stress() {
    let Some(repo) = Repo::new("none") else {
        return;
    };
    let (code, out) = repo.run(&["-n", "2", "--stress-new", "2"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("no new or edited test passed"), "{out}");
}

#[test]
fn the_base_of_changed_is_the_stress_base() {
    let Some(repo) = Repo::new("base") else {
        return;
    };
    repo.write("test_new.py", "def test_new():\n    pass\n");
    repo.commit();
    let (code, out) = repo.run(&["-n", "2", "--changed=HEAD~1", "--stress-new", "1"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("1 test passed 1 round"), "{out}");
}

#[test]
fn what_it_cannot_work_with_is_refused_before_any_test_runs() {
    let Some(repo) = Repo::new("refuse") else {
        return;
    };
    for (args, why) in [
        (vec!["-n", "0"], "can't be combined with -n 0"),
        (vec!["-n", "2", "-s"], "needs the parallel pool"),
        (vec!["-n", "2", "--dist", "each"], "--dist each"),
        (vec!["-n", "2", "--changed=nope"], "nope"),
    ] {
        let args = [args, vec!["--stress-new", "2"]].concat();
        let (code, out) = repo.run(&args);
        assert_ne!(code, 0, "{args:?}\n{out}");
        assert!(out.contains(why), "{args:?}\n{out}");
        assert!(!repo.dir.join("old_marker").exists(), "{args:?} ran tests");
    }
}

#[test]
fn the_recorded_wall_time_leaves_the_rounds_out() {
    let Some(repo) = Repo::new("wall") else {
        return;
    };
    // Slow in the rounds only: they don't import test_old.py.
    repo.write(
        "test_new.py",
        "import sys, time\n\ndef test_new():\n    \
         time.sleep(0 if 'test_old' in sys.modules else 1)\n",
    );
    let start = std::time::Instant::now();
    let (code, out) = repo.run(&["-n", "2", "--stress-new", "3"]);
    let total = start.elapsed().as_secs_f64();
    assert_eq!(code, 0, "{out}");
    let wall = repo.json("wall.json")["secs"].as_f64().unwrap();
    assert!(total - wall >= 3.0, "total {total}, recorded {wall}");
}

#[test]
fn a_deadline_before_the_first_round_ends_fails_the_run() {
    let Some(repo) = Repo::new("deadline") else {
        return;
    };
    // Hangs in the rounds only: they don't import test_old.py.
    repo.write(
        "test_new.py",
        "import sys, time\n\ndef test_new():\n    \
         time.sleep(0 if 'test_old' in sys.modules else 60)\n",
    );
    let (code, out) = repo.run(&["-n", "2", "--stress-new", "2", "--deadline", "8"]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("3 passed"), "the main run is green\n{out}");
    assert!(out.contains("after 0 of 2 rounds"), "{out}");
}
