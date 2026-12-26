use super::*;
use crate::incremental::coverage_skip::tests::{index, key};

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
