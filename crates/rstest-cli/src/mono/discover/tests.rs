use super::*;

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rstest-mono-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn mkproj(root: &Path, rel: &str, cfg: &str) {
    let d = root.join(rel);
    std::fs::create_dir_all(&d).unwrap();
    let (file, content) = match cfg {
        "ini" => ("pytest.ini", "[pytest]\n".to_string()),
        "pyproject" => (
            "pyproject.toml",
            "[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n".to_string(),
        ),
        _ => unreachable!(),
    };
    std::fs::write(d.join(file), content).unwrap();
}

#[test]
fn discovers_configured_dirs_only() {
    let root = tmp("disc");
    mkproj(&root, "libs/a", "ini");
    mkproj(&root, "libs/b", "pyproject");
    // pyproject WITHOUT pytest section: not a project
    std::fs::create_dir_all(root.join("libs/c")).unwrap();
    std::fs::write(
        root.join("libs/c/pyproject.toml"),
        "[project]\nname=\"c\"\n",
    )
    .unwrap();
    // venv-shaped dir with a config inside: pruned
    std::fs::create_dir_all(root.join(".venv/x")).unwrap();
    std::fs::write(root.join(".venv/x/pytest.ini"), "[pytest]\n").unwrap();
    let found = discover_projects(&root, None);
    let rels: Vec<String> = found.iter().map(|p| slug(&root, p)).collect();
    assert_eq!(rels, vec!["libs-a", "libs-b"]);
}

#[test]
fn nested_configs_belong_to_their_project() {
    let root = tmp("nested");
    mkproj(&root, "pkg", "ini");
    mkproj(&root, "pkg/sub", "ini"); // inside a project: not separate
    let found = discover_projects(&root, None);
    assert_eq!(found.len(), 1);
}

#[test]
fn globs_filter() {
    let root = tmp("globs");
    mkproj(&root, "libs/a", "ini");
    mkproj(&root, "libs/b", "ini");
    mkproj(&root, "services/x", "ini");
    let globs = vec!["libs/*".to_string()];
    let found = discover_projects(&root, Some(&globs));
    assert_eq!(found.len(), 2);
}

#[test]
fn suffix_insertion() {
    assert_eq!(
        suffixed(Path::new("out/junit.xml"), "libs-a"),
        PathBuf::from("out/junit.libs-a.xml")
    );
    assert_eq!(
        suffixed(Path::new("report"), "x"),
        PathBuf::from("report.x")
    );
}
