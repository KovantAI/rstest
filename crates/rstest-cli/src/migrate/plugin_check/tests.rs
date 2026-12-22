use super::{names_plugin, note, plugin_name, row, verdict, Verdict};

#[test]
fn verdict_follows_the_table() {
    assert_eq!(verdict(true, None, false), Verdict::Works);
    assert_eq!(verdict(true, None, true), Verdict::Caveat);
    assert_eq!(verdict(false, Some(true), false), Verdict::SerialOnly);
    assert_eq!(verdict(false, Some(true), true), Verdict::SerialOnly);
    assert_eq!(verdict(false, Some(false), false), Verdict::DiffersSerially);
}

#[test]
fn verdict_serializes_as_documented() {
    let s = |v| serde_json::to_string(&v).unwrap();
    assert_eq!(s(Verdict::Works), "\"works\"");
    assert_eq!(s(Verdict::Caveat), "\"caveat\"");
    assert_eq!(s(Verdict::SerialOnly), "\"n0\"");
    assert_eq!(s(Verdict::DiffersSerially), "\"differs-serially\"");
}

#[test]
fn row_escapes_pipes_and_dashes_unknown_cells() {
    let r = row("pytest-foo", Verdict::Works, "a | b");
    assert_eq!(r, "| – | pytest-foo | – | ✅ Works | V | a \\| b |");
    assert_eq!(r.matches(" | ").count(), 5, "six cells: {r}");
}

#[test]
fn note_names_the_pool_size_and_versions() {
    let n = note(Verdict::Works, 212, "4", 0, "Python 3.12.1, pytest 8.3.0");
    assert!(
        n.starts_with("Own suite: 212 tests identical to pytest at -n 4 (rstest "),
        "{n}"
    );
    assert!(n.ends_with(", Python 3.12.1, pytest 8.3.0)."), "{n}");
    let n = note(Verdict::SerialOnly, 10, "2", 3, "pytest");
    assert!(
        n.contains("3 of 10 tests differ from pytest at -n 2, identical at -n 0"),
        "{n}"
    );
}

#[test]
fn name_comes_from_pyproject_then_dir() {
    let py = "[project]\nname = \"pytest-foo\"\nversion = \"1\"\n";
    assert_eq!(plugin_name(Some(py), "checkout"), "pytest-foo");
    assert_eq!(plugin_name(Some("[tool.x]\n"), "checkout"), "checkout");
    assert_eq!(plugin_name(Some("not toml ["), "checkout"), "checkout");
    assert_eq!(plugin_name(None, "checkout"), "checkout");
}

#[test]
fn dead_master_match_is_the_plugin_label_normalized() {
    let line = "rstest: warning: pytest_foo 1.0 reads workerinput[\"k\"], which only an \
                xdist controller sets; ...";
    assert!(names_plugin(line, "pytest-foo"));
    assert!(names_plugin(line, "Pytest.Foo"));
    // Another plugin, a prefix of it, or a conftest is not this plugin.
    assert!(!names_plugin(line, "pytest-fo"));
    assert!(!names_plugin(line, "pytest-bar"));
    let conftest = "rstest: warning: conftest.py:3 runs only when there is no workerinput \
                    (the xdist controller); ...";
    assert!(!names_plugin(conftest, "pytest-foo"));
}
