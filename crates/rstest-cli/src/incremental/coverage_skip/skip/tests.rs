use super::*;
use crate::incremental::coverage_skip::tests::{base, index, key};
use crate::incremental::coverage_skip::ModuleHash;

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
