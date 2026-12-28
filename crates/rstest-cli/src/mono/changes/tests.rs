use super::*;

fn proj(root: &Path, rel: &str, name: &str, deps: &[&str]) -> PathBuf {
    let d = root.join(rel);
    std::fs::create_dir_all(&d).unwrap();
    let deps_toml: Vec<String> = deps.iter().map(|d| format!("\"{d}\"")).collect();
    std::fs::write(
        d.join("pyproject.toml"),
        format!(
            "[project]\nname = \"{name}\"\ndependencies = [{}]\n\n[tool.pytest.ini_options]\n",
            deps_toml.join(", ")
        ),
    )
    .unwrap();
    d
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rstest-chg-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn req_names_normalize() {
    assert_eq!(
        req_name("langgraph-checkpoint>=2.0,<3"),
        "langgraph-checkpoint"
    );
    assert_eq!(req_name("Foo_Bar.baz[extra]==1.0"), "foo-bar-baz");
    assert_eq!(req_name("simple"), "simple");
}

#[test]
fn classify_direct_dependent_unaffected() {
    let root = tmp("cls");
    let a = proj(&root, "libs/a", "pkg-a", &[]);
    let b = proj(&root, "libs/b", "pkg-b", &["pkg-a>=1"]);
    let c = proj(&root, "libs/c", "pkg-c", &["requests"]);
    // transitive: d -> b -> a
    let d = proj(&root, "libs/d", "pkg-d", &["pkg-b"]);
    let projects = vec![a, b, c, d];
    let changed = vec![PathBuf::from("libs/a/src/x.py")];
    let impacts = classify_changes(&root, &projects, &changed, false, &mut Sink::captured().0);
    assert_eq!(
        impacts,
        vec![
            ChangeImpact::Direct,
            ChangeImpact::Dependent,
            ChangeImpact::Unaffected,
            ChangeImpact::Dependent,
        ]
    );
}

#[test]
fn direct_project_with_changed_dependency_runs_full() {
    let root = tmp("dirdep");
    let a = proj(&root, "libs/a", "pkg-a", &[]);
    let b = proj(&root, "libs/b", "pkg-b", &["pkg-a"]);
    let c = proj(&root, "libs/c", "pkg-c", &["pkg-b"]);
    let changed = vec![
        PathBuf::from("libs/a/x.py"),
        PathBuf::from("libs/b/y.py"),
        PathBuf::from("libs/c/z.py"),
    ];
    let impacts = classify_changes(&root, &[a, b, c], &changed, false, &mut Sink::captured().0);
    // a has no affected deps and narrows; b and c test a changed
    // dependency's code and must not narrow to their own subtree
    assert_eq!(
        impacts,
        vec![
            ChangeImpact::Direct,
            ChangeImpact::Dependent,
            ChangeImpact::Dependent,
        ]
    );
}

#[test]
fn orphan_changes_run_everything() {
    let root = tmp("orphan");
    let a = proj(&root, "libs/a", "pkg-a", &[]);
    let b = proj(&root, "libs/b", "pkg-b", &[]);
    let impacts = classify_changes(
        &root,
        &[a, b],
        &[PathBuf::from("shared/util.py")],
        false,
        &mut Sink::captured().0,
    );
    // full runs, no narrowing: the change is invisible to
    // project-local import graphs
    assert!(impacts.iter().all(|i| *i == ChangeImpact::Dependent));
}

#[test]
fn no_changes_no_projects_run() {
    let root = tmp("none");
    let a = proj(&root, "libs/a", "pkg-a", &[]);
    let impacts = classify_changes(&root, &[a], &[], false, &mut Sink::captured().0);
    assert_eq!(impacts, vec![ChangeImpact::Unaffected]);
}

fn proj_with_code(root: &Path, rel: &str, name: &str, modname: &str, code: &str) -> PathBuf {
    let d = root.join(rel);
    std::fs::create_dir_all(d.join(modname)).unwrap();
    std::fs::write(
        d.join("pyproject.toml"),
        format!("[project]\nname = \"{name}\"\ndependencies = []\n\n[tool.pytest.ini_options]\n"),
    )
    .unwrap();
    std::fs::write(d.join(modname).join("__init__.py"), "").unwrap();
    std::fs::write(d.join("test_x.py"), code).unwrap();
    d
}

#[test]
fn top_level_module_detection() {
    let root = tmp("tlm");
    let p = proj_with_code(&root, "libs/a", "pkg-a", "pkg_a", "");
    let mods = top_level_modules(&p);
    assert!(mods.contains("pkg_a"), "{mods:?}");
    assert!(!mods.contains("tests"));
}

#[test]
fn undeclared_import_becomes_edge_under_strict() {
    let root = tmp("edge");
    let a = proj_with_code(&root, "libs/a", "pkg-a", "pkg_a", "");
    // b imports pkg_a WITHOUT declaring it
    let b = proj_with_code(&root, "libs/b", "pkg-b", "pkg_b", "import pkg_a\n");
    let projects = vec![a, b];
    let changed = vec![PathBuf::from("libs/a/pkg_a/__init__.py")];
    let lax = classify_changes(&root, &projects, &changed, false, &mut Sink::captured().0);
    assert_eq!(
        lax[1],
        ChangeImpact::Unaffected,
        "lax misses undeclared import"
    );
    let strict = classify_changes(&root, &projects, &changed, true, &mut Sink::captured().0);
    assert_eq!(strict[1], ChangeImpact::Dependent, "strict catches it");
}
