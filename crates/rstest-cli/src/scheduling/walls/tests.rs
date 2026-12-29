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

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_narrow_run_leaves_the_whole_suites_records_alone() {
    // agent-library (2026-12-29): a 6-file run at 4 workers replaced the
    // 14-worker whole-suite record, so lazy had nothing to be compared with.
    let dir = std::env::temp_dir().join(format!(
        "rstest-keyed-walls-{}-{}",
        std::process::id(),
        crate::time::now_epoch_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(MODE_WALL_FILE);
    // Schema 1, one record for every selection, reads as unrecorded.
    std::fs::write(
        &path,
        r#"{"schema":1,"full":{"secs":9.0,"workers":14,"tests":10,"epoch":5},"lazy":null}"#,
    )
    .unwrap();
    assert!(load_keyed::<ModeWalls>(&path).is_empty());

    let wall = |secs, tests| {
        Some(ModeWall {
            secs,
            tests,
            epoch: 5,
        })
    };
    let save = |key: &str, full: Option<ModeWall>, lazy: Option<ModeWall>| {
        update_keyed(&path, key, |w: &mut ModeWalls| {
            if full.is_some() {
                w.full = full;
            }
            if lazy.is_some() {
                w.lazy = lazy;
            }
        });
    };
    save(&mode_key("all", 14), wall(150.0, 19_000), None);
    save(&mode_key("six files", 4), wall(27.0, 396), None);
    save(&mode_key("all", 4), wall(300.0, 19_000), None);
    save(&mode_key("all", 14), None, wall(99.0, 19_000));
    let runs = load_keyed::<ModeWalls>(&path);
    assert_eq!(runs.len(), 3);
    assert_eq!(runs[0].0, "all:14");
    assert_eq!(runs[0].1.full, wall(150.0, 19_000));
    assert_eq!(runs[0].1.lazy, wall(99.0, 19_000));
    let _ = std::fs::remove_dir_all(&dir);
}
