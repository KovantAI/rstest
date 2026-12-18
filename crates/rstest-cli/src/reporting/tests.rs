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
