//! End-to-end test: lazy collection imports every conftest before the first
//! test, as a full collection does.
//!
//! Eager collection walks the whole tree up front, so a conftest's
//! import-time code (a `sys.path` edit, an env default, a settings reload)
//! runs before any test. Lazy collection used to reach a directory only when
//! one of its files was assigned, so that code ran mid-session, or never on a
//! worker that got no file from that directory.
//!
//! Needs a python with pytest and the rstest worker; skips cleanly otherwise:
//! `RSTEST_TEST_VENV=/path/to/venv cargo test -p rstest-cli --test lazy_conftest`

use std::path::{Path, PathBuf};
use std::process::Command;

mod common;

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

/// Root tests that each need a later-sorted subdirectory's conftest to have
/// run, an ignored `build/` whose conftest must not run, and a directory whose
/// conftest skips at import, which must still report as a skip.
fn write_suite(dir: &Path) {
    std::fs::write(dir.join("pytest.ini"), "[pytest]\n").unwrap();
    for i in 0..6 {
        std::fs::write(
            dir.join(format!("test_root_{i}.py")),
            "import os\n\n\
             def test_sees_sub_conftest():\n    \
             assert os.environ.get(\"RSTEST_SUB_CONFTEST\") == str(os.getpid())\n    \
             assert \"RSTEST_BUILD_WALKED\" not in os.environ\n",
        )
        .unwrap();
    }
    let sub = dir.join("zz_sub");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(
        sub.join("conftest.py"),
        "import os\n\nimport pytest\n\n\
         os.environ[\"RSTEST_SUB_CONFTEST\"] = str(os.getpid())\n\n\n\
         @pytest.fixture\n\
         def sub_fixture():\n    \
         return \"from zz_sub/conftest.py\"\n",
    )
    .unwrap();
    // The conftest's fixtures must still reach its directory's tests, however
    // late a batch collects that directory.
    for i in 0..3 {
        std::fs::write(
            sub.join(format!("test_sub_{i}.py")),
            "def test_sub(sub_fixture):\n    assert sub_fixture == \"from zz_sub/conftest.py\"\n",
        )
        .unwrap();
    }
    // An ignored directory's conftest must not be imported.
    let build = dir.join("build");
    std::fs::create_dir_all(&build).unwrap();
    std::fs::write(
        build.join("conftest.py"),
        "import os\n\nos.environ[\"RSTEST_BUILD_WALKED\"] = \"1\"\n",
    )
    .unwrap();
    let skipped = dir.join("zz_skip");
    std::fs::create_dir_all(&skipped).unwrap();
    std::fs::write(
        skipped.join("conftest.py"),
        "import pytest\n\npytest.importorskip(\"rstest_no_such_module\")\n",
    )
    .unwrap();
    std::fs::write(
        skipped.join("test_skipped.py"),
        "def test_never():\n    pass\n",
    )
    .unwrap();
}

fn suite_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rstest-lazy-conftest-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    write_suite(&d);
    d
}

#[test]
fn lazy_imports_every_conftest_before_the_first_test() {
    let Some(venv) = common::pytest_env("pytest, rstest_worker") else {
        return;
    };

    // Eager: the baseline the lazy run must match.
    let dir = suite_dir("eager");
    let (code, out) = run(&venv, &dir, &["-n", "2", "--collect", "full"]);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(code, 0, "eager sees the conftest everywhere\n{out}");
    assert!(out.contains("9 passed, 1 skipped"), "eager baseline\n{out}");

    let dir = suite_dir("lazy");
    let (code, out) = run(&venv, &dir, &["-n", "2", "--collect", "lazy"]);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        code, 0,
        "lazy must import zz_sub/conftest.py up front on every worker\n{out}"
    );
    assert!(
        out.contains("9 passed, 1 skipped"),
        "same outcome as eager\n{out}"
    );
}
