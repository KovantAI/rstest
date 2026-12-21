use super::*;
use crate::select::CoverageFile;

/// `--cov=pkg` rooted at `scope`.
fn pkg_scope(scope: &Path) -> CovScope {
    CovScope::from_sources(scope, &["pkg"])
}

/// Line -> nodeids that covered it (test fixture shorthand).
type LineSpec<'a> = (u32, &'a [&'a str]);
/// (file path, content hash, lines) for one file in a test index.
type FileSpec<'a> = (&'a str, &'a str, &'a [LineSpec<'a>]);

fn index(files: &[FileSpec]) -> CoverageIndex {
    let mut idx = CoverageIndex {
        shared_lines: Default::default(),
        schema: 0,
        files: HashMap::new(),
    };
    for (path, hash, lines) in files {
        let mut lm = HashMap::new();
        for (ln, ids) in *lines {
            lm.insert(*ln, ids.iter().map(|s| s.to_string()).collect());
        }
        idx.files.insert(
            (*path).to_string(),
            CoverageFile {
                module: None,
                hash: (*hash).to_string(),
                lines: lm,
            },
        );
    }
    idx
}

/// Baseline with `ids` green, each of their test files hashed to `tf_hash`
/// and recorded with an empty import closure.
fn base(ids: &[&str], tf_hash: &str) -> Baseline {
    let green: HashSet<String> = ids.iter().map(|s| s.to_string()).collect();
    let test_file_hashes: HashMap<String, String> = green
        .iter()
        .map(|id| (test_file_of(id).to_string(), tf_hash.to_string()))
        .collect();
    let test_imports = test_file_hashes
        .keys()
        .map(|tf| (tf.clone(), Vec::new()))
        .collect();
    Baseline {
        green,
        test_file_hashes,
        test_imports,
        ..Baseline::default()
    }
}

#[test]
fn changed_import_closure_file_is_not_skippable() {
    // test_a covers only mod.py, but t.py imports consts.py at import time
    // (no test owns those lines in the index). Editing it must bust.
    let idx = index(&[("mod.py", "H", &[(1, &["t.py::test_a"])])]);
    let mut b = base(&["t.py::test_a"], "TF");
    b.test_imports
        .insert("t.py".into(), vec!["consts.py".into()]);
    b.import_hashes.insert("consts.py".into(), "C".into());
    let live = |c: &'static str| {
        move |rel: &str| {
            Some(
                match rel {
                    "mod.py" => "H",
                    "consts.py" => c,
                    _ => "TF",
                }
                .to_string(),
            )
        }
    };
    assert!(skippable(&idx, &b, live("C"), live("C")).contains("t.py::test_a"));
    assert!(skippable(&idx, &b, live("EDITED"), live("EDITED")).is_empty());
    // No recorded hash for a closure file: nothing vouches for it.
    b.import_hashes.clear();
    assert!(skippable(&idx, &b, live("C"), live("C")).is_empty());
    // No recorded closure for the test file at all: must run.
    b.test_imports.clear();
    assert!(skippable(&idx, &b, live("C"), live("C")).is_empty());
}

/// A hash stub: test files hash to `tf`, everything else to `src`.
fn stub<'a>(src: &'a str, tf: &'a str) -> impl Fn(&str) -> Option<String> + 'a {
    move |rel: &str| {
        Some(
            if rel.ends_with(".py") && rel.starts_with('t') {
                tf
            } else {
                src
            }
            .to_string(),
        )
    }
}

#[test]
fn green_and_unchanged_is_skippable() {
    // mod.py (hash H) covered by test_a; both mod.py and the test file unchanged.
    let idx = index(&[("mod.py", "H", &[(1, &["t.py::test_a"])])]);
    let skip = skippable(
        &idx,
        &base(&["t.py::test_a"], "TF"),
        stub("H", "TF"),
        stub("H", "TF"),
    );
    assert!(skip.contains("t.py::test_a"));
}

#[test]
fn changed_covered_file_is_not_skippable() {
    let idx = index(&[("mod.py", "H", &[(1, &["t.py::test_a"])])]);
    // covered mod.py hash differs from stored H.
    let skip = skippable(
        &idx,
        &base(&["t.py::test_a"], "TF"),
        stub("DIFFERENT", "TF"),
        stub("DIFFERENT", "TF"),
    );
    assert!(skip.is_empty());
}

#[test]
fn changed_test_file_is_not_skippable() {
    // The dependency is unchanged, but the test's OWN file was edited.
    let idx = index(&[("mod.py", "H", &[(1, &["t.py::test_a"])])]);
    let skip = skippable(
        &idx,
        &base(&["t.py::test_a"], "TF"),
        stub("H", "EDITED"),
        stub("H", "EDITED"),
    );
    assert!(skip.is_empty(), "editing the test file must force a run");
}

#[test]
fn non_green_test_is_not_skippable() {
    let idx = index(&[("mod.py", "H", &[(1, &["t.py::test_a"])])]);
    // test_a not in the green set (failed / never recorded).
    let skip = skippable(
        &idx,
        &base(&["t.py::test_b"], "TF"),
        stub("H", "TF"),
        stub("H", "TF"),
    );
    assert!(!skip.contains("t.py::test_a"));
}

#[test]
fn deleted_covered_file_is_not_skippable() {
    let idx = index(&[("mod.py", "H", &[(1, &["t.py::test_a"])])]);
    let skip = skippable(&idx, &base(&["t.py::test_a"], "TF"), |_| None, |_| None);
    assert!(skip.is_empty());
}

#[test]
fn test_covering_many_files_needs_all_unchanged() {
    // test_a covers a.py (H1) and b.py (H2); a changed, b not.
    let idx = index(&[
        ("a.py", "H1", &[(1, &["t.py::test_a"])]),
        ("b.py", "H2", &[(2, &["t.py::test_a"])]),
    ]);
    let skip = skippable(
        &idx,
        &base(&["t.py::test_a"], "TF"),
        |rel| {
            Some(
                match rel {
                    "a.py" => "CHANGED",
                    "b.py" => "H2",
                    _ => "TF", // the test file
                }
                .to_string(),
            )
        },
        |rel| {
            Some(
                match rel {
                    "a.py" => "CHANGED",
                    "b.py" => "H2",
                    _ => "TF", // the test file
                }
                .to_string(),
            )
        },
    );
    assert!(skip.is_empty(), "one changed dependency must force a run");
}

#[test]
fn carry_forward_unrun_keeps_unrun_tests_unless_a_covered_file_changed() {
    // A subset run executed only test_b. test_a (not run) covered a.py,
    // unmeasured this run: carried. test_c (not run) covered b.py, which
    // this run measured with NEW content: its old lines are stale, so it is
    // dropped everywhere. test_b ran, so only its fresh coverage counts.
    let old = index(&[
        ("a.py", "HA", &[(1, &["t.py::test_a"])]),
        ("b.py", "HB", &[(2, &["t.py::test_b", "t.py::test_c"])]),
        ("c.py", "HC", &[(3, &["t.py::test_b", "t.py::test_c"])]),
    ]);
    let mut new = index(&[("b.py", "HB2", &[(5, &["t.py::test_b"])])]);
    let ran: HashSet<String> = ["t.py::test_b".to_string()].into_iter().collect();
    carry_forward_unrun(&old, &mut new, &ran);
    assert_eq!(new.files["a.py"].hash, "HA");
    assert_eq!(
        new.files["a.py"].lines[&1],
        vec!["t.py::test_a".to_string()]
    );
    assert_eq!(new.files["b.py"].hash, "HB2");
    assert_eq!(new.files["b.py"].lines.len(), 1);
    assert_eq!(
        new.files["b.py"].lines[&5],
        vec!["t.py::test_b".to_string()]
    );
    assert!(!new.files.contains_key("c.py"), "{:?}", new.files.keys());
}

#[test]
fn record_keeps_unrun_green_tests_of_a_subset_run() {
    let scope = std::env::temp_dir().join(format!("rstest-covskip-merge-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scope);
    std::fs::create_dir_all(&scope).unwrap();
    let file = |name: &str, body: &str| {
        let p = scope.join(name);
        std::fs::write(&p, body).unwrap();
        p.to_string_lossy().into_owned()
    };
    let a = file("t_a.py", "def test_a(): pass\n");
    let b = file("t_b.py", "def test_b(): pass\n");
    let c = file("t_c.py", "def test_c(): pass\n");
    let ids = |names: &[&str]| -> HashSet<String> { names.iter().map(|s| s.to_string()).collect() };
    let (ta, tb, tc) = (
        format!("{a}::test_a"),
        format!("{b}::test_b"),
        format!("{c}::test_c"),
    );
    let cfg = |fp: &str| ConfigState {
        fp: fp.to_string(),
        ..ConfigState::default()
    };
    record(
        &scope,
        &cfg("A"),
        ids(&[&ta, &tb, &tc]),
        HashMap::new(),
        &ids(&[&ta, &tb, &tc]),
        None,
        &Default::default(),
    );
    // A subset run executes only test_b (green). test_a and test_c were not
    // run: kept. test_c's file was edited meanwhile, so it keeps the hash
    // it was recorded under (never the new content's), which busts its skip.
    let c_old = current_sha256(Path::new(&c)).unwrap();
    std::fs::write(&c, "def test_c(): assert 1\n").unwrap();
    record(
        &scope,
        &cfg("A"),
        ids(&[&tb]),
        HashMap::new(),
        &ids(&[&tb]),
        None,
        &Default::default(),
    );
    let b1 = load(&scope, "A");
    assert_eq!(b1.green, ids(&[&ta, &tb, &tc]));
    assert_eq!(b1.test_file_hashes.get(&c), Some(&c_old));
    // A test file this run hashed with new content drops the unrun tests
    // recorded under its old content.
    let tb2 = format!("{b}::test_b2");
    std::fs::write(&b, "def test_b(): pass\ndef test_b2(): pass\n").unwrap();
    record(
        &scope,
        &cfg("A"),
        ids(&[&tb2]),
        HashMap::new(),
        &ids(&[&tb2]),
        None,
        &Default::default(),
    );
    let b2 = load(&scope, "A").green;
    assert!(b2.contains(&tb2) && !b2.contains(&tb), "{b2:?}");
    // A test this run executed and that is not green now is dropped.
    record(
        &scope,
        &cfg("A"),
        ids(&[&tb]),
        HashMap::new(),
        &ids(&[&ta, &tb]),
        None,
        &Default::default(),
    );
    assert!(!load(&scope, "A").green.contains(&ta));
    // A different config fingerprint carries nothing over.
    record(
        &scope,
        &cfg("A"),
        ids(&[&ta, &tb]),
        HashMap::new(),
        &ids(&[&ta, &tb]),
        None,
        &Default::default(),
    );
    record(
        &scope,
        &cfg("B"),
        ids(&[&tb]),
        HashMap::new(),
        &ids(&[&tb]),
        None,
        &Default::default(),
    );
    assert_eq!(load(&scope, "B").green, ids(&[&tb]));
    let _ = std::fs::remove_dir_all(&scope);
}

#[test]
fn carry_forward_restores_cached_test_coverage() {
    // Old index knew both tests; the new one (only test_b ran) dropped
    // test_a's coverage. Carrying test_a forward must restore it.
    let old = index(&[
        ("a.py", "HA", &[(1, &["t.py::test_a"])]),
        ("b.py", "HB", &[(2, &["t.py::test_b"])]),
    ]);
    let mut new = index(&[("b.py", "HB", &[(2, &["t.py::test_b"])])]);
    let cached: HashSet<String> = ["t.py::test_a".to_string()].into_iter().collect();
    carry_forward(&old, &mut new, &cached);
    assert_eq!(new.files["a.py"].hash, "HA");
    assert_eq!(
        new.files["a.py"].lines[&1],
        vec!["t.py::test_a".to_string()]
    );
    assert!(new.files.contains_key("b.py"), "ran test's coverage kept");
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
fn coverage_requested_detects_cov_flag_only() {
    assert!(coverage_requested(&["--cov=.".to_string()]));
    assert!(coverage_requested(&["--cov".to_string()]));
    assert!(!coverage_requested(&["-n".to_string(), "2".to_string()]));
    // Coverage sub-options alone don't enable coverage collection.
    assert!(!coverage_requested(&["--cov-report=".to_string()]));
    assert!(!coverage_requested(&["--cov-context=test".to_string()]));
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

#[test]
fn helper_change_busts_but_test_module_change_does_not() {
    // A changed test-named file that holds no green test is a shared helper:
    // nothing is skippable. One that IS a recorded test module is left to
    // the per-test own-file guard.
    let idx = index(&[("mod.py", "H", &[(1, &["t_a.py::test_a"])])]);
    let mut b = base(&["t_a.py::test_a"], "TF");
    b.test_named_hashes = [
        ("t_a.py".to_string(), "A1".to_string()),
        ("test_utils.py".to_string(), "U1".to_string()),
    ]
    .into_iter()
    .collect();
    let now = |a: &str, u: Option<&str>| -> HashMap<String, String> {
        let mut m: HashMap<String, String> = [("t_a.py".to_string(), a.to_string())].into();
        if let Some(u) = u {
            m.insert("test_utils.py".to_string(), u.to_string());
        }
        m
    };
    assert!(!helper_changed(&b, &now("A1", Some("U1"))));
    assert!(
        !helper_changed(&b, &now("A2", Some("U1"))),
        "test module edit"
    );
    assert!(helper_changed(&b, &now("A1", Some("U2"))), "helper edit");
    assert!(helper_changed(&b, &now("A1", None)), "helper deleted");
    let state = ConfigState {
        started: None,
        fp: String::new(),
        test_named: now("A1", Some("U2")),
        index_cov_args: Some(Vec::new()),
        index_cov_cwd: None,
        meta: HashMap::new(),
    };
    assert!(skippable_now(&idx, &b, &state, None).is_empty());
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
fn test_file_hashes_hashes_existing_files_only() {
    // An existing test file is hashed once; a nonexistent one is omitted.
    let dir = std::env::temp_dir().join(format!("rstest-tfh-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let real = dir.join("t_real.py");
    std::fs::write(&real, b"def test_x(): pass\n").unwrap();
    let real_id = format!("{}::test_x", real.to_string_lossy());
    let green: HashSet<String> = [real_id.clone(), "does_not_exist.py::test_y".to_string()]
        .into_iter()
        .collect();
    let hashes = test_file_hashes(&green);
    assert!(hashes.contains_key(real.to_string_lossy().as_ref()));
    assert!(!hashes.contains_key("does_not_exist.py"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn record_and_read_round_trip_with_config_gate() {
    let scope = std::env::temp_dir().join(format!("rstest-covskip-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scope);
    std::fs::create_dir_all(&scope).unwrap();
    let green: HashSet<String> = ["t.py::test_a".to_string()].into_iter().collect();
    let lines: HashMap<String, u64> = [("t.py::test_a".to_string(), 7)].into_iter().collect();
    let cfg = |fp: &str| ConfigState {
        started: None,
        fp: fp.to_string(),
        test_named: HashMap::new(),
        index_cov_args: Some(vec!["--cov=pkg".to_string()]),
        index_cov_cwd: None,
        meta: HashMap::new(),
    };
    record(
        &scope,
        &cfg("cfg-A"),
        green,
        lines,
        &HashSet::new(),
        None,
        &Default::default(),
    );
    let b = load(&scope, "cfg-A");
    assert!(b.green.contains("t.py::test_a"));
    // The def line round-trips for restoring a cached entry next run.
    assert_eq!(b.test_lines.get("t.py::test_a"), Some(&7));
    // A config change (different fingerprint) disables skipping.
    assert!(load(&scope, "cfg-B").green.is_empty());
    // The index's coverage args round-trip, ungated by the fingerprint.
    assert_eq!(
        stored_index_cov_args(&scope),
        Some(vec!["--cov=pkg".to_string()])
    );
}

#[test]
fn test_file_hashes_dedups_shared_test_file() {
    // Two green nodeids in ONE test file: the file is hashed exactly once
    // (the `contains_key` short-circuit), not re-read per nodeid.
    let dir = std::env::temp_dir().join(format!("rstest-tfh-dedup-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let tf = dir.join("t_shared.py");
    std::fs::write(&tf, b"def test_x(): pass\ndef test_y(): pass\n").unwrap();
    let rel = tf.to_string_lossy().to_string();
    let green: HashSet<String> = [format!("{rel}::test_x"), format!("{rel}::test_y")]
        .into_iter()
        .collect();
    let hashes = test_file_hashes(&green);
    // One distinct file -> one entry, regardless of the two nodeids.
    assert_eq!(hashes.len(), 1);
    assert!(hashes.contains_key(rel.as_str()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn skippable_empty_green_baseline_skips_nothing() {
    // No recorded green set -> the early return: nothing is skippable even
    // when the index and hashes would otherwise match.
    let idx = index(&[("mod.py", "H", &[(1, &["t.py::test_a"])])]);
    let empty = Baseline::default();
    assert!(skippable(&idx, &empty, stub("H", "TF"), stub("H", "TF")).is_empty());
}

#[test]
fn an_unchanged_module_level_closure_file_needs_no_helper() {
    // No interpreter here, so the helper can't run: an unchanged file must
    // reuse its recorded module-level hash, an edited one can't be vouched for.
    let dir = std::env::temp_dir().join(format!("rstest-modcache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dep = dir.join("dep.py");
    let testf = dir.join("t.py");
    std::fs::write(&dep, b"def f():\n    return 1\n").unwrap();
    std::fs::write(&testf, b"import dep\ndef test_a(): pass\n").unwrap();
    let deprel = dep.to_string_lossy().to_string();
    let testrel = testf.to_string_lossy().to_string();
    let id = format!("{testrel}::test_a");
    let test_hash = current_sha256(&testf).unwrap();
    let idx = index(&[(testrel.as_str(), test_hash.as_str(), &[(2, &[id.as_str()])])]);
    let baseline = Baseline {
        green: [id.clone()].into_iter().collect(),
        test_file_hashes: [(testrel.clone(), test_hash.clone())].into(),
        test_imports: [(testrel, vec![deprel.clone()])].into(),
        import_hashes: [(deprel.clone(), "MODULE-LEVEL".to_string())].into(),
        import_keep: [(
            deprel,
            ModuleHash {
                keep: Vec::new(),
                file: current_sha256(&dep).unwrap(),
                lines: "L".to_string(),
            },
        )]
        .into(),
        ..Baseline::default()
    };
    let state = ConfigState {
        index_cov_args: Some(Vec::new()),
        ..ConfigState::default()
    };
    assert!(skippable_now(&idx, &baseline, &state, None).contains(&id));
    std::fs::write(&dep, b"def f():\n    return 2\n").unwrap();
    assert!(skippable_now(&idx, &baseline, &state, None).is_empty());
    std::fs::remove_file(&dep).unwrap();
    assert!(
        skippable_now(&idx, &baseline, &state, None).is_empty(),
        "a deleted closure file can't be vouched for"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_record_reuses_a_module_level_hash_only_while_file_and_lines_match() {
    let m = ModuleHash {
        keep: vec!["f".to_string()],
        file: "W".to_string(),
        lines: "D".to_string(),
    };
    let prev = Outcomes {
        import_hashes: [("a.py".to_string(), "M".to_string())].into(),
        import_keep: [("a.py".to_string(), m.clone())].into(),
        ..Outcomes::default()
    };
    assert_eq!(
        reusable(&prev, "a.py", "W", "D"),
        Some(("M".to_string(), m))
    );
    assert_eq!(reusable(&prev, "a.py", "W2", "D"), None, "file edited");
    assert_eq!(
        reusable(&prev, "a.py", "W", "D2"),
        None,
        "shared lines moved"
    );
    assert_eq!(reusable(&prev, "b.py", "W", "D"), None, "not recorded");
}

#[test]
fn skippable_now_hashes_live_files() {
    // Wire [`skippable`] to the real working tree via absolute paths (so it
    // is cwd-independent): a green test whose covered file + own file are
    // byte-identical to the index/baseline hashes is skippable.
    let dir = std::env::temp_dir().join(format!("rstest-skipnow-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let modf = dir.join("mod.py");
    let testf = dir.join("t.py");
    std::fs::write(&modf, b"x = 1\n").unwrap();
    std::fs::write(&testf, b"def test_a(): pass\n").unwrap();
    let modrel = modf.to_string_lossy().to_string();
    let testrel = testf.to_string_lossy().to_string();
    let id = format!("{testrel}::test_a");
    let mod_hash = current_sha256(&modf).unwrap();
    let test_hash = current_sha256(&testf).unwrap();
    let idx = index(&[(modrel.as_str(), mod_hash.as_str(), &[(1, &[id.as_str()])])]);
    let green: HashSet<String> = [id.clone()].into_iter().collect();
    let baseline = Baseline {
        green,
        test_imports: [(testrel.clone(), Vec::new())].into_iter().collect(),
        test_file_hashes: [(testrel, test_hash)].into_iter().collect(),
        ..Baseline::default()
    };
    let cfg = ConfigState {
        index_cov_args: Some(Vec::new()),
        ..ConfigState::default()
    };
    assert!(skippable_now(&idx, &baseline, &cfg, None).contains(&id));
    // An index of unknown coverage scope is never trusted.
    assert!(skippable_now(&idx, &baseline, &ConfigState::default(), None).is_empty());
    // Editing the covered file busts it.
    std::fs::write(&modf, b"x = 2\n").unwrap();
    assert!(skippable_now(&idx, &baseline, &cfg, None).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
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

/// A changed `mod.py` whose index entry has a per-function key: `a` (lines
/// 2-3) covered by `test_a`, `b` (lines 6-7) covered by `test_b`, and a
/// module-level line 9 covered by `test_m`.
fn keyed_index() -> (CoverageIndex, Baseline) {
    let mut idx = index(&[(
        "mod.py",
        "H",
        &[
            (2, &["t.py::test_a"]),
            (6, &["t.py::test_b"]),
            (9, &["t.py::test_m"]),
        ],
    )]);
    idx.files.get_mut("mod.py").unwrap().module = Some(key("M", "A", "B"));
    let b = base(&["t.py::test_a", "t.py::test_b", "t.py::test_m"], "TF");
    (idx, b)
}

fn key(module: &str, a: &str, b: &str) -> ModuleKey {
    ModuleKey {
        hash: module.to_string(),
        keep: Vec::new(),
        defs: [
            ("a".to_string(), (2, 3, a.to_string())),
            ("b".to_string(), (6, 7, b.to_string())),
        ]
        .into(),
        // def a / 2-3 a's body / blank / def b / 6-7 b's body / blank / 9.
        code: vec![1, 2, 3, 5, 6, 7, 9],
    }
}

#[test]
fn a_changed_file_skips_tests_whose_functions_did_not_change() {
    let (idx, b) = keyed_index();
    let skip = |changed: HashMap<String, ModuleKey>| {
        skippable_keyed(&idx, &b, stub("H2", "TF"), stub("H2", "TF"), &changed)
    };
    // Only `b`'s body changed.
    let only_b = skip([("mod.py".to_string(), key("M", "A", "B2"))].into());
    assert!(only_b.contains("t.py::test_a"));
    assert!(
        only_b.contains("t.py::test_m"),
        "module-level line, module unchanged"
    );
    assert!(!only_b.contains("t.py::test_b"));
    // The module-level part changed: every test covering the file runs.
    assert!(skip([("mod.py".to_string(), key("M2", "A", "B"))].into()).is_empty());
    // `a` is gone now (renamed or deleted): its test runs.
    let mut gone = key("M", "A", "B");
    gone.defs.remove("a");
    let without_a = skip([("mod.py".to_string(), gone)].into());
    assert!(!without_a.contains("t.py::test_a"));
    // No current key (no helper, unparseable): whole-file rule, all run.
    assert!(skip(HashMap::new()).is_empty());
}

#[test]
fn an_edited_test_file_reruns_only_the_tests_whose_functions_changed() {
    // `t.py` itself is measured: `test_a` (lines 2-3) and `test_b` (5-6).
    let mut idx = index(&[(
        "t.py",
        "TF",
        &[(2, &["t.py::test_a"]), (5, &["t.py::test_b"])],
    )]);
    let defs = |a: &str, b: &str| -> HashMap<String, (u32, u32, String)> {
        [
            ("test_a".to_string(), (2, 3, a.to_string())),
            ("test_b".to_string(), (5, 6, b.to_string())),
        ]
        .into()
    };
    let key = |module: &str, a: &str, b: &str| ModuleKey {
        hash: module.to_string(),
        keep: Vec::new(),
        defs: defs(a, b),
        code: Vec::new(),
    };
    idx.files.get_mut("t.py").unwrap().module = Some(key("M", "A", "B"));
    let b = base(&["t.py::test_a", "t.py::test_b"], "TF");
    let skip = |changed: HashMap<String, ModuleKey>| {
        skippable_keyed(&idx, &b, stub("H", "TF2"), stub("H", "TF2"), &changed)
    };
    // Only test_b's body was edited.
    let only_b = skip([("t.py".to_string(), key("M", "A", "B2"))].into());
    assert!(only_b.contains("t.py::test_a"));
    assert!(!only_b.contains("t.py::test_b"));
    // A module-level edit (an import, a fixture, a new test's def line): both.
    assert!(skip([("t.py".to_string(), key("M2", "A", "B"))].into()).is_empty());
    // No key for the file: the whole-file rule, both run.
    assert!(skip(HashMap::new()).is_empty());
}

#[test]
fn carry_forward_unrun_moves_lines_of_unchanged_parts_of_a_changed_file() {
    // mod.py changed: `a` grew by two lines, so `b` (same body) moved down two.
    // test_a ran. test_b (skipped) ran only `b`: its lines move with `b`.
    // test_m ran a module-level line (module level unchanged): it moves too.
    // test_c ran a line of the changed `a`: dropped.
    let mut old = index(&[(
        "mod.py",
        "H",
        &[
            (2, &["t.py::test_a", "t.py::test_c"]),
            (6, &["t.py::test_b"]),
            (7, &["t.py::test_b"]),
            (9, &["t.py::test_m"]),
        ],
    )]);
    old.files.get_mut("mod.py").unwrap().module = Some(key("M", "A", "B"));
    let mut new = index(&[("mod.py", "H2", &[(2, &["t.py::test_a"])])]);
    new.files.get_mut("mod.py").unwrap().module = Some(ModuleKey {
        hash: "M".to_string(),
        keep: Vec::new(),
        defs: [
            ("a".to_string(), (2, 5, "A2".to_string())),
            ("b".to_string(), (8, 9, "B".to_string())),
        ]
        .into(),
        code: vec![1, 2, 3, 4, 5, 7, 8, 9, 11],
    });
    let ran: HashSet<String> = ["t.py::test_a".to_string()].into_iter().collect();
    carry_forward_unrun(&old, &mut new, &ran);
    let f = &new.files["mod.py"];
    assert_eq!(f.hash, "H2");
    assert_eq!(f.lines[&8], vec!["t.py::test_b".to_string()]);
    assert_eq!(f.lines[&9], vec!["t.py::test_b".to_string()]);
    assert_eq!(f.lines[&11], vec!["t.py::test_m".to_string()]);
    assert_eq!(f.lines[&2], vec!["t.py::test_a".to_string()]);
    assert_eq!(f.lines.len(), 4, "{:?}", f.lines);
}

#[test]
fn carry_forward_unrun_drops_a_test_with_any_unmovable_line() {
    // test_b also covered plain.py, changed and without per-function keys:
    // nothing to move its line by, so it is dropped from every file.
    let mut old = index(&[
        ("mod.py", "H", &[(6, &["t.py::test_b"])]),
        ("plain.py", "P", &[(1, &["t.py::test_b"])]),
    ]);
    old.files.get_mut("mod.py").unwrap().module = Some(key("M", "A", "B"));
    let mut new = index(&[
        ("mod.py", "H", &[(2, &["t.py::test_a"])]),
        ("plain.py", "P2", &[(1, &["t.py::test_a"])]),
    ]);
    new.files.get_mut("mod.py").unwrap().module = Some(key("M", "A", "B"));
    carry_forward_unrun(&old, &mut new, &["t.py::test_a".to_string()].into());
    let carried: Vec<_> = new
        .files
        .values()
        .flat_map(|f| f.lines.values().flatten())
        .filter(|id| *id == "t.py::test_b")
        .collect();
    assert!(carried.is_empty(), "{:?}", new.files);
}

#[test]
fn carry_forward_unrun_moves_nothing_when_the_module_level_changed() {
    // A subset run left test_b unrun while mod.py's module level changed: its
    // last green predates that change, so moving it would mark it unchanged.
    let mut old = index(&[("mod.py", "H", &[(6, &["t.py::test_b"])])]);
    old.files.get_mut("mod.py").unwrap().module = Some(key("M", "A", "B"));
    let mut new = index(&[("mod.py", "H2", &[(2, &["t.py::test_a"])])]);
    new.files.get_mut("mod.py").unwrap().module = Some(key("M2", "A", "B"));
    carry_forward_unrun(&old, &mut new, &["t.py::test_a".to_string()].into());
    assert!(
        !new.files["mod.py"].lines.contains_key(&6),
        "{:?}",
        new.files
    );
    assert_eq!(new.files["mod.py"].lines.len(), 1);
}

#[test]
fn carry_forward_unrun_moves_lines_past_a_comment_added_inside_a_body() {
    // A comment was added inside `b` (between its two lines): the body hash is
    // the same, its second code line is one line further down, and the
    // module-level line after it two... one further too.
    let mut old = index(&[(
        "mod.py",
        "H",
        &[(6, &["t.py::test_b"]), (7, &["t.py::test_b"])],
    )]);
    old.files.get_mut("mod.py").unwrap().module = Some(key("M", "A", "B"));
    let mut new = index(&[("mod.py", "H2", &[(2, &["t.py::test_a"])])]);
    let mut nkey = key("M", "A", "B");
    nkey.defs.insert("b".to_string(), (6, 8, "B".to_string()));
    nkey.code = vec![1, 2, 3, 5, 6, 8, 10];
    new.files.get_mut("mod.py").unwrap().module = Some(nkey);
    carry_forward_unrun(&old, &mut new, &["t.py::test_a".to_string()].into());
    let f = &new.files["mod.py"];
    assert_eq!(f.lines[&6], vec!["t.py::test_b".to_string()]);
    assert_eq!(f.lines[&8], vec!["t.py::test_b".to_string()]);
    assert_eq!(f.lines.len(), 3, "{:?}", f.lines);
}

#[test]
fn carry_forward_unrun_moves_nothing_without_code_lines() {
    // An index written before keys carried code lines: nothing to move by.
    let mut old = index(&[("mod.py", "H", &[(6, &["t.py::test_b"])])]);
    let mut okey = key("M", "A", "B");
    okey.code.clear();
    old.files.get_mut("mod.py").unwrap().module = Some(okey);
    let mut new = index(&[("mod.py", "H2", &[(2, &["t.py::test_a"])])]);
    new.files.get_mut("mod.py").unwrap().module = Some(key("M", "A", "B"));
    carry_forward_unrun(&old, &mut new, &["t.py::test_a".to_string()].into());
    assert_eq!(new.files["mod.py"].lines.len(), 1, "{:?}", new.files);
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

#[test]
fn a_docs_file_is_unread_only_while_nothing_could_have_read_it() {
    let mut seen = RecordedInputs::default();
    assert!(seen.unread("docs/guide.md"));
    seen.reads.insert("docs/guide.md".to_string());
    assert!(!seen.unread("docs/guide.md"), "opened");
    seen.dirs.insert("examples".to_string());
    assert!(
        seen.unread("examples/one.md"),
        "a listing sees names, not edits"
    );
    assert!(!seen.unlisted("examples/new.md"), "listed parent");
    assert!(!seen.unlisted("examples/sub/new.md"), "listed ancestor");
    assert!(seen.unlisted("CHANGELOG.md"));
    seen.dirs.insert(String::new());
    assert!(!seen.unlisted("CHANGELOG.md"), "root listed");
    assert!(seen.unread("CHANGELOG.md"), "root listed, edit unseen");
    let outside = RecordedInputs {
        spawned_outside: true,
        ..Default::default()
    };
    assert!(!outside.unread("CHANGELOG.md"), "spawned outside a call");
    assert!(!outside.unlisted("CHANGELOG.md"));
}

#[test]
fn inputs_are_trusted_only_from_a_run_of_every_green_test() {
    let ids = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<HashSet<_>>();
    let seen = crate::reporting::report::SeenInputs {
        spawners: ["t.py::a".to_string()].into_iter().collect(),
        ..Default::default()
    };
    // A cached test read nothing this run: no record yet means none now.
    assert_eq!(
        next_inputs(
            None,
            &seen,
            &ids(&["t.py::a", "t.py::b"]),
            &ids(&["t.py::a"])
        ),
        None
    );
    let all = next_inputs(None, &seen, &ids(&["t.py::a"]), &ids(&["t.py::a"])).unwrap();
    assert!(all.spawners.contains("t.py::a"));
    // Later runs add to it; a spawner that stopped being green is dropped.
    let prev = RecordedInputs {
        reads: ["docs/x.md".to_string()].into_iter().collect(),
        spawners: ids(&["t.py::gone"]).into_iter().collect(),
        ..Default::default()
    };
    let next = next_inputs(Some(&prev), &seen, &ids(&["t.py::a"]), &HashSet::new()).unwrap();
    assert!(next.reads.contains("docs/x.md"));
    assert_eq!(next.spawners, ids(&["t.py::a"]).into_iter().collect());
}

#[test]
fn a_test_file_saved_mid_run_is_not_recorded_green() {
    let scope = std::env::temp_dir().join(format!("rstest-covskip-midrun-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scope);
    std::fs::create_dir_all(&scope).unwrap();
    let t = scope.join("t_w.py");
    std::fs::write(&t, "def test_w(): pass\n").unwrap();
    let id: HashSet<String> = [format!("{}::test_w", t.display())].into();
    let cfg = |started| ConfigState {
        fp: "A".to_string(),
        started: Some(started),
        ..ConfigState::default()
    };
    let rec = |started| {
        record(
            &scope,
            &cfg(started),
            id.clone(),
            HashMap::new(),
            &id,
            None,
            &Default::default(),
        )
    };
    // Saved before the run started: recorded.
    let before = std::time::SystemTime::now();
    std::thread::sleep(std::time::Duration::from_millis(20));
    rec(std::time::SystemTime::now());
    assert_eq!(load(&scope, "A").green, id);
    // Saved after the run started (the run tested the old body): the record
    // is dropped, so the next run skips nothing.
    std::fs::write(&t, "def test_w(): assert 0\n").unwrap();
    rec(before);
    assert!(load(&scope, "A").green.is_empty());
    let _ = std::fs::remove_dir_all(&scope);
}

#[test]
fn a_future_mtime_is_not_a_mid_run_save() {
    // `os.utime`, `touch -d` or an unpacked archive can date mtime ahead of
    // the clock. A file written before the run must not read as saved during
    // it, or every record is dropped until the clock catches up (Windows used
    // to compare mtime, so DV-13 flaked there).
    let dir = std::env::temp_dir().join(format!("rstest-covskip-future-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("m.py");
    std::fs::write(&f, "x = 1\n").unwrap();
    let file = std::fs::File::options().write(true).open(&f).unwrap();
    file.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(3600))
        .unwrap();
    drop(file);
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert!(!saved_since(&f, std::time::SystemTime::now()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn filetime_converts_from_the_1601_epoch() {
    let t = |ticks| filetime_to_system(ticks);
    assert_eq!(t(116_444_736_000_000_000), Some(std::time::UNIX_EPOCH));
    assert_eq!(
        t(116_444_736_000_000_000 + 15),
        Some(std::time::UNIX_EPOCH + std::time::Duration::from_nanos(1500))
    );
    assert_eq!(t(0), None);
}
