use super::{collect_test_files, expand_glob, fnmatch_ex, glob_match, has_python_files};
use crate::config::ProjectConfig;

fn project(name: &str) -> ProjectConfig {
    let root = std::env::temp_dir().join(format!("rstest-collect-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    ProjectConfig {
        rootdir: root,
        ..ProjectConfig::default()
    }
}

#[test]
fn has_python_files_sees_any_py_but_not_virtualenvs() {
    let cfg = project("haspy");
    assert!(!has_python_files(&[], &cfg).unwrap(), "empty folder");
    std::fs::write(cfg.rootdir.join("README.md"), "").unwrap();
    let venv = cfg.rootdir.join(".venv/lib");
    std::fs::create_dir_all(&venv).unwrap();
    std::fs::write(cfg.rootdir.join(".venv/pyvenv.cfg"), "").unwrap();
    std::fs::write(venv.join("site.py"), "").unwrap();
    assert!(
        !has_python_files(&[], &cfg).unwrap(),
        "only a venv and non-py files"
    );
    // Not test-named: a --doctest-modules suite still counts.
    std::fs::write(cfg.rootdir.join("mod.py"), "").unwrap();
    assert!(has_python_files(&[], &cfg).unwrap());
    let _ = std::fs::remove_dir_all(&cfg.rootdir);
}

fn touch(cfg: &ProjectConfig, rel: &str) {
    let p = cfg.rootdir.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, "").unwrap();
}

fn walked(cfg: &ProjectConfig) -> Vec<String> {
    collect_test_files(&[], cfg)
        .unwrap()
        .iter()
        .map(|p| {
            p.strip_prefix(&cfg.rootdir)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect()
}

#[test]
fn explicit_file_args_are_collected_whatever_their_name() {
    let cfg = project("explicit");
    touch(&cfg, "tests/check_x.py");
    touch(&cfg, "tests/test_1.py");
    touch(&cfg, "tests/helper.py");
    let named = cfg.rootdir.join("tests/check_x.py");
    let files = collect_test_files(&[named.clone(), cfg.rootdir.join("tests")], &cfg).unwrap();
    // Named check_x.py is collected (pytest's `isinitpath`); helper.py,
    // only reached by walking the directory, still needs python_files.
    assert_eq!(files, [named, cfg.rootdir.join("tests/test_1.py")]);
    let _ = std::fs::remove_dir_all(&cfg.rootdir);
}

#[test]
fn walk_follows_pytest_recursion_not_ripgrep_filters() {
    let mut cfg = project("norecurse");
    touch(&cfg, "tests/test_a.py");
    touch(&cfg, "tests/.hidden/test_h.py");
    touch(&cfg, "legacy/test_old.py");
    touch(&cfg, "node_modules/test_n.py");
    touch(&cfg, "b/test_b.py");
    std::fs::write(cfg.rootdir.join(".ignore"), "b/\n").unwrap();
    std::fs::write(cfg.rootdir.join(".gitignore"), "b/\n").unwrap();
    // pytest's default norecursedirs prunes `.*` and `node_modules`; a
    // `.ignore` / `.gitignore` means nothing to pytest.
    assert_eq!(
        walked(&cfg),
        ["b/test_b.py", "legacy/test_old.py", "tests/test_a.py"]
    );
    // Overriding norecursedirs replaces the defaults (hidden dirs recurse).
    cfg.extra
        .push(("norecursedirs".into(), vec!["legacy".into()]));
    assert_eq!(
        walked(&cfg),
        [
            "b/test_b.py",
            "node_modules/test_n.py",
            "tests/.hidden/test_h.py",
            "tests/test_a.py"
        ]
    );
    let _ = std::fs::remove_dir_all(&cfg.rootdir);
}

#[test]
fn testpaths_are_globbed_like_pytest() {
    let mut cfg = project("globpaths");
    touch(&cfg, "pkgs/one/tests/test_1.py");
    touch(&cfg, "pkgs/two/tests/test_2.py");
    touch(&cfg, "pkgs/.dot/tests/test_d.py");
    touch(&cfg, "other/test_x.py");
    cfg.testpaths = vec!["pkgs/*/tests".into(), "missing".into()];
    assert_eq!(
        walked(&cfg),
        ["pkgs/one/tests/test_1.py", "pkgs/two/tests/test_2.py"]
    );
    let one = cfg.rootdir.join("pkgs/one/tests");
    assert_eq!(expand_glob(&cfg.rootdir, "pkgs/**/tests")[0], one);
    // Nothing matches: pytest falls back to the rootdir.
    cfg.testpaths = vec!["nope/*".into()];
    assert_eq!(walked(&cfg).len(), 3);
    let _ = std::fs::remove_dir_all(&cfg.rootdir);
}

#[test]
fn fnmatch_ex_matches_basename_or_anchored_path() {
    // `/r` is not absolute on Windows (no drive), which would skip the
    // `*/` anchoring under test; real collected paths always carry one.
    let root = std::path::PathBuf::from(if cfg!(windows) { r"C:\r" } else { "/r" });
    assert!(fnmatch_ex(".*", &root.join("tests/.hidden")));
    assert!(!fnmatch_ex(".*", &root.join(".x/tests")));
    assert!(fnmatch_ex("*.egg", &root.join("foo.egg")));
    assert!(fnmatch_ex("tests/data", &root.join("tests/data")));
    assert!(!fnmatch_ex("tests/data", &root.join("tests/datum")));
}

#[test]
fn globs() {
    assert!(glob_match("test_*.py", "test_foo.py"));
    assert!(glob_match("*_test.py", "foo_test.py"));
    assert!(glob_match("tests.py", "tests.py"));
    assert!(!glob_match("test_*.py", "foo_test.py"));
    assert!(!glob_match("tests.py", "tests_extra.py"));
}
