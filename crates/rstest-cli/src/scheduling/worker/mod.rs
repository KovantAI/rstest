use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::path::Path;
#[cfg(unix)]
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};

use crate::scheduling::proto;

mod env;
mod proc;
mod stderr;
#[cfg(unix)]
mod template;
mod transport;
#[cfg(unix)]
pub use template::{drop_if_stale as drop_stale_template, enable as enable_template};

#[cfg(unix)]
use env::apply_shared_worker_env;
use env::build_worker_command;
pub use env::{scrub_secrets, worker_pythonpath, NetworkGuard, WorkerEnv, WorkerQuarantine};
use proc::Proc;
#[cfg(unix)]
use proc::{ensure_fd_headroom, is_fd_exhaustion, Tracked};
use stderr::{format_death_detail, StderrTail};
pub(crate) use stderr::{SeenStartupStderr, StartupStderr};

/// Hard ceiling on the bytes a single [`proto::Event`] may consume off the
/// pipe. The wire is bare, self-describing msgpack (no length framing), so a
/// worker that emits a value whose length prefix claims a giant array/str/map
/// would otherwise drive an unbounded read - a crashed or wedged worker turns
/// into an orchestrator hang, and decode latency stops being predictable.
/// Capping per message keeps worst-case decode work bounded regardless of the
/// bytes on the wire. Legit payloads (even a CollectionDone for a millions-item
/// suite) sit far below this; override via `RSTEST_MAX_MESSAGE_BYTES` for the
/// rare suite that genuinely exceeds it.
const DEFAULT_MAX_MESSAGE_BYTES: usize = 256 * 1024 * 1024;

fn max_message_bytes() -> usize {
    std::env::var("RSTEST_MAX_MESSAGE_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_MAX_MESSAGE_BYTES)
}

/// A `Read` that refuses to yield more than a per-message budget. The budget is
/// reset before each [`EventReader::recv`], so any single event that tries to
/// read past the cap fails fast instead of allocating/looping unbounded. The
/// budget is `Arc<AtomicUsize>` (not a plain field) because the `Deserializer`
/// owns the reader after construction, yet `recv` still needs to reset it - and
/// `EventReader` is moved onto a dedicated reader thread, so the handle must be
/// `Send`.
struct LimitedReader<R> {
    inner: R,
    budget: Arc<AtomicUsize>,
    /// The pipe's fd and the flag [`Worker::kill`] sets. A killed worker's
    /// pipe can stay open (a process its test forked inherits the write end),
    /// so once the flag is set an idle pipe reads as EOF instead of blocking
    /// the reader thread until that process exits.
    #[cfg(unix)]
    abandon: Option<(std::os::fd::RawFd, Arc<AtomicBool>)>,
}

/// How often a blocked read rechecks the abandon flag.
#[cfg(unix)]
const ABANDON_POLL_MS: libc::c_int = 200;

impl<R: Read> Read for LimitedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let allowed = self.budget.load(Ordering::Relaxed);
        if allowed == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "worker event exceeds RSTEST_MAX_MESSAGE_BYTES cap",
            ));
        }
        let cap = buf.len().min(allowed);
        loop {
            // Read first; wait only when the pipe is empty. On unix the pipe is
            // non-blocking (see `EventReader::new`), so a busy worker's events
            // cost one read each instead of a poll and a read.
            match self.inner.read(&mut buf[..cap]) {
                Ok(n) => {
                    self.budget.fetch_sub(n, Ordering::Relaxed);
                    return Ok(n);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if !self.wait_readable()? {
                        return Ok(0);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }
}

impl<R> LimitedReader<R> {
    /// Block until the pipe has data, EOF or an error (true), or until the
    /// worker is abandoned with its pipe still empty (false: the caller reads
    /// that as EOF, see [`LimitedReader::abandon`]).
    #[cfg(unix)]
    fn wait_readable(&self) -> io::Result<bool> {
        if let Some((fd, abandoned)) = &self.abandon {
            loop {
                let mut pfd = libc::pollfd {
                    fd: *fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: one valid pollfd; the fd is owned by `inner`.
                let ready = unsafe { libc::poll(&mut pfd, 1, ABANDON_POLL_MS) };
                if ready > 0 {
                    break; // data, EOF or an error: the read below reports it
                }
                if ready < 0 {
                    let e = io::Error::last_os_error();
                    if e.kind() != io::ErrorKind::Interrupted {
                        return Err(e);
                    }
                } else if abandoned.load(Ordering::Relaxed) {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// Off unix the pipe stays blocking, so a read never returns `WouldBlock`.
    #[cfg(not(unix))]
    fn wait_readable(&self) -> io::Result<bool> {
        Ok(true)
    }
}

/// Transport: a pair of anonymous OS pipes per worker (POSIX pipes on unix,
/// CreatePipe handles on Windows), never stdio (D4: fd 0/1/2 stay free). The
/// child gets its endpoints as numeric argv: fds on unix, HANDLEs on Windows.
pub struct Worker {
    proc: Proc,
    cmd_w: File,
    reader: Option<EventReader>,
    /// Tail of the worker's stderr, kept so a worker that dies can say why
    /// (see [`Worker::death_detail`]). `None` when stderr isn't ours to read:
    /// passthrough mode (inherited) and fork-prewarmed workers.
    stderr: Option<StderrTail>,
    /// When `Shutdown` was first sent. A reparented worker's exit timeout runs
    /// from here, so a wind-down that sends every Shutdown and then waits the
    /// workers one by one shares one deadline instead of stacking N of them.
    shutdown_sent: Option<std::time::Instant>,
    /// Set by [`Worker::kill`]: a SIGKILL death is then ours (the hang
    /// watchdog), not the out-of-memory killer.
    killed: bool,
    /// Shared with the event reader: set on kill so the reader stops waiting
    /// for an EOF a leftover grandchild may hold off forever.
    abandoned: Arc<AtomicBool>,
}

/// Upper bound on waiting for the zygote's pid report. The zygote only imports
/// the vendored pytest core and forks (no collection), so this is generous; it
/// exists so a wedged interpreter start (a hanging `sitecustomize`, say) fails
/// the run with a diagnostic instead of hanging it before any watchdog exists.
#[cfg(unix)]
const ZYGOTE_REPORT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// The read half of a worker's event pipe, split off from [`Worker`] so a
/// reader thread can own it while the orchestrator keeps the write half.
pub struct EventReader {
    events: rmp_serde::Deserializer<rmp_serde::decode::ReadReader<BufReader<LimitedReader<File>>>>,
    /// Per-message read budget, reset before every [`recv`] (see
    /// [`LimitedReader`]).
    budget: Arc<AtomicUsize>,
    cap: usize,
    /// Whether any event arrived yet: an EOF before the first one means the
    /// worker died during startup (a broken interpreter, a missing import).
    received: bool,
    /// The worker's held-back startup stderr (pool workers only), released as
    /// soon as an event shows the worker got past startup into running tests.
    startup: Option<Arc<StartupStderr>>,
}

impl EventReader {
    fn new(evt_r: File, abandoned: Arc<AtomicBool>) -> Self {
        let cap = max_message_bytes();
        let budget = Arc::new(AtomicUsize::new(cap));
        #[cfg(unix)]
        let abandon = {
            let fd = std::os::fd::AsRawFd::as_raw_fd(&evt_r);
            // Non-blocking, so `LimitedReader::read` tries the read first and
            // polls only on an empty pipe. Our end only: the worker's write end
            // is a separate open file and stays blocking.
            // SAFETY: fcntl on a valid fd we own.
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFL);
                if flags >= 0 {
                    libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                }
            }
            Some((fd, abandoned))
        };
        #[cfg(not(unix))]
        let _ = abandoned;
        let reader = LimitedReader {
            inner: evt_r,
            budget: Arc::clone(&budget),
            #[cfg(unix)]
            abandon,
        };
        EventReader {
            events: rmp_serde::Deserializer::new(BufReader::new(reader)),
            budget,
            cap,
            received: false,
            startup: None,
        }
    }

    /// Block for the next msgpack [`proto::Event`] from the worker. Each call
    /// refreshes the read budget so the cap applies per message, not per stream.
    pub fn recv(&mut self) -> Result<proto::Event> {
        use serde::Deserialize;
        self.budget.store(self.cap, Ordering::Relaxed);
        match proto::Event::deserialize(&mut self.events) {
            Ok(ev) => {
                self.received = true;
                if let Some(startup) = &self.startup {
                    if StartupStderr::ends_startup(&ev) {
                        startup.release(&mut io::stderr());
                    }
                }
                Ok(ev)
            }
            // A clean EOF at a message boundary is the worker going away, not a
            // protocol fault: say that instead of msgpack's "failed to fill
            // whole buffer".
            Err(rmp_serde::decode::Error::InvalidMarkerRead(e))
                if e.kind() == io::ErrorKind::UnexpectedEof =>
            {
                Err(anyhow::anyhow!(if self.received {
                    "its event pipe closed (the process exited)"
                } else {
                    "exited during startup, before sending any event"
                }))
            }
            Err(e) => Err(anyhow::Error::new(e).context("reading worker event")),
        }
    }
}

/// How long [`Worker::death_detail`] waits for a dying worker to exit, and
/// then for its stderr to drain. Short: it runs on the event loop.
const DEATH_GRACE: Duration = Duration::from_millis(250);

/// What the worker's stdout/stdin look like. The protocol always rides
/// dedicated pipes, so stdio is free to be either suppressed (we render)
/// or inherited (pytest renders: --co, -s, --pdb).
#[derive(Clone, Copy, PartialEq)]
pub enum Stdio {
    /// Suppress worker stdio; the orchestrator renders output itself.
    Null,
    /// Let the worker inherit stdio so pytest renders directly (`--co`, `-s`,
    /// `--pdb`).
    Inherit,
}

impl Worker {
    /// Spawn a worker with its stdio suppressed (the common case; the
    /// orchestrator renders output). `worker` is `(index, count)` in a pool,
    /// or `None` for the lone single-worker session.
    pub fn spawn(python: &Path, worker: Option<(usize, usize)>, env: &WorkerEnv) -> Result<Self> {
        Self::spawn_with_io(python, worker, Stdio::Null, env)
    }

    /// Spawn a worker, choosing whether its stdio is suppressed or inherited
    /// (see [`Stdio`]). Sets up the two dedicated pipes and the child's
    /// per-run environment.
    pub fn spawn_with_io(
        python: &Path,
        worker: Option<(usize, usize)>,
        io: Stdio,
        env: &WorkerEnv,
    ) -> Result<Self> {
        Self::spawn_inner(python, worker, io, env, None)
    }

    /// [`Worker::spawn_with_io`], optionally holding back startup stderr
    /// against the pool's shared `seen` set (see [`StartupStderr`]).
    fn spawn_inner(
        python: &Path,
        worker: Option<(usize, usize)>,
        io: Stdio,
        env: &WorkerEnv,
        seen: Option<&SeenStartupStderr>,
    ) -> Result<Self> {
        // cmd: parent writes -> child reads; evt: child writes -> parent reads.
        let cmd = transport::pipe()?;
        let evt = transport::pipe()?;
        transport::prepare_parent_end(cmd.write.raw())?;
        transport::prepare_parent_end(evt.read.raw())?;
        transport::prepare_child_end(cmd.read.raw())?;
        transport::prepare_child_end(evt.write.raw())?;

        let mut command =
            build_worker_command(python, worker, io, env, cmd.read.raw(), evt.write.raw());
        let mut child = command
            .spawn()
            .with_context(|| format!("spawning worker: {}", python.display()))?;
        let startup = seen.map(|seen| Arc::new(StartupStderr::new(Arc::clone(seen))));
        let stderr = child.stderr.take().map(|e| StderrTail::capture(e, startup));

        // Close the child's ends in the parent or EOF detection breaks
        // (Endpoint::drop calls transport::close). The parent ends become
        // Files, which own the raw endpoint from here on.
        drop(cmd.read);
        drop(evt.write);
        let cmd_w = transport::into_file(cmd.write.into_raw());
        let evt_r = transport::into_file(evt.read.into_raw());
        let abandoned = Arc::new(AtomicBool::new(false));
        let mut reader = EventReader::new(evt_r, Arc::clone(&abandoned));
        reader.startup = stderr.as_ref().and_then(|t| t.startup.clone());
        Ok(Self {
            proc: Proc::Owned(child),
            cmd_w,
            reader: Some(reader),
            stderr,
            shutdown_sent: None,
            killed: false,
            abandoned,
        })
    }

    /// Spawn a pool of `n` workers with stdio suppressed. When `fork_prewarm` is
    /// set (Unix only) the workers are forked off one warm zygote that imports
    /// the vendored pytest core a single time; otherwise each is an independent
    /// `python -m rstest_worker` process (the portable path). Either way the
    /// caller drives the returned workers identically (send a session command,
    /// attach a reader). Respawn-after-crash always uses the plain per-worker
    /// [`Worker::spawn`], so this covers only the initial pool.
    pub fn spawn_pool(
        python: &Path,
        n: usize,
        env: &WorkerEnv,
        fork_prewarm: bool,
    ) -> Result<Vec<Self>> {
        // One startup-stderr set per pool: a startup error every worker hits
        // the same way prints once, not n times.
        let seen = SeenStartupStderr::default();
        #[cfg(unix)]
        if Self::prewarms(fork_prewarm, n) {
            // `--watch --fork-pool=app`: fork off the session's template server.
            if let Some(result) = template::fork_pool(python, n, env, &seen) {
                return result;
            }
            ensure_fd_headroom(n);
            match Self::spawn_forked_pool(python, n, env, &seen) {
                // The zygote holds both ends of all 3n pipes at once (~6n fds,
                // vs ~3n for plain spawns, which close each worker's child ends
                // as they go), so it can hit the fd limit where the plain path
                // still fits: fall back to plain spawns rather than failing.
                Err(e) if is_fd_exhaustion(&e) => {}
                result => return result,
            }
        }
        #[cfg(not(unix))]
        let _ = fork_prewarm;
        // Plain spawns hold ~3 fds per worker (command, event, stderr pipes),
        // under the zygote's ~6n, so the same headroom covers them.
        #[cfg(unix)]
        ensure_fd_headroom(n);
        (0..n)
            .map(|idx| Self::spawn_inner(python, Some((idx, n)), Stdio::Null, env, Some(&seen)))
            .collect()
    }

    /// Whether [`Worker::spawn_pool`] with these arguments tries to fork off a
    /// zygote (Unix only, and only for a non-empty pool). It may still fall
    /// back to plain spawns; see [`Worker::is_forked`] for what happened.
    #[cfg(unix)]
    fn prewarms(fork_prewarm: bool, n: usize) -> bool {
        fork_prewarm && n > 0
    }

    /// Whether this worker was actually forked off a zygote (vs spawned).
    pub fn is_forked(&self) -> bool {
        match self.proc {
            Proc::Owned(_) => false,
            #[cfg(unix)]
            Proc::Reparented(_) => true,
        }
    }

    /// Send one msgpack [`proto::Command`] down the worker's command pipe.
    pub fn send(&mut self, cmd: &proto::Command) -> Result<()> {
        if matches!(cmd, proto::Command::Shutdown) && self.shutdown_sent.is_none() {
            self.shutdown_sent = Some(std::time::Instant::now());
        }
        let buf = rmp_serde::encode::to_vec_named(cmd)?;
        self.cmd_w.write_all(&buf)?;
        self.cmd_w.flush()?;
        Ok(())
    }

    /// The worker process's pid: the child's for a spawned worker, the tracked
    /// one for a forked worker (`None` once it is known to have exited).
    pub fn pid(&self) -> Option<u32> {
        match &self.proc {
            Proc::Owned(child) => Some(child.id()),
            #[cfg(unix)]
            Proc::Reparented(t) => t.map(|t| t.pid),
        }
    }

    /// Detach the event stream (for a dedicated reader thread). Errors if the
    /// reader was already taken (would otherwise be a double-detach bug).
    pub fn take_reader(&mut self) -> Result<EventReader> {
        self.reader.take().context("event reader already detached")
    }

    /// Block for the next event on the still-attached reader. Errors if the
    /// reader was detached via [`Worker::take_reader`].
    pub fn recv(&mut self) -> Result<proto::Event> {
        let res = self
            .reader
            .as_mut()
            .context("event reader was detached; recv is unavailable after take_reader")?
            .recv();
        res.map_err(|e| self.explain_failure(e))
    }

    /// `e` (this worker's failed event stream) with [`Worker::death_detail`]
    /// appended, so the error names why the worker went away.
    pub fn explain_failure(&mut self, e: anyhow::Error) -> anyhow::Error {
        let detail = self.death_detail();
        if detail.is_empty() {
            e
        } else {
            anyhow::anyhow!("{e:#}{detail}")
        }
    }

    /// Why a worker whose event stream just failed went away: its exit status
    /// (when it exits within a short grace) and the last lines it wrote to
    /// stderr. Empty when neither is known. Call it before [`Worker::reap`],
    /// which kills first and would report that kill as the cause.
    pub fn death_detail(&mut self) -> String {
        let status = self.proc.exit_status_within(DEATH_GRACE);
        // The stderr pipe drains after the exit; give the forwarder the same
        // grace to reach EOF so the last lines (the actual error) are in.
        let tail = self.stderr.as_ref().map_or_else(Vec::new, |t| {
            t.snapshot(if status.is_some() {
                DEATH_GRACE
            } else {
                Duration::ZERO
            })
        });
        format_death_detail(status, &tail, self.killed)
    }

    /// Ask the worker to exit cleanly (send `Shutdown`, then reap it).
    pub fn shutdown(mut self) -> Result<()> {
        self.send(&proto::Command::Shutdown)?;
        self.proc.wait(self.shutdown_sent);
        Ok(())
    }

    /// Hard-kill the worker process (hang watchdog). The reader thread
    /// sees EOF and the normal crash machinery takes over.
    pub fn kill(&mut self) {
        self.killed = true;
        self.proc.kill();
        self.abandoned.store(true, Ordering::Relaxed);
    }

    /// Wait for the worker process to exit (after a Shutdown was sent).
    pub fn wait(mut self) -> Result<()> {
        self.proc.wait(self.shutdown_sent);
        Ok(())
    }

    /// Kill (if still running) and reap the child in place. Unlike [`Worker::wait`]
    /// this borrows `&mut self`, so a state slot that must stay in the pool's vec
    /// (marked dead, awaiting end-of-run cleanup) can be reaped immediately rather
    /// than lingering as an orphan / `<defunct>` zombie until then. Idempotent: a
    /// later `wait()` on the already-reaped child returns the cached `ExitStatus`
    /// (`std::process::Child::wait` stores it on first success and never calls
    /// `waitpid` again), so the end-of-run cleanup double-wait is safe.
    pub fn reap(&mut self) {
        self.proc.reap();
    }
}

#[cfg(unix)]
impl Worker {
    /// Fork-prewarm `n` workers off one warm zygote (see [`Worker::spawn_pool`]).
    /// The orchestrator creates every pipe, spawns the zygote passing all child
    /// endpoints via argv, and reads back the forked child pids. Each child is
    /// reparented to init when the zygote exits, so its [`Proc`] is
    /// `Reparented(pid)` — killable by signal, reaped by init.
    fn spawn_forked_pool(
        python: &Path,
        n: usize,
        env: &WorkerEnv,
        seen: &SeenStartupStderr,
    ) -> Result<Vec<Self>> {
        // One cmd, evt and stderr pipe per worker, plus a report pipe the
        // zygote uses to hand the forked child pids back. Each worker's own
        // stderr pipe goes through the pool's startup dedupe and keeps a tail
        // for its death detail, as a spawned worker's does.
        let mut cmds = Vec::with_capacity(n);
        let mut evts = Vec::with_capacity(n);
        let mut errs = Vec::with_capacity(n);
        for _ in 0..n {
            cmds.push(transport::pipe()?);
            evts.push(transport::pipe()?);
            errs.push(transport::pipe()?);
        }
        let mut report = transport::pipe()?;
        // Held open until every worker's identity is recorded: the zygote blocks
        // on it, staying the workers' parent so none of their pids can be
        // recycled before `Tracked::capture` has seen them.
        let mut release = transport::pipe()?;

        // Parent keeps: each cmd write, each evt read, the report read — all
        // CLOEXEC so they never leak into the zygote (leaked evt-write ends would
        // defeat per-worker EOF/crash detection). Child ends inherit as-is.
        for c in &cmds {
            transport::prepare_parent_end(c.write.raw())?;
            transport::prepare_child_end(c.read.raw())?;
        }
        for e in evts.iter().chain(&errs) {
            transport::prepare_parent_end(e.read.raw())?;
            transport::prepare_child_end(e.write.raw())?;
        }
        transport::prepare_parent_end(report.read.raw())?;
        transport::prepare_child_end(report.write.raw())?;
        transport::prepare_parent_end(release.write.raw())?;
        transport::prepare_child_end(release.read.raw())?;

        // argv: --fork-pool <n> <report_write_fd> <release_read_fd> <cmd0> <evt0> <err0> ...
        // where cmd_i is the worker's command-READ end, evt_i its event-WRITE
        // end and err_i its stderr-WRITE end (matching _fork_pool in
        // python/rstest_worker/__main__.py).
        let mut command = Command::new(python);
        command.args([
            "-m",
            "rstest_worker",
            "--fork-pool",
            &n.to_string(),
            &report.write.raw().to_string(),
            &release.read.raw().to_string(),
        ]);
        for i in 0..n {
            command.arg(cmds[i].read.raw().to_string());
            command.arg(evts[i].write.raw().to_string());
            command.arg(errs[i].write.raw().to_string());
        }
        apply_shared_worker_env(&mut command, n, env);
        // Same stdio as a plain non-passthrough worker (see build_worker_command):
        // stdout is rendered Rust-side, and stdin must not be inherited because
        // `--watch` keeps a thread blocked reading it for `q`. The zygote's
        // own stderr is inherited; each forked worker swaps in its own pipe.
        command
            .stdout(std::process::Stdio::null())
            .stdin(std::process::Stdio::null());

        let mut zygote = command
            .spawn()
            .with_context(|| format!("spawning worker zygote: {}", python.display()))?;

        // Close the child ends in the parent so EOF detection works and no
        // endpoint leaks; the parent ends become owned Files below.
        for c in &mut cmds {
            c.read.close_now();
        }
        for e in evts.iter_mut().chain(&mut errs) {
            e.write.close_now();
        }
        report.write.close_now();
        release.read.close_now();

        // Read the forked child pids (newline-separated) off the report pipe.
        // Bounded: this runs before the pool's event loop and hang watchdog, so
        // an unbounded read would hang the run silently on a wedged zygote.
        let report_r = transport::into_file(report.read.take_raw());
        let pid_text = match read_with_timeout(report_r, ZYGOTE_REPORT_TIMEOUT) {
            Ok(text) => text,
            Err(e) => {
                // Killing the zygote also ends any child it already forked:
                // those see EOF on their command pipe once our write ends drop.
                let _ = zygote.kill();
                let _ = zygote.wait();
                return Err(e).context("reading forked worker pids from zygote");
            }
        };
        let pids = match parse_pid_report(&pid_text, n) {
            Ok(pids) => pids,
            Err(e) => {
                // Reap the zygote (it IS our child) so a bad report can't leave
                // it a zombie; it is blocked on the release pipe, so kill it.
                let _ = zygote.kill();
                let _ = zygote.wait();
                return Err(e);
            }
        };
        // Record identities while the zygote is still every worker's parent,
        // then release it: it exits and the workers reparent to init.
        let tracked: Vec<_> = pids.iter().map(|&pid| Tracked::capture(pid)).collect();
        release.write.close_now();
        let _ = zygote.wait();

        let mut workers = Vec::with_capacity(n);
        for (i, tracked) in tracked.into_iter().enumerate() {
            let cmd_w = transport::into_file(cmds[i].write.take_raw());
            let evt_r = transport::into_file(evts[i].read.take_raw());
            let err_r = transport::into_file(errs[i].read.take_raw());
            let startup = Arc::new(StartupStderr::new(Arc::clone(seen)));
            let stderr = StderrTail::capture(err_r, Some(startup));
            let abandoned = Arc::new(AtomicBool::new(false));
            let mut reader = EventReader::new(evt_r, Arc::clone(&abandoned));
            reader.startup = stderr.startup.clone();
            workers.push(Self {
                proc: Proc::Reparented(tracked),
                cmd_w,
                reader: Some(reader),
                stderr: Some(stderr),
                shutdown_sent: None,
                killed: false,
                abandoned,
            });
        }
        Ok(workers)
    }
}

/// Read `file` to EOF as UTF-8, failing if EOF doesn't arrive within `timeout`.
#[cfg(unix)]
fn read_with_timeout(mut file: std::fs::File, timeout: std::time::Duration) -> Result<String> {
    use std::io::Read;
    use std::os::fd::AsRawFd;

    let deadline = std::time::Instant::now() + timeout;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            anyhow::bail!("timed out after {}s", timeout.as_secs());
        }
        let mut pfd = libc::pollfd {
            fd: file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = remaining.as_millis().min(libc::c_int::MAX as u128) as libc::c_int;
        // SAFETY: `pfd` is one valid pollfd for the duration of the call.
        let ready = unsafe { libc::poll(&mut pfd, 1, ms.max(1)) };
        if ready < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err.into());
        }
        if ready == 0 {
            continue;
        }
        match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(k) => buf.extend_from_slice(&chunk[..k]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(String::from_utf8(buf)?)
}

/// Parse the zygote's newline-separated pid report, requiring exactly `n` pids.
#[cfg(unix)]
fn parse_pid_report(text: &str, n: usize) -> Result<Vec<u32>> {
    let pids: Vec<u32> = text
        .split_whitespace()
        .map(|s| s.parse::<u32>())
        .collect::<Result<_, _>>()
        .with_context(|| format!("parsing zygote pid report {text:?}"))?;
    if pids.len() != n {
        anyhow::bail!("zygote reported {} worker pids, expected {n}", pids.len());
    }
    Ok(pids)
}

#[cfg(test)]
mod tests {
    use super::env::{build_worker_command, WorkerEnv};
    use super::stderr::{
        format_death_detail, forward_stderr, StartupStderr, STDERR_TAIL_LINES,
        STDERR_TAIL_LINE_BYTES,
    };
    use super::transport::Endpoint;
    use super::{transport, EventReader};
    use super::{LimitedReader, Stdio};
    use crate::scheduling::proto;
    use serde::Deserialize;
    use std::collections::HashMap;
    use std::collections::VecDeque;
    use std::io;
    use std::io::{BufReader, Cursor, Read};
    use std::path::Path;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::sync::Mutex;

    /// The budget is a hard ceiling: once exhausted, reads fail instead of
    /// draining the underlying source (which is what bounds decode work).
    #[test]
    fn limited_reader_stops_at_budget() {
        let budget = Arc::new(AtomicUsize::new(10));
        let mut r = LimitedReader {
            inner: Cursor::new(vec![0u8; 1000]),
            budget: Arc::clone(&budget),
            #[cfg(unix)]
            abandon: None,
        };
        let mut sink = Vec::new();
        // read_to_end surfaces the cap as an error after exactly 10 bytes.
        let err = r.read_to_end(&mut sink).unwrap_err();
        assert_eq!(sink.len(), 10);
        assert_eq!(budget.load(Ordering::Relaxed), 0);
        assert!(
            err.to_string().contains("RSTEST_MAX_MESSAGE_BYTES"),
            "{err}"
        );
    }

    /// Decode an event through the same LimitedReader path recv() uses: a frame
    /// larger than the budget is rejected fast, never read to completion.
    #[test]
    fn oversized_event_is_rejected_not_read_to_completion() {
        // A legit-but-large event: a Stopped with 50k unrun indices.
        let big = proto::Event::Stopped {
            unrun: (0..50_000u64).collect(),
        };
        let bytes = rmp_serde::encode::to_vec_named(&big).unwrap();
        assert!(bytes.len() > 1024, "frame should be large: {}", bytes.len());

        let decode_with = |cap: usize| {
            let budget = Arc::new(AtomicUsize::new(cap));
            let reader = LimitedReader {
                inner: Cursor::new(bytes.clone()),
                budget,
                #[cfg(unix)]
                abandon: None,
            };
            let mut de = rmp_serde::Deserializer::new(BufReader::new(reader));
            proto::Event::deserialize(&mut de)
        };

        // Tiny cap trips before the frame is fully read.
        assert!(decode_with(64).is_err());
        // Ample cap decodes the exact same bytes fine.
        assert!(decode_with(bytes.len() + 1).is_ok());
    }

    /// A quiet baseline WorkerEnv (no doctor / timeout / debug / stream).
    #[test]
    fn forward_stderr_copies_bytes_and_keeps_a_bounded_tail() {
        let long = "x".repeat(STDERR_TAIL_LINE_BYTES + 50);
        let mut input = String::new();
        for i in 0..STDERR_TAIL_LINES + 3 {
            input.push_str(&format!("line {i}\n\n"));
        }
        input.push_str(&long);
        input.push_str("\nno trailing newline");
        let tail = Mutex::new(VecDeque::new());
        let mut out = Vec::new();
        forward_stderr(io::Cursor::new(input.clone()), &mut out, &tail, None);
        // Everything is forwarded verbatim, blank lines included.
        assert_eq!(out, input.as_bytes());
        let tail: Vec<String> = tail.into_inner().unwrap().into();
        assert_eq!(tail.len(), STDERR_TAIL_LINES, "{tail:?}");
        // Blank lines are skipped, the oldest dropped, long lines cut.
        assert!(tail.iter().all(|l| !l.trim().is_empty()));
        assert_eq!(tail.last().unwrap(), "no trailing newline");
        assert_eq!(tail[tail.len() - 2].len(), STDERR_TAIL_LINE_BYTES);
        assert!(!tail.iter().any(|l| l == "line 0"));
    }

    #[test]
    fn identical_startup_stderr_from_a_pool_prints_once() {
        let seen = super::stderr::SeenStartupStderr::default();
        let err = "ERROR: usage: rstest [options]\nrstest: error: unrecognized arguments: --x\n";
        let mut out = Vec::new();
        for _ in 0..3 {
            let startup = StartupStderr::new(Arc::clone(&seen));
            let tail = Mutex::new(VecDeque::new());
            forward_stderr(io::Cursor::new(err), &mut out, &tail, Some(&startup));
            // The tail still sees every line, for death_detail.
            assert_eq!(tail.into_inner().unwrap().len(), 2);
        }
        assert_eq!(String::from_utf8(out).unwrap(), err);

        // A worker whose startup text differs still prints its own.
        let startup = StartupStderr::new(Arc::clone(&seen));
        let mut out = Vec::new();
        let tail = Mutex::new(VecDeque::new());
        forward_stderr(
            io::Cursor::new("other error\n"),
            &mut out,
            &tail,
            Some(&startup),
        );
        assert_eq!(out, b"other error\n");
    }

    #[test]
    fn startup_stderr_goes_live_once_tests_run_and_is_never_deduped_after() {
        let seen = super::stderr::SeenStartupStderr::default();
        let mut out = Vec::new();
        for _ in 0..2 {
            let startup = StartupStderr::new(Arc::clone(&seen));
            startup.forward(b"held\n", &mut out);
            assert!(out.is_empty() || out.ends_with(b"live\n"));
            // Running tests: what was held prints verbatim, then lines go
            // straight through, and nothing is left for EOF to dedupe.
            startup.release(&mut out);
            startup.forward(b"live\n", &mut out);
            startup.finish(&mut out);
            assert!(!startup.holding());
        }
        assert_eq!(String::from_utf8(out).unwrap(), "held\nlive\nheld\nlive\n");
    }

    #[test]
    fn startup_stderr_past_the_hold_cap_is_printed_and_goes_live() {
        let startup = StartupStderr::new(super::stderr::SeenStartupStderr::default());
        let mut out = Vec::new();
        let big = vec![b'x'; super::stderr::STARTUP_HOLD_BYTES + 1];
        startup.forward(&big, &mut out);
        assert_eq!(out.len(), big.len());
        assert!(!startup.holding());
        startup.forward(b"next\n", &mut out);
        assert!(out.ends_with(b"next\n"));
    }

    #[test]
    fn only_test_activity_ends_startup() {
        assert!(StartupStderr::ends_startup(&proto::Event::ItemStart {
            index: 0,
            timeout: None,
        }));
        assert!(StartupStderr::ends_startup(&proto::Event::ItemDone {
            index: 0
        }));
        // A collection_done rides even a "not found" usage error (pytest sends
        // it from a finally), and done ends every failed startup.
        assert!(!StartupStderr::ends_startup(&proto::Event::Done {
            exitstatus: 4,
            peak_rss: None,
            imported: vec![],
            sys_path: vec![],
            coverage: false,
            rewrite: vec![],
            env: vec![],
        }));
    }

    #[test]
    fn format_death_detail_renders_status_and_tail() {
        assert_eq!(format_death_detail(None, &[], false), "");
        let tail = vec![
            "Traceback".to_string(),
            "ModuleNotFoundError: x".to_string(),
        ];
        assert_eq!(
            format_death_detail(None, &tail, false),
            "\n  last lines of its stderr:\n    Traceback\n    ModuleNotFoundError: x"
        );
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            use std::process::ExitStatus;
            // Raw wait statuses: exit code 2 is 2 << 8; signal 9 is 9.
            let exited = ExitStatus::from_raw(2 << 8);
            assert_eq!(
                format_death_detail(Some(exited), &[], false),
                "\n  exited with code 2"
            );
            let killed = ExitStatus::from_raw(9);
            // A SIGKILL nobody here sent: name the likely OOM kill.
            assert_eq!(
                format_death_detail(Some(killed), &[], false),
                "\n  killed by signal 9 (SIGKILL: likely the out-of-memory killer; lower -n, \
                 or let -n auto size the pool by memory)"
            );
            // The watchdog's own kill: no OOM guess.
            assert_eq!(
                format_death_detail(Some(killed), &[], true),
                "\n  killed by signal 9"
            );
            // Another signal is never called an OOM kill.
            assert_eq!(
                format_death_detail(Some(ExitStatus::from_raw(15)), &[], false),
                "\n  killed by signal 15"
            );
        }
    }

    #[test]
    fn eof_before_and_after_the_first_event_reads_as_an_exit() {
        let pipe = transport::pipe().expect("pipe");
        let mut reader = EventReader::new(
            transport::into_file(pipe.read.into_raw()),
            Arc::new(AtomicBool::new(false)),
        );
        drop(pipe.write);
        let err = format!("{:#}", reader.recv().unwrap_err());
        assert_eq!(err, "exited during startup, before sending any event");
        reader.received = true;
        let err = format!("{:#}", reader.recv().unwrap_err());
        assert_eq!(err, "its event pipe closed (the process exited)");
    }

    /// A killed worker's pipe can stay open (a process its test forked holds
    /// the write end): once abandoned, the blocked reader returns an exit
    /// instead of waiting for that process.
    #[cfg(unix)]
    #[test]
    fn an_abandoned_reader_returns_while_the_write_end_is_still_open() {
        let pipe = transport::pipe().expect("pipe");
        let abandoned = Arc::new(AtomicBool::new(false));
        let mut reader = EventReader::new(
            transport::into_file(pipe.read.into_raw()),
            Arc::clone(&abandoned),
        );
        reader.received = true;
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(format!("{:#}", reader.recv().unwrap_err()));
        });
        assert!(rx
            .recv_timeout(std::time::Duration::from_millis(500))
            .is_err());
        abandoned.store(true, Ordering::Relaxed);
        let err = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("reader still blocked after abandon");
        assert_eq!(err, "its event pipe closed (the process exited)");
        drop(pipe.write); // held open until here, as the leftover process would
    }

    /// The read end is non-blocking: an empty pipe waits (no busy loop, no
    /// spurious EOF) until the worker writes, and frames batched into one
    /// write (a test's reports and its `item_done`) decode one by one.
    #[cfg(unix)]
    #[test]
    fn a_nonblocking_reader_waits_for_data_and_splits_batched_frames() {
        use std::io::Write;
        let pipe = transport::pipe().expect("pipe");
        let mut reader = EventReader::new(
            transport::into_file(pipe.read.into_raw()),
            Arc::new(AtomicBool::new(false)),
        );
        let mut w = transport::into_file(pipe.write.into_raw());
        let frame = |i: u64| {
            rmp_serde::to_vec_named(
                &serde_json::json!({"kind": "item_done", "payload": {"index": i}}),
            )
            .unwrap()
        };
        let batch = [frame(1), frame(2)].concat();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            w.write_all(&batch).unwrap();
            w
        });
        for want in [1, 2] {
            match reader.recv().expect("event") {
                proto::Event::ItemDone { index } => assert_eq!(index, want),
                other => panic!("unexpected {other:?}"),
            }
        }
        drop(writer.join().unwrap()); // EOF at a frame boundary: the worker left
        assert!(reader.recv().is_err());
    }

    /// A worker that dies at startup (here: a fake interpreter that prints an
    /// error and exits 3) is reported with its exit code and its stderr.
    #[cfg(unix)]
    #[test]
    fn a_worker_that_dies_at_startup_names_its_error() {
        let dir = std::env::temp_dir().join(format!("rstest-dead-worker-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("python");
        crate::test_env::write_executable(
            &fake,
            "#!/bin/sh\necho 'Traceback (most recent call last):' >&2\n\
             echo \"ModuleNotFoundError: No module named 'exceptiongroup'\" >&2\nexit 3\n",
        );
        let mut worker = Worker::spawn(&fake, None, &base_env()).expect("spawn");
        let err = format!("{:#}", worker.recv().unwrap_err());
        worker.reap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            err.starts_with("exited during startup, before sending any event"),
            "{err}"
        );
        assert!(err.contains("exited with code 3"), "{err}");
        assert!(err.contains("No module named 'exceptiongroup'"), "{err}");
    }

    #[test]
    fn network_guard_env_reaches_the_worker() {
        let envs = |network: Option<super::env::NetworkGuard>| {
            let mut cmd = Command::new("true");
            super::env::apply_network_env(
                &mut cmd,
                &WorkerEnv {
                    network,
                    ..base_env()
                },
            );
            cmd.get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .collect::<std::collections::HashMap<_, _>>()
        };
        assert!(envs(None).is_empty());
        let e = envs(Some(super::env::NetworkGuard {
            allow: vec!["postgres".into(), "10.0.0.0/8".into()],
        }));
        assert_eq!(e["RSTEST_NETWORK"].as_deref(), Some("record"));
        assert_eq!(
            e["RSTEST_NETWORK_ALLOW"].as_deref(),
            Some("postgres\n10.0.0.0/8")
        );
        // Never inherited from the caller's environment.
        assert!(super::env::INTERNAL_ENV.contains(&"RSTEST_NETWORK"));
        assert!(super::env::INTERNAL_ENV.contains(&"RSTEST_NETWORK_ALLOW"));
    }

    #[test]
    fn every_internal_env_var_is_documented() {
        // RSTEST_AUTO_QUARANTINE{,_MAX} shipped with environment.md crediting
        // their payload to RSTEST_QUARANTINE. Every variable rstest sets on a
        // worker is named in the reference page as inline code.
        let page = crate::doc_pages::pages()
            .into_iter()
            .find(|(p, _)| p == "docs/reference/environment.md")
            .expect("environment.md not found")
            .1;
        let missing: Vec<&str> = super::env::INTERNAL_ENV
            .iter()
            .copied()
            .filter(|v| !page.contains(&format!("`{v}`")))
            .collect();
        assert!(
            missing.is_empty(),
            "worker env vars missing from docs/reference/environment.md: {missing:?}"
        );
    }

    pub(super) fn base_env() -> WorkerEnv {
        WorkerEnv {
            run_uid: "uid-1".into(),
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
        }
    }

    fn args_of(c: &Command) -> Vec<String> {
        c.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    fn envs_of(c: &Command) -> HashMap<String, String> {
        c.get_envs()
            .filter_map(|(k, v)| {
                v.map(|v| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.to_string_lossy().into_owned(),
                    )
                })
            })
            .collect()
    }

    #[test]
    fn workers_are_told_the_orchestrator_version() {
        // Both spawn paths: a worker refuses a different rstest version.
        let cmd = build_worker_command(Path::new("python3"), None, Stdio::Null, &base_env(), 3, 4);
        assert_eq!(
            envs_of(&cmd)[super::env::ORCHESTRATOR_VERSION_ENV],
            env!("CARGO_PKG_VERSION")
        );
        #[cfg(unix)]
        {
            let mut zygote = Command::new("python3");
            super::env::apply_shared_worker_env(&mut zygote, 2, &base_env());
            assert_eq!(
                envs_of(&zygote)[super::env::ORCHESTRATOR_VERSION_ENV],
                env!("CARGO_PKG_VERSION")
            );
        }
    }

    #[test]
    fn worker_version_file_matches_the_cargo_version() {
        // A release bump that misses python/rstest_worker/_version.py would
        // make every worker refuse the new orchestrator.
        let src = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../python/rstest_worker/_version.py"
        ));
        let want = format!("__version__ = \"{}\"", env!("CARGO_PKG_VERSION"));
        assert!(src.contains(&want), "_version.py must hold {want}");
    }

    #[test]
    fn build_command_default_run_has_no_debug_or_stream_env() {
        let cmd = build_worker_command(Path::new("python3"), None, Stdio::Null, &base_env(), 3, 4);
        // Plain argv: no `-X frozen_modules=off`, the two fds passed through.
        assert_eq!(args_of(&cmd), ["-m", "rstest_worker", "3", "4"]);
        let envs = envs_of(&cmd);
        assert_eq!(envs["RSTEST_RUN_UID"], "uid-1");
        // Lone worker, send_ids false → "0".
        assert_eq!(envs["RSTEST_SEND_IDS"], "0");
        for absent in [
            "RSTEST_DEBUGPY_PORT",
            "RSTEST_STREAM_OUTPUT",
            "RSTEST_DOCTOR",
            "RSTEST_TIMEOUT",
            "RSTEST_LEAKCHECK",
            "RSTEST_DEAD_MASTER_SCAN",
            "RSTEST_WORKER_ID",
        ] {
            assert!(!envs.contains_key(absent), "unexpected {absent}");
        }
    }

    #[test]
    fn build_command_debug_prepends_frozen_modules_and_sets_port() {
        let mut env = base_env();
        env.debug_port = Some("5678".into());
        let cmd = build_worker_command(Path::new("python3"), None, Stdio::Inherit, &env, 3, 4);
        // The interpreter flag must precede `-m`.
        assert_eq!(
            args_of(&cmd),
            ["-X", "frozen_modules=off", "-m", "rstest_worker", "3", "4"]
        );
        assert_eq!(envs_of(&cmd)["RSTEST_DEBUGPY_PORT"], "5678");
    }

    #[test]
    fn build_command_stream_output_sets_env() {
        let mut env = base_env();
        env.stream_output = true;
        let cmd = build_worker_command(Path::new("python3"), None, Stdio::Null, &env, 3, 4);
        assert_eq!(envs_of(&cmd)["RSTEST_STREAM_OUTPUT"], "1");
        // Still no debug flag when only streaming.
        assert!(!args_of(&cmd).contains(&"-X".to_string()));
    }

    #[test]
    fn build_command_doctor_timeout_leakcheck_envs() {
        let mut env = base_env();
        env.doctor = true;
        env.timeout = Some(1.5);
        env.leakcheck = true;
        env.dead_master_scan = true;
        let cmd = build_worker_command(Path::new("python3"), None, Stdio::Null, &env, 3, 4);
        let envs = envs_of(&cmd);
        assert_eq!(envs["RSTEST_DOCTOR"], "1");
        assert_eq!(envs["RSTEST_TIMEOUT"], "1.5");
        assert_eq!(envs["RSTEST_LEAKCHECK"], "1");
        assert_eq!(envs["RSTEST_DEAD_MASTER_SCAN"], "1");
    }

    #[test]
    fn build_command_maxfail_exemption_envs() {
        // Off by default: a plain run sets neither.
        let cmd = build_worker_command(Path::new("python3"), None, Stdio::Null, &base_env(), 3, 4);
        let envs = envs_of(&cmd);
        assert!(!envs.contains_key("RSTEST_RERUNS"));
        assert!(!envs.contains_key("RSTEST_QUARANTINE"));
        let mut env = base_env();
        env.reruns = true;
        env.quarantine = Some(super::env::WorkerQuarantine {
            file: "^a\\.py::t$\n^b\\.py::.*$".into(),
            auto: "c.py::flap".into(),
            max_pct: 5,
        });
        let cmd = build_worker_command(Path::new("python3"), Some((0, 2)), Stdio::Null, &env, 3, 4);
        let envs = envs_of(&cmd);
        assert_eq!(envs["RSTEST_RERUNS"], "1");
        assert_eq!(envs["RSTEST_QUARANTINE"], "^a\\.py::t$\n^b\\.py::.*$");
        assert_eq!(envs["RSTEST_AUTO_QUARANTINE"], "c.py::flap");
        assert_eq!(envs["RSTEST_AUTO_QUARANTINE_MAX"], "5");
    }

    #[test]
    fn build_command_pool_worker_identity_and_send_ids() {
        // Worker 0 of a pool ships ids and carries the gwN identity.
        let cmd0 = build_worker_command(
            Path::new("python3"),
            Some((0, 4)),
            Stdio::Null,
            &base_env(),
            3,
            4,
        );
        let e0 = envs_of(&cmd0);
        assert_eq!(e0["RSTEST_WORKER_ID"], "gw0");
        assert_eq!(e0["RSTEST_WORKER_COUNT"], "4");
        assert_eq!(e0["RSTEST_SEND_IDS"], "1");
        assert!(e0.contains_key("RSTEST_BASETEMP"));

        // A non-zero pool worker does not ship ids.
        let cmd1 = build_worker_command(
            Path::new("python3"),
            Some((1, 4)),
            Stdio::Null,
            &base_env(),
            3,
            4,
        );
        let e1 = envs_of(&cmd1);
        assert_eq!(e1["RSTEST_WORKER_ID"], "gw1");
        assert_eq!(e1["RSTEST_SEND_IDS"], "0");
    }

    /// Keys the command explicitly removes (`env_remove` shows up in
    /// `get_envs` as a `None` value).
    fn removed_of(cmd: &Command) -> Vec<String> {
        cmd.get_envs()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn build_command_clears_inherited_internal_env() {
        // A lone (-n 0) worker must not inherit RSTEST_WORKER_ID & co. or a
        // stale xdist identity from the caller: each is removed, not left to
        // fall through from the parent environment.
        let cmd = build_worker_command(Path::new("python3"), None, Stdio::Null, &base_env(), 3, 4);
        let removed = removed_of(&cmd);
        for key in super::env::INTERNAL_ENV
            .iter()
            .copied()
            .filter(|k| *k != "RSTEST_SEND_IDS")
            .chain([
                "PYTEST_XDIST_WORKER",
                "PYTEST_XDIST_WORKER_COUNT",
                "PYTEST_XDIST_TESTRUNUID",
            ])
        {
            assert!(removed.iter().any(|r| r == key), "{key} not cleared");
        }
        // User settings and the shared run uid still pass through.
        for kept in ["RSTEST_WORKER_PATH", "RSTEST_MAX_MESSAGE_BYTES"] {
            assert!(
                !removed.iter().any(|r| r == kept),
                "{kept} must stay inherited"
            );
        }
        assert_eq!(envs_of(&cmd)["RSTEST_RUN_UID"], "uid-1");
    }

    #[test]
    fn worker_commands_never_carry_the_remote_cache_token() {
        // Test code runs in these processes; the cache write token must not
        // reach it, on the plain spawn path or the fork-pool zygote.
        let cmd = build_worker_command(Path::new("python3"), None, Stdio::Null, &base_env(), 3, 4);
        assert!(removed_of(&cmd)
            .iter()
            .any(|r| r == "RSTEST_CACHE_REMOTE_TOKEN"));
        #[cfg(unix)]
        {
            let mut zygote = Command::new("python3");
            super::env::apply_shared_worker_env(&mut zygote, 2, &base_env());
            assert!(removed_of(&zygote)
                .iter()
                .any(|r| r == "RSTEST_CACHE_REMOTE_TOKEN"));
        }
    }

    #[test]
    fn build_command_pool_worker_sets_identity_over_cleared_env() {
        // In a pool the identity is cleared and then set: the explicit value
        // wins, and the xdist vars are left for rstest_worker to assign.
        let cmd = build_worker_command(
            Path::new("python3"),
            Some((2, 4)),
            Stdio::Null,
            &base_env(),
            3,
            4,
        );
        let envs = envs_of(&cmd);
        assert_eq!(envs["RSTEST_WORKER_ID"], "gw2");
        assert_eq!(envs["RSTEST_WORKER_COUNT"], "4");
        assert!(!removed_of(&cmd).iter().any(|r| r == "PYTEST_XDIST_WORKER"));
    }

    #[test]
    fn endpoint_into_raw_takes_ownership_without_closing() {
        // A fake, never-opened raw value: raw() reads it, into_raw() hands it
        // off and defuses Drop (no close of an fd we don't own).
        let e = Endpoint::new(0xDEAD_BEEF);
        assert_eq!(e.raw(), 0xDEAD_BEEF);
        assert_eq!(e.into_raw(), 0xDEAD_BEEF);
    }

    #[test]
    fn worker_pythonpath_includes_explicit_override() {
        // The explicit override is pushed first, so it must appear in the joined
        // result. Exercises build_pythonpath directly to avoid mutating the
        // process-global RSTEST_WORKER_PATH (which would race parallel tests).
        let sentinel = "/tmp/rstest-pp-sentinel";
        let pp = super::env::build_pythonpath(Some(sentinel), None);
        assert!(
            pp.contains(sentinel),
            "PYTHONPATH {pp:?} missing explicit override {sentinel:?}"
        );
    }

    // fcntl(F_GETFD) on an fd that was never opened fails with EBADF, driving
    // the parent-end error path. F_SETFD's own failure branch is left uncovered
    // (no way to make GETFD succeed but SETFD fail on the same live fd).
    #[cfg(unix)]
    #[test]
    fn prepare_parent_end_errors_on_a_bad_fd() {
        // A high fd number that is not open in the test process.
        let err = super::transport::prepare_parent_end(1_000_000).unwrap_err();
        assert!(err.to_string().contains("F_GETFD"), "{err}");
    }

    // WorkerEnv / Path already imported at the module top (used by the
    // build_worker_command tests on every platform).
    #[cfg(unix)]
    use super::Worker;
    #[cfg(unix)]
    use std::path::PathBuf;

    /// A repo python that can import pytest + rstest_worker, plus the worker
    /// PYTHONPATH root. None => skip (no suitable interpreter present).
    #[cfg(unix)]
    fn worker_python() -> Option<(PathBuf, PathBuf)> {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)?
            .to_path_buf();
        let worker_path = repo.join("python");
        let candidates = [
            std::env::var("RSTEST_TEST_PYTHON").ok().map(PathBuf::from),
            Some(repo.join(".venv/bin/python")),
        ];
        for cand in candidates.into_iter().flatten() {
            if !cand.exists() {
                continue;
            }
            let ok = std::process::Command::new(&cand)
                .args(["-c", "import pytest, rstest_worker"])
                .env("PYTHONPATH", &worker_path)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if ok {
                return Some((cand, worker_path));
            }
        }
        None
    }

    /// [`worker_python`], with production `worker_pythonpath()` pointed at the
    /// repo package while the returned guard lives. None => skip.
    #[cfg(unix)]
    fn live_python(
        held: &crate::test_env::Held,
    ) -> Option<(PathBuf, crate::test_env::VarGuard<'_>)> {
        let found = worker_python();
        found
            .is_none()
            .then(|| eprintln!("skipping: no python with pytest found"));
        let (python, worker_path) = found?;
        let guard = crate::test_env::set_var(held, "RSTEST_WORKER_PATH", &worker_path);
        Some((python, guard))
    }

    /// Run `f` with a worker-capable python, holding the env lock throughout:
    /// [`worker_python`] and the spawn resolve python via PATH, and the spawn
    /// reads RSTEST_WORKER_PATH. Skips (returns) when no such python exists.
    #[cfg(unix)]
    pub(super) fn with_live_python(f: impl FnOnce(&crate::test_env::Held, &Path)) {
        let held = crate::test_env::lock();
        let found = live_python(&held);
        if let Some((python, _worker_path)) = found {
            f(&held, &python);
        }
    }

    /// A worker's pid: the child's for an owned worker, the tracked one for a
    /// forked worker (None once it has been forgotten).
    #[cfg(unix)]
    pub(super) fn pid_of(w: &Worker) -> Option<u32> {
        match &w.proc {
            super::proc::Proc::Owned(child) => Some(child.id()),
            super::proc::Proc::Reparented(t) => t.map(|t| t.pid),
        }
    }

    /// Whether `pid` still exists. A zombie (killed but un-reaped) still counts
    /// as alive here — signal 0 succeeds until the parent `wait()`s it away.
    #[cfg(unix)]
    pub(super) fn alive(pid: u32) -> bool {
        // SAFETY: signal 0 performs no action; it only probes whether `pid`
        // is a live, signalable process. Touches no memory.
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }

    /// Both pools' respawn arm reaps the old worker with `kill()` + `wait()`
    /// before replacing it: a decode-error respawn can leave the child alive,
    /// and `Child`'s drop neither kills nor waits. After kill+wait the pid must
    /// be GONE (ESRCH) — a `<defunct>` zombie would still answer `kill(pid, 0)`,
    /// so this asserts the reaping `wait()`, not merely the `kill()`.
    #[cfg(unix)]
    #[test]
    fn kill_then_wait_reaps_the_worker_child() {
        with_live_python(|_, python| {
            let env = WorkerEnv {
                run_uid: format!("reap-{}", std::process::id()),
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
            };
            // A freshly spawned worker blocks on its first command: alive, and never
            // sent anything — the decode-error/respawn precondition (child still
            // running against the pipe, not a clean exit).
            let mut worker = Worker::spawn(python, None, &env).expect("spawn worker");
            assert!(!worker.is_forked(), "plain spawn should be Owned");
            let pid = pid_of(&worker).expect("fresh worker has a pid");
            assert!(alive(pid), "worker should be alive right after spawn");

            // Exactly what the respawn arm now does with the old worker.
            worker.kill();
            let _ = worker.wait();

            // wait() returning is itself proof the child was reaped; the alive()
            // probe is the observable proxy. It can in theory false-fail if the
            // kernel recycles `pid` to another live process between wait() and the
            // probe, but this thread spawns nothing after wait(), so that window is
            // negligible (and reuse can only spuriously fail, never falsely pass).
            assert!(
                !alive(pid),
                "worker pid {pid} still present after kill+wait -> orphan or <defunct> zombie"
            );
        });
    }

    /// Fork-prewarm spawns N live workers off one zygote, each a distinct
    /// reparented pid on its own pipe pair, and each shuts down cleanly with no
    /// zombie left behind (init reaps the orphans). Exercises the whole zygote
    /// round-trip: pid report parse, per-worker Files, and `Proc::Reparented`
    /// kill/wait.
    #[cfg(unix)]
    #[test]
    fn fork_prewarm_pool_spawns_distinct_live_workers_and_reaps_clean() {
        with_live_python(|_, python| {
            let env = WorkerEnv {
                run_uid: format!("fork-{}", std::process::id()),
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
            };
            let n = 3;
            let workers = Worker::spawn_pool(python, n, &env, true).expect("fork-prewarm pool");
            assert_eq!(workers.len(), n, "expected {n} forked workers");

            let mut pids = Vec::new();
            for w in &workers {
                assert!(w.is_forked(), "fork-prewarm worker should be Reparented");
                // Its own stderr pipe: deduped at startup, tailed for a crash.
                assert!(w.stderr.is_some(), "forked worker should own its stderr");
                let pid = pid_of(w).expect("fresh forked worker lost its pid");
                assert!(alive(pid), "forked worker pid {pid} should be alive");
                pids.push(pid);
            }
            pids.sort_unstable();
            pids.dedup();
            assert_eq!(pids.len(), n, "forked worker pids must be distinct");

            // Clean shutdown: each worker blocks on its first command, so Shutdown
            // ends it. shutdown() waits until the worker has exited, so it must not
            // be running on return. A not-yet-reaped zombie counts as exited:
            // init reaps it on its own schedule, so `kill(pid, 0)` (which still
            // answers for a zombie) raced init and flaked on CI.
            for w in workers {
                w.shutdown().expect("shutdown forked worker");
            }
            for pid in pids {
                assert!(
                    !matches!(super::proc::probe(pid), super::proc::Probe::Alive { .. }),
                    "forked worker pid {pid} still running after shutdown"
                );
            }
        });
    }

    /// `reap()` on a forked worker that is exiting on its own (the crash/EOF
    /// path) leaves it gone and forgets the pid, so it is never signalled
    /// again.
    #[cfg(unix)]
    #[test]
    fn reap_forgets_pid_of_exited_forked_worker() {
        with_live_python(|_, python| {
            let env = WorkerEnv {
                run_uid: format!("fork-reap-{}", std::process::id()),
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
            };
            let mut workers = Worker::spawn_pool(python, 1, &env, true).expect("fork-prewarm pool");
            let mut worker = workers.pop().expect("one forked worker");
            assert!(
                worker.is_forked(),
                "fork-prewarm worker should be Reparented"
            );
            let pid = pid_of(&worker).expect("fresh forked worker has a pid");

            // The worker exits on its own, as after a crash, before reap runs.
            worker
                .send(&crate::scheduling::proto::Command::Shutdown)
                .expect("send shutdown");
            worker.reap();

            // A zombie init has yet to reap counts as exited (see above).
            assert!(
                !matches!(super::proc::probe(pid), super::proc::Probe::Alive { .. }),
                "forked worker pid {pid} still alive after reap"
            );
            assert!(
                matches!(worker.proc, super::proc::Proc::Reparented(None)),
                "reap must forget the pid of an exited worker"
            );
        });
    }

    /// `reap` SIGKILLs a still-alive forked worker at once (the watchdog /
    /// decode-error case, on the event-loop thread) and then forgets it.
    #[cfg(unix)]
    #[test]
    fn reap_kills_live_forked_worker_without_grace() {
        with_live_python(|_, python| {
            let mut env = base_env();
            env.run_uid = format!("fork-kill-{}", std::process::id());
            let mut workers = Worker::spawn_pool(python, 1, &env, true).expect("fork-prewarm pool");
            let mut worker = workers.pop().expect("one forked worker");
            assert!(
                worker.is_forked(),
                "fork-prewarm worker should be Reparented"
            );
            let pid = pid_of(&worker).expect("fresh forked worker has a pid");
            assert!(
                alive(pid),
                "forked worker should block on its first command"
            );

            let started = std::time::Instant::now();
            worker.reap();
            assert!(
                started.elapsed() < std::time::Duration::from_secs(1),
                "reap waited for a live worker instead of killing it at once"
            );

            // Not running: gone, or a zombie launchd/init has yet to reap
            // (`reap` returns as soon as the kill lands, before the reaper).
            assert!(
                !matches!(super::proc::probe(pid), super::proc::Probe::Alive { .. }),
                "forked worker pid {pid} survived the SIGKILL fallback"
            );
            assert!(matches!(worker.proc, super::proc::Proc::Reparented(None)));
            // Once forgotten, kill and wait are no-ops (no signal to a recycled pid).
            worker.kill();
            worker.wait().expect("wait on a forgotten worker");
        });
    }

    /// A forked worker still running when the exit timeout lapses (stuck in
    /// teardown) is SIGKILLed rather than abandoned to outlive the run.
    #[cfg(unix)]
    #[test]
    fn wait_kills_forked_worker_stuck_past_exit_timeout() {
        with_live_python(|_, python| {
            let mut env = base_env();
            env.run_uid = format!("fork-stuck-{}", std::process::id());
            let mut workers = Worker::spawn_pool(python, 1, &env, true).expect("fork-prewarm pool");
            let mut worker = workers.pop().expect("one forked worker");
            assert!(
                worker.is_forked(),
                "fork-prewarm worker should be Reparented"
            );
            let pid = pid_of(&worker).expect("fresh forked worker has a pid");
            // Never sent Shutdown: it blocks on its first command, i.e. it will not
            // exit on its own within the (zero) timeout.
            worker.proc.wait_or_kill(std::time::Duration::ZERO);

            assert!(
                !matches!(super::proc::probe(pid), super::proc::Probe::Alive { .. }),
                "stuck forked worker {pid} left running"
            );
            assert!(matches!(worker.proc, super::proc::Proc::Reparented(None)));
        });
    }

    /// Only `Shutdown` stamps the wind-down deadline, and only the first one.
    #[cfg(unix)]
    #[test]
    fn shutdown_deadline_is_stamped_once_by_first_shutdown() {
        with_live_python(|_, python| {
            let mut worker = Worker::spawn(python, None, &base_env()).expect("spawn worker");
            assert!(worker.shutdown_sent.is_none());
            worker
                .send(&crate::scheduling::proto::Command::Shutdown)
                .expect("send shutdown");
            let first = worker.shutdown_sent.expect("stamped by Shutdown");
            let _ = worker.send(&crate::scheduling::proto::Command::Shutdown);
            assert_eq!(
                worker.shutdown_sent,
                Some(first),
                "restamped by a later Shutdown"
            );
            worker.wait().expect("wait");
        });
    }

    #[cfg(unix)]
    #[test]
    fn fd_exhaustion_is_detected_through_context() {
        let emfile = anyhow::Error::from(std::io::Error::from_raw_os_error(libc::EMFILE))
            .context("pipe()")
            .context("spawning pool");
        assert!(super::proc::is_fd_exhaustion(&emfile));
        let other = anyhow::Error::from(std::io::Error::from_raw_os_error(libc::EACCES));
        assert!(!super::proc::is_fd_exhaustion(&other));
    }

    /// Raising headroom never lowers the soft limit and never exceeds the hard.
    #[cfg(unix)]
    #[test]
    fn ensure_fd_headroom_raises_soft_limit_within_hard() {
        let get = || {
            // SAFETY: an all-zero rlimit is a valid value of this plain-data struct.
            let mut lim: libc::rlimit = unsafe { std::mem::zeroed() };
            // SAFETY: `lim` is a live rlimit for getrlimit to fill.
            assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) }, 0);
            lim
        };
        let before = get();
        super::proc::ensure_fd_headroom(64);
        let after = get();
        assert!(after.rlim_cur >= before.rlim_cur);
        assert!(after.rlim_cur <= after.rlim_max);
        assert!(after.rlim_cur >= (4 * 64 + 4 + 256).min(after.rlim_max));
    }

    /// `wait_reparented` gives up (false) when the worker outlives the timeout,
    /// keeping the pid, and returns true at once for an already-forgotten slot.
    #[cfg(unix)]
    #[test]
    fn wait_reparented_times_out_on_live_pid_and_skips_forgotten_slot() {
        // Our own pid is always alive and never our child (waitpid -> ECHILD).
        let me = super::proc::Tracked::capture(std::process::id()).expect("self is alive");
        let mut slot = Some(me);
        assert!(!super::proc::wait_reparented(
            &mut slot,
            std::time::Duration::ZERO
        ));
        assert_eq!(slot, Some(me), "a live pid must be kept");

        let mut gone = None;
        assert!(super::proc::wait_reparented(
            &mut gone,
            std::time::Duration::ZERO
        ));
    }

    /// A tracked pid whose start time no longer matches (the pid was recycled
    /// to another process) counts as exited: `wait_reparented` forgets it and
    /// `kill` never signals it.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn recycled_pid_is_treated_as_exited_and_never_signalled() {
        let me = super::proc::Tracked::capture(std::process::id()).expect("self is alive");
        let start = me.start.expect("linux/macos expose a start time");
        let recycled = super::proc::Tracked {
            start: Some(start.wrapping_add(1)),
            ..me
        };
        assert_eq!(recycled.status(), super::proc::Status::Gone);

        let mut slot = Some(recycled);
        assert!(super::proc::wait_reparented(
            &mut slot,
            std::time::Duration::ZERO
        ));
        assert_eq!(slot, None);

        // Would SIGKILL this test process if identity weren't re-checked.
        let mut proc = super::proc::Proc::Reparented(Some(recycled));
        proc.kill();
        assert!(matches!(proc, super::proc::Proc::Reparented(None)));
    }

    /// An exited-but-unreaped child (zombie) counts as exited, so a PID 1 that
    /// never reaps orphans can't stall wind-down for the full exit timeout.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn zombie_counts_as_exited() {
        let mut child = Command::new("true").spawn().expect("spawn true");
        let tracked = super::proc::Tracked {
            pid: child.id(),
            start: None,
        };
        // Our own child: it stays a zombie until we wait() it. Poll for the
        // zombie state rather than sleeping a fixed time.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !matches!(
            super::proc::probe(tracked.pid),
            super::proc::Probe::Zombie { .. }
        ) {
            assert!(
                std::time::Instant::now() < deadline,
                "child never became a zombie"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_ne!(tracked.status(), super::proc::Status::Running);
        child.wait().expect("reap zombie");
    }

    /// Spawn `true` and wait until it is a zombie (our own child, so it stays
    /// one until we reap it: the PID 1 / subreaper case for a forked worker).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn zombie_child() -> u32 {
        let child = Command::new("true").spawn().expect("spawn true");
        let pid = child.id();
        // Dropping a Child neither kills nor waits it.
        drop(child);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !matches!(super::proc::probe(pid), super::proc::Probe::Zombie { .. }) {
            assert!(
                std::time::Instant::now() < deadline,
                "child never became a zombie"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        pid
    }

    /// `kill` on a zombie worker keeps it tracked, so the following `wait`
    /// reaps it instead of leaving it <defunct> when we are its reaper.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn kill_keeps_zombie_so_wait_reaps_it() {
        let pid = zombie_child();
        let tracked = super::proc::Tracked { pid, start: None };
        let mut proc = super::proc::Proc::Reparented(Some(tracked));
        proc.kill();
        assert!(
            matches!(proc, super::proc::Proc::Reparented(Some(_))),
            "kill must not forget an unreaped zombie"
        );
        proc.wait(None);
        assert!(matches!(proc, super::proc::Proc::Reparented(None)));
        assert_eq!(
            super::proc::probe(pid),
            super::proc::Probe::Gone,
            "zombie left unreaped"
        );
    }

    /// A worker already dead when first tracked stays tracked on Linux (a
    /// zombie's start time is visible), so the following wait reaps it.
    #[cfg(target_os = "linux")]
    #[test]
    fn captured_zombie_with_known_identity_is_reaped() {
        let pid = zombie_child();
        let mut slot = super::proc::Tracked::capture(pid);
        assert!(slot.is_some(), "linux exposes a zombie's start time");
        assert!(super::proc::wait_reparented(
            &mut slot,
            std::time::Duration::ZERO
        ));
        assert_eq!(slot, None);
        assert_eq!(
            super::proc::probe(pid),
            super::proc::Probe::Gone,
            "zombie left unreaped"
        );
    }

    /// On macOS a zombie has no start time (and launchd is always the reaper),
    /// so a worker already dead when first tracked is dropped.
    #[cfg(target_os = "macos")]
    #[test]
    fn captured_zombie_without_identity_is_dropped() {
        let pid = zombie_child();
        assert_eq!(super::proc::Tracked::capture(pid), None);
        assert!(super::proc::try_reap(pid), "clean up the test zombie");
    }

    /// A reparented worker that exits within a few ms of Shutdown is noticed
    /// within a few ms, not after a fixed 10ms sleep: on a fork pool, wind-down
    /// pays that sleep at the end of every run. The clock starts once `cat` is
    /// provably running and is told to exit, so process startup (several ms on
    /// a loaded CI runner) stays out of the measurement.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn wait_reparented_notices_a_quick_exit_quickly() {
        let mut waits: Vec<std::time::Duration> = (0..20)
            .map(|_| {
                let mut child = Command::new("cat")
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .spawn()
                    .expect("spawn cat");
                let mut stdin = child.stdin.take().expect("cat stdin");
                std::io::Write::write_all(&mut stdin, b"x").expect("write to cat");
                let mut echo = [0u8; 1];
                child
                    .stdout
                    .as_mut()
                    .expect("cat stdout")
                    .read_exact(&mut echo)
                    .expect("cat echoes");
                let mut slot = super::proc::Tracked::capture(child.id());
                assert!(slot.is_some(), "cat is running");
                let t = std::time::Instant::now();
                drop(stdin); // EOF: cat exits at once
                assert!(super::proc::wait_reparented(
                    &mut slot,
                    std::time::Duration::from_secs(5)
                ));
                let waited = t.elapsed();
                drop(child); // already reaped by wait_reparented (it was ours)
                waited
            })
            .collect();
        waits.sort();
        let median = waits[waits.len() / 2];
        assert!(
            median < std::time::Duration::from_millis(5),
            "median wait {median:?} for a process exiting at once: {waits:?}"
        );
    }

    /// A worker already reaped when first tracked leaves nothing to track.
    #[cfg(unix)]
    #[test]
    fn capture_of_a_reaped_pid_tracks_nothing() {
        let mut child = Command::new("true").spawn().expect("spawn true");
        let pid = child.id();
        child.wait().expect("reap true");
        assert_eq!(super::proc::Tracked::capture(pid), None);
    }

    /// The signal-0 fallback reports existence only: no start time.
    #[cfg(unix)]
    #[test]
    fn probe_by_signal_reports_liveness_without_start_time() {
        assert_eq!(
            super::proc::probe_by_signal(std::process::id()),
            super::proc::Probe::Alive { start: None }
        );
        let mut child = Command::new("true").spawn().expect("spawn true");
        let pid = child.id();
        child.wait().expect("reap true");
        assert_eq!(super::proc::probe_by_signal(pid), super::proc::Probe::Gone);
    }

    /// A zombie whose start time doesn't match the tracked worker (the worker
    /// was reaped and its pid recycled to another, now-exited child of ours) is
    /// forgotten without `waitpid`, leaving that child's exit status intact.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn zombie_with_other_identity_is_forgotten_not_reaped() {
        let pid = zombie_child();
        let mut slot = Some(super::proc::Tracked {
            pid,
            start: Some(1),
        });
        assert!(super::proc::wait_reparented(
            &mut slot,
            std::time::Duration::ZERO
        ));
        assert_eq!(slot, None);
        assert!(
            matches!(super::proc::probe(pid), super::proc::Probe::Zombie { .. }),
            "someone else's zombie must not be reaped"
        );
        assert!(super::proc::try_reap(pid), "clean up the test zombie");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parse_proc_stat_reads_state_and_start_time() {
        // comm with spaces and a ')' exercises the rfind split.
        let line = "42 (a b) c) S 1 42 42 0 -1 4194560 0 0 0 0 0 0 0 0 20 0 1 0 777 0 0";
        assert_eq!(
            super::proc::parse_proc_stat(line),
            Some(super::proc::Probe::Alive { start: Some(777) })
        );
        let zombie = "42 (w) Z 1 42 42 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 777 0 0";
        assert_eq!(
            super::proc::parse_proc_stat(zombie),
            Some(super::proc::Probe::Zombie { start: Some(777) })
        );
        assert_eq!(super::proc::parse_proc_stat("garbage"), None);
    }

    /// The zygote-report read gives up when the writer never closes, and
    /// returns everything written once it does.
    #[cfg(unix)]
    #[test]
    fn read_with_timeout_times_out_on_open_writer_and_reads_to_eof() {
        let mut p = super::transport::pipe().expect("pipe");
        let r = super::transport::into_file(p.read.take_raw());
        let w = super::transport::into_file(p.write.take_raw());
        let err = super::read_with_timeout(r, std::time::Duration::from_millis(20)).unwrap_err();
        assert!(format!("{err:#}").contains("timed out"));

        let mut p = super::transport::pipe().expect("pipe");
        let r = super::transport::into_file(p.read.take_raw());
        let mut w2 = super::transport::into_file(p.write.take_raw());
        std::io::Write::write_all(&mut w2, b"11\n22\n").expect("write");
        drop(w2);
        let text = super::read_with_timeout(r, std::time::Duration::from_secs(5)).expect("read");
        assert_eq!(text, "11\n22\n");
        drop(w);
    }

    /// `reap` on a directly spawned (owned) worker kills and waits it.
    #[cfg(unix)]
    #[test]
    fn reap_kills_and_waits_owned_worker() {
        with_live_python(|_, python| {
            let mut worker = Worker::spawn(python, None, &base_env()).expect("spawn worker");
            assert!(!worker.is_forked(), "plain spawn should be Owned");
            let pid = pid_of(&worker).expect("owned worker has a pid");
            worker.reap();
            assert!(
                !alive(pid),
                "owned worker pid {pid} still present after reap"
            );
        });
    }

    /// Without fork-prewarm, `spawn_pool` spawns `n` independent owned workers.
    #[cfg(unix)]
    #[test]
    fn spawn_pool_without_prewarm_spawns_owned_workers() {
        with_live_python(|_, python| {
            let workers = Worker::spawn_pool(python, 2, &base_env(), false).expect("plain pool");
            assert_eq!(workers.len(), 2);
            for w in workers {
                assert!(!w.is_forked());
                w.shutdown().expect("shutdown plain worker");
            }
        });
    }

    #[cfg(unix)]
    #[test]
    fn parse_pid_report_accepts_exact_count_and_rejects_mismatch_or_garbage() {
        assert_eq!(
            super::parse_pid_report("11\n22\n", 2).unwrap(),
            vec![11, 22]
        );
        let short = super::parse_pid_report("11\n", 2).unwrap_err();
        assert!(format!("{short:#}").contains("reported 1 worker pids, expected 2"));
        let bad = super::parse_pid_report("11\nxx\n", 2).unwrap_err();
        assert!(format!("{bad:#}").contains("parsing zygote pid report"));
    }

    /// `--fork-pool=app`: every worker records its imports; only the zygote
    /// gets the manifest to import and the result path.
    #[test]
    fn warm_env_records_everywhere_and_prewarms_only_the_zygote() {
        let mut env = base_env();
        env.warm = Some(crate::scheduling::warm::WorkerWarm {
            manifest: Some("/c/warm/manifest.json".into()),
            result: "/t/warm-result.json".into(),
            coverage: Some(crate::scheduling::warm::WarmCoverage {
                data: "/t/warm.coverage".into(),
                args: vec!["--cov=pkg".into()],
            }),
        });
        let cmd = build_worker_command(Path::new("python3"), None, Stdio::Null, &env, 3, 4);
        let envs = envs_of(&cmd);
        assert_eq!(envs["RSTEST_WARM_RECORD"], "1");
        assert!(!envs.contains_key("RSTEST_WARM_MANIFEST"));
        assert!(!envs.contains_key("RSTEST_WARM_COV"));
        #[cfg(unix)]
        {
            let mut cmd = Command::new("python");
            super::env::apply_shared_worker_env(&mut cmd, 3, &env);
            let envs = envs_of(&cmd);
            assert_eq!(envs["RSTEST_WARM_RECORD"], "1");
            assert_eq!(envs["RSTEST_WARM_MANIFEST"], "/c/warm/manifest.json");
            assert_eq!(envs["RSTEST_WARM_RESULT"], "/t/warm-result.json");
            assert_eq!(
                envs["RSTEST_WARM_COV"],
                r#"{"data":"/t/warm.coverage","args":["--cov=pkg"]}"#
            );
        }
        let cmd = build_worker_command(Path::new("python3"), None, Stdio::Null, &base_env(), 3, 4);
        assert!(!envs_of(&cmd).contains_key("RSTEST_WARM_RECORD"));
    }

    /// The zygote carries every run-wide opt-in flag its children inherit.
    #[cfg(unix)]
    #[test]
    fn shared_worker_env_sets_run_wide_flags() {
        let mut env = base_env();
        env.doctor = true;
        env.timeout = Some(1.5);
        env.leakcheck = true;
        env.stream_output = true;
        env.dead_master_scan = true;
        let mut cmd = Command::new("python");
        super::env::apply_shared_worker_env(&mut cmd, 3, &env);
        let envs = envs_of(&cmd);
        assert_eq!(envs["RSTEST_WORKER_COUNT"], "3");
        assert_eq!(envs["RSTEST_DOCTOR"], "1");
        assert_eq!(envs["RSTEST_TIMEOUT"], "1.5");
        assert_eq!(envs["RSTEST_LEAKCHECK"], "1");
        assert_eq!(envs["RSTEST_STREAM_OUTPUT"], "1");
        assert_eq!(envs["RSTEST_DEAD_MASTER_SCAN"], "1");
        // Per-worker identity is applied post-fork, never on the shared env.
        assert!(!envs.contains_key("RSTEST_WORKER_ID"));
        assert!(!envs.contains_key("RSTEST_SEND_IDS"));
    }

    /// A read error on the zygote-report pipe (here EISDIR) surfaces as an
    /// error instead of being retried or treated as EOF.
    #[cfg(unix)]
    #[test]
    fn read_with_timeout_surfaces_read_errors() {
        let dir = std::fs::File::open(std::env::temp_dir()).expect("open temp dir");
        let err = super::read_with_timeout(dir, std::time::Duration::from_secs(5)).unwrap_err();
        assert!(
            err.downcast_ref::<std::io::Error>().is_some(),
            "expected an io error, got {err:#}"
        );
    }

    /// Run `spawn_pool` with fork-prewarm against a stand-in `rstest_worker`
    /// package whose `__main__` is `body`, so the zygote misbehaves on cue, and
    /// assert the pool fails with an error mentioning `needle`.
    #[cfg(unix)]
    fn assert_fake_zygote_fails(tag: &str, body: &str, needle: &str) {
        with_live_python(|held, python| {
            let root = std::env::temp_dir()
                .join(format!("rstest-fake-zygote-{}-{tag}", std::process::id()));
            let pkg = root.join("rstest_worker");
            std::fs::create_dir_all(&pkg).expect("create fake package");
            std::fs::write(pkg.join("__init__.py"), "").expect("write __init__");
            std::fs::write(pkg.join("__main__.py"), body).expect("write __main__");
            // Shadows the repo package: the explicit worker path leads PYTHONPATH.
            let fake = crate::test_env::set_var(held, "RSTEST_WORKER_PATH", &root);
            let result = Worker::spawn_pool(python, 2, &base_env(), true);
            drop(fake);
            let _ = std::fs::remove_dir_all(&root);
            let err = result
                .err()
                .expect("a bad zygote report must fail the pool");
            assert!(format!("{err:#}").contains(needle), "{err:#}");
        });
    }

    /// A zygote that exits without reporting any pid fails the pool with the
    /// count mismatch (and is reaped, not left a zombie).
    #[cfg(unix)]
    #[test]
    fn fork_pool_rejects_a_zygote_that_reports_no_pids() {
        assert_fake_zygote_fails(
            "empty",
            "import sys\nsys.exit(0)\n",
            "reported 0 worker pids, expected 2",
        );
    }

    /// A zygote report that can't be read (not UTF-8) fails the pool with the
    /// read context.
    #[cfg(unix)]
    #[test]
    fn fork_pool_rejects_an_unreadable_zygote_report() {
        assert_fake_zygote_fails(
            "utf8",
            "import os, sys\nos.write(int(sys.argv[3]), b'\\xff')\n",
            "reading forked worker pids from zygote",
        );
    }

    /// Env var marking the re-executed child of
    /// [`fork_prewarm_falls_back_to_plain_spawns_on_fd_exhaustion`].
    #[cfg(unix)]
    const FD_CHILD: &str = "RSTEST_TEST_FD_EXHAUSTION_CHILD";

    /// When the zygote's ~6n pipe fds don't fit under the fd limit (but the
    /// plain path's ~3n do), `spawn_pool` falls back to plain spawns instead of
    /// failing. Lowering the hard limit can't be undone, so the body runs in a
    /// re-executed copy of this test binary.
    #[cfg(unix)]
    #[test]
    fn fork_prewarm_falls_back_to_plain_spawns_on_fd_exhaustion() {
        if std::env::var_os(FD_CHILD).is_none() {
            let (_, module) = module_path!()
                .split_once("::")
                .expect("crate-qualified path");
            let name =
                format!("{module}::fork_prewarm_falls_back_to_plain_spawns_on_fd_exhaustion");
            let out = Command::new(std::env::current_exe().expect("test binary"))
                .args([name.as_str(), "--exact", "--nocapture", "--test-threads=1"])
                .env(FD_CHILD, "1")
                .output()
                .expect("re-exec test binary");
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                out.status.success() && stdout.contains("1 passed"),
                "child failed or ran no test:\n{stdout}{stderr}"
            );
            return;
        }

        with_live_python(|_, python| {
            let n = 12;
            // Room for the plain path (3 fds per live worker: command, event and
            // stderr pipes; plus the child ends and spawn's internal pipe while
            // each spawns), not the zygote's 6n + 4.
            let open = std::fs::read_dir("/dev/fd").expect("list fds").count() as u64;
            let limit = open + 3 * n as u64 + 10;
            let lim = libc::rlimit {
                rlim_cur: limit as libc::rlim_t,
                rlim_max: limit as libc::rlim_t,
            };
            // SAFETY: `lim` is a valid rlimit; this process is a throwaway child.
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lim) }, 0);

            let workers = Worker::spawn_pool(python, n, &base_env(), true).expect("fallback pool");
            assert_eq!(workers.len(), n);
            for w in workers {
                assert!(
                    !w.is_forked(),
                    "fd exhaustion must fall back to plain spawns"
                );
                w.shutdown().expect("shutdown fallback worker");
            }
        });
    }
}
