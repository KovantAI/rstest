use super::*;

#[test]
fn cacheprovider_disabled_follows_pytest_plugin_args_last_wins() {
    let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert!(cacheprovider_disabled(&args(&["-p", "no:cacheprovider"])));
    assert!(cacheprovider_disabled(&args(&[
        "-q",
        "-pno:cacheprovider",
        "tests"
    ])));
    assert!(!cacheprovider_disabled(&args(&[
        "-p",
        "no:randomly",
        "tests"
    ])));
    assert!(!cacheprovider_disabled(&args(&[
        "-p",
        "no:cacheprovider",
        "-p",
        "cacheprovider"
    ])));
    assert!(!cacheprovider_disabled(&args(&["tests/no:cacheprovider"])));
    assert!(!cacheprovider_disabled(&args(&["-p"])));
}

#[test]
fn a_new_cache_dir_ignores_itself_and_carries_a_cachedir_tag() {
    let root = std::env::temp_dir().join(format!("rstest-cache-mark-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let cache = root.join(DIR_NAME);
    write_atomic(&cache.join("replay").join("latest.json"), b"{}").unwrap();
    let ignore = std::fs::read_to_string(cache.join(IGNORE_FILE.0)).unwrap();
    assert!(ignore.lines().any(|l| l == "*"), "{ignore}");
    let tag = std::fs::read_to_string(cache.join(CACHEDIR_TAG.0)).unwrap();
    assert!(tag.starts_with("Signature: 8a477f597d28d172789f06886806bc55"));
    // Nested dirs are not marked, and an existing ignore file is kept.
    assert!(!cache.join("replay").join(IGNORE_FILE.0).exists());
    std::fs::write(cache.join(IGNORE_FILE.0), "custom\n").unwrap();
    write_supporting_files(&cache);
    assert_eq!(
        std::fs::read_to_string(cache.join(IGNORE_FILE.0)).unwrap(),
        "custom\n"
    );
    // A dir outside any cache is left alone.
    write_atomic(&root.join("other").join("f.json"), b"{}").unwrap();
    assert!(!root.join("other").join(IGNORE_FILE.0).exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn mono_override_namespaces_rstest_cache_per_project() {
    let held = crate::test_env::lock();
    let root = Path::new("/repo");
    {
        let _unset = crate::test_env::remove_var(&held, "RSTEST_CACHE");
        // Unset: children keep their own .rstest_cache.
        assert_eq!(mono_override(root, "libs-a"), None);
    }
    {
        let abs = if cfg!(windows) {
            r"C:\ci\cache"
        } else {
            "/ci/cache"
        };
        let _abs = crate::test_env::set_var(&held, "RSTEST_CACHE", abs);
        assert_eq!(
            mono_override(root, "libs-a"),
            Some(Path::new(abs).join("libs-a"))
        );
    }
    let _rel = crate::test_env::set_var(&held, "RSTEST_CACHE", "cache");
    // A relative value anchors at the monorepo root, not each child's cwd.
    assert_eq!(
        mono_override(root, "libs-a"),
        Some(PathBuf::from("/repo/cache/libs-a"))
    );
}

#[test]
fn file_in_uses_project_dir_and_name() {
    let p = file_in(Path::new("/repo/libs/a"), "durations.json");
    assert_eq!(p, Path::new("/repo/libs/a/.rstest_cache/durations.json"));
}

#[test]
fn write_atomic_creates_dirs_writes_and_leaves_no_tmp() {
    let base = std::env::temp_dir().join(format!("rstest-cache-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let target = base.join("nested").join("durations.json");
    write_atomic(&target, b"{\"x\":1.0}").unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), b"{\"x\":1.0}");
    // No leftover per-pid tmp sidecar next to the target.
    let leftovers: Vec<_> = std::fs::read_dir(target.parent().unwrap())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "tmp sidecar leaked: {leftovers:?}");
    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(target_os = "macos")]
#[test]
fn write_atomic_skips_full_fsync_on_macos() {
    // `F_FULLFSYNC` (std's `sync_all` on macOS) cost ~50ms per 1-test run.
    // Compare against it on the same filesystem; if it's no slower than plain
    // fsync here (CI VMs, ramdisks ignore the drive-cache flush) there's no
    // signal, so skip rather than flake.
    use std::os::unix::io::AsRawFd;
    let base = std::env::temp_dir().join(format!("rstest-cache-fsync-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    const N: u32 = 20;
    // Best of several rounds: a single sample on a shared CI VM can stall
    // either side (run 48333617446: ours 24ms vs full 39ms).
    let best = |f: &dyn Fn(u32)| {
        (0..5)
            .map(|_| {
                let t = std::time::Instant::now();
                (0..N).for_each(f);
                t.elapsed()
            })
            .min()
            .unwrap()
    };
    // Both baselines do write_atomic's work (create, write, sync, rename,
    // dir sync) so only the sync call differs; a cheaper baseline left
    // `ours` ~8x `plain` on CI VMs and flaked (runs 48333617446..48372637950).
    let mirror = |name: &str, sync: &dyn Fn(&std::fs::File)| {
        use std::io::Write;
        let tmp = base.join(format!("{name}.tmp"));
        let mut f = std::fs::File::create(&tmp).unwrap();
        f.write_all(b"{}").unwrap();
        sync(&f);
        std::fs::rename(&tmp, base.join(format!("{name}.json"))).unwrap();
        sync(&std::fs::File::open(&base).unwrap());
    };
    let full = best(&|i| mirror(&format!("full{i}"), &|f| f.sync_all().unwrap()));
    // Baseline calls libc directly, not `fsync` above, so regressing that
    // helper to `sync_all` can't also turn the skip on.
    let plain = best(&|i| {
        mirror(&format!("plain{i}"), &|f| {
            // SAFETY: `f` owns a valid fd for the duration of the call.
            assert_eq!(unsafe { libc::fsync(f.as_raw_fd()) }, 0);
        })
    });
    // Real disks: F_FULLFSYNC ~4.5ms/iter, 50x+ plain fsync. CI VMs measured
    // ~3ms/iter for both (run 43826207281), no gap to test.
    if full < plain * 4 {
        let _ = std::fs::remove_dir_all(&base);
        return;
    }
    let ours = best(&|i| write_atomic(&base.join(format!("w{i}.json")), b"{}").unwrap());
    let _ = std::fs::remove_dir_all(&base);
    // Same work as both baselines, so `ours` lands next to whichever sync it
    // really issues: assert it sits nearer `plain` than `full`.
    assert!(
        ours * 2 < full + plain,
        "write_atomic {ours:?} vs F_FULLFSYNC {full:?}, plain fsync {plain:?}"
    );
}

#[test]
fn with_lock_serializes_concurrent_read_modify_write() {
    // Model the lost-update race: N threads each load a counter, +1, store it
    // back. Without the lock, interleaved load→store lose increments and the
    // final value is < N; the lock must serialize them so it lands exactly N.
    let dir = std::env::temp_dir().join(format!("rstest-lock-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let counter = dir.join("counter");
    std::fs::write(&counter, b"0").unwrap();

    const N: usize = 16;
    std::thread::scope(|s| {
        for _ in 0..N {
            let dir = dir.clone();
            let counter = counter.clone();
            s.spawn(move || {
                with_lock_in(&dir, || {
                    let cur: u64 = std::fs::read_to_string(&counter)
                        .unwrap()
                        .trim()
                        .parse()
                        .unwrap();
                    // Widen the window the racy version would lose in.
                    std::thread::yield_now();
                    std::fs::write(&counter, (cur + 1).to_string()).unwrap();
                });
            });
        }
    });

    let final_val: u64 = std::fs::read_to_string(&counter)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(final_val, N as u64, "lock must serialize every increment");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn with_lock_returns_closure_value_and_creates_dir() {
    let dir = std::env::temp_dir().join(format!("rstest-lock-ret-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let got = with_lock_in(&dir, || 42);
    assert_eq!(got, 42);
    assert!(
        dir.join(LOCK_FILE).exists(),
        "lock sentinel must be created"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn write_atomic_reports_error_on_unwritable_path() {
    // A write that can't succeed must return Err (so remote writers can react)
    // rather than silently swallowing it.
    let base = std::env::temp_dir().join(format!("rstest-cache-err-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let file = base.join("afile");
    std::fs::write(&file, b"x").unwrap();
    // Parent component `afile` is a regular file, so create_dir_all fails.
    let target = file.join("nested").join("durations.json");
    assert!(write_atomic(&target, b"{}").is_err());
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn with_lock_runs_unlocked_when_dir_uncreatable() {
    // Cache dir under a regular file can't be created: acquire degrades to
    // unlocked and the closure still runs.
    let base = std::env::temp_dir().join(format!("rstest-lock-nodir-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let file = base.join("afile");
    std::fs::write(&file, b"x").unwrap();
    let dir = file.join("cache");
    let lock = CacheLock::acquire(&dir);
    assert!(lock.file.is_none(), "uncreatable dir must yield no lock");
    assert_eq!(with_lock_in(&dir, || 7), 7);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn with_lock_runs_unlocked_when_lock_file_unopenable() {
    // Lock sentinel path is a directory, so opening it as a file fails:
    // acquire degrades to unlocked and the closure still runs.
    let dir = std::env::temp_dir().join(format!("rstest-lock-noopen-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(LOCK_FILE)).unwrap();
    let lock = CacheLock::acquire(&dir);
    assert!(
        lock.file.is_none(),
        "unopenable lock file must yield no lock"
    );
    assert_eq!(with_lock_in(&dir, || "ran"), "ran");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn rc_to_result_maps_nonzero_to_err() {
    assert!(rc_to_result(0).is_ok());
    assert!(rc_to_result(-1).is_err());
}

/// Every file a run persists under `.rstest_cache/` must be in the docs'
/// file list and the CI "cache only the files that matter" list, or users
/// who copy that list silently drop it.
#[test]
fn docs_name_every_persisted_cache_file() {
    let files = [
        crate::scheduling::durations::FILE,
        crate::scheduling::walls::WALL_FILE,
        crate::scheduling::walls::COLLECT_FILE,
        crate::scheduling::walls::MODE_WALL_FILE,
        crate::scheduling::selection::SELECTED_FILES_FILE,
        crate::reporting::flakes::FILE,
        crate::reporting::history::FILE,
        crate::reporting::fixture_uses::FILE,
        crate::incremental::since_green::FILE,
        crate::incremental::FILE,
        crate::incremental::coverage_skip::FILE,
        crate::select::COVERAGE_INDEX_FILE,
    ];
    let docs = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs");
    for page in ["concepts/caching.md", "guides/ci-shared-cache.md"] {
        let text = std::fs::read_to_string(docs.join(page)).unwrap();
        for f in files {
            assert!(
                text.contains(&format!("`{f}`")),
                "{page} does not mention `{f}`"
            );
        }
    }
}

#[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct Doc {
    schema: u32,
    v: String,
}

impl Versioned for Doc {
    const SCHEMA: u32 = 2;
    fn schema(&self) -> u32 {
        self.schema
    }
}

#[test]
fn versioned_roundtrips_and_reads_other_schemas_as_absent() {
    let dir = std::env::temp_dir().join(format!("rstest-cache-versioned-{}", std::process::id()));
    let path = dir.join("doc.json");
    assert_eq!(load_versioned::<Doc>(&path), None, "missing");
    let doc = Doc {
        schema: 2,
        v: "x".into(),
    };
    store_versioned(&path, &doc).unwrap();
    assert_eq!(load_versioned::<Doc>(&path), Some(doc));
    store_versioned(
        &path,
        &Doc {
            schema: 1,
            v: "old".into(),
        },
    )
    .unwrap();
    assert_eq!(load_versioned::<Doc>(&path), None, "older schema");
    std::fs::write(&path, b"{not json").unwrap();
    assert_eq!(load_versioned::<Doc>(&path), None, "corrupt");
    let _ = std::fs::remove_dir_all(&dir);
}
