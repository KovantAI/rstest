use super::{
    apply_diff_cov_gate, build_diff_lines, copy_diff_cov_json, cov_failed, covtool_command,
    diff_cov_gate,
};

fn utf8(buf: Vec<u8>) -> String {
    String::from_utf8(buf).unwrap()
}

#[test]
fn covtool_command_scrubs_the_remote_cache_token() {
    // covtool loads the project's coverage plugins, so a pull request's
    // code must not be able to read the shared cache's write token.
    let cmd = covtool_command(std::path::Path::new("python"), &[]);
    let removed = cmd
        .get_envs()
        .any(|(k, v)| k == "RSTEST_CACHE_REMOTE_TOKEN" && v.is_none());
    assert!(removed, "covtool inherits RSTEST_CACHE_REMOTE_TOKEN");
}

#[test]
fn cov_failed_on_a_nonzero_covtool_exit_only() {
    let mut sink = Vec::new();
    assert!(cov_failed(&mut sink, Ok(false)));
    assert!(!cov_failed(&mut sink, Ok(true)));
    assert!(sink.is_empty());
    // Spawn error warns but never fails the run.
    let mut buf = Vec::new();
    assert!(!cov_failed(&mut buf, Err("no python".into())));
    assert!(utf8(buf).contains("coverage reporting failed to run: no python"));
}

#[test]
fn diff_cov_gate_breaches_below_threshold() {
    let (breached, msg) = diff_cov_gate(Some(50.0), 80.0);
    assert!(breached);
    assert!(msg.contains("diff coverage 50.0% is below 80%"), "{msg}");
    let (breached, msg) = diff_cov_gate(Some(100.0), 80.0);
    assert!(!breached);
    assert!(msg.contains("meets 80%"), "{msg}");
}

#[test]
fn diff_cov_gate_meets_threshold_passes() {
    let (breached, msg) = diff_cov_gate(Some(80.0), 80.0);
    assert!(!breached);
    assert!(msg.contains("meets 80%"), "{msg}");
    // Exactly-at with float slop (e.g. 79.9999996) still counts as meeting.
    let (breached, _) = diff_cov_gate(Some(80.0 - 1e-10), 80.0);
    assert!(!breached);
}

#[test]
fn build_diff_lines_warns_and_yields_none_on_git_error() {
    let mut buf = Vec::new();
    let out = build_diff_lines(&mut buf, Err(anyhow::anyhow!("bad rev")));
    assert!(out.is_none());
    assert!(utf8(buf).contains("--cov-diff-fail-under: bad rev"));
}

#[test]
fn build_diff_lines_writes_normalized_map_on_ok() {
    let mut map = std::collections::BTreeMap::new();
    map.insert(std::path::PathBuf::from("pkg/mod.py"), vec![1u32, 2]);
    let mut buf = Vec::new();
    let (lines_path, out_path) = build_diff_lines(&mut buf, Ok(map)).unwrap();
    assert!(buf.is_empty());
    let written = std::fs::read(&lines_path).unwrap();
    let smap: std::collections::BTreeMap<String, Vec<u32>> =
        serde_json::from_slice(&written).unwrap();
    assert_eq!(smap.get("pkg/mod.py"), Some(&vec![1, 2]));
    // out_path is only a name for covtool to fill; it must not exist yet.
    assert!(!out_path.exists());
    std::fs::remove_file(&lines_path).ok();
}

#[test]
fn apply_diff_cov_gate_reads_pct_and_warns() {
    let path =
        std::env::temp_dir().join(format!("rstest-diffcov-test-{}.json", std::process::id()));
    std::fs::write(&path, br#"{"pct": 40.0}"#).unwrap();
    let mut buf = Vec::new();
    // 40% below an 80% bar breaches.
    assert!(apply_diff_cov_gate(&mut buf, &path, 80.0));
    assert!(utf8(buf).contains("diff coverage 40.0% is below 80%"));
    std::fs::remove_file(&path).ok();
}

#[test]
fn apply_diff_cov_gate_missing_file_scores_none() {
    let path = std::env::temp_dir().join(format!(
        "rstest-diffcov-missing-{}.json",
        std::process::id()
    ));
    std::fs::remove_file(&path).ok();
    let mut buf = Vec::new();
    // No result file => None pct => reported, never failed.
    assert!(!apply_diff_cov_gate(&mut buf, &path, 80.0));
    assert!(utf8(buf).contains("no added executable lines to score"));
}

#[test]
fn copy_diff_cov_json_copies_result_to_dst() {
    let dir = std::env::temp_dir();
    let src = dir.join(format!("rstest-diffcov-src-{}.json", std::process::id()));
    let dst = dir.join(format!("rstest-diffcov-dst-{}.json", std::process::id()));
    std::fs::write(&src, br#"{"pct": 90.0}"#).unwrap();
    std::fs::remove_file(&dst).ok();
    let mut buf = Vec::new();
    copy_diff_cov_json(&mut buf, &src, &dst);
    // Success is silent; the destination now holds the scored result.
    assert!(utf8(buf).is_empty());
    assert_eq!(std::fs::read(&dst).unwrap(), br#"{"pct": 90.0}"#);
    std::fs::remove_file(&src).ok();
    std::fs::remove_file(&dst).ok();
}

#[test]
fn copy_diff_cov_json_missing_src_warns() {
    let dir = std::env::temp_dir();
    let src = dir.join(format!("rstest-diffcov-nosrc-{}.json", std::process::id()));
    let dst = dir.join(format!("rstest-diffcov-nodst-{}.json", std::process::id()));
    // No source => copy errors => warn, never gate.
    std::fs::remove_file(&src).ok();
    std::fs::remove_file(&dst).ok();
    let mut buf = Vec::new();
    copy_diff_cov_json(&mut buf, &src, &dst);
    assert!(utf8(buf).contains("could not write --cov-diff-json"));
    assert!(!dst.exists());
}

#[test]
fn diff_cov_gate_none_reports_nothing_scored_without_failing() {
    let (breached, msg) = diff_cov_gate(None, 80.0);
    assert!(!breached);
    assert!(msg.contains("no added executable lines to score"), "{msg}");
}
