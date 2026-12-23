//! One worker slot's in-flight bookkeeping, shared by the eager and lazy
//! pools: liveness, the items sent and not done, the running item (hang
//! watchdog, crash attribution) and the buffered rerun attempt. `K` is how
//! the pool names an item (an index there, a nodeid here); `X` holds what
//! only one pool tracks (collection and seeding state, queues).

use std::collections::VecDeque;
use std::hash::Hash;
use std::time::Instant;

use crate::proto;
use crate::scheduling::orchestrator::{FinishedAttempt, Slot, Watchdog};
use crate::scheduling::reruns::Reruns;
use crate::scheduling::worker::Worker;

pub(crate) struct InFlight<K, X> {
    pub(crate) worker: Worker,
    /// Told "queue exhausted for now" (NoMoreItems). Still listening!
    pub(crate) finishing: bool,
    /// Told EndSession (no resend).
    pub(crate) ended: bool,
    pub(crate) dead: bool,
    /// Items sent and not yet done, in dispatch order.
    pub(crate) outstanding: VecDeque<K>,
    /// The item the worker announced via item_start and hasn't finished.
    pub(crate) running: Option<K>,
    /// When the in-flight item started (hang watchdog).
    pub(crate) running_since: Option<Instant>,
    /// The in-flight item's hang limit (from its reported timeout).
    pub(crate) running_watchdog: Option<Watchdog>,
    /// Set when the watchdog killed this worker (better crash message).
    pub(crate) timeout_killed: bool,
    /// Reports of the in-flight attempt (only used when reruns are on).
    pub(crate) attempt: Vec<proto::Report>,
    pub(crate) attempt_failed: bool,
    /// What only this pool kind tracks.
    pub(crate) extra: X,
}

/// What a finished item's attempt comes to (reruns on).
pub(crate) enum Finish<K> {
    /// Failed with budget left: its reports are dropped, run it again.
    Requeue(K),
    /// Final: record it. `flaky_key` is the first report's nodeid.
    Finalize(FinishedAttempt),
}

/// A crashed worker's items: the one it was running and the rest it held.
pub(crate) struct Crash<K> {
    /// The running item when the rerun and restart budgets allow it another
    /// go (requeue it).
    pub(crate) retry: Option<K>,
    /// The running item when it does not (report it crashed).
    pub(crate) report: Option<K>,
    /// Everything else sent and not done, the crashed item left out so it
    /// never runs twice.
    pub(crate) rest: Vec<K>,
}

impl<K, X> Slot for InFlight<K, X> {
    fn dead(&self) -> bool {
        self.dead
    }
    fn set_finishing(&mut self, v: bool) {
        self.finishing = v;
    }
    fn timeout_killed(&self) -> bool {
        self.timeout_killed
    }
    fn set_timeout_killed(&mut self) {
        self.timeout_killed = true;
    }
    fn running_since(&self) -> Option<Instant> {
        self.running_since
    }
    fn running_watchdog(&self) -> Option<Watchdog> {
        self.running_watchdog
    }
    fn kill_worker(&mut self) {
        self.worker.kill();
    }
    fn send_stop_run(&mut self) {
        let _ = self.worker.send(&proto::Command::StopRun);
    }
    fn reap_dead(&mut self) {
        self.worker.reap();
        self.dead = true;
    }
}

impl<K: Clone + Eq + Hash, X> InFlight<K, X> {
    pub(crate) fn fresh(worker: Worker, extra: X) -> Self {
        Self {
            worker,
            finishing: false,
            ended: false,
            dead: false,
            outstanding: VecDeque::new(),
            running: None,
            running_since: None,
            running_watchdog: None,
            timeout_killed: false,
            attempt: Vec::new(),
            attempt_failed: false,
            extra,
        }
    }

    /// item_start: `key` runs now, under `watchdog`.
    pub(crate) fn start(&mut self, key: K, watchdog: Option<Watchdog>) {
        self.running = Some(key);
        self.running_since = Some(Instant::now());
        self.running_watchdog = watchdog;
    }

    /// Drop `key` from the items sent and not done (first match).
    pub(crate) fn forget(&mut self, key: &K) {
        if let Some(pos) = self.outstanding.iter().position(|x| x == key) {
            self.outstanding.remove(pos);
        }
    }

    /// item_done for `key`: nothing runs now and `key` is no longer held.
    /// Then [`Self::finish`] settles its attempt.
    pub(crate) fn done(&mut self, key: &K) {
        self.running = None;
        self.running_since = None;
        self.running_watchdog = None;
        self.forget(key);
    }

    /// Settle a [`done`](Self::done) item's attempt. `None` when reruns are
    /// off for it (its reports were recorded as they came). `nodeid` is the
    /// clean nodeid for the known-flaky gate.
    pub(crate) fn finish(
        &mut self,
        key: K,
        nodeid: Option<&str>,
        retry: &mut Reruns<K>,
    ) -> Option<Finish<K>> {
        if retry.budget(&key) == 0 {
            return None;
        }
        let failed = std::mem::take(&mut self.attempt_failed);
        let attempt = std::mem::take(&mut self.attempt);
        if retry.retry_attempt(&key, nodeid, &attempt, failed) {
            return Some(Finish::Requeue(key));
        }
        Some(Finish::Finalize(FinishedAttempt {
            attempts_used: retry.used(&key),
            flaky_key: attempt.first().map(|r| r.nodeid.clone()),
            reports: attempt,
            failed,
        }))
    }

    /// pytest.exit() mid-test: the running item never finishes and has no
    /// outcome. Returns it.
    pub(crate) fn session_exit(&mut self) -> Option<K> {
        self.attempt.clear();
        self.attempt_failed = false;
        self.running_since = None;
        self.running_watchdog = None;
        self.running.take()
    }

    /// The worker died: take its running item and everything it held. The
    /// running item retries only when `restartable` (restart budget) and the
    /// rerun budget allow. `nodeid` gives an item's clean nodeid.
    pub(crate) fn crash(
        &mut self,
        restartable: bool,
        retry: &mut Reruns<K>,
        nodeid: impl FnOnce(&K) -> Option<String>,
    ) -> Crash<K> {
        let crashed = self.running.take();
        self.attempt.clear();
        self.attempt_failed = false;
        // The crashed item is in `outstanding` too: left out by identity.
        let rest = self
            .outstanding
            .drain(..)
            .filter(|k| Some(k) != crashed.as_ref())
            .collect();
        let (retry, report) = match crashed {
            Some(k) if restartable && retry.retry_crash(&k, nodeid(&k).as_deref()) => {
                (Some(k), None)
            }
            other => (None, other),
        };
        Crash {
            retry,
            report,
            rest,
        }
    }
}

#[cfg(all(test, unix))]
mod tests;
