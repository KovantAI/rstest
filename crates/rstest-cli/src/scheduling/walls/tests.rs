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
fn stamped_walls_round_trip_and_unstamped_ones_read_unrecorded() {
    let dir = std::env::temp_dir().join(format!(
        "rstest-walls-{}-{}",
        std::process::id(),
        crate::time::now_epoch_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let now = crate::time::now_epoch_secs();
    let wall = Wall {
        schema: SCHEMA,
        secs: 9.0,
        epoch: now,
        work: None,
    };
    cache::store_versioned(&dir.join(WALL_FILE), &wall).unwrap();
    assert_eq!(load_work_in(&dir), Some(9.0));
    // Work wins over the wall, but never drops under it.
    for (work, want) in [(40.0, 40.0), (0.1, 9.0)] {
        let w = Wall {
            work: Some(work),
            ..wall
        };
        cache::store_versioned(&dir.join(WALL_FILE), &w).unwrap();
        assert_eq!(load_work_in(&dir), Some(want));
    }
    // The pre-schema shapes: a bare float, an unstamped object.
    for old in [&b"12.5"[..], br#"{"secs":9.0,"epoch":5}"#] {
        std::fs::write(dir.join(WALL_FILE), old).unwrap();
        assert_eq!(load_work_in(&dir), None);
    }

    let path = dir.join(MODE_WALL_FILE);
    let m = ModeWall {
        secs: 4.0,
        workers: 2,
        tests: 10,
        epoch: now,
        selection: "key".into(),
    };
    let stored = StoredModeWalls {
        schema: SCHEMA,
        walls: ModeWalls {
            full: Some(m.clone()),
            lazy: None,
        },
    };
    cache::store_versioned(&path, &stored).unwrap();
    let raw: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(raw["schema"], 1);
    assert_eq!(raw["full"]["secs"], 4.0, "walls stay flat beside schema");
    assert_eq!(load_mode_walls_from(&path).full, Some(m));
    std::fs::write(&path, serde_json::to_vec(&stored.walls).unwrap()).unwrap();
    let old = load_mode_walls_from(&path);
    assert!(old.full.is_none() && old.lazy.is_none());
    let _ = std::fs::remove_dir_all(&dir);
}
