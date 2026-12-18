use super::{
    affected_with_coverage, diff_old_side, normalize_newlines, old_side_sha256, select_from_index,
    CoverageFile, CoverageIndex, COVERAGE_INDEX_FILE, COVERAGE_INDEX_SCHEMA,
};
use super::{ChangedLines, Selection};
use crate::config::ProjectConfig;
use crate::select::git::FileChange;
use crate::test_env::{self, Held};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Line -> nodeids that covered it (test fixture shorthand).
type LineSpec<'a> = (u32, &'a [&'a str]);
/// (file path, content hash, lines) for one file in a test index.
type FileSpec<'a> = (&'a str, &'a str, &'a [LineSpec<'a>]);

/// A warm (schema-current) index from `file -> (hash, [(line, [nodeids])])`.
fn cov_index(files: &[FileSpec]) -> CoverageIndex {
    let mut idx = CoverageIndex {
        shared_lines: Default::default(),
        schema: COVERAGE_INDEX_SCHEMA,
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

fn file_change(old_ranges: &[(u32, u32)], has_new_code: bool) -> FileChange {
    FileChange {
        old_ranges: old_ranges.to_vec(),
        has_new_code,
    }
}

/// A canonical temp fixture dir (used as rootdir; entered as cwd per test).
fn fixture(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rstest-cov-sel-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d.canonicalize().unwrap()
}

fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// Takes the held lock: it spawns `git`, which resolves through PATH that
/// a sibling test may be shimming.
fn init_repo(_held: &Held, name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rstest-cov-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    git(&d, &["init", "-q"]);
    git(&d, &["config", "user.email", "t@example.com"]);
    git(&d, &["config", "user.name", "t"]);
    git(&d, &["config", "commit.gpgsign", "false"]);
    d
}

fn write(dir: &Path, rel: &str, body: &str) {
    let p = dir.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
}

#[test]
fn old_side_sha256_hashes_committed_content_and_none_when_absent() {
    let held = test_env::lock();
    let repo = init_repo(&held, "oldside");
    write(&repo, "a.py", "x = 1\n");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    let _cwd = test_env::set_cwd(&held, &repo);
    // Present at HEAD: a hash matching the working-tree content (unchanged).
    let h =
        old_side_sha256(Path::new("."), "HEAD", Path::new("a.py")).expect("committed file hashes");
    assert_eq!(h.len(), 64);
    assert_eq!(
        super::current_sha256(Path::new("a.py")).as_deref(),
        Some(&*h)
    );
    // Absent at HEAD: git show fails -> None.
    assert_eq!(
        old_side_sha256(Path::new("."), "HEAD", Path::new("nope.py")),
        None
    );
}

#[test]
fn diff_old_side_resolves_triple_dot_via_merge_base() {
    let held = test_env::lock();
    let repo = init_repo(&held, "tripledot");
    write(&repo, "a.py", "x = 1\n");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    let _cwd = test_env::set_cwd(&held, &repo);
    let head = {
        let out = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    // `HEAD...HEAD` reduces to merge-base(HEAD, HEAD) == HEAD.
    assert_eq!(diff_old_side(Some("HEAD...HEAD")), head);
    // merge-base of two bogus refs fails -> fall back to the left side.
    assert_eq!(diff_old_side(Some("bad1...bad2")), "bad1");
    // Empty left side of a `...` range means HEAD before the merge-base call.
    assert_eq!(diff_old_side(Some("...HEAD")), head);
}

#[test]
fn conftest_change_falls_back_to_the_graph_with_a_warm_index() {
    let held = test_env::lock();
    let root = std::env::temp_dir().join(format!("rstest-cov-conftest-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    // Canonical rootdir so graph-fallback results come back rootdir-relative.
    let root = root.canonicalize().unwrap();
    write(&root, "pkg/conftest.py", "");
    write(&root, "pkg/test_a.py", "def test_a():\n    pass\n");

    // Warm (schema-current) index in a private cache dir.
    let cache_dir = root.join("cache");
    std::fs::create_dir_all(&cache_dir).unwrap();
    let index = CoverageIndex {
        shared_lines: Default::default(),
        schema: COVERAGE_INDEX_SCHEMA,
        files: Default::default(),
    };
    std::fs::write(
        cache_dir.join(COVERAGE_INDEX_FILE),
        serde_json::to_vec(&index).unwrap(),
    )
    .unwrap();
    let cache_env = test_env::set_var(&held, "RSTEST_CACHE", &cache_dir);

    let mut changes: ChangedLines = ChangedLines::new();
    changes.insert(PathBuf::from("pkg/conftest.py"), FileChange::default());
    let sel = affected_with_coverage(&root, &ProjectConfig::default(), &changes, false, None);
    drop(cache_env);

    // A changed conftest routes to the graph (Rule 2), selecting its subtree.
    match sel.unwrap() {
        Selection::Tests(tests) => {
            assert!(tests.contains(&PathBuf::from("pkg/test_a.py")), "{tests:?}");
        }
        Selection::FullRun(r) => panic!("unexpected full run: {r}"),
    }
    // Keep the `_` binding to prove the warm-index CoverageFile type is wired.
    let _ = CoverageFile::default();
}

#[test]
fn mapped_test_count_dedups_nodeids_across_files_and_lines() {
    let held = test_env::lock();
    let dir = fixture("mapcount");
    // test_a appears on two lines of one file and again in another file:
    // the distinct-nodeid count must be 2 (test_a, test_b), not 3.
    // test_gone's file was deleted since the index was built: not counted.
    let index = cov_index(&[
        (
            "s1.py",
            "H",
            &[
                (1, &["t.py::test_a"]),
                (2, &["t.py::test_a", "t.py::test_b", "gone.py::test_gone"]),
            ],
        ),
        ("s2.py", "H", &[(9, &["t.py::test_a"])]),
    ]);
    std::fs::write(dir.join("t.py"), "").unwrap();
    std::fs::write(
        dir.join(COVERAGE_INDEX_FILE),
        serde_json::to_vec(&index).unwrap(),
    )
    .unwrap();
    let cache_env = test_env::set_var(&held, "RSTEST_CACHE", &dir);
    let cwd = test_env::set_cwd(&held, &dir);
    let n = super::mapped_test_count(&dir);
    // A cold cache (no file) reads None.
    std::fs::remove_file(dir.join(COVERAGE_INDEX_FILE)).unwrap();
    let cold = super::mapped_test_count(&dir);
    drop(cwd);
    drop(cache_env);
    assert_eq!(n, Some(2));
    assert_eq!(cold, None);
}

#[test]
fn diff_old_side_reduces_ranges_to_a_single_commit() {
    // Bare ref (and None => HEAD) is already its own old side - no shell-out.
    assert_eq!(diff_old_side(None), "HEAD");
    assert_eq!(diff_old_side(Some("origin/main")), "origin/main");
    assert_eq!(diff_old_side(Some("HEAD~3")), "HEAD~3");
    // `A..B` diffs against A (the left side).
    assert_eq!(diff_old_side(Some("origin/main..HEAD")), "origin/main");
    assert_eq!(diff_old_side(Some("HEAD~2..HEAD")), "HEAD~2");
    // Empty left side of a range means HEAD.
    assert_eq!(diff_old_side(Some("..HEAD")), "HEAD");
    // `...` is matched before `..`, so it is never mis-split into "" / ".B".
    // (The symmetric case resolves via `git merge-base`, exercised in the
    // integration tests; here we only assert `..` doesn't steal it.)
}

#[test]
fn newline_normalization_makes_crlf_and_lf_hash_equal() {
    // The whole point: CRLF working tree and LF blob must normalize equal.
    assert_eq!(normalize_newlines(b"a\r\nb\r\n"), b"a\nb\n");
    assert_eq!(normalize_newlines(b"a\nb\n"), b"a\nb\n");
    // A lone CR (old-Mac, or mid-line) is NOT a line ending git rewrites,
    // so it is preserved - only CR immediately before LF is dropped.
    assert_eq!(normalize_newlines(b"a\rb"), b"a\rb");
    assert_eq!(normalize_newlines(b"trailing\r"), b"trailing\r");
    // Content difference still survives normalization.
    assert_ne!(normalize_newlines(b"x\r\n"), normalize_newlines(b"y\r\n"));
}

#[test]
fn index_hit_selects_the_covered_nodeid_and_skips_the_graph() {
    let held = test_env::lock();
    // Drift hash matches and the changed old-side line is indexed to a live
    // test: the exact coverage nodeid is picked, with no graph fallback.
    let root = fixture("hit");
    write(&root, "src.py", "x = 1\n");
    write(
        &root,
        "test_src.py",
        "import src\ndef test_a():\n    assert src.x\n",
    );
    let _cwd = test_env::set_cwd(&held, &root);
    let index = cov_index(&[("src.py", "H", &[(1, &["test_src.py::test_a"])])]);
    let mut changes = ChangedLines::new();
    changes.insert(PathBuf::from("src.py"), file_change(&[(1, 1)], false));
    let sel = select_from_index(
        &root,
        &ProjectConfig::default(),
        &changes,
        false,
        &index,
        |_| Some("H".to_string()),
    )
    .unwrap();
    match sel {
        Selection::Tests(t) => {
            assert_eq!(t, vec![PathBuf::from("test_src.py::test_a")], "{t:?}");
        }
        Selection::FullRun(r) => panic!("unexpected full run: {r}"),
    }
}

#[test]
fn drift_hash_mismatch_routes_the_file_to_the_graph() {
    let held = test_env::lock();
    // The base content no longer hashes to what the index recorded, so the
    // index entry is treated as absent and the file goes to the import graph -
    // which selects the WHOLE test file, not a (possibly wrong) coverage nodeid.
    let root = fixture("drift");
    write(&root, "src.py", "x = 1\n");
    write(
        &root,
        "test_src.py",
        "import src\ndef test_a():\n    assert src.x\n",
    );
    let _cwd = test_env::set_cwd(&held, &root);
    let index = cov_index(&[("src.py", "H", &[(1, &["test_src.py::test_a"])])]);
    let mut changes = ChangedLines::new();
    changes.insert(PathBuf::from("src.py"), file_change(&[(1, 1)], false));
    let sel = select_from_index(
        &root,
        &ProjectConfig::default(),
        &changes,
        false,
        &index,
        |_| Some("STALE".to_string()),
    )
    .unwrap();
    match sel {
        Selection::Tests(t) => {
            assert!(t.contains(&PathBuf::from("test_src.py")), "{t:?}");
            assert!(
                !t.iter().any(|p| p.to_string_lossy().contains("::")),
                "no coverage nodeid: {t:?}"
            );
        }
        Selection::FullRun(r) => panic!("unexpected full run: {r}"),
    }
}

#[test]
fn a_changed_line_absent_from_the_index_falls_back_to_the_graph() {
    let held = test_env::lock();
    // Drift hash matches, but the changed old-side line has no nodeid in the
    // index (a def/decorator/blank line). Selecting from the index would pick
    // ZERO tests, so the file must fall back to the graph instead.
    let root = fixture("uncov");
    write(&root, "src.py", "x = 1\ny = 2\n");
    write(
        &root,
        "test_src.py",
        "import src\ndef test_a():\n    assert src.x\n",
    );
    let _cwd = test_env::set_cwd(&held, &root);
    // The index knows line 1 only; the change touches the uncovered line 2.
    let index = cov_index(&[("src.py", "H", &[(1, &["test_src.py::test_a"])])]);
    let mut changes = ChangedLines::new();
    changes.insert(PathBuf::from("src.py"), file_change(&[(2, 2)], false));
    let sel = select_from_index(
        &root,
        &ProjectConfig::default(),
        &changes,
        false,
        &index,
        |_| Some("H".to_string()),
    )
    .unwrap();
    match sel {
        Selection::Tests(t) => assert!(t.contains(&PathBuf::from("test_src.py")), "{t:?}"),
        Selection::FullRun(r) => panic!("unexpected full run: {r}"),
    }
}

#[test]
fn a_stale_nodeid_demotes_its_file_to_the_graph_and_is_not_selected() {
    let held = test_env::lock();
    // The index points a covered line at a test file that no longer exists
    // (renamed/deleted since the warm run). Handing that stale nodeid to pytest
    // would error or skip real coverage, so the file is demoted to the graph
    // and the stale nodeid is never selected.
    let root = fixture("stale");
    write(&root, "src.py", "x = 1\n");
    write(
        &root,
        "test_src.py",
        "import src\ndef test_a():\n    assert src.x\n",
    );
    let _cwd = test_env::set_cwd(&held, &root);
    let index = cov_index(&[("src.py", "H", &[(1, &["gone_test.py::test_dead"])])]);
    let mut changes = ChangedLines::new();
    changes.insert(PathBuf::from("src.py"), file_change(&[(1, 1)], false));
    let sel = select_from_index(
        &root,
        &ProjectConfig::default(),
        &changes,
        false,
        &index,
        |_| Some("H".to_string()),
    )
    .unwrap();
    match sel {
        Selection::Tests(t) => {
            assert!(
                !t.iter().any(|p| p.to_string_lossy().contains("gone_test")),
                "stale nodeid must not be selected: {t:?}"
            );
            // Demoted to the graph, which finds the real importing test.
            assert!(t.contains(&PathBuf::from("test_src.py")), "{t:?}");
        }
        Selection::FullRun(r) => panic!("unexpected full run: {r}"),
    }
}

#[test]
fn new_code_forces_the_graph_and_dedups_the_redundant_nodeid() {
    let held = test_env::lock();
    // A changed file with an indexed line hit AND brand-new code: the index
    // hit yields a `file::test` nodeid, but has_new_code also routes it to the
    // graph, which selects the WHOLE test file. The whole-file result makes the
    // nodeid redundant (pytest would collect it twice), so it is deduped away.
    let root = fixture("newcode");
    write(&root, "src.py", "x = 1\n");
    write(
        &root,
        "test_src.py",
        "import src\ndef test_a():\n    assert src.x\n",
    );
    let _cwd = test_env::set_cwd(&held, &root);
    let index = cov_index(&[("src.py", "H", &[(1, &["test_src.py::test_a"])])]);
    let mut changes = ChangedLines::new();
    changes.insert(PathBuf::from("src.py"), file_change(&[(1, 1)], true));
    let sel = select_from_index(
        &root,
        &ProjectConfig::default(),
        &changes,
        false,
        &index,
        |_| Some("H".to_string()),
    )
    .unwrap();
    match sel {
        Selection::Tests(t) => {
            assert_eq!(t, vec![PathBuf::from("test_src.py")], "{t:?}");
        }
        Selection::FullRun(r) => panic!("unexpected full run: {r}"),
    }
}

#[test]
fn a_changed_test_file_selects_itself_directly() {
    let held = test_env::lock();
    // A changed test file always runs its own tests (fixtures/assertions may
    // have changed) - selected directly, never consulting the index.
    let root = fixture("direct");
    write(&root, "test_src.py", "def test_a():\n    pass\n");
    let _cwd = test_env::set_cwd(&held, &root);
    let index = cov_index(&[]);
    let mut changes = ChangedLines::new();
    changes.insert(PathBuf::from("test_src.py"), file_change(&[(1, 1)], false));
    let sel = select_from_index(
        &root,
        &ProjectConfig::default(),
        &changes,
        false,
        &index,
        |_| None,
    )
    .unwrap();
    match sel {
        Selection::Tests(t) => assert_eq!(t, vec![PathBuf::from("test_src.py")]),
        Selection::FullRun(r) => panic!("unexpected full run: {r}"),
    }
}

#[test]
fn a_deleted_test_file_is_skipped_not_handed_to_pytest() {
    let held = test_env::lock();
    // A changed test file whose name matches but is no longer on disk (git
    // reports deletions) must be skipped rather than dispatched as a missing path.
    let root = fixture("deleted");
    let _cwd = test_env::set_cwd(&held, &root); // test_gone.py is deliberately never written.
    let index = cov_index(&[]);
    let mut changes = ChangedLines::new();
    changes.insert(PathBuf::from("test_gone.py"), file_change(&[(1, 1)], false));
    let sel = select_from_index(
        &root,
        &ProjectConfig::default(),
        &changes,
        false,
        &index,
        |_| None,
    )
    .unwrap();
    match sel {
        Selection::Tests(t) => assert!(t.is_empty(), "deleted test must be skipped: {t:?}"),
        Selection::FullRun(r) => panic!("unexpected full run: {r}"),
    }
}

#[test]
fn a_direct_test_files_existence_is_checked_against_rootdir_not_cwd() {
    let held = test_env::lock();
    // Started from a subdirectory: the changed key is rootdir-relative (git
    // runs in the rootdir). Resolving it against the cwd would misjudge it
    // deleted; it must be selected, still rootdir-relative.
    let root = fixture("cwd-exist");
    write(&root, "sub/test_x.py", "def test_x():\n    pass\n");
    let _cwd = test_env::set_cwd(&held, &root.join("sub"));
    let index = cov_index(&[]);
    let mut changes = ChangedLines::new();
    changes.insert(
        PathBuf::from("sub/test_x.py"),
        file_change(&[(1, 1)], false),
    );
    let sel = select_from_index(
        &root,
        &ProjectConfig::default(),
        &changes,
        false,
        &index,
        |_| None,
    )
    .unwrap();
    match sel {
        Selection::Tests(t) => assert_eq!(t, vec![PathBuf::from("sub/test_x.py")]),
        Selection::FullRun(r) => panic!("unexpected full run: {r}"),
    }
}

#[test]
fn index_keys_and_nodeids_resolve_against_the_rootdir_from_a_subdirectory() {
    let held = test_env::lock();
    // Started in sub/: the index keys, the changes and the nodeids are all
    // rootdir-relative, including a change outside the cwd subtree.
    let root = fixture("cwd-index");
    write(&root, "sub/src.py", "x = 1\n");
    write(&root, "sub/test_src.py", "def test_a():\n    pass\n");
    write(&root, "top.py", "y = 1\n");
    write(&root, "test_top.py", "def test_t():\n    pass\n");
    let _cwd = test_env::set_cwd(&held, &root.join("sub"));
    let index = cov_index(&[
        ("sub/src.py", "H", &[(1, &["sub/test_src.py::test_a"])]),
        ("top.py", "H", &[(1, &["test_top.py::test_t"])]),
    ]);
    let mut changes = ChangedLines::new();
    changes.insert(PathBuf::from("sub/src.py"), file_change(&[(1, 1)], false));
    changes.insert(PathBuf::from("top.py"), file_change(&[(1, 1)], false));
    let sel = select_from_index(
        &root,
        &ProjectConfig::default(),
        &changes,
        false,
        &index,
        |_| Some("H".to_string()),
    )
    .unwrap();
    match sel {
        Selection::Tests(t) => assert_eq!(
            t,
            vec![
                PathBuf::from("sub/test_src.py::test_a"),
                PathBuf::from("test_top.py::test_t")
            ]
        ),
        Selection::FullRun(r) => panic!("unexpected full run: {r}"),
    }
}

#[test]
fn a_direct_test_file_outside_the_cwd_is_still_selected() {
    let held = test_env::lock();
    let root = fixture("cwd-outside");
    write(&root, "tests/test_x.py", "def test_x():\n    pass\n");
    std::fs::create_dir_all(root.join("q")).unwrap();
    let _cwd = test_env::set_cwd(&held, &root.join("q"));
    let index = cov_index(&[]);
    let mut changes = ChangedLines::new();
    changes.insert(
        PathBuf::from("tests/test_x.py"),
        file_change(&[(1, 1)], false),
    );
    let sel = select_from_index(
        &root,
        &ProjectConfig::default(),
        &changes,
        false,
        &index,
        |_| None,
    )
    .unwrap();
    match sel {
        Selection::Tests(t) => assert_eq!(t, vec![PathBuf::from("tests/test_x.py")]),
        Selection::FullRun(r) => panic!("unexpected full run: {r}"),
    }
}

#[test]
fn strict_fallback_that_reaches_no_test_propagates_a_full_run() {
    let held = test_env::lock();
    // A source file no test imports, routed to the graph under --strict: the
    // graph can't prove reachability, so its FullRun must propagate out rather
    // than silently selecting nothing (a false skip).
    let root = fixture("strict");
    write(&root, "lonely.py", "x = 1\n");
    write(&root, "test_other.py", "def test_o():\n    pass\n");
    let _cwd = test_env::set_cwd(&held, &root);
    let index = cov_index(&[]); // cold for lonely.py => graph fallback
    let mut changes = ChangedLines::new();
    changes.insert(PathBuf::from("lonely.py"), file_change(&[], true));
    let sel = select_from_index(
        &root,
        &ProjectConfig::default(),
        &changes,
        true,
        &index,
        |_| None,
    )
    .unwrap();
    match sel {
        Selection::FullRun(r) => assert!(r.contains("lonely.py"), "{r}"),
        Selection::Tests(t) => panic!("expected full run, got {t:?}"),
    }
}
