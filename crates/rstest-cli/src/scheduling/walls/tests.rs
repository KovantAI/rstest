use super::*;

#[test]
fn wall_ttl_parse_defaults_and_disables() {
    const DAY: u64 = 24 * 60 * 60;
    assert_eq!(parse_ttl_days(None), 30 * DAY);
    assert_eq!(parse_ttl_days(Some("garbage".into())), 30 * DAY);
    assert_eq!(parse_ttl_days(Some("7".into())), 7 * DAY);
    assert_eq!(parse_ttl_days(Some("0".into())), 0);
}

#[test]
fn wall_expiry_respects_window_zero_and_skew() {
    const DAY: u64 = 24 * 60 * 60;
    let now = 100 * DAY;
    assert!(wall_expired(now - 31 * DAY, now, 30 * DAY)); // older than window
    assert!(!wall_expired(now - 29 * DAY, now, 30 * DAY)); // inside window
    assert!(!wall_expired(now - 31 * DAY, now, 0)); // TTL 0 = keep forever
    assert!(!wall_expired(0, now, 30 * DAY)); // legacy/unstamped epoch kept
    assert!(!wall_expired(now + DAY, now, 30 * DAY)); // future epoch (skew) kept
}

#[test]
fn stored_wall_accepts_legacy_bare_and_tagged() {
    let bare: StoredWall = serde_json::from_slice(b"12.5").unwrap();
    assert!(matches!(bare, StoredWall::Bare(s) if s == 12.5));
    let tag: StoredWall = serde_json::from_slice(br#"{"secs":9.0,"epoch":5}"#).unwrap();
    assert!(matches!(tag, StoredWall::Tagged(w) if w.secs == 9.0 && w.epoch == 5));
}
