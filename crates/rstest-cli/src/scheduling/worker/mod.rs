use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::path::Path;
#[cfg(unix)]
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};

use crate::proto;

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
pub use env::{
    controller_command, replay_command, scrub_secrets, worker_pythonpath, NetworkGuard, WorkerEnv,
    WorkerQuarantine,
};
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

    /// Whether the next [`EventReader::recv`] can decode from bytes already
    /// read, without blocking on the worker.
    pub fn has_buffered(&self) -> bool {
        !self.events.get_ref().buffer().is_empty()
    }

    /// Block for the next event, then also decode every event whose bytes
    /// already sit in the read buffer, so a reader thread hands the event
    /// loop one batch per wakeup (a test's reports and `item_done` arrive in
    /// one worker write). Never waits for more than the first event: the
    /// batch ends where the buffer does, or at `Done` or an error, which end
    /// the stream.
    pub fn recv_batch(&mut self) -> Vec<Result<proto::Event>> {
        let mut batch = Vec::new();
        loop {
            let event = self.recv();
            let last = matches!(event, Ok(proto::Event::Done { .. }) | Err(_));
            batch.push(event);
            if last || self.events.get_ref().buffer().is_empty() {
                return batch;
            }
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

    /// Whether the attached reader holds bytes of an unread event, so the
    /// next [`Worker::recv`] will not block (see [`EventReader::has_buffered`]).
    pub fn has_buffered_events(&self) -> bool {
        self.reader.as_ref().is_some_and(EventReader::has_buffered)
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
mod tests;
