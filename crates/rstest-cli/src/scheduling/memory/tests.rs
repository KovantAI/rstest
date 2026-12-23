use super::*;

const GIB: u64 = 1 << 30;

#[test]
fn caps_only_when_memory_fits_fewer_workers() {
    // 16 GiB * 0.8 / 2 GiB = 6.4 -> 6 of 10.
    let c = cap_for(10, 2 * GIB, 16 * GIB).unwrap();
    assert_eq!(c.workers, 6);
    assert!(c.note().contains("capped at 6 workers"), "{}", c.note());
    assert!(c.note().contains("2.0 GiB recorded, 16.0 GiB available"));
    // Room for all of them: no cap.
    assert_eq!(cap_for(4, 2 * GIB, 16 * GIB), None);
    // Never below one worker, however big the peak.
    assert_eq!(cap_for(8, 64 * GIB, 16 * GIB).unwrap().workers, 1);
    assert_eq!(cap_for(8, 0, 16 * GIB), None);
}

#[test]
fn record_keeps_the_last_runs_and_cap_uses_their_largest() {
    let dir = std::env::temp_dir().join(format!("rstest-mem-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(FILE);
    for peak in [9, 1, 2, 3, 4, 5] {
        record_in(&path, peak);
    }
    // The oldest (9) aged out; the largest kept is 5.
    assert_eq!(load(&path), [1, 2, 3, 4, 5]);
    let raw: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(raw["schema"], 1);
    // The pre-schema shape starts cold.
    std::fs::write(&path, br#"{"peaks":[7,8]}"#).unwrap();
    assert!(load(&path).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn meminfo_total_reads_kib() {
    let m = "MemTotal:       16318412 kB\nMemFree:          123 kB\n";
    assert_eq!(meminfo_total(m), Some(16_318_412 * 1024));
    assert_eq!(meminfo_total("nothing"), None);
}

#[test]
fn cgroup_limit_takes_the_tightest_on_the_path() {
    let root = std::env::temp_dir().join(format!("rstest-cg-{}", std::process::id()));
    let leaf = root.join("ci.slice/job");
    std::fs::create_dir_all(&leaf).unwrap();
    std::fs::write(root.join("memory.max"), "max\n").unwrap();
    std::fs::write(root.join("ci.slice/memory.max"), "4294967296\n").unwrap();
    std::fs::write(leaf.join("memory.max"), "max\n").unwrap();
    // v2: the parent slice's 4 GiB applies to the job below it.
    assert_eq!(cgroup_limit(&root, "0::/ci.slice/job\n"), Some(4 * GIB));
    // No limit anywhere: none.
    std::fs::write(root.join("ci.slice/memory.max"), "max\n").unwrap();
    assert_eq!(cgroup_limit(&root, "0::/ci.slice/job\n"), None);
    // v1: the memory controller's own hierarchy.
    let v1 = root.join("memory/docker/abc");
    std::fs::create_dir_all(&v1).unwrap();
    std::fs::write(v1.join("memory.limit_in_bytes"), "2147483648\n").unwrap();
    assert_eq!(
        cgroup_limit(&root, "4:cpu,cpuacct:/docker/abc\n3:memory:/docker/abc\n"),
        Some(2 * GIB)
    );
    let _ = std::fs::remove_dir_all(&root);
}
