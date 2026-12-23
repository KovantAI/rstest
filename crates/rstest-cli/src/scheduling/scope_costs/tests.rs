use super::*;

#[test]
fn stamped_round_trip_and_an_unstamped_file_reads_empty() {
    let dir = std::env::temp_dir().join(format!(
        "rstest-scope-{}-{}",
        std::process::id(),
        crate::time::now_epoch_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(SCOPE_FILE);
    overlay_scope_costs_in(&path, [("t/test_a.py".to_string(), 1.5)]);
    overlay_scope_costs_in(&path, [("t/test_b.py".to_string(), 0.5)]);
    let got = load_scope_costs_from(&path);
    assert_eq!((got["t/test_a.py"], got["t/test_b.py"]), (1.5, 0.5));
    let raw: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(raw["schema"], 1);
    // The pre-schema shape (a bare scope -> seconds map) starts cold.
    std::fs::write(&path, br#"{"t/test_a.py":1.5}"#).unwrap();
    assert!(load_scope_costs_from(&path).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}
