use super::*;

/// `--cov=pkg` rooted at `scope`.
fn pkg_scope(scope: &Path) -> CovScope {
    CovScope::from_sources(scope, &["pkg"])
}

#[test]
fn conftest_change_busts_config_fingerprint() {
    // A conftest.py outside the coverage scope must still bust skipping:
    // adding, editing, and removing one must each move the fingerprint.
    let scope = std::env::temp_dir().join(format!("rstest-conftest-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scope);
    std::fs::create_dir_all(scope.join("tests")).unwrap();
    let base = config_fingerprint(&scope, &CovScope::default());
    std::fs::write(scope.join("tests/conftest.py"), b"import pytest\n").unwrap();
    let added = config_fingerprint(&scope, &CovScope::default());
    assert_ne!(base, added, "adding a nested conftest must bust");
    std::fs::write(scope.join("tests/conftest.py"), b"import pytest  # edit\n").unwrap();
    let edited = config_fingerprint(&scope, &CovScope::default());
    assert_ne!(added, edited, "editing a conftest must bust");
    std::fs::remove_file(scope.join("tests/conftest.py")).unwrap();
    assert_eq!(
        base,
        config_fingerprint(&scope, &CovScope::default()),
        "removing it returns to base"
    );
    let _ = std::fs::remove_dir_all(&scope);
}

#[test]
fn config_fingerprint_folds_uncovered_first_party_source() {
    // Under --cov=pkg, editing an out-of-scope first-party module (other/mod.py)
    // must move the config fingerprint so the skip set busts; editing in-scope
    // source (covered per-file) must NOT — coverage already guards it.
    let scope = std::env::temp_dir().join(format!("rstest-uncov-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scope);
    std::fs::create_dir_all(scope.join("pkg")).unwrap();
    std::fs::create_dir_all(scope.join("other")).unwrap();
    std::fs::write(scope.join("pkg/mod.py"), b"x = 1\n").unwrap();
    std::fs::write(scope.join("other/mod.py"), b"y = 1\n").unwrap();
    let scopes = pkg_scope(&scope);
    let base = config_fingerprint(&scope, &scopes);
    // Out-of-scope edit busts.
    std::fs::write(scope.join("other/mod.py"), b"y = 2\n").unwrap();
    let after_out = config_fingerprint(&scope, &scopes);
    assert_ne!(base, after_out, "out-of-scope edit must bust");
    // In-scope edit does NOT change the fingerprint (coverage guards it).
    let before_in = config_fingerprint(&scope, &scopes);
    std::fs::write(scope.join("pkg/mod.py"), b"x = 2\n").unwrap();
    assert_eq!(
        before_in,
        config_fingerprint(&scope, &scopes),
        "in-scope source is coverage-visible, not folded here"
    );
    let _ = std::fs::remove_dir_all(&scope);
}

#[test]
fn config_fingerprint_ignores_uncovered_source_when_whole_tree() {
    // With no narrowed scope (empty cov_scopes), out-of-scope .py is NOT
    // folded — whole-tree coverage measures it per-file already.
    let scope = std::env::temp_dir().join(format!("rstest-uncov-wt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scope);
    std::fs::create_dir_all(scope.join("other")).unwrap();
    std::fs::write(scope.join("other/mod.py"), b"y = 1\n").unwrap();
    let base = config_fingerprint(&scope, &CovScope::default());
    std::fs::write(scope.join("other/mod.py"), b"y = 2\n").unwrap();
    assert_eq!(
        base,
        config_fingerprint(&scope, &CovScope::default()),
        "not folded when whole-tree"
    );
    let _ = std::fs::remove_dir_all(&scope);
}

#[test]
fn is_test_file_matches_pytest_unittest_conventions() {
    assert!(is_test_file("test_foo.py"));
    assert!(is_test_file("foo_test.py"));
    assert!(!is_test_file("mod.py"));
    assert!(!is_test_file("contest.py"));
}

#[test]
fn unmeasured_test_named_files_are_tracked_not_folded() {
    // Under --cov=pkg a test-named file outside pkg moves ConfigState's
    // test_named map, never the fingerprint (a test edit must not bust all).
    let scope = std::env::temp_dir().join(format!("rstest-tf-helper-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scope);
    std::fs::create_dir_all(scope.join("tests")).unwrap();
    std::fs::write(scope.join("tests/test_utils.py"), b"def make(): return 1\n").unwrap();
    let cov = pkg_scope(&scope);
    let before = config_state(&scope, &cov);
    assert!(before.test_named.contains_key("tests/test_utils.py"));
    std::fs::write(scope.join("tests/test_utils.py"), b"def make(): return 2\n").unwrap();
    let after = config_state(&scope, &cov);
    assert_eq!(before.fp, after.fp);
    assert_ne!(before.test_named, after.test_named);
    let _ = std::fs::remove_dir_all(&scope);
}

/// A fresh git repo at a temp path (hold the PATH lock: git is spawned).
fn git_repo(_held: &crate::test_env::Held, name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rstest-fp-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "t@example.com"],
        &["config", "user.name", "t"],
        &["config", "commit.gpgsign", "false"],
    ] {
        run_git(&d, args);
    }
    d
}

fn run_git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

#[test]
fn git_mode_folds_ignored_and_honors_staging() {
    // In a git checkout the walk still picks the files; git only hashes
    // them. An ignored first-party .py (generated code a test may import)
    // folds like any other, a tracked edit busts, and staging an edit
    // (content unchanged) does not.
    let held = crate::test_env::lock();
    let scope = git_repo(&held, "git");
    std::fs::create_dir_all(scope.join("pkg")).unwrap();
    std::fs::create_dir_all(scope.join("gen")).unwrap();
    std::fs::write(scope.join(".gitignore"), b"gen/\n").unwrap();
    std::fs::write(scope.join("pkg/mod.py"), b"x = 1\n").unwrap();
    std::fs::write(scope.join("helper.py"), b"y = 1\n").unwrap();
    std::fs::write(scope.join("gen/api_pb2.py"), b"g = 1\n").unwrap();
    run_git(&scope, &["add", "."]);
    run_git(&scope, &["commit", "-q", "-m", "init"]);
    let cov = pkg_scope(&scope);
    let paths = [scope.join("helper.py"), scope.join("gen/api_pb2.py")];
    assert!(
        git_blob_ids(&scope, &paths).is_some(),
        "git mode is in effect"
    );
    let base = config_fingerprint(&scope, &cov);
    std::fs::write(scope.join("gen/api_pb2.py"), b"g = 2\n").unwrap();
    let regen = config_fingerprint(&scope, &cov);
    assert_ne!(base, regen, "ignored first-party .py must fold");
    std::fs::write(scope.join("pkg/mod.py"), b"x = 2\n").unwrap();
    assert_eq!(
        regen,
        config_fingerprint(&scope, &cov),
        "in-scope edit must not bust"
    );
    std::fs::write(scope.join("helper.py"), b"y = 2\n").unwrap();
    let edited = config_fingerprint(&scope, &cov);
    assert_ne!(regen, edited, "tracked edit must bust");
    run_git(&scope, &["add", "helper.py"]);
    assert_eq!(
        edited,
        config_fingerprint(&scope, &cov),
        "staging alone must not bust"
    );
    std::fs::write(scope.join("new_helper.py"), b"z = 1\n").unwrap();
    assert_ne!(
        edited,
        config_fingerprint(&scope, &cov),
        "untracked .py must fold"
    );
    std::fs::remove_file(scope.join("new_helper.py")).unwrap();
    std::fs::remove_file(scope.join("helper.py")).unwrap();
    assert_ne!(
        edited,
        config_fingerprint(&scope, &cov),
        "deleting a tracked .py must bust"
    );
    drop(held);
    let _ = std::fs::remove_dir_all(&scope);
}

#[test]
fn tracked_data_files_fold_into_the_fingerprint() {
    // A data file a test reads is never measured by coverage: a tracked
    // edit must bust, staging alone must not, and untracked outputs and
    // runner artifacts never enter the fold.
    let held = crate::test_env::lock();
    let scope = git_repo(&held, "data");
    std::fs::create_dir_all(scope.join("tests/data")).unwrap();
    std::fs::write(scope.join("tests/data/case.json"), b"{\"n\": 1}\n").unwrap();
    std::fs::write(scope.join("coverage.xml"), b"<x/>\n").unwrap();
    std::fs::write(scope.join("mod.py"), b"x = 1\n").unwrap();
    run_git(&scope, &["add", "."]);
    run_git(&scope, &["commit", "-q", "-m", "init"]);
    let names: Vec<String> = tracked_data_ids(&scope)
        .into_iter()
        .map(|(r, _, _)| r)
        .collect();
    assert_eq!(names, vec!["tests/data/case.json"]);
    let cov = CovScope::default();
    let base = config_fingerprint(&scope, &cov);
    std::fs::write(scope.join("tests/data/case.json"), b"{\"n\": 2}\n").unwrap();
    let edited = config_fingerprint(&scope, &cov);
    assert_ne!(base, edited, "tracked data edit must bust");
    run_git(&scope, &["add", "tests/data/case.json"]);
    assert_eq!(
        edited,
        config_fingerprint(&scope, &cov),
        "staging must not bust"
    );
    std::fs::write(scope.join("report.xml"), b"<r/>\n").unwrap();
    std::fs::write(scope.join("coverage.xml"), b"<y/>\n").unwrap();
    assert_eq!(
        edited,
        config_fingerprint(&scope, &cov),
        "untracked outputs and coverage artifacts must not bust"
    );
    std::fs::remove_file(scope.join("tests/data/case.json")).unwrap();
    assert_ne!(
        edited,
        config_fingerprint(&scope, &cov),
        "deleting must bust"
    );
    drop(held);
    let _ = std::fs::remove_dir_all(&scope);
    // Outside git there is no tracked set: nothing folds (the documented gap).
    let plain = std::env::temp_dir().join(format!("rstest-data-nogit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&plain);
    std::fs::create_dir_all(&plain).unwrap();
    std::fs::write(plain.join("case.json"), b"{}\n").unwrap();
    assert!(tracked_data_ids(&plain).is_empty());
    let _ = std::fs::remove_dir_all(&plain);
}

#[test]
fn git_ids_match_walk_ids_in_a_repo_subdirectory() {
    // The project may sit in a SUBFOLDER of the repo (monorepo), or even be
    // ignored by a parent repo: hash-object resolves paths from the repo
    // root, so ids must still be right. Git ids equal `git hash-object`'s.
    let held = crate::test_env::lock();
    let repo = git_repo(&held, "subdir");
    let scope = repo.join("services/api");
    std::fs::create_dir_all(&scope).unwrap();
    std::fs::write(scope.join("helper.py"), b"y = 1\n").unwrap();
    std::fs::write(scope.join("tracked.py"), b"t = 1\n").unwrap();
    run_git(&repo, &["add", "services/api/tracked.py"]);
    let paths = [scope.join("helper.py"), scope.join("tracked.py")];
    let ids = git_blob_ids(&scope, &paths).unwrap();
    let expect = |p: &Path| {
        let out = std::process::Command::new("git")
            .args(["hash-object"])
            .arg(p)
            .current_dir(&repo)
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    assert_eq!(ids, vec![expect(&paths[0]), expect(&paths[1])]);
    // A parent repo that ignores the whole project still yields ids.
    std::fs::write(repo.join(".gitignore"), b"services/\n").unwrap();
    let cov = pkg_scope(&scope);
    let base = config_fingerprint(&scope, &cov);
    std::fs::write(scope.join("helper.py"), b"y = 2\n").unwrap();
    assert_ne!(
        base,
        config_fingerprint(&scope, &cov),
        "ignored project still folds"
    );
    drop(held);
    let _ = std::fs::remove_dir_all(&repo);
}

#[test]
fn git_mode_prunes_virtualenv_and_folds_nested_repos() {
    // The walk prunes a venv of any name by pyvenv.cfg, and descends into a
    // nested repo and a submodule checkout (ls-files lists neither's files).
    let held = crate::test_env::lock();
    let scope = git_repo(&held, "venv-nested");
    let sp = scope.join("env/lib/python3.12/site-packages");
    std::fs::create_dir_all(&sp).unwrap();
    std::fs::write(scope.join("env/pyvenv.cfg"), b"home = /usr\n").unwrap();
    std::fs::write(sp.join("dep.py"), b"x = 1\n").unwrap();
    let shared = scope.join("libs/shared");
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::write(shared.join("util.py"), b"u = 1\n").unwrap();
    run_git(&shared, &["init", "-q"]);
    let cov = pkg_scope(&scope);
    let base = config_fingerprint(&scope, &cov);
    std::fs::write(sp.join("dep.py"), b"x = 2\n").unwrap();
    assert_eq!(
        base,
        config_fingerprint(&scope, &cov),
        "venv contents must not fold"
    );
    std::fs::write(shared.join("util.py"), b"u = 22\n").unwrap();
    assert_ne!(
        base,
        config_fingerprint(&scope, &cov),
        "nested-repo .py must fold"
    );
    drop(held);
    let _ = std::fs::remove_dir_all(&scope);
}

#[cfg(unix)]
#[test]
fn symlinked_files_and_dirs_fold_by_target_content() {
    // A tracked symlink's git id hashes the link TEXT; a symlinked package
    // dir isn't a dir to `file_type()`. Editing the target must bust both.
    let held = crate::test_env::lock();
    let repo = git_repo(&held, "symlink");
    let scope = repo.join("proj");
    let shared = repo.join("libs/shared");
    std::fs::create_dir_all(&scope).unwrap();
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::write(shared.join("util.py"), b"u = 1\n").unwrap();
    std::fs::write(repo.join("libs/helper.py"), b"h = 1\n").unwrap();
    std::os::unix::fs::symlink("../libs/shared", scope.join("shared")).unwrap();
    std::os::unix::fs::symlink("../libs/helper.py", scope.join("helper.py")).unwrap();
    // A loop back to an ancestor must not recurse forever.
    std::os::unix::fs::symlink("..", shared.join("up")).unwrap();
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-q", "-m", "init"]);
    let cov = pkg_scope(&scope);
    let base = config_fingerprint(&scope, &cov);
    std::fs::write(repo.join("libs/helper.py"), b"h = 22\n").unwrap();
    let after_file = config_fingerprint(&scope, &cov);
    assert_ne!(base, after_file, "symlinked file target edit must bust");
    std::fs::write(shared.join("util.py"), b"u = 22\n").unwrap();
    assert_ne!(
        after_file,
        config_fingerprint(&scope, &cov),
        "symlinked dir edit must bust"
    );
    drop(held);
    let _ = std::fs::remove_dir_all(&repo);
}

#[test]
fn git_mode_hashes_thousands_of_dirty_files_without_deadlock() {
    // Enough untracked paths that both hash-object's stdin (paths) and its
    // stdout (ids) exceed a pipe buffer: writing all input before reading
    // any output would hang here.
    let held = crate::test_env::lock();
    let scope = git_repo(&held, "many");
    let dir = scope.join("a_directory_name_long_enough_to_fill_the_pipe_quickly");
    std::fs::create_dir_all(&dir).unwrap();
    let paths: Vec<PathBuf> = (0..3000)
        .map(|i| {
            let p = dir.join(format!("module_{i:05}.py"));
            std::fs::write(&p, format!("v = {i}\n")).unwrap();
            p
        })
        .collect();
    let ids = git_blob_ids(&scope, &paths).unwrap();
    assert_eq!(ids.len(), 3000);
    assert_ne!(ids[0], ids[1]);
    drop(held);
    let _ = std::fs::remove_dir_all(&scope);
}

#[test]
fn config_fingerprint_does_not_fold_out_of_scope_test_files() {
    // Under --cov=pkg, editing an out-of-scope TEST file must NOT move the
    // config fingerprint: test-file edits are guarded per-test elsewhere, so
    // folding them here would bust the whole skip set.
    let scope = std::env::temp_dir().join(format!("rstest-tf-fold-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scope);
    std::fs::create_dir_all(scope.join("tests")).unwrap();
    std::fs::write(scope.join("tests/test_foo.py"), b"def test_x(): pass\n").unwrap();
    let scopes = pkg_scope(&scope);
    let base = config_fingerprint(&scope, &scopes);
    std::fs::write(
        scope.join("tests/test_foo.py"),
        b"def test_x(): pass  # edit\n",
    )
    .unwrap();
    assert_eq!(
        base,
        config_fingerprint(&scope, &scopes),
        "out-of-scope test-file edit must NOT bust the fingerprint"
    );
    let _ = std::fs::remove_dir_all(&scope);
}

#[test]
fn config_fingerprint_prunes_venv_by_pyvenv_cfg() {
    // A venv of a non-standard name (not in PRUNE_DIRS) is pruned by its
    // pyvenv.cfg marker: its site-packages .py must NOT fold as first-party.
    let scope = std::env::temp_dir().join(format!("rstest-venv-prune-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scope);
    let sp = scope
        .join("env")
        .join("lib")
        .join("python3.12")
        .join("site-packages");
    std::fs::create_dir_all(&sp).unwrap();
    std::fs::write(scope.join("env/pyvenv.cfg"), b"home = /usr\n").unwrap();
    std::fs::write(sp.join("dep.py"), b"x = 1\n").unwrap();
    let scopes = pkg_scope(&scope);
    let base = config_fingerprint(&scope, &scopes);
    // Editing a third-party module inside the venv must not move the fp.
    std::fs::write(sp.join("dep.py"), b"x = 2\n").unwrap();
    assert_eq!(
        base,
        config_fingerprint(&scope, &scopes),
        "venv (pyvenv.cfg) contents must not fold as first-party"
    );
    let _ = std::fs::remove_dir_all(&scope);
}

#[test]
fn config_fingerprint_folds_dot_slash_scoped_source_correctly() {
    // --cov=./pkg must classify pkg/ as in-scope (not fold the whole tree):
    // editing in-scope source stays stable, out-of-scope busts.
    let scope = std::env::temp_dir().join(format!("rstest-dotslash-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scope);
    std::fs::create_dir_all(scope.join("pkg")).unwrap();
    std::fs::create_dir_all(scope.join("other")).unwrap();
    std::fs::write(scope.join("pkg/mod.py"), b"x = 1\n").unwrap();
    std::fs::write(scope.join("other/mod.py"), b"y = 1\n").unwrap();
    let scopes = CovScope::from_sources(&scope, &["./pkg"]);
    let base = config_fingerprint(&scope, &scopes);
    // In-scope edit must NOT bust (proves ./pkg matched, not folded-everything).
    std::fs::write(scope.join("pkg/mod.py"), b"x = 2\n").unwrap();
    assert_eq!(
        base,
        config_fingerprint(&scope, &scopes),
        "in-scope stays stable"
    );
    // Out-of-scope edit still busts.
    std::fs::write(scope.join("other/mod.py"), b"y = 2\n").unwrap();
    assert_ne!(
        base,
        config_fingerprint(&scope, &scopes),
        "out-of-scope busts"
    );
    let _ = std::fs::remove_dir_all(&scope);
}

#[test]
fn config_file_change_busts_config_fingerprint() {
    // A tracked config file's presence and content must fold into the
    // fingerprint (the CONFIG_FILES loop body).
    let scope = std::env::temp_dir().join(format!("rstest-cfgfile-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scope);
    std::fs::create_dir_all(&scope).unwrap();
    let empty = config_fingerprint(&scope, &CovScope::default());
    std::fs::write(scope.join("pyproject.toml"), b"[tool.pytest]\n").unwrap();
    let added = config_fingerprint(&scope, &CovScope::default());
    assert_ne!(empty, added, "adding pyproject.toml must bust");
    std::fs::write(scope.join("pyproject.toml"), b"[tool.pytest]  # edit\n").unwrap();
    assert_ne!(
        added,
        config_fingerprint(&scope, &CovScope::default()),
        "editing it must bust"
    );
    let _ = std::fs::remove_dir_all(&scope);
}

#[test]
fn config_fingerprint_on_missing_scope_is_stable() {
    // Nonexistent scope: read_dir fails (the walk returns early) and
    // no config file hashes → the empty-hash fingerprint, computed twice equal.
    let scope = std::env::temp_dir().join(format!("rstest-nodir-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scope);
    assert!(!scope.exists());
    assert_eq!(
        config_fingerprint(&scope, &CovScope::default()),
        config_fingerprint(&scope, &CovScope::default())
    );
}

#[test]
fn collect_fingerprint_inputs_prunes_and_descends() {
    // Real filesystem so the walk sees genuine dir/file FileTypes: a conftest
    // at root and in a nested source dir is collected; one under a pruned dir
    // (.venv), a dot dir, and an Err file_type arm are not reached.
    let root = std::env::temp_dir().join(format!("rstest-conf-walk-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join(".venv")).unwrap();
    std::fs::create_dir_all(root.join(".hidden")).unwrap();
    std::fs::write(root.join("conftest.py"), b"").unwrap();
    std::fs::write(root.join("src/conftest.py"), b"").unwrap();
    std::fs::write(root.join("not_a_conftest.py"), b"").unwrap();
    std::fs::write(root.join(".venv/conftest.py"), b"").unwrap();
    std::fs::write(root.join(".hidden/conftest.py"), b"").unwrap();
    let mut out = FingerprintInputs::default();
    collect_fingerprint_inputs(&root, &root, None, &mut out);
    let mut names: Vec<String> = out
        .conftests
        .iter()
        .map(|p| {
            p.strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect();
    names.sort();
    assert_eq!(names, vec!["conftest.py", "src/conftest.py"]);
    // With no cov scope, no uncovered .py is collected (not_a_conftest.py skipped).
    assert!(out.unmeasured.is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn docs_and_repo_files_are_told_apart_from_test_inputs() {
    for rel in [
        "CHANGELOG.md",
        "README.rst",
        "docs/conf.yaml",
        "docs/img/logo.png",
        "changelog.d/123.bugfix",
        ".github/workflows/ci.yml",
        ".pre-commit-config.yaml",
        ".gitignore",
        "LICENSE.txt",
    ] {
        assert!(is_docs_or_meta(rel), "{rel}");
    }
    for rel in [
        "tests/data/case.json",
        "requirements-dev.txt",
        "uv.lock",
        "templates/page.html",
        "docs",
        "pyproject.toml",
    ] {
        assert!(!is_docs_or_meta(rel), "{rel}");
    }
}
