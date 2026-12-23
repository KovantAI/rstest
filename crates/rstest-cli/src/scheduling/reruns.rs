//! Per-run rerun bookkeeping shared by the eager and lazy pools: each item's
//! retry budget (the global `--reruns` or its `@pytest.mark.flaky(reruns=N)`),
//! the attempts it has used, and the `--only-rerun` /
//! `--reruns-only-known-flaky` gates. `K` is how the pool names an item: its
//! collection index (eager) or its nodeid (lazy).

use std::collections::{HashMap, HashSet};
use std::hash::Hash;

use crate::proto;

pub(crate) struct Reruns<'a, K> {
    /// The global `--reruns` budget.
    default: u32,
    pub(crate) only_rerun: &'a [regex::Regex],
    known_flaky: Option<&'a HashSet<String>>,
    /// `@pytest.mark.flaky(reruns=N)` budgets, from the collection payload.
    pub(crate) marked: HashMap<K, u32>,
    /// Retries used so far, per item.
    used: HashMap<K, u32>,
}

impl<'a, K: Hash + Eq + Clone> Reruns<'a, K> {
    pub(crate) fn new(
        default: u32,
        only_rerun: &'a [regex::Regex],
        known_flaky: Option<&'a HashSet<String>>,
    ) -> Self {
        Self {
            default,
            only_rerun,
            known_flaky,
            marked: HashMap::new(),
            used: HashMap::new(),
        }
    }

    /// The item's retry budget: its flaky mark's, else the global one.
    pub(crate) fn budget(&self, key: &K) -> u32 {
        self.marked.get(key).copied().unwrap_or(self.default)
    }

    /// Whether the item is rerun-eligible under `--reruns-only-known-flaky`: no
    /// gate set (feature off) always passes; otherwise an explicit
    /// `@mark.flaky` (present in `marked`) or a prior-flaky nodeid in the set
    /// qualifies. `nodeid` is the CLEAN nodeid (not a report id, which may
    /// carry a `[gwN]` suffix under `--dist each`), so the finished-item and
    /// crash gates stay consistent.
    pub(crate) fn known_flaky_ok(&self, key: &K, nodeid: Option<&str>) -> bool {
        self.known_flaky.is_none_or(|set| {
            self.marked.contains_key(key) || nodeid.is_some_and(|id| set.contains(id))
        })
    }

    /// Retries spent on the item so far.
    pub(crate) fn used(&self, key: &K) -> u32 {
        self.used.get(key).copied().unwrap_or(0)
    }

    /// Whether a finished attempt runs again: it failed, has budget left, and
    /// the `--only-rerun` and known-flaky gates allow. A retry spends one.
    /// `nodeid` as in [`Self::known_flaky_ok`].
    pub(crate) fn retry_attempt(
        &mut self,
        key: &K,
        nodeid: Option<&str>,
        attempt: &[proto::Report],
        failed: bool,
    ) -> bool {
        failed
            && crate::scheduling::orchestrator::rerun_allowed(self.only_rerun, attempt)
            && self.spend(key, nodeid)
    }

    /// Whether a crashed item runs again: budget left and the known-flaky gate
    /// allows (no `--only-rerun` check, there is no report to match). The
    /// caller also gates on the restart budget (segfault-loop guard).
    pub(crate) fn retry_crash(&mut self, key: &K, nodeid: Option<&str>) -> bool {
        self.spend(key, nodeid)
    }

    fn spend(&mut self, key: &K, nodeid: Option<&str>) -> bool {
        let ok = self.used(key) < self.budget(key) && self.known_flaky_ok(key, nodeid);
        if ok {
            *self.used.entry(key.clone()).or_insert(0) += 1;
        }
        ok
    }
}

#[cfg(test)]
mod tests;
