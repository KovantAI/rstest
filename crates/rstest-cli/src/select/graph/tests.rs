use super::{affected_tests, affected_tests_cached, imports_of, CollectionCache, Selection};
use crate::config::ProjectConfig;
use std::path::{Path, PathBuf};

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rstest-graph-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    // Canonicalize: the walker canonicalizes indexed files, so the rootdir
    // must too or strip_prefix can't make results rootdir-relative.
    d.canonicalize().unwrap()
}

fn write(dir: &Path, rel: &str, body: &str) {
    let p = dir.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
}

#[test]
fn import_closures_follow_transitive_imports_and_package_inits() {
    let root = tmp("closure");
    write(&root, "consts.py", "LIMIT = 5\n");
    write(&root, "wrap.py", "from consts import LIMIT\n");
    write(&root, "unrelated.py", "X = 1\n");
    write(&root, "pkg/__init__.py", "FACTOR = 2\n");
    write(&root, "pkg/sub/__init__.py", "");
    write(&root, "pkg/sub/calc.py", "def calc():\n    return 1\n");
    write(&root, "tests/test_a.py", "import wrap\n");
    write(&root, "tests/test_b.py", "import pkg.sub.calc\n");
    let a = root.join("tests/test_a.py");
    let b = root.join("tests/test_b.py");
    let closures = super::import_closures(&root, &[a.clone(), b.clone()]);
    assert_eq!(
        closures[&a],
        vec![root.join("consts.py"), root.join("wrap.py")]
    );
    // `import pkg.sub.calc` names only calc.py; both package inits run too.
    assert_eq!(
        closures[&b],
        vec![
            root.join("pkg/__init__.py"),
            root.join("pkg/sub/__init__.py"),
            root.join("pkg/sub/calc.py"),
        ]
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn plain_and_comma_imports() {
    let mods = imports_of(
        "import os, mypkg.utils\nimport json as j\n",
        "tests.test_x",
        false,
    );
    assert!(mods.contains(&"os".to_string()));
    assert!(mods.contains(&"mypkg.utils".to_string()));
    assert!(mods.contains(&"json".to_string()));
}

#[test]
fn from_imports_add_submodule_candidates() {
    let mods = imports_of("from mypkg import utils, helpers\n", "tests.test_x", false);
    // the package itself AND each name as a possible submodule
    assert!(mods.contains(&"mypkg".to_string()));
    assert!(mods.contains(&"mypkg.utils".to_string()));
    assert!(mods.contains(&"mypkg.helpers".to_string()));
}

#[test]
fn relative_imports_resolve_against_importer_package() {
    // tests/sub/test_a.py doing `from ..core import thing`
    let mods = imports_of("from ..core import thing\n", "tests.sub.test_a", false);
    assert!(mods.contains(&"tests.core".to_string()), "{mods:?}");
    assert!(mods.contains(&"tests.core.thing".to_string()));
    // `from . import sibling`
    let mods = imports_of("from . import sibling\n", "tests.sub.test_a", false);
    assert!(mods.contains(&"tests.sub.sibling".to_string()), "{mods:?}");
}

#[test]
fn from_without_import_keyword_is_skipped() {
    // `from x` with no ` import ` clause is incomplete: it contributes no
    // module and must not panic (the split_once returns None -> continue).
    let mods = imports_of("from x\nfrom y import z\n", "tests.test_x", false);
    assert!(!mods.iter().any(|m| m == "x"), "{mods:?}");
    assert!(mods.contains(&"y".to_string()), "{mods:?}");
}

#[test]
fn conftest_change_selects_every_test_in_its_subtree() {
    // Rule 2: a changed conftest.py affects all tests below its directory,
    // with no import edge needed (the conftest branch's `continue`).
    let root = tmp("conftest");
    write(&root, "pkg/conftest.py", "");
    write(&root, "pkg/test_a.py", "def test_a():\n    pass\n");
    write(&root, "pkg/sub/test_b.py", "def test_b():\n    pass\n");
    write(&root, "other/test_c.py", "def test_c():\n    pass\n");

    let sel = affected_tests(
        &root,
        &ProjectConfig::default(),
        &[PathBuf::from("pkg/conftest.py")],
        false,
    )
    .unwrap();
    match sel {
        Selection::Tests(tests) => {
            assert!(tests.contains(&PathBuf::from("pkg/test_a.py")), "{tests:?}");
            assert!(
                tests.contains(&PathBuf::from("pkg/sub/test_b.py")),
                "{tests:?}"
            );
            // A test outside the conftest's subtree is not pulled in.
            assert!(
                !tests.contains(&PathBuf::from("other/test_c.py")),
                "{tests:?}"
            );
        }
        Selection::FullRun(r) => panic!("unexpected full run: {r}"),
    }
}

#[test]
fn source_imported_by_a_conftest_selects_the_conftest_subtree() {
    // conftest.py imports app.other (transitively, via app.helper) for a
    // fixture: an edit to app/other.py affects every test below the
    // conftest, not just the tests that import app.other themselves.
    let root = tmp("conftest-importer");
    write(&root, "app/__init__.py", "");
    write(&root, "app/other.py", "def mul(a, b):\n    return a * b\n");
    write(&root, "app/helper.py", "from app.other import mul\n");
    write(&root, "tests/conftest.py", "from app.helper import mul\n");
    write(
        &root,
        "tests/test_calc.py",
        "def test_calc(doubled):\n    pass\n",
    );
    write(
        &root,
        "tests/sub/test_deep.py",
        "def test_deep():\n    pass\n",
    );
    write(&root, "other/test_c.py", "def test_c():\n    pass\n");

    for strict in [false, true] {
        let sel = affected_tests(
            &root,
            &ProjectConfig::default(),
            &[PathBuf::from("app/other.py")],
            strict,
        )
        .unwrap();
        match sel {
            Selection::Tests(tests) => assert_eq!(
                tests,
                vec![
                    PathBuf::from("tests/sub/test_deep.py"),
                    PathBuf::from("tests/test_calc.py"),
                ],
                "strict={strict}"
            ),
            Selection::FullRun(r) => panic!("unexpected full run (strict={strict}): {r}"),
        }
    }
}

// An unreadable .py file must be walked over (read_to_string errors ->
// `continue`) rather than aborting the whole index build.
#[cfg(unix)]
#[test]
fn unreadable_source_file_is_skipped_during_build() {
    use std::os::unix::fs::PermissionsExt;
    let root = tmp("unreadable");
    write(&root, "pkg/mod.py", "x = 1\n");
    write(&root, "pkg/test_a.py", "from pkg import mod\n");
    let bad = root.join("pkg/bad.py");
    std::fs::write(&bad, "import pkg.mod\n").unwrap();
    std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o000)).unwrap();

    let sel = affected_tests(
        &root,
        &ProjectConfig::default(),
        &[PathBuf::from("pkg/mod.py")],
        false,
    );
    // Restore perms so the temp dir can be cleaned up regardless.
    let _ = std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o644));
    let sel = sel.unwrap();
    match sel {
        Selection::Tests(tests) => {
            assert!(tests.contains(&PathBuf::from("pkg/test_a.py")), "{tests:?}");
        }
        Selection::FullRun(r) => panic!("unexpected full run: {r}"),
    }
}

#[test]
fn star_imports_keep_base_only() {
    let mods = imports_of("from mypkg.core import *\n", "tests.test_x", false);
    assert_eq!(mods, vec!["mypkg".to_string(), "mypkg.core".to_string()]);
}

#[test]
fn relative_import_in_a_package_init_resolves_against_that_package() {
    // pkg/__init__.py's dotted name is already `pkg`, so `from . import x`
    // there means pkg.x, not a top-level x.
    let mods = imports_of("from . import helper\n", "pkg", true);
    assert!(mods.contains(&"pkg.helper".to_string()), "{mods:?}");
    let mods = imports_of("from .. import up\nfrom .sub import y\n", "pkg.inner", true);
    assert!(mods.contains(&"pkg.up".to_string()), "{mods:?}");
    assert!(mods.contains(&"pkg.inner.sub.y".to_string()), "{mods:?}");
}

#[test]
fn multi_line_from_imports_record_every_name() {
    let src = "from pkg import (\n    a,  # first\n    b as bee,\n)\n\
                   from other import x, \\\n    y\nimport after\n";
    let mods = imports_of(src, "tests.test_x", false);
    for want in ["pkg", "pkg.a", "pkg.b", "other.x", "other.y", "after"] {
        assert!(mods.contains(&want.to_string()), "{want}: {mods:?}");
    }
    assert!(!mods.iter().any(|m| m.contains('#')), "{mods:?}");
}

#[test]
fn dotted_imports_add_every_parent_package() {
    let mods = imports_of(
        "import q.sub.mod\nfrom r.s import t\n",
        "tests.test_x",
        false,
    );
    for want in ["q", "q.sub", "q.sub.mod", "r", "r.s", "r.s.t"] {
        assert!(mods.contains(&want.to_string()), "{want}: {mods:?}");
    }
}

#[test]
fn import_forms_reach_the_modules_they_execute() {
    // pkg/__init__.py re-exports helper; test_pkg only imports pkg.
    // q/__init__.py runs on `import q.mod`. Multi-line names are edges too.
    let root = tmp("import-forms");
    write(&root, "pkg/__init__.py", "from . import helper\n");
    write(&root, "pkg/helper.py", "");
    write(&root, "pkg/multi.py", "");
    write(&root, "q/__init__.py", "");
    write(&root, "q/mod.py", "");
    write(&root, "tests/test_pkg.py", "import pkg\n");
    write(&root, "tests/test_q.py", "import q.mod\n");
    write(
        &root,
        "tests/test_multi.py",
        "from pkg import (\n    multi,\n)\n",
    );
    let proj = ProjectConfig::default();
    let sel = |f: &str| tests_of(affected_tests(&root, &proj, &[PathBuf::from(f)], false).unwrap());
    // helper <- pkg/__init__ <- every test importing pkg (or under it).
    assert_eq!(
        sel("pkg/helper.py"),
        vec![
            PathBuf::from("tests/test_multi.py"),
            PathBuf::from("tests/test_pkg.py")
        ]
    );
    assert_eq!(sel("q/__init__.py"), vec![PathBuf::from("tests/test_q.py")]);
    assert_eq!(
        sel("pkg/multi.py"),
        vec![PathBuf::from("tests/test_multi.py")]
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn indented_imports_inside_functions_count() {
    // over-selection by design: function-local imports still create edges
    let mods = imports_of(
        "def test_x():\n    import lazy_dep\n",
        "tests.test_x",
        false,
    );
    assert!(mods.contains(&"lazy_dep".to_string()));
}

#[test]
fn source_change_selects_importing_test_across_multiple_hops() {
    // leaf.py <- mid.py <- test_leaf.py: a change to leaf reaches the test
    // through two reverse-import BFS hops (leaf -> mid -> test_leaf).
    let root = tmp("bfs");
    write(&root, "leaf.py", "VALUE = 1\n");
    write(&root, "mid.py", "import leaf\n");
    write(
        &root,
        "test_leaf.py",
        "import mid\ndef test_v():\n    pass\n",
    );
    let sel = affected_tests(
        &root,
        &ProjectConfig::default(),
        &[PathBuf::from("leaf.py")],
        false,
    )
    .unwrap();
    match sel {
        Selection::Tests(tests) => {
            assert!(tests.contains(&PathBuf::from("test_leaf.py")), "{tests:?}");
        }
        Selection::FullRun(r) => panic!("unexpected full run: {r}"),
    }
}

#[test]
fn strict_source_reaching_no_test_forces_a_full_run() {
    // Under --strict a changed source file that reaches no test via the graph
    // (dynamic-import target / unused module) forces a full run rather than a
    // silent empty selection.
    let root = tmp("strict-none");
    write(&root, "orphan.py", "x = 1\n");
    write(&root, "test_unrelated.py", "def test_u():\n    pass\n");
    let sel = affected_tests(
        &root,
        &ProjectConfig::default(),
        &[PathBuf::from("orphan.py")],
        true,
    )
    .unwrap();
    match sel {
        Selection::FullRun(r) => assert!(r.contains("orphan.py"), "{r}"),
        Selection::Tests(tests) => panic!("expected full run, got {tests:?}"),
    }
}

#[test]
fn strict_source_that_reaches_a_test_selects_normally() {
    // The strict reachability gate passes when the source provably reaches a
    // test, so selection proceeds as usual.
    let root = tmp("strict-ok");
    write(&root, "dep.py", "x = 1\n");
    write(
        &root,
        "test_dep.py",
        "import dep\ndef test_d():\n    pass\n",
    );
    let sel = affected_tests(
        &root,
        &ProjectConfig::default(),
        &[PathBuf::from("dep.py")],
        true,
    )
    .unwrap();
    match sel {
        Selection::Tests(tests) => {
            assert!(tests.contains(&PathBuf::from("test_dep.py")), "{tests:?}");
        }
        Selection::FullRun(r) => panic!("unexpected full run: {r}"),
    }
}

#[test]
fn a_deleted_changed_test_file_is_dropped_from_the_selection() {
    // A changed test file that no longer exists (git reports deletions) matches
    // is_test_file by name, but the exists() filter must drop it so pytest is
    // never handed a missing path.
    let root = tmp("del-changed");
    write(&root, "test_real.py", "def test_r():\n    pass\n");
    let sel = affected_tests(
        &root,
        &ProjectConfig::default(),
        &[PathBuf::from("test_ghost.py")], // never written to disk
        false,
    )
    .unwrap();
    match sel {
        Selection::Tests(tests) => {
            assert!(tests.is_empty(), "deleted test must be dropped: {tests:?}");
        }
        Selection::FullRun(r) => panic!("unexpected full run: {r}"),
    }
}

#[test]
fn a_deleted_module_selects_its_importers() {
    // pkg/gone.py is gone from disk, so it is in no reverse edge; its
    // importers still name it and must be selected (they now fail to
    // import). An unrelated test stays out.
    let root = tmp("del-module");
    write(&root, "pkg/__init__.py", "");
    write(&root, "pkg/other.py", "");
    write(&root, "tests/test_gone.py", "from pkg.gone import h\n");
    write(&root, "tests/test_pkg.py", "from pkg import gone\n");
    write(&root, "tests/test_plain.py", "import pkg.gone as g\n");
    write(&root, "tests/test_other.py", "from pkg import other\n");
    let proj = ProjectConfig::default();
    let changed = [PathBuf::from("pkg/gone.py")];
    let want = vec![
        PathBuf::from("tests/test_gone.py"),
        PathBuf::from("tests/test_pkg.py"),
        PathBuf::from("tests/test_plain.py"),
    ];
    assert_eq!(
        tests_of(affected_tests(&root, &proj, &changed, false).unwrap()),
        want
    );
    // --changed-strict: the importers prove the deleted file reaches tests.
    assert_eq!(
        tests_of(affected_tests(&root, &proj, &changed, true).unwrap()),
        want
    );
    // The watch cache agrees, cold and after the delete is reported.
    write(&root, "pkg/gone.py", "def h():\n    return 1\n");
    let mut cache = CollectionCache::new();
    let _ = cache.index(&root, &[]);
    std::fs::remove_file(root.join("pkg/gone.py")).unwrap();
    assert_eq!(
        tests_of(affected_tests_cached(&root, &proj, &changed, false, &mut cache).unwrap()),
        want
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_deleted_module_reaches_tests_through_a_surviving_importer() {
    // gone.py <- mid.py <- test_mid.py: mid.py survives the delete and is
    // linked by name, then the BFS continues through the normal edges.
    let root = tmp("del-transitive");
    write(&root, "mid.py", "import gone\n");
    write(&root, "test_mid.py", "import mid\n");
    let sel = affected_tests(
        &root,
        &ProjectConfig::default(),
        &[PathBuf::from("gone.py")],
        true,
    )
    .unwrap();
    assert_eq!(tests_of(sel), vec![PathBuf::from("test_mid.py")]);
    let _ = std::fs::remove_dir_all(&root);
}

fn tests_of(sel: Selection) -> Vec<PathBuf> {
    match sel {
        Selection::Tests(t) => t,
        Selection::FullRun(r) => panic!("unexpected full run: {r}"),
    }
}

#[test]
fn cached_selection_matches_fresh_and_updates_on_edit() {
    // The cache is a pure speedup: cached selection must equal a fresh build,
    // both on the warm hit and after an edit changes a source's imports.
    let root = tmp("cache-eq");
    write(&root, "a.py", "VALUE = 1\n");
    write(&root, "b.py", "VALUE = 2\n");
    write(
        &root,
        "test_a.py",
        "import a\ndef test_a():\n    assert a.VALUE\n",
    );
    write(
        &root,
        "test_b.py",
        "import b\ndef test_b():\n    assert b.VALUE\n",
    );
    let proj = ProjectConfig::default();
    let mut cache = CollectionCache::new();

    // Editing a.py selects only test_a.py; cached == fresh.
    let changed = [PathBuf::from("a.py")];
    let fresh = tests_of(affected_tests(&root, &proj, &changed, false).unwrap());
    let cached =
        tests_of(affected_tests_cached(&root, &proj, &changed, false, &mut cache).unwrap());
    assert_eq!(cached, fresh);
    assert_eq!(cached, vec![PathBuf::from("test_a.py")]);

    // A second reselection reuses the cache (warm) and still agrees.
    let changed = [PathBuf::from("b.py")];
    let fresh = tests_of(affected_tests(&root, &proj, &changed, false).unwrap());
    let cached =
        tests_of(affected_tests_cached(&root, &proj, &changed, false, &mut cache).unwrap());
    assert_eq!(cached, fresh);
    assert_eq!(cached, vec![PathBuf::from("test_b.py")]);

    // Rewrite test_b.py to import a instead of b, then report THAT edit (as
    // the watcher would). The cache must re-parse test_b.py and re-edge it,
    // so a subsequent edit to a.py now reaches BOTH tests.
    write(
        &root,
        "test_b.py",
        "import a\ndef test_b():\n    assert a.VALUE\n",
    );
    bump_mtime(&root, "test_b.py");
    let edit = [PathBuf::from("test_b.py")];
    let _ = affected_tests_cached(&root, &proj, &edit, false, &mut cache).unwrap();

    let changed = [PathBuf::from("a.py")];
    let fresh = tests_of(affected_tests(&root, &proj, &changed, false).unwrap());
    let cached =
        tests_of(affected_tests_cached(&root, &proj, &changed, false, &mut cache).unwrap());
    assert_eq!(
        cached, fresh,
        "cached must still equal a fresh build after the edit"
    );
    assert!(
        cached.contains(&PathBuf::from("test_a.py"))
            && cached.contains(&PathBuf::from("test_b.py")),
        "the re-edged import must reach both tests: {cached:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cache_evicts_deleted_files() {
    // A file removed between builds must not leak stale import edges.
    let root = tmp("cache-evict");
    write(&root, "a.py", "VALUE = 1\n");
    write(
        &root,
        "test_a.py",
        "import a\ndef test_a():\n    assert a.VALUE\n",
    );
    let proj = ProjectConfig::default();
    let mut cache = CollectionCache::new();
    let _ = affected_tests_cached(&root, &proj, &[PathBuf::from("a.py")], false, &mut cache);
    std::fs::remove_file(root.join("test_a.py")).unwrap();
    // The watcher reports the deletion: a change set naming a path that no
    // longer exists is structural, forcing a full rebuild that evicts it.
    let cached = tests_of(
        affected_tests_cached(
            &root,
            &proj,
            &[PathBuf::from("test_a.py")],
            false,
            &mut cache,
        )
        .unwrap(),
    );
    assert!(
        cached.is_empty(),
        "deleted importer must not select: {cached:?}"
    );
    assert!(
        !cache.files.keys().any(|p| p.ends_with("test_a.py")),
        "cache must evict the deleted file"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// Push `rel`'s mtime forward so the cache sees an edit without sleeping
/// past a coarse-resolution filesystem's mtime granularity.
fn bump_mtime(dir: &Path, rel: &str) {
    let f = std::fs::File::options()
        .write(true)
        .open(dir.join(rel))
        .unwrap();
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(10);
    f.set_modified(later).unwrap();
}

#[test]
fn cached_config_change_is_a_full_run() {
    // Rule 1 runs before the cache is consulted: a non-Python change defeats
    // the graph and must not warm (or touch) the cache.
    let root = tmp("cache-rule1");
    let mut cache = CollectionCache::new();
    let sel = affected_tests_cached(
        &root,
        &ProjectConfig::default(),
        &[PathBuf::from("pyproject.toml")],
        false,
        &mut cache,
    )
    .unwrap();
    assert!(matches!(sel, Selection::FullRun(_)));
    assert_eq!(
        cache.pending,
        vec![root.join("pyproject.toml")],
        "the batch is queued for the next reselection"
    );
    assert!(
        cache.files.is_empty(),
        "rule 1 must short-circuit the cache"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cached_resolves_package_init_modules() {
    // `pkg/__init__.py` is the module `pkg`, so `import pkg` must reach it on
    // both the cold build and an edit-only repatch.
    let root = tmp("cache-init");
    write(&root, "pkg/__init__.py", "VALUE = 1\n");
    write(
        &root,
        "test_pkg.py",
        "import pkg\ndef test_pkg():\n    assert pkg.VALUE\n",
    );
    let proj = ProjectConfig::default();
    let mut cache = CollectionCache::new();
    let changed = [PathBuf::from("pkg/__init__.py")];
    let cold = tests_of(affected_tests_cached(&root, &proj, &changed, false, &mut cache).unwrap());
    assert_eq!(cold, vec![PathBuf::from("test_pkg.py")]);
    assert_eq!(
        cold,
        tests_of(affected_tests(&root, &proj, &changed, false).unwrap())
    );
    let init = root.join("pkg/__init__.py");
    assert_eq!(cache.dotted.get(&init).map(String::as_str), Some("pkg"));

    write(&root, "pkg/__init__.py", "VALUE = 2\n");
    bump_mtime(&root, "pkg/__init__.py");
    let warm = tests_of(affected_tests_cached(&root, &proj, &changed, false, &mut cache).unwrap());
    assert_eq!(warm, cold, "edit-only repatch must keep the package edge");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cached_create_links_unchanged_importer_and_reparses_edits() {
    // test_new.py imports `helper` before helper.py exists (no edge). Creating
    // helper.py is structural: the full rebuild must link the UNCHANGED
    // importer to it (reusing its cached parse), and re-read any file edited
    // in the same batch while reusing the untouched ones.
    let root = tmp("cache-create");
    write(&root, "a.py", "VALUE = 1\n");
    write(
        &root,
        "test_a.py",
        "import a\ndef test_a():\n    assert a.VALUE\n",
    );
    write(
        &root,
        "test_new.py",
        "import helper\ndef test_new():\n    assert helper.VALUE\n",
    );
    let proj = ProjectConfig::default();
    let mut cache = CollectionCache::new();
    let _ =
        affected_tests_cached(&root, &proj, &[PathBuf::from("a.py")], false, &mut cache).unwrap();
    let test_new = root.join("test_new.py");
    let before = cache.files.get(&test_new).unwrap().stamp;

    // One batch: create helper.py, and edit test_a.py to import it too.
    write(&root, "helper.py", "VALUE = 1\n");
    write(
        &root,
        "test_a.py",
        "import a, helper\ndef test_a():\n    assert a.VALUE\n",
    );
    bump_mtime(&root, "test_a.py");
    let batch = [PathBuf::from("helper.py"), PathBuf::from("test_a.py")];
    let _ = affected_tests_cached(&root, &proj, &batch, false, &mut cache).unwrap();
    assert_eq!(
        cache.files.get(&test_new).unwrap().stamp,
        before,
        "unchanged importer must keep its cached entry"
    );

    let changed = [PathBuf::from("helper.py")];
    let cached =
        tests_of(affected_tests_cached(&root, &proj, &changed, false, &mut cache).unwrap());
    assert_eq!(
        cached,
        tests_of(affected_tests(&root, &proj, &changed, false).unwrap())
    );
    assert_eq!(
        cached,
        vec![PathBuf::from("test_a.py"), PathBuf::from("test_new.py")],
        "new target must reach the edited AND the unchanged importer"
    );
    let _ = std::fs::remove_dir_all(&root);
}

fn test_a_and_b(tag: &str) -> PathBuf {
    let root = tmp(tag);
    write(&root, "a.py", "VALUE = 1\n");
    write(&root, "b.py", "VALUE = 2\n");
    write(&root, "test_a.py", "import a\n");
    write(&root, "test_b.py", "import b\n");
    root
}

fn assert_a_reaches_both(root: &Path, cache: &mut CollectionCache) {
    let proj = ProjectConfig::default();
    let changed = [PathBuf::from("a.py")];
    let cached = tests_of(affected_tests_cached(root, &proj, &changed, false, cache).unwrap());
    assert_eq!(
        cached,
        tests_of(affected_tests(root, &proj, &changed, false).unwrap())
    );
    assert_eq!(
        cached,
        vec![PathBuf::from("test_a.py"), PathBuf::from("test_b.py")]
    );
}

#[test]
fn cache_picks_up_an_edit_nobody_reported() {
    // test_b.py is edited but never named in a change set (a test-only
    // rerun, or an event drained mid-run). The re-stat sweep must re-read it.
    let root = test_a_and_b("cache-unreported");
    let mut cache = CollectionCache::new();
    let _ = cache.index(&root, &[]);
    write(&root, "test_b.py", "import a, b\n");
    bump_mtime(&root, "test_b.py");
    assert_a_reaches_both(&root, &mut cache);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cache_detects_a_rewrite_that_keeps_the_mtime() {
    // Same mtime (coarse timestamp tick, `cp -p`), different content: the
    // size half of the stamp must still invalidate the cached parse.
    let root = test_a_and_b("cache-same-mtime");
    let mut cache = CollectionCache::new();
    let _ = cache.index(&root, &[]);
    let test_b = root.join("test_b.py");
    let mtime = std::fs::metadata(&test_b).unwrap().modified().unwrap();
    write(&root, "test_b.py", "import a, b\n");
    std::fs::File::options()
        .write(true)
        .open(&test_b)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    assert_a_reaches_both(&root, &mut cache);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cache_evicts_a_delete_nobody_reported() {
    // The sweep finding a cached file gone is a file-set change on its own.
    let root = test_a_and_b("cache-unreported-delete");
    let mut cache = CollectionCache::new();
    let _ = cache.index(&root, &[]);
    std::fs::remove_file(root.join("test_b.py")).unwrap();
    let _ = cache.index(&root, &[]);
    assert!(
        !cache.files.keys().any(|p| p.ends_with("test_b.py")),
        "vanished file must be evicted"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cache_rebuilds_when_only_a_directory_is_reported() {
    // `mv /tmp/newpkg ./newpkg` reports the directory, not its files. The
    // tests inside must still be linked before the next source edit.
    let root = test_a_and_b("cache-dir-move");
    let mut cache = CollectionCache::new();
    let _ = cache.index(&root, &[]);
    write(&root, "newpkg/test_n.py", "import a\n");
    cache.note_changed(&root, &[PathBuf::from("newpkg")]);
    let got = tests_of(
        affected_tests_cached(
            &root,
            &ProjectConfig::default(),
            &[PathBuf::from("a.py")],
            false,
            &mut cache,
        )
        .unwrap(),
    );
    assert_eq!(
        got,
        vec![
            PathBuf::from("newpkg/test_n.py"),
            PathBuf::from("test_a.py")
        ]
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cache_rereads_a_reported_file_even_when_its_stamp_matches() {
    // Same size AND same mtime (`import b` -> `import a` within one tick, or
    // `cp -p`): the stamp can't see it, but the watcher named the file.
    let root = test_a_and_b("cache-forced");
    let mut cache = CollectionCache::new();
    let _ = cache.index(&root, &[]);
    let test_b = root.join("test_b.py");
    let mtime = std::fs::metadata(&test_b).unwrap().modified().unwrap();
    write(&root, "test_b.py", "import a\n");
    std::fs::File::options()
        .write(true)
        .open(&test_b)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    let _ = cache.index(&root, &[PathBuf::from("test_b.py")]);
    let got = tests_of(
        affected_tests_cached(
            &root,
            &ProjectConfig::default(),
            &[PathBuf::from("a.py")],
            false,
            &mut cache,
        )
        .unwrap(),
    );
    assert_eq!(
        got,
        vec![PathBuf::from("test_a.py"), PathBuf::from("test_b.py")]
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn rebuild_rereads_a_forced_file_even_when_its_stamp_matches() {
    // Same as above, but the batch also holds a create, so the rebuild path
    // (not the repatch path) must honor the forced re-read.
    let root = test_a_and_b("cache-forced-rebuild");
    let mut cache = CollectionCache::new();
    let _ = cache.index(&root, &[]);
    let test_b = root.join("test_b.py");
    let mtime = std::fs::metadata(&test_b).unwrap().modified().unwrap();
    write(&root, "test_b.py", "import a\n");
    std::fs::File::options()
        .write(true)
        .open(&test_b)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    write(&root, "c.py", "");
    let _ = cache.index(&root, &[PathBuf::from("test_b.py"), PathBuf::from("c.py")]);
    assert_eq!(cache.files[&test_b].modules, vec!["a".to_string()]);
    let _ = std::fs::remove_dir_all(&root);
}

/// Whether reporting `paths` makes the next reselection do a full rebuild.
/// Detected by planting a sentinel out-edge on the unchanged `a.py`: only a
/// rebuild re-resolves it.
fn rebuilds_for(root: &Path, cache: &mut CollectionCache, paths: &[&str]) -> bool {
    let a = root.join("a.py");
    let sentinel = vec![PathBuf::from("/sentinel")];
    cache.files.get_mut(&a).unwrap().out = sentinel.clone();
    let paths: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
    cache.note_changed(root, &paths);
    let _ = cache.index(root, &[]);
    cache.files[&a].out != sentinel
}

#[test]
fn cache_keeps_the_fast_path_for_paths_the_walk_never_indexes() {
    let root = test_a_and_b("cache-unwalkable");
    let mut cache = CollectionCache::new();
    let _ = cache.index(&root, &[]);
    // Hidden paths: a tox env, a CI script, a dangling Emacs lock link.
    write(&root, ".tox/py3/lib/site.py", "");
    write(&root, ".github/scripts/gate.py", "");
    #[cfg(unix)]
    std::os::unix::fs::symlink("user@host.1234", root.join(".#a.py")).unwrap();
    // A virtualenv not named .venv, reported as a dir and as a file.
    write(&root, "venv/pyvenv.cfg", "home = /usr/bin\n");
    write(&root, "venv/lib/mod.py", "");
    // A tool-output dir with no Python in it, and an existing package
    // whose files are all already cached.
    write(&root, "htmlcov/index.html", "");
    write(&root, "pkg/__init__.py", "");
    let _ = cache.index(&root, &[PathBuf::from("pkg/__init__.py")]);
    for paths in [
        &[".tox/py3/lib/site.py", ".tox"][..],
        &[".github/scripts/gate.py"],
        &[".#a.py"],
        &["venv", "venv/lib/mod.py"],
        &["htmlcov"],
        &["pkg"],
    ] {
        assert!(!rebuilds_for(&root, &mut cache, paths), "{paths:?}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cache_still_rebuilds_for_walkable_unknowns() {
    // Controls for the filter above: these must keep forcing the full walk.
    let root = test_a_and_b("cache-walkable");
    let mut cache = CollectionCache::new();
    let _ = cache.index(&root, &[]);
    write(&root, "sub/test_new.py", "");
    assert!(rebuilds_for(&root, &mut cache, &["sub/test_new.py"]));
    write(&root, "newpkg/mod.py", "");
    assert!(rebuilds_for(&root, &mut cache, &["newpkg"]));
    // A .py never indexed and now gone (created then deleted mid-run).
    assert!(rebuilds_for(&root, &mut cache, &["ghost.py"]));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cache_rebuilds_for_a_create_queued_by_note_changed() {
    // A new file can't be found by re-statting known ones; a path queued
    // via note_changed that the graph doesn't know forces the full walk.
    let root = test_a_and_b("cache-note-create");
    let mut cache = CollectionCache::new();
    let _ = cache.index(&root, &[]);
    write(&root, "test_c.py", "import a\n");
    cache.note_changed(&root, &[PathBuf::from("test_c.py")]);
    let proj = ProjectConfig::default();
    let got = tests_of(
        affected_tests_cached(&root, &proj, &[PathBuf::from("a.py")], false, &mut cache).unwrap(),
    );
    assert_eq!(
        got,
        vec![PathBuf::from("test_a.py"), PathBuf::from("test_c.py")]
    );
    assert!(cache.pending.is_empty(), "the queue is consumed");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cache_ignores_non_python_paths_in_the_queue() {
    // A queued config/txt path is not a file-set change for the graph.
    let root = test_a_and_b("cache-note-nonpy");
    let mut cache = CollectionCache::new();
    let _ = cache.index(&root, &[]);
    let a = root.join("a.py");
    // Only a rebuild re-resolves an unchanged file's out-edges.
    let sentinel = vec![PathBuf::from("/sentinel")];
    cache.files.get_mut(&a).unwrap().out = sentinel.clone();
    cache.note_changed(&root, &[PathBuf::from("notes.txt")]);
    let _ = cache.index(&root, &[]);
    assert_eq!(cache.files[&a].out, sentinel, "no rebuild ran");
    // Control: a queued unknown .py does rebuild, replacing the sentinel.
    cache.note_changed(&root, &[PathBuf::from("new.py")]);
    let _ = cache.index(&root, &[]);
    assert!(cache.files[&a].out.is_empty(), "rebuild re-resolved");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn repatch_adds_a_file_the_cache_has_not_seen() {
    // repatch_file on an unknown file has no old edges to drop and no cached
    // dotted name: it must derive one and add the file's out-edges.
    let root = tmp("cache-repatch-new");
    write(&root, "a.py", "VALUE = 1\n");
    let mut cache = CollectionCache::new();
    let _ = cache.index(&root, &[]);
    write(&root, "sub/test_late.py", "import a\n");
    let late = root.join("sub/test_late.py");
    let resolver = cache.resolver();
    cache.repatch_file(&root, &late, &resolver);
    assert_eq!(
        cache.dotted.get(&late).map(String::as_str),
        Some("sub.test_late")
    );
    assert!(cache
        .reverse
        .get(&root.join("a.py"))
        .is_some_and(|imps| imps.contains(&late)));
    let _ = std::fs::remove_dir_all(&root);
}

/// Before/after micro-benchmark for incremental collection under `--watch`.
/// Ignored by default (it writes a large tree and is timing-based); run with:
///   cargo test -p rstest-cli --lib -- --ignored --nocapture watch_collection_bench
// Excluded from instrumented builds (`cargo llvm-cov` sets `cfg(coverage)`):
// it is `#[ignore]`d, so it never runs there and would only count as uncovered.
#[cfg(not(coverage))]
#[test]
#[ignore]
#[allow(non_snake_case)] // FILES/TESTS/CYCLES read as consts throughout the body
fn watch_collection_bench() {
    use std::time::Instant;
    // Source modules == test files; override with RSTEST_BENCH_FILES to sweep
    // sizes, RSTEST_BENCH_CYCLES for the cycle count, RSTEST_BENCH_EDITS for
    // how many source files each cycle rewrites (a formatter / checkout).
    let edits: usize = std::env::var("RSTEST_BENCH_EDITS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    let files: usize = std::env::var("RSTEST_BENCH_FILES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(800);
    let cycles: usize = std::env::var("RSTEST_BENCH_CYCLES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20);
    let (FILES, TESTS, CYCLES) = (files, files, cycles);

    let root = tmp("bench");
    // Realistic file bodies: a block of imports + filler lines, so the
    // read+parse cost the cache removes is representative (not a 1-line stub).
    let filler: String = (0..60)
        .map(|k| format!("# line {k} of filler content here\n"))
        .collect();
    for i in 0..FILES {
        let deps: String = (0..5)
            .map(|d| format!("from pkg import mod_{}\n", (i + d + 1) % FILES))
            .collect();
        write(
            &root,
            &format!("pkg/mod_{i}.py"),
            &format!("{deps}VALUE = {i}\n{filler}"),
        );
    }
    write(&root, "pkg/__init__.py", "");
    for i in 0..TESTS {
        write(
                &root,
                &format!("tests/test_{i}.py"),
                &format!(
                    "from pkg import mod_{m}\n{filler}def test_{i}():\n    assert mod_{m}.VALUE == {m}\n",
                    m = i % FILES
                ),
            );
    }
    let proj = ProjectConfig::default();
    let edits = edits.clamp(1, FILES);
    let changed: Vec<PathBuf> = (0..edits)
        .map(|i| PathBuf::from(format!("pkg/mod_{i}.py")))
        .collect();
    // Simulate real edits each cycle: rewrite the changed files (same
    // imports, different body) so their stamps move and the cache must
    // re-read them.
    let edit = |cycle: usize| {
        for i in 0..edits {
            let deps: String = (0..5)
                .map(|d| format!("from pkg import mod_{}\n", (i + d + 1) % FILES))
                .collect();
            write(
                &root,
                &format!("pkg/mod_{i}.py"),
                &format!("{deps}VALUE = {i}  # edit {cycle}\n{filler}"),
            );
        }
    };

    // BEFORE: a fresh full index build every cycle (today's --watch).
    let t0 = Instant::now();
    for c in 0..CYCLES {
        edit(c);
        let _ = affected_tests(&root, &proj, &changed, false).unwrap();
    }
    let before = t0.elapsed();

    // AFTER: one warm CollectionCache reused across cycles (this feature).
    // First call warms it (full build); the rest are edit-only fast paths.
    let mut cache = CollectionCache::new();
    let t1 = Instant::now();
    for c in 0..CYCLES {
        edit(c);
        let _ = affected_tests_cached(&root, &proj, &changed, false, &mut cache).unwrap();
    }
    let after = t1.elapsed();

    let files = FILES + TESTS + 1;
    eprintln!("\n=== incremental collection under --watch ===");
    eprintln!(
        "project: {files} .py files, {CYCLES} reselect cycles ({edits} file(s) changed each)"
    );
    eprintln!(
        "BEFORE (fresh index each change): {:>8.1?}  ({:.1?}/cycle)",
        before,
        before / CYCLES as u32
    );
    eprintln!(
        "AFTER  (warm collection cache):   {:>8.1?}  ({:.1?}/cycle)",
        after,
        after / CYCLES as u32
    );
    let speedup = before.as_secs_f64() / after.as_secs_f64().max(1e-9);
    eprintln!("speedup: {speedup:.1}x\n");
    let _ = std::fs::remove_dir_all(&root);
}
