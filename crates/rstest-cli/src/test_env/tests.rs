use super::*;

/// Exec a freshly written script while sibling threads keep spawning
/// processes (the setup that failed CI with ETXTBSY). A script written
/// with `std::fs::write` loses this race within a few hundred rounds on
/// Linux; `write_executable` never exposes a writable fd to inherit.
#[cfg(unix)]
#[test]
fn write_executable_survives_concurrent_spawns() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    let dir = std::env::temp_dir().join(format!("rstest-write-exec-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let spawners: Vec<_> = (0..4)
        .map(|_| {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let _ = std::process::Command::new("/bin/sh")
                        .args(["-c", "exit 0"])
                        .status();
                }
            })
        })
        .collect();
    let result = std::panic::catch_unwind(|| {
        for i in 0..300 {
            let script = dir.join(format!("s{i}.sh"));
            write_executable(&script, "#!/bin/sh\nexit 7\n");
            let status = std::process::Command::new(&script)
                .status()
                .unwrap_or_else(|e| panic!("exec round {i}: {e}"));
            assert_eq!(status.code(), Some(7));
        }
    });
    stop.store(true, Ordering::Relaxed);
    for t in spawners {
        t.join().unwrap();
    }
    let _ = std::fs::remove_dir_all(&dir);
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

/// Callers plant stand-ins while PATH points at an empty dir, so the
/// writer must not resolve anything through PATH.
#[cfg(unix)]
#[test]
fn write_executable_works_without_path() {
    let held = lock();
    let dir = std::env::temp_dir().join(format!("rstest-write-exec-np-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("s.sh");
    {
        let _p = set_var(&held, "PATH", &dir);
        write_executable(&script, "#!/bin/sh\nexit 7\n");
    }
    let status = std::process::Command::new(&script).status().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(status.code(), Some(7));
}

#[test]
fn var_guard_restores_previous_value_and_absence() {
    let held = lock();
    let key = "RSTEST_TEST_ENV_GUARD";
    std::env::remove_var(key);
    {
        let _a = set_var(&held, key, "one");
        assert_eq!(std::env::var(key).unwrap(), "one");
        {
            let _b = remove_var(&held, key);
            assert!(std::env::var_os(key).is_none());
        }
        assert_eq!(std::env::var(key).unwrap(), "one");
    }
    assert!(std::env::var_os(key).is_none());
}

#[test]
fn var_guard_restores_on_panic() {
    let key = "RSTEST_TEST_ENV_PANIC";
    let r = std::panic::catch_unwind(|| {
        let held = lock();
        let _g = set_var(&held, key, "leak");
        panic!("boom");
    });
    assert!(r.is_err());
    let _held = lock();
    assert!(std::env::var_os(key).is_none());
}

/// Test code must plant executables through `write_executable`: a
/// `fs::write` + `set_permissions(0o7..)` stand-in races sibling spawns into
/// ETXTBSY on Linux (plugin_check's fake python failed CI this way).
#[test]
fn test_code_plants_executables_only_through_write_executable() {
    fn walk(dir: &Path, bad: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, bad);
                continue;
            }
            let is_test = p.file_name().is_some_and(|n| n == "tests.rs")
                || p.components().any(|c| c.as_os_str() == "tests");
            if is_test
                && !p.ends_with("test_env/tests.rs")
                && std::fs::read_to_string(&p)
                    .unwrap()
                    .contains("from_mode(0o7")
            {
                bad.push(p.display().to_string());
            }
        }
    }
    let mut bad = Vec::new();
    walk(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut bad);
    assert!(bad.is_empty(), "use test_env::write_executable in: {bad:?}");
}
