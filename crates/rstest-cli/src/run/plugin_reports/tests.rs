use super::*;

fn sv(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| (*s).to_string()).collect()
}

#[test]
fn replay_wanted_for_plugin_flags_or_azure() {
    assert!(wanted(&sv(&["--ctrf=r.json", "tests"]), false));
    assert!(wanted(&sv(&["--report-log", "r.jsonl"]), false));
    // pytest-html's flag from ini addopts (rstest's own never gets here).
    assert!(wanted(&sv(&["--html=plugin.html"]), false));
    // pytest-profiling: either flag alone turns it on.
    assert!(wanted(&sv(&["--profile"]), false));
    assert!(wanted(&sv(&["--profile-svg"]), false));
    assert!(wanted(&sv(&["tests"]), true));
    assert!(!wanted(&sv(&["tests", "-v"]), false));
    assert!(!wanted(&sv(&["--mdx"]), false));
}

#[test]
fn controller_wanted_for_reportportal_and_pytestrail() {
    assert!(controller_wanted(&sv(&["--reportportal", "tests"]), &[]));
    assert!(controller_wanted(&sv(&["--pytestrail"]), &[]));
    assert!(!controller_wanted(&sv(&["--ctrf=r.json", "tests"]), &[]));
    assert!(!controller_wanted(&sv(&["--reportportalx"]), &[]));
    let ini = |v: &str| vec![("pytestrail".to_string(), sv(&[v]))];
    assert!(controller_wanted(&[], &ini("True")));
    assert!(!controller_wanted(&[], &ini("false")));
}

#[test]
fn spool_detection_ignores_empty_files() {
    let dir = std::env::temp_dir().join(format!("rstest-spool-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    assert!(!has_worker_spool(&dir));
    std::fs::write(dir.join("gw0-1.jsonl"), "").unwrap();
    assert!(!has_worker_spool(&dir));
    std::fs::write(dir.join("gw1-2.jsonl"), "{}\n").unwrap();
    assert!(has_worker_spool(&dir));
    let _ = std::fs::remove_dir_all(&dir);
}
