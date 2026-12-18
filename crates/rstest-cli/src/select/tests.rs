use super::targets_as_args;
use std::path::PathBuf;

#[test]
fn near_changes_tiers_edited_tests_and_affected_tests() {
    use super::{near_changes, NEAR_AFFECTED, NEAR_DIRTY_TEST, NEAR_TEST};
    use std::collections::HashMap;
    let held = crate::test_env::lock();
    let root = std::env::temp_dir().join(format!("rstest-near-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("tests")).unwrap();
    let root = root.canonicalize().unwrap();
    // Cold coverage index: graph selection.
    let _cache = crate::test_env::set_var(&held, "RSTEST_CACHE", root.join(".cache"));
    let git = |args: &[&str]| {
        let ok = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(&root)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    };
    let write = |rel: &str, body: &str| std::fs::write(root.join(rel), body).unwrap();
    write("pytest.ini", "[pytest]\n");
    write(".gitignore", ".cache/\n");
    write("core.py", "X = 1\n");
    write("tests/test_core.py", "import core\ndef test_c(): pass\n");
    write("tests/test_edit.py", "def test_e(): pass\n");
    write("tests/test_other.py", "def test_o(): pass\n");
    write("README.md", "hi\n");
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    let project = crate::config::discover(&root, &mut std::io::sink());
    let near = |base| near_changes(&root, &project, base);

    // Working tree vs HEAD. A README edit must not void the ranking the
    // way it forces --changed into a full run.
    write("core.py", "X = 2\n");
    write("tests/test_edit.py", "def test_e(): assert 1\n");
    write("README.md", "bye\n");
    assert_eq!(
        near(None),
        HashMap::from([
            ("tests/test_core.py".to_string(), NEAR_AFFECTED),
            ("tests/test_edit.py".to_string(), NEAR_DIRTY_TEST),
        ])
    );

    // Against an older base: committed test edits rank below the one
    // being edited now.
    git(&["commit", "-qam", "edits"]);
    write("tests/test_other.py", "def test_o(): assert 1\n");
    assert_eq!(
        near(Some("HEAD~1")),
        HashMap::from([
            ("tests/test_core.py".to_string(), NEAR_AFFECTED),
            ("tests/test_edit.py".to_string(), NEAR_TEST),
            ("tests/test_other.py".to_string(), NEAR_DIRTY_TEST),
        ])
    );

    // A base that no longer resolves is no signal, not an error.
    assert!(near(Some("0000000000000000000000000000000000000000")).is_empty());
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn targets_are_re_anchored_at_the_cwd() {
    let root = std::env::temp_dir().join(format!("rstest-select-args-{}", std::process::id()));
    std::fs::create_dir_all(root.join("q")).unwrap();
    let root = root.canonicalize().unwrap();
    let targets = vec![
        PathBuf::from("tests/test_q.py"),
        PathBuf::from("tests/test_q.py::test_a[x::y]"),
    ];
    // From the rootdir: unchanged.
    assert_eq!(
        targets_as_args(&root, &root, &targets),
        vec!["tests/test_q.py", "tests/test_q.py::test_a[x::y]"]
    );
    // From a subdirectory: relative to it, the nodeid suffix kept whole.
    // Join per component so the expected separators are native on Windows.
    let up = |s: &str| {
        s.split('/')
            .fold(PathBuf::from(".."), |p, c| p.join(c))
            .to_string_lossy()
            .into_owned()
    };
    assert_eq!(
        targets_as_args(&root, &root.join("q"), &targets),
        vec![
            up("tests/test_q.py"),
            format!("{}::test_a[x::y]", up("tests/test_q.py"))
        ]
    );
    let _ = std::fs::remove_dir_all(&root);
}
