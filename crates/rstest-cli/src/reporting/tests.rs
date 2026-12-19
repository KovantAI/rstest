use super::write_output;

#[test]
fn write_output_creates_missing_parent_dirs() {
    let root = std::env::temp_dir().join(format!("rstest-write-output-{}", std::process::id()));
    let path = root.join("test-results").join("junit.xml");
    write_output(&path, b"<x/>").unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"<x/>");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn write_output_error_names_the_path() {
    let blocker =
        std::env::temp_dir().join(format!("rstest-write-output-file-{}", std::process::id()));
    std::fs::write(&blocker, b"").unwrap();
    let path = blocker.join("report.json");
    let err = format!("{:#}", write_output(&path, b"{}").unwrap_err());
    assert!(err.contains(&blocker.display().to_string()), "got: {err}");
    let _ = std::fs::remove_file(&blocker);
}

/// The report is replaced by rename, never rewritten in place: a reader
/// holding the old file (here a hard link to it) keeps the complete old bytes.
#[cfg(unix)]
#[test]
fn write_output_replaces_atomically() {
    let root =
        std::env::temp_dir().join(format!("rstest-write-output-atomic-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("junit.xml");
    let held = root.join("held.xml");
    std::fs::write(&path, b"<old/>").unwrap();
    std::fs::hard_link(&path, &held).unwrap();
    write_output(&path, b"<new/>").unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"<new/>");
    assert_eq!(std::fs::read(&held).unwrap(), b"<old/>");
    let _ = std::fs::remove_dir_all(&root);
}

/// Layering: `reporting` sits below `scheduling`, `cli`, `doctor`, `run` and
/// `explain`, which all use it. A reference back up re-creates the cycle
/// that blocks a crate split.
#[test]
fn reporting_does_not_reach_up() {
    fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs")
                && p.file_name().is_some_and(|n| n != "tests.rs")
            {
                out.push(p);
            }
        }
    }
    let mut files = Vec::new();
    walk(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/reporting"),
        &mut files,
    );
    assert!(!files.is_empty());
    let mut bad = Vec::new();
    for f in &files {
        for (i, line) in std::fs::read_to_string(f).unwrap().lines().enumerate() {
            let code = line.split("//").next().unwrap_or("");
            for up in ["scheduling", "cli", "doctor", "run", "explain"] {
                if code.contains(&format!("crate::{up}::"))
                    || code.contains(&format!("crate::{up};"))
                {
                    bad.push(format!("{}:{}: {}", f.display(), i + 1, line.trim()));
                }
            }
        }
    }
    assert!(bad.is_empty(), "reporting reaches up:\n{}", bad.join("\n"));
}
