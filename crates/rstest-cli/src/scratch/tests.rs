use super::*;

fn root(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rstest-scratch-test-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn guard_drop_deletes_the_folder() {
    let dir = root("drop").join("rstest-1");
    let guard = claim_at(dir.clone()).unwrap();
    std::fs::create_dir_all(dir.join("gw0")).unwrap();
    std::fs::write(dir.join("gw0/f"), "x").unwrap();
    assert!(dir.join(LOCK).is_file());
    assert!(!dir.join(".lock-pending").exists());
    drop(guard);
    assert!(!dir.exists());
}

#[test]
fn sweep_deletes_unlocked_and_keeps_held_own_and_foreign() {
    let root = root("sweep");
    let dead = root.join("rstest-11");
    let live = root.join("rstest-12");
    let own = root.join("rstest-13");
    let legacy = root.join("rstest-14");
    let foreign = [
        root.join("rstest-nocache-1-ab"),
        root.join("rstest-xr-test-a-1"),
    ];
    // A SIGKILLed owner's folder: the lock file stays, the lock is gone.
    // Never flock it here: a sibling test spawning a child mid-claim hands
    // that child a dup of the locked fd, holding the lock until it execs.
    std::fs::create_dir_all(&dead).unwrap();
    std::fs::write(dead.join(LOCK), "").unwrap();
    let held = claim_at(live.clone()).unwrap();
    for d in [&own, &legacy].into_iter().chain(&foreign) {
        std::fs::create_dir_all(d).unwrap();
    }
    // A pre-lock folder younger than the grace period may be one being set up.
    sweep_in(&root, 13, Duration::from_secs(3600));
    assert!(!dead.exists(), "abandoned lock: deleted");
    assert!(live.exists(), "held lock: kept");
    assert!(own.exists(), "own pid: kept");
    assert!(legacy.exists(), "young, no lock: kept");
    // Past the grace period a lock-less folder is a leftover from before the lock.
    sweep_in(&root, 13, Duration::ZERO);
    assert!(!legacy.exists(), "old, no lock: deleted");
    assert!(live.exists() && own.exists());
    assert!(
        foreign.iter().all(|d| d.exists()),
        "other rstest-* names: kept"
    );
    drop(held);
    let _ = std::fs::remove_dir_all(&root);
}
