//! Test-only access to process-global state: env vars and the CWD.
//!
//! Unit tests share one process, so a test that changes `PATH`, a config env
//! var, or the CWD can break any sibling test running at the same time (a
//! `git` shim on `PATH` once made `select::git` tests flaky this way). The
//! contract, enforced by `clippy::disallowed_methods` outside this module:
//!
//! 1. Hold [`lock`] for the whole time the state is changed, and take it
//!    before any setup that reads that state (e.g. resolving `git` on PATH).
//!    Tests that only *read* state another test changes should hold it too.
//! 2. Change state only through [`set_var`], [`remove_var`] and [`set_cwd`].
//!    They take the held lock as proof, and return a guard that restores the
//!    previous value on drop, so a panicking test can't leak its changes.
#![allow(clippy::disallowed_methods)]

use std::ffi::{OsStr, OsString};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

static LOCK: Mutex<()> = Mutex::new(());

/// Proof that the caller holds the process-global test lock.
pub(crate) type Held = MutexGuard<'static, ()>;

/// Take the process-global test lock. A poisoned lock (a sibling test
/// panicked while holding it) is still usable: its guards already restored
/// whatever it changed.
pub(crate) fn lock() -> Held {
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Restores one env var to its previous value (or absence) on drop. Borrows
/// the lock so it can't outlive it.
#[must_use = "the variable is restored when this guard drops"]
pub(crate) struct VarGuard<'a> {
    key: String,
    saved: Option<OsString>,
    _held: PhantomData<&'a Held>,
}

impl Drop for VarGuard<'_> {
    fn drop(&mut self) {
        match &self.saved {
            Some(v) => std::env::set_var(&self.key, v),
            None => std::env::remove_var(&self.key),
        }
    }
}

pub(crate) fn set_var<'a>(_held: &'a Held, key: &str, value: impl AsRef<OsStr>) -> VarGuard<'a> {
    let saved = std::env::var_os(key);
    std::env::set_var(key, value);
    VarGuard {
        key: key.to_string(),
        saved,
        _held: PhantomData,
    }
}

pub(crate) fn remove_var<'a>(_held: &'a Held, key: &str) -> VarGuard<'a> {
    let saved = std::env::var_os(key);
    std::env::remove_var(key);
    VarGuard {
        key: key.to_string(),
        saved,
        _held: PhantomData,
    }
}

/// Restores the CWD on drop.
#[must_use = "the CWD is restored when this guard drops"]
pub(crate) struct CwdGuard<'a> {
    orig: PathBuf,
    _held: PhantomData<&'a Held>,
}

impl Drop for CwdGuard<'_> {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.orig);
    }
}

pub(crate) fn set_cwd<'a>(_held: &'a Held, dir: &Path) -> CwdGuard<'a> {
    let orig = std::env::current_dir().unwrap();
    std::env::set_current_dir(dir).unwrap();
    CwdGuard {
        orig,
        _held: PhantomData,
    }
}

/// Write `contents` to `path` as an executable (0755) stand-in script.
///
/// Open file descriptors are process-global too: `std::fs::write` holds a
/// writable fd on the script, and a sibling test that spawns a process in that
/// window hands its child a copy until the child execs. Exec'ing the script
/// while any process holds it open for writing fails on Linux with ETXTBSY
/// ("Text file busy"), which once failed CI on a worker stand-in. Writing
/// through a short-lived `sh` keeps the only writable fd in that child, so no
/// sibling fork can inherit it.
#[cfg(unix)]
pub(crate) fn write_executable(path: &Path, contents: &str) {
    let status = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            r#"printf '%s' "$1" > "$2" && /bin/chmod 755 "$2""#,
            "sh",
        ])
        .arg(contents)
        .arg(path)
        .status()
        .expect("run /bin/sh to write the stand-in");
    assert!(
        status.success(),
        "writing {} failed: {status}",
        path.display()
    );
}

/// A worker process that never reads its command pipe (from the
/// orchestrator's side, a worker busy running a long list). An unbounded
/// write to it blocks once the pipe buffer fills. Remove the script after.
#[cfg(unix)]
pub(crate) fn silent_worker(tag: &str) -> (crate::scheduling::worker::Worker, std::path::PathBuf) {
    let script = std::env::temp_dir().join(format!(
        "rstest-silent-worker-{}-{tag}.sh",
        std::process::id()
    ));
    write_executable(&script, "#!/bin/sh\nexec sleep 60\n");
    let env = crate::scheduling::worker::WorkerEnv {
        run_uid: "uid-feed".into(),
        doctor: false,
        timeout: None,
        leakcheck: false,
        warm: None,
        dead_master_scan: false,
        track_inputs: false,
        send_ids: false,
        debug_port: None,
        stream_output: false,
        junitxml: None,
        reruns: false,
        quarantine: None,
        network: None,
        shared_fixtures: Vec::new(),
        report_spool: None,
        controller_input: None,
    };
    let worker = crate::scheduling::worker::Worker::spawn(&script, Some((0, 1)), &env)
        .expect("spawn stand-in");
    (worker, script)
}

#[cfg(test)]
mod tests;
