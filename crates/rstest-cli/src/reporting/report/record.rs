//! Folding worker reports into a [`Run`]: one phase report ([`Run::record`]) or
//! one collection error ([`Run::collect_error`]) at a time.

use super::{Failure, Run};
use crate::proto;

/// Byte cap on any failure/collection-error text we persist. junit/html embed
/// it and the console failures block prints it, so an uncapped copy would let a
/// multi-MB traceback (pandas scale) land unbounded in those artifacts. One cap
/// applied at every recording site keeps all persisted failure text bounded.
const FAILURE_TEXT_CAP: usize = 20_000;

impl Run {
    pub fn record(&mut self, worker: Option<usize>, mut r: proto::Report) {
        if let Some(seen) = &r.inputs {
            let into = &mut self.inputs;
            into.reads.extend(seen.reads.iter().cloned());
            into.dirs.extend(seen.dirs.iter().cloned());
            match seen.spawn.as_deref() {
                Some("call") => {
                    into.spawners.insert(r.nodeid.clone());
                }
                Some(_) => into.spawned_outside = true,
                None => {}
            }
        }
        // Taken, not cloned: nothing below reads the report's fixture list.
        if let Some(fx) = r.fixtures.take() {
            self.fixture_uses.insert(r.nodeid.clone(), fx);
        }
        if !r.network.is_empty() {
            // Each attempt (rerun) ships its own list: keep each host once.
            let dests = self.network.entry(r.nodeid.clone()).or_default();
            for d in &r.network {
                if !dests.contains(d) {
                    dests.push(d.clone());
                }
            }
        }
        // The cause comes from the same report as the test's failure text (its
        // first failed one), so a group's example traceback shows that cause;
        // a later teardown error or rerun doesn't regroup the test.
        if r.outcome == "failed" && !self.failure_by_id.contains_key(&r.nodeid) {
            if let Some(c) = r.cause.as_ref().filter(|_| !r.subtest) {
                self.causes.insert(r.nodeid.clone(), c.clone());
            }
        }
        if self.track_phase_durations {
            self.phase_durations
                .push((r.duration, r.when.clone(), r.nodeid.clone()));
        }
        // Cap once, then reuse for both the `failures` copy (junit/html/console)
        // and `entry.longrepr` (report-json) — avoids truncating the same text
        // twice. `Some` iff pytest actually sent a longrepr, so an absent repr
        // stays `None` on the entry rather than becoming an empty string.
        let capped_longrepr = if r.outcome == "failed" {
            self.failure_by_id
                .entry(r.nodeid.clone())
                .or_insert(self.failures.len());
            let mut repr = r.longrepr.clone().unwrap_or_default();
            crate::text::truncate_on_boundary(&mut repr, FAILURE_TEXT_CAP);
            self.failures.push(Failure {
                worker,
                nodeid: r.nodeid.clone(),
                when: r.when.clone(),
                longrepr: repr.clone(),
                sections: r.sections.clone(),
                crash: r.crash.clone(),
                subtest_desc: r.subtest_desc.clone(),
            });
            r.longrepr.as_ref().map(|_| repr)
        } else {
            None
        };
        let seq = self.tests.len();
        let entry = self
            .tests
            .entry(r.nodeid)
            .or_insert_with(|| super::TestEntry {
                seq,
                ..super::TestEntry::default()
            });
        if let Some(w) = worker {
            entry.worker = Some(format!("gw{w}"));
        }
        if r.subtest {
            // A subtest shares the parent's nodeid and `when="call"`: only a
            // failure matters, and it marks the whole test failed. The
            // parent's own call report (sent after its subtests) keeps it so.
            if r.outcome == "failed" {
                entry.subtests_failed += 1;
                if entry.longrepr.is_none() {
                    entry.longrepr = capped_longrepr;
                }
                entry.call = Some(r.outcome);
            } else if r.subtest_shown {
                let category = match (r.outcome.as_str(), r.wasxfail) {
                    ("passed", false) => "subtests passed",
                    ("skipped", false) => "skipped",
                    ("skipped", true) => "xfailed",
                    _ => return,
                };
                *self.shown_subtests.entry(category).or_default() += 1;
            }
            return;
        }
        if r.outcome == "failed" && entry.longrepr.is_none() {
            // Machine consumers need the WHY, not just the phase verdict
            // (the agent-fleet persona's #1 blocker).
            entry.longrepr = capped_longrepr;
        }
        let outcome = Some(r.outcome);
        // Any phase but setup/teardown is the test itself, as pytest counts it:
        // pytest-forked reports a crashed child as `when="???"`.
        match r.when.as_str() {
            "setup" => {
                entry.setup = outcome;
                entry.setup_seconds = r.duration;
                entry.wide_setup_seconds = r.wide_setup.unwrap_or(0.0);
                entry.setup_cpu = r.cpu;
            }
            "teardown" => {
                entry.teardown = outcome;
                entry.teardown_seconds = r.duration;
                entry.wide_teardown_seconds = r.wide_teardown.unwrap_or(0.0);
                entry.teardown_cpu = r.cpu;
                // Leak deltas ride the teardown report (measured after teardown).
                if r.thread_delta.is_some() {
                    entry.thread_delta = r.thread_delta;
                }
                if r.fd_delta.is_some() {
                    entry.fd_delta = r.fd_delta;
                }
                if r.xleak.is_some() {
                    entry.xleak = r.xleak;
                }
            }
            _ => {
                if entry.subtests_failed > 0 {
                    entry.own_call = outcome;
                } else {
                    entry.call = outcome;
                }
                entry.duration = Some((r.duration * 10_000.0).round() / 10_000.0);
                entry.cpu = r.cpu;
                entry.marker_timeout = r.marker_timeout;
            }
        }
        entry.wasxfail |= r.wasxfail;
        if entry.lineno.is_none() {
            entry.lineno = r.lineno;
        }
        if entry.skip_reason.is_none() {
            entry.skip_reason = r.skip_reason;
        }
        if entry.xfail_reason.is_none() {
            entry.xfail_reason = r.xfail_reason;
        }
        if entry.skip_location.is_none() {
            entry.skip_location = r.skip_location;
        }
    }

    /// Record a collection error; returns false (and records nothing) for a
    /// repeat. Every pool worker collects the whole suite, so each reports the
    /// same broken module: it counts once, as in pytest. Synthetic `<...>`
    /// paths (internal errors, orchestrator notes) repeat only on identical
    /// text, since different workers may hit different ones.
    pub fn collect_error(&mut self, path: String, mut longrepr: String) -> bool {
        // Same bound as failure text: html embeds this verbatim, so a giant
        // collection-error traceback must not land unbounded in the artifact.
        crate::text::truncate_on_boundary(&mut longrepr, FAILURE_TEXT_CAP);
        let synthetic = path.starts_with('<');
        if self
            .collect_errors
            .iter()
            .any(|(p, l)| *p == path && (!synthetic || *l == longrepr))
        {
            return false;
        }
        self.collect_errors.push((path, longrepr));
        true
    }
}

#[cfg(test)]
mod tests;
