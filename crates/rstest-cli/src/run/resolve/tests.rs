#[test]
fn network_guard_only_records_under_doctor() {
    assert_eq!(super::network_guard(&[], false), None);
    let configured = vec!["redis".to_string()];
    // The allowlist alone turns nothing on: there is no blocking mode.
    assert_eq!(super::network_guard(&configured, false), None);
    assert_eq!(
        super::network_guard(&configured, true),
        Some(crate::scheduling::worker::NetworkGuard {
            allow: vec!["redis".into()]
        })
    );
}

#[test]
fn one_worker_pool_also_serves_watch_incremental() {
    // --reruns at -n 0/1 already used it.
    assert!(super::one_worker_pool(2, false, 1, false));
    // --watch --incremental at -n 0/1 now does too, so a narrowed watch cycle
    // (-n auto sized to 1) keeps the skip set instead of turning it off.
    assert!(super::one_worker_pool(0, true, 1, false));
    assert!(super::one_worker_pool(0, true, 0, false));
    // Plain -n 0/1 stays the in-process session; -n >= 2 is the real pool;
    // passthrough can't be pooled.
    assert!(!super::one_worker_pool(0, false, 1, false));
    assert!(!super::one_worker_pool(0, true, 4, false));
    assert!(!super::one_worker_pool(0, true, 1, true));
}
