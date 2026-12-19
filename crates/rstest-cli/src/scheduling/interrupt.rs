//! SIGINT/SIGTERM (Ctrl+C / Ctrl+Break on Windows) during a run, and the
//! `--deadline` that stands in for one. With the default action the
//! orchestrator dies on the spot: no summary, no journal, no reports, and its
//! workers keep running, reparented to init. A CI job killed by its timeout
//! then leaves nothing to `rstest replay` and a hung interpreter behind.
//!
//! [`Guard::install`] swaps in a handler that only records the signal; the pool
//! loops poll [`requested`] on every event and idle tick (at most 500ms late),
//! then stop the workers, name what each was running and fall through to the
//! normal wind-down, so the journal and reports are still written. A second
//! signal exits at once, as the default action would. The guard restores the
//! previous handlers when the pool returns, so `--watch`'s Ctrl+C between runs
//! still quits. On Windows a console control handler plays the same part.
//!
//! `--deadline` ([`set_deadline`]) makes [`requested`] answer [`DEADLINE`] once
//! it passes, so a run about to hit its CI job limit takes the same wind-down.

use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// What [`requested`] answers once `--deadline` passed: no real signal number.
pub(crate) const DEADLINE: i32 = -1;

/// When `--deadline` runs out, and the flag's value for messages.
static DEADLINE_AT: OnceLock<(Instant, String)> = OnceLock::new();

/// Arm `--deadline`: `after` from now, `label` as typed (`25m`). First call
/// wins; the run calls it once, at startup.
pub(crate) fn set_deadline(after: Duration, label: &str) {
    let _ = DEADLINE_AT.set((Instant::now() + after, label.to_string()));
}

/// The first signal caught since the last [`Guard::install`], 0 for none.
static CAUGHT: AtomicI32 = AtomicI32::new(0);

/// The signal that asked the run to stop, if one arrived, else [`DEADLINE`]
/// once `--deadline` passed.
pub(crate) fn requested() -> Option<i32> {
    match CAUGHT.load(Ordering::SeqCst) {
        0 => DEADLINE_AT
            .get()
            .filter(|(at, _)| Instant::now() >= *at)
            .map(|_| DEADLINE),
        sig => Some(sig),
    }
}

/// The signal's name, for the "interrupted by" line.
pub(crate) fn name(sig: i32) -> String {
    if sig == DEADLINE {
        let label = DEADLINE_AT.get().map_or("", |(_, l)| l.as_str());
        return format!("--deadline {label}");
    }
    #[cfg(windows)]
    {
        if sig == WIN_CTRL_C {
            return "Ctrl+C".into();
        }
        if sig == WIN_CTRL_BREAK {
            return "Ctrl+Break".into();
        }
    }
    #[cfg(unix)]
    {
        if sig == libc::SIGINT {
            return "SIGINT".into();
        }
        if sig == libc::SIGTERM {
            return "SIGTERM".into();
        }
    }
    format!("signal {sig}")
}

/// Holds the interrupt handlers for one pool run; the previous ones come back
/// on drop.
pub(crate) struct Guard {
    #[cfg(unix)]
    prev: Vec<(libc::c_int, libc::sigaction)>,
}

#[cfg(unix)]
extern "C" fn on_signal(sig: libc::c_int) {
    if CAUGHT
        .compare_exchange(0, sig, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        // The second signal: the user insists. Exit now, as the default
        // action would have. `_exit` is async-signal-safe; `exit` is not.
        // SAFETY: `_exit` touches no Rust state and never returns.
        unsafe { libc::_exit(128 + sig) };
    }
}

/// What the Windows handler records: the C runtime's SIGINT and SIGBREAK
/// numbers (`CTRL_C_EVENT` is 0, which [`CAUGHT`] reads as none).
#[cfg(windows)]
const WIN_CTRL_C: i32 = 2;
#[cfg(windows)]
const WIN_CTRL_BREAK: i32 = 21;

/// Console control handler, run by Windows on a thread of its own: Ctrl+C or
/// Ctrl+Break (what a CI runner sends to cancel a job) is recorded like a Unix
/// signal; a second one exits, as the default handler would. Close, logoff and
/// shutdown go on to the default handler.
#[cfg(windows)]
unsafe extern "system" fn on_ctrl(ctrl: u32) -> windows_sys::core::BOOL {
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT};
    let sig = match ctrl {
        CTRL_C_EVENT => WIN_CTRL_C,
        CTRL_BREAK_EVENT => WIN_CTRL_BREAK,
        _ => return 0,
    };
    if CAUGHT
        .compare_exchange(0, sig, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        // Immediate, like the Unix handler's `_exit`: no atexit handlers or
        // DLL detach that a busy main thread could deadlock.
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
        // SAFETY: ends this process; touches no Rust state.
        unsafe { TerminateProcess(GetCurrentProcess(), (128 + sig) as u32) };
    }
    1
}

impl Guard {
    /// Catch SIGINT and SIGTERM until dropped, clearing any signal left over
    /// from an earlier run. A signal the parent set to ignore (`nohup`, a
    /// background job's SIGINT) stays ignored.
    pub(crate) fn install() -> Self {
        CAUGHT.store(0, Ordering::SeqCst);
        #[cfg(unix)]
        {
            let mut prev = Vec::new();
            for sig in [libc::SIGINT, libc::SIGTERM] {
                // SAFETY: all-zero is a valid `sigaction` (plain data), and
                // `sigaction` only reads `act` and writes `old`, both live.
                unsafe {
                    let mut old: libc::sigaction = std::mem::zeroed();
                    if libc::sigaction(sig, std::ptr::null(), &mut old) != 0
                        || old.sa_sigaction == libc::SIG_IGN
                    {
                        continue;
                    }
                    let mut act: libc::sigaction = std::mem::zeroed();
                    act.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
                    // Restart interrupted syscalls: the worker reader threads
                    // block in pipe reads that must not fail with EINTR.
                    act.sa_flags = libc::SA_RESTART;
                    libc::sigemptyset(&mut act.sa_mask);
                    if libc::sigaction(sig, &act, &mut old) == 0 {
                        prev.push((sig, old));
                    }
                }
            }
            Guard { prev }
        }
        #[cfg(windows)]
        {
            // SAFETY: registers a plain function; removed again on drop.
            unsafe {
                windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(on_ctrl), 1);
            }
        }
        #[cfg(not(unix))]
        Guard {}
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        #[cfg(unix)]
        for (sig, old) in &self.prev {
            // SAFETY: restores a `sigaction` the kernel handed back above.
            unsafe {
                libc::sigaction(*sig, old, std::ptr::null_mut());
            }
        }
        #[cfg(windows)]
        // SAFETY: unregisters the handler `install` added.
        unsafe {
            windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(on_ctrl), 0);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn names_the_two_caught_signals() {
        assert_eq!(name(libc::SIGINT), "SIGINT");
        assert_eq!(name(libc::SIGTERM), "SIGTERM");
        assert_eq!(name(99), "signal 99");
    }
}
