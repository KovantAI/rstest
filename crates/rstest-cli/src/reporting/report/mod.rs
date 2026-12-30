use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;

use crate::proto;

mod read;
mod record;
/// Terminal rendering (`print_*`) lives here; [`Run`] and its accounting stay in
/// this module.
mod render;
mod types;
pub use read::{ReportDoc, ShardDoc};
pub(crate) use render::{trim_message, wcswidth};
pub use types::{
    DurationRegression, FailureGroup, FailureWrap, FixtureTotals, Interruption, Leak, RunMeta,
    SeenInputs, SessionExit, ShardFiles, ShardJson, ShardMeta, Snapshot, SnapshotMeta, TestEntry,
    TestLeak, WarmStats, WarmTemplateJson, REPORT_SCHEMA,
};

/// A message with what varies between occurrences of one cause masked:
/// hex addresses and runs of digits (ports, ids, counts, timestamps).
fn cause_key(msg: &str) -> String {
    use std::sync::OnceLock;
    static HEX: OnceLock<regex::Regex> = OnceLock::new();
    static NUM: OnceLock<regex::Regex> = OnceLock::new();
    let hex = HEX.get_or_init(|| regex::Regex::new(r"0x[0-9a-fA-F]+").unwrap());
    let num = NUM.get_or_init(|| regex::Regex::new(r"[0-9]+").unwrap());
    num.replace_all(&hex.replace_all(msg, "<addr>"), "N")
        .into_owned()
}

/// One failed phase report, in arrival order.
#[derive(Debug)]
struct Failure {
    worker: Option<usize>,
    nodeid: String,
    /// `setup`, `call` or `teardown`: a setup/teardown failure is an error.
    when: String,
    longrepr: String,
    /// Captured output sections, (header, body).
    sections: Vec<(String, String)>,
    /// The short test summary's message (see [`proto::Report::crash`]).
    crash: Option<String>,
    /// A failed subtest's description (see [`proto::Report::subtest_desc`]).
    subtest_desc: Option<String>,
}

/// pytest's `--tb` style, as far as the failures block cares. The worker
/// already renders each failure's text in the chosen style; `line` and `no`
/// also change the block around it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum TbStyle {
    /// auto / long / short / native: a headed block per failure.
    #[default]
    Full,
    /// `--tb=line`: no header; the text (whose last line is the worker's
    /// `path:line: message` crash line), captured output before that line.
    Line,
    /// `--tb=no`: no failures or errors block at all.
    No,
}

impl TbStyle {
    /// The last `--tb` among `opts` (`--tb=X` or `--tb X`), in pytest's
    /// precedence order: ini `addopts`, then `PYTEST_ADDOPTS`, then argv.
    pub fn from_opts<'a>(opts: impl IntoIterator<Item = &'a str>) -> Self {
        let mut style = Self::Full;
        let mut opts = opts.into_iter();
        while let Some(a) = opts.next() {
            let value = match a {
                "--tb" => opts.next(),
                _ => a.strip_prefix("--tb="),
            };
            match value {
                Some("line") => style = Self::Line,
                Some("no") => style = Self::No,
                Some(_) => style = Self::Full,
                None => {}
            }
        }
        style
    }
}

/// pytest's resolved `-r` chars (`getreportopt`) from `opts` in precedence
/// order (ini `addopts`, `PYTEST_ADDOPTS`, argv; the last `-r` wins):
/// `a`/`A` expanded, `N` resets, `F`/`S` lowered. `w` is left out: the
/// warnings summary is its own block. Default `fE`.
pub fn report_chars<'a>(opts: impl IntoIterator<Item = &'a str>) -> String {
    let mut raw = "fE";
    let mut opts = opts.into_iter();
    while let Some(a) = opts.next() {
        let value = if a == "--report-chars" {
            opts.next()
        } else if let Some(v) = a.strip_prefix("--report-chars=") {
            Some(v)
        } else {
            // `-r X`, `-rX` or a cluster ending in it (`-vrA`).
            let switches = crate::session_args::short_switches(a);
            if switches.last() == Some(&'r') {
                let rest = &a[1 + switches.len()..];
                if rest.is_empty() {
                    opts.next()
                } else {
                    Some(rest)
                }
            } else {
                None
            }
        };
        if let Some(v) = value {
            raw = v;
        }
    }
    let mut chars = String::new();
    for c in raw.chars() {
        let c = match c {
            'F' => 'f',
            'S' => 's',
            c => c,
        };
        match c {
            'a' => chars = "sxXEf".into(),
            'A' => chars = "PpsxXEf".into(),
            'N' => chars.clear(),
            'w' => {}
            c if !chars.contains(c) => chars.push(c),
            _ => {}
        }
    }
    chars
}

#[derive(Debug, Default)]
pub struct Run {
    tests: BTreeMap<String, TestEntry>,
    collect_errors: Vec<(String, String)>,
    failures: Vec<Failure>,
    /// nodeid -> index of its FIRST entry in `failures`, so `failure_text`
    /// is O(1). Without it junit's per-failure lookup is O(n) each -> O(n²)
    /// on an all-red suite.
    failure_by_id: std::collections::HashMap<String, usize>,
    /// Modules/dirs skipped at collection (count into "skipped", as pytest does).
    pub collect_skips: u64,
    /// Items pytest deselected (`-k`/`-m`, `pytest_deselected` hooks); shown
    /// in the summary line only, as pytest does.
    pub deselected: u64,
    /// Collected tests `--budget` left out, in collection order. Counted as
    /// deselected in the summary line.
    pub budget_skipped: Vec<String>,
    /// What a lazy `--shard` run covered, for `shard-verify`.
    pub shard_files: Option<ShardFiles>,
    /// Passed/skipped/xfailed subtests pytest shows (`verbosity_subtests`,
    /// -v), by pytest's category: `subtests passed`, `skipped`, `xfailed`.
    /// Summary line only, as the categories exist only at that verbosity.
    shown_subtests: BTreeMap<&'static str, u64>,
    /// Collectors the previous lastfailed recorded as failed that collected
    /// now, with the nodeids they yielded (pytest swaps the key for these).
    pub lf_recollected: BTreeMap<String, Vec<String>>,
    /// nodeids that passed only after rerun(s), with attempt counts.
    pub flaky: Vec<(String, u32)>,
    /// Record (duration, phase, nodeid) for every phase report - only when
    /// --durations was requested (3 entries per test; pandas-scale memory
    /// is real, so default off).
    pub track_phase_durations: bool,
    phase_durations: Vec<(f64, String, String)>,
    /// `--junitxml`: pytest's testcase elements as the workers streamed them.
    pub junit: crate::reporting::junit::JunitParts,
    /// `-x`/`--maxfail` stopped the pool after this many failures: the
    /// closing summary prints pytest's `stopping after N failures` banner.
    pub stopped_after: Option<u64>,
    /// The test count the in-run `--auto-quarantine-max` cap was a share of
    /// (the collected suite or a shard's bucket), so the post-run demotion
    /// uses the same cap even when `-x` stopped the run early. `None` when
    /// never known; the demotion then counts the tests that reported.
    pub cap_total: Option<usize>,
    /// Set when SIGINT/SIGTERM stopped the run.
    pub interruption: Option<Interruption>,
    /// Set when a test called `pytest.exit()`, which stops the whole run.
    pub session_exit: Option<SessionExit>,
    /// Each failed test's exception and project frame, from its failing
    /// report (for [`Run::failure_groups`]).
    causes: std::collections::HashMap<String, proto::Cause>,
    /// Outbound destinations each test reached (network guard), by nodeid.
    pub network: BTreeMap<String, Vec<String>>,
    /// Tests in this run that `--auto-quarantine` quarantined (passing ones
    /// included); empty when it was off or over its cap.
    pub auto_quarantined: std::collections::BTreeSet<String>,
    /// Module/class fixture setup per scope nodeid, summed over the workers:
    /// (seconds, setups). Saved for fixture-cost-aware dispatch.
    pub scope_costs: std::collections::HashMap<String, (f64, u64)>,
    /// Leak check: wide fixtures that leaked past their scope end, by
    /// (fixture, scope), summed over the workers: (threads, fds).
    pub fixture_leaks: BTreeMap<(String, String), (i64, i64)>,
    /// Plugins' `pytest_terminal_summary` sections from the workers, in
    /// arrival order; a section several workers sent alike is kept once.
    pub terminal_summaries: Vec<String>,
    /// The entry-point plugins the workers loaded (`<name> <version>`).
    pub plugins: std::collections::BTreeSet<String>,
    /// `--incremental`: what the workers saw the project read, list and spawn
    /// (see [`proto::Inputs`]), over the whole run.
    pub inputs: SeenInputs,
    /// Every fixture's setups and their setup and teardown seconds, by
    /// (`baseid::argname`, scope), summed over the workers: kept in the run
    /// history.
    pub fixture_times: BTreeMap<(String, String), FixtureTotals>,
    /// Each test's declared fixtures (`baseid::argname`), from the setup
    /// report its worker sent (empty: it declares none): kept in
    /// `fixture_uses.json` for `rstest explain`. Unordered: its writer merges
    /// it into the file's own map, and a sorted insert per test showed up in
    /// the driver's profile on fixture-heavy suites.
    pub fixture_uses: std::collections::HashMap<String, Vec<String>>,
}

impl Run {
    /// One setup's mean seconds per session/package/module/class scope this run
    /// set up.
    pub fn scope_cost_means(&self) -> impl Iterator<Item = (&String, f64)> {
        self.scope_costs
            .iter()
            .filter(|(_, &(_, setups))| setups > 0)
            .map(|(k, &(secs, setups))| (k, secs / setups as f64))
    }

    /// Fold one worker session's session/package/module/class fixture setup
    /// costs in.
    pub fn add_scope_costs(&mut self, costs: Vec<proto::ScopeCost>) {
        for c in costs {
            let e = self.scope_costs.entry(c.key).or_default();
            e.0 += c.total;
            e.1 += c.count;
        }
    }

    pub fn add_fixture_times(&mut self, times: Vec<proto::FixtureTime>) {
        for t in times {
            let e = self.fixture_times.entry((t.fixture, t.scope)).or_default();
            e.count += t.count;
            e.setup += t.setup;
            e.teardown += t.teardown;
        }
    }

    pub fn add_fixture_leaks(&mut self, leaks: Vec<proto::FixtureLeak>) {
        for l in leaks {
            let e = self.fixture_leaks.entry((l.fixture, l.scope)).or_default();
            e.0 += l.threads;
            e.1 += l.fds;
        }
    }

    pub fn add_terminal_summary(&mut self, text: String) {
        if !self.terminal_summaries.contains(&text) {
            self.terminal_summaries.push(text);
        }
    }

    /// Carry forward a test that was NOT run this session because it is
    /// unchanged since it last passed (`--incremental`): record it as a passed,
    /// cached entry so every artifact (summary, report-json, junit) reflects the
    /// whole suite, not just the tests that actually ran.
    pub fn record_cached(&mut self, nodeid: String) {
        let entry = self.tests.entry(nodeid).or_default();
        entry.call = Some("passed".into());
        entry.cached = true;
    }

    /// How many entries were carried forward as cached passes.
    pub fn cached_count(&self) -> usize {
        self.tests.values().filter(|e| e.cached).count()
    }

    /// The nodeids carried forward as cached passes this run — used to fold their
    /// prior coverage back into the rewritten index so they stay skippable.
    pub fn cached_nodeids(&self) -> std::collections::HashSet<String> {
        self.tests
            .iter()
            .filter(|(_, e)| e.cached)
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// nodeids that are GREEN in this run (clean passes) — the set to persist as
    /// the incremental baseline. Includes carried-forward cached passes, since
    /// they remain green.
    pub fn green_nodeids(&self) -> std::collections::HashSet<String> {
        self.tests
            .iter()
            .filter(|(_, e)| classify(e) == "passed")
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Source line of every GREEN nodeid that has one — persisted alongside the
    /// baseline so a future cached (not-run) entry can be restored with its real
    /// def line instead of a blank. Cached passes backfilled by
    /// [`Run::backfill_cached_linenos`] are included, so the line survives across
    /// arbitrarily many skip runs.
    pub fn green_linenos(&self) -> std::collections::HashMap<String, u64> {
        self.tests
            .iter()
            .filter(|(_, e)| classify(e) == "passed")
            .filter_map(|(id, e)| e.lineno.map(|l| (id.clone(), l)))
            .collect()
    }

    /// Restore each cached (carried-forward) entry's source line from the prior
    /// baseline: a cached test is not run this session, so pytest reports no
    /// location, but its def line hasn't moved (an edit to its file would have
    /// busted the skip). Fills only cached entries still missing a `lineno`.
    pub fn backfill_cached_linenos(&mut self, lines: &std::collections::HashMap<String, u64>) {
        for (id, e) in &mut self.tests {
            if e.cached && e.lineno.is_none() {
                if let Some(l) = lines.get(id) {
                    e.lineno = Some(*l);
                }
            }
        }
    }

    /// Collection errors as (path, longrepr) pairs, for report renderers.
    pub fn collect_errors(&self) -> &[(String, String)] {
        &self.collect_errors
    }

    /// Flag an entry whose failure was fabricated by the orchestrator
    /// (worker crash / watchdog kill) rather than reported by pytest.
    pub fn mark_crashed(&mut self, nodeid: &str) {
        if let Some(e) = self.tests.get_mut(nodeid) {
            e.crashed = true;
        }
    }

    /// Flag an entry that was running when SIGINT/SIGTERM stopped the run (see
    /// [`TestEntry::interrupted`]).
    pub fn mark_interrupted(&mut self, nodeid: &str) {
        if let Some(e) = self.tests.get_mut(nodeid) {
            e.interrupted = true;
        }
    }

    /// Drop the entry of a test that never finished its protocol because it
    /// called `pytest.exit()` mid-setup or mid-call: pytest reports no outcome
    /// for it, so it must not count as an error. A test that already has a
    /// call outcome or a failed phase keeps its entry.
    pub fn forget_unfinished(&mut self, nodeid: &str) {
        let unfinished = self.tests.get(nodeid).is_some_and(|e| {
            e.call.is_none() && e.setup.as_deref() != Some("failed") && e.teardown.is_none()
        });
        if unfinished {
            self.tests.remove(nodeid);
        }
    }

    /// Record that a test passed only after `attempts` reruns.
    pub fn mark_flaky(&mut self, nodeid: String, attempts: u32) {
        if let Some(e) = self.tests.get_mut(&nodeid) {
            e.flaky = true;
        }
        self.flaky.push((nodeid, attempts));
    }

    /// All test entries, for doctor analysis.
    pub fn tests(&self) -> &BTreeMap<String, TestEntry> {
        &self.tests
    }

    /// Per worker: summed protocol seconds and test count, keyed by worker
    /// name (`serial` when none was recorded). A worker that ran no test is
    /// absent. The doctor's load balance and the history's per-run `busy`
    /// both read this, so they can't drift.
    pub fn busy_by_worker(&self) -> BTreeMap<&str, (f64, usize)> {
        let mut by_worker: BTreeMap<&str, (f64, usize)> = BTreeMap::new();
        for e in self.tests.values() {
            if let Some(d) = e.protocol_seconds() {
                let slot = by_worker
                    .entry(e.worker.as_deref().unwrap_or("serial"))
                    .or_default();
                slot.0 += d;
                slot.1 += 1;
            }
        }
        by_worker
    }

    /// Seconds of work the suite holds, however many workers shared it: every
    /// call plus every fixture's setup and teardown. A session fixture counts
    /// once, since each worker repeats it. Unlike the wall it does not depend
    /// on the worker count, and unlike [`Run::busy_by_worker`] it sees the
    /// setup of a test that failed or skipped there.
    pub fn work_seconds(&self) -> f64 {
        let calls: f64 = self.tests.values().filter_map(|e| e.duration).sum();
        let fixtures: f64 = self
            .fixture_times
            .iter()
            .map(|((_, scope), t)| {
                let secs = t.setup + t.teardown;
                if scope == "session" {
                    secs / t.count.max(1) as f64
                } else {
                    secs
                }
            })
            .sum();
        calls + fixtures
    }

    /// nodeid -> call duration as measured this run (the `--durations-regress`
    /// comparison). A test an interrupt stopped mid-run has no real duration
    /// and is left out.
    pub fn durations(&self) -> impl Iterator<Item = (&String, f64)> {
        self.tests
            .iter()
            .filter(|(_, e)| !e.interrupted)
            .filter_map(|(id, e)| e.duration.map(|d| (id, d)))
    }

    /// The durations worth learning, for the duration cache (LPT scheduling,
    /// `explain`, the `--durations-regress` baseline) and `--cache-push`:
    /// [`Run::durations`] minus failed tests (a fail-fast call's 0.0002s is
    /// not the test's cost) and tests `--durations-regress` flagged (adopting
    /// the regressed time would silence the gate on the next run). Their
    /// previous cached timing stays.
    /// A test that absorbed a wait left by the test before it teaches its
    /// fastest recorded time instead (the wait was not its own).
    /// Each comes with its own setup and teardown seconds
    /// ([`TestEntry::own_setup_seconds`]): `(nodeid, call, setup, teardown)`.
    pub fn learned_timings(&self) -> impl Iterator<Item = (&String, f64, f64, f64)> {
        self.durations().filter_map(|(id, d)| {
            let e = self.tests.get(id)?;
            (!e.any_phase_failed() && e.duration_regressed.is_none()).then(|| {
                let call = e.absorbed.as_ref().map_or(d, |(_, fast)| *fast);
                (id, call, e.own_setup_seconds(), e.own_teardown_seconds())
            })
        })
    }

    /// Tests skipped in setup (a mark, or a fixture that called `pytest.skip`),
    /// with their own setup and teardown seconds. They have no call phase, so
    /// [`Run::learned_timings`] leaves them out, but a fixture that waits for a
    /// missing server before it skips occupies the worker all the same.
    pub fn skipped_timings(&self) -> impl Iterator<Item = (&String, f64, f64)> {
        self.tests
            .iter()
            .filter(|(_, e)| {
                !e.interrupted
                    && !e.any_phase_failed()
                    && e.duration.is_none()
                    && e.setup.as_deref() == Some("skipped")
            })
            .map(|(id, e)| (id, e.own_setup_seconds(), e.own_teardown_seconds()))
    }

    /// Flag a test that carried a wait `culprit` left behind; `fast` is the
    /// time to learn for it (see [`TestEntry::absorbed`]).
    pub fn mark_absorbed(&mut self, nodeid: &str, culprit: &str, fast: f64) {
        if let Some(e) = self.tests.get_mut(nodeid) {
            e.absorbed = Some((culprit.to_string(), fast));
        }
    }

    /// Tests that carried a wait the test before them left: (test, culprit).
    pub fn absorbed(&self) -> impl Iterator<Item = (&String, &String)> {
        self.tests
            .iter()
            .filter_map(|(id, e)| e.absorbed.as_ref().map(|(c, _)| (id, c)))
    }

    /// Flag a test `--durations-regress` reported (see
    /// [`TestEntry::duration_regressed`]).
    pub fn mark_duration_regressed(&mut self, nodeid: &str, baseline: f64, new: f64) {
        if let Some(e) = self.tests.get_mut(nodeid) {
            e.duration_regressed = Some(DurationRegression { baseline, new });
        }
    }

    /// Record each test's leak (see [`TestEntry::leaked`]). Fixture leaks
    /// (`scope` set) stay in the doctor report: they belong to no one test.
    pub fn mark_leaks(&mut self, leaks: &[Leak]) {
        for l in leaks.iter().filter(|l| l.scope.is_none()) {
            if let Some(e) = self.tests.get_mut(&l.nodeid) {
                e.leaked = Some(TestLeak {
                    threads: l.threads,
                    fds: l.fds,
                    allowed: l.allowed.clone(),
                });
            }
        }
    }

    /// Tests `--durations-regress` flagged this run (see
    /// [`Run::mark_duration_regressed`]).
    pub fn duration_regressed_nodeids(&self) -> impl Iterator<Item = &String> {
        self.tests
            .iter()
            .filter_map(|(id, e)| e.duration_regressed.is_some().then_some(id))
    }

    /// [`Run::failed_nodeids`] minus the tests an interrupt stopped mid-run:
    /// the failures the run history (lastfailed, flakes) records.
    pub fn history_failed_nodeids(&self) -> impl Iterator<Item = &String> {
        self.tests
            .iter()
            .filter_map(|(id, e)| (e.any_phase_failed() && !e.interrupted).then_some(id))
    }

    /// nodeids with any failed phase, interrupted ones included.
    #[cfg(test)]
    pub fn failed_nodeids(&self) -> impl Iterator<Item = &String> {
        self.tests
            .iter()
            .filter_map(|(id, e)| e.any_phase_failed().then_some(id))
    }

    /// Failed tests that share a cause, largest group first: same exception
    /// type, same message once numbers and addresses are masked, and same
    /// deepest project frame. Only groups of two or more; quarantined and
    /// recovered (flaky) tests don't count.
    pub fn failure_groups(&self) -> Vec<FailureGroup> {
        let mut groups: BTreeMap<(String, String, Option<String>), FailureGroup> = BTreeMap::new();
        for (id, e) in &self.tests {
            if !e.any_phase_failed() || e.quarantined || e.flaky {
                continue;
            }
            let Some(c) = self.causes.get(id) else {
                continue;
            };
            let g = groups
                .entry((c.exc.clone(), cause_key(&c.message), c.at.clone()))
                .or_insert_with(|| FailureGroup {
                    exception: c.exc.clone(),
                    message: c.message.clone(),
                    at: c.at.clone(),
                    count: 0,
                    nodeids: Vec::new(),
                });
            g.count += 1;
            g.nodeids.push(id.clone());
        }
        let mut out: Vec<FailureGroup> = groups.into_values().filter(|g| g.count > 1).collect();
        out.sort_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| a.nodeids.cmp(&b.nodeids))
        });
        out
    }

    /// A failed test's first failure text (junit/html rendering).
    pub fn failure_text(&self, nodeid: &str) -> Option<&str> {
        let idx = *self.failure_by_id.get(nodeid)?;
        Some(self.failures[idx].longrepr.as_str())
    }

    pub fn all_passed(&self) -> bool {
        self.collect_errors.is_empty()
            && self
                .tests
                .values()
                .all(|e| e.quarantined || !e.any_phase_failed())
    }

    /// Demote failures matching --quarantine: they count as "quarantined",
    /// never fail the run, print separately. Returns demoted nodeids.
    /// Only actual failures are touched; a quarantined pass stays a pass.
    pub fn quarantine(&mut self, matches: impl Fn(&str) -> bool) -> Vec<String> {
        let mut demoted = Vec::new();
        for (nodeid, e) in &mut self.tests {
            if e.any_phase_failed() && matches(nodeid) {
                e.quarantined = true;
                demoted.push(nodeid.clone());
            }
        }
        demoted
    }

    /// pytest-style "N failed, N passed, ..." line from [`Run::counts`], with no
    /// warnings part. See [`Run::summary_line_with`].
    pub fn summary_line(&self) -> String {
        self.summary_line_with(0)
    }

    /// pytest's terminal summary line from [`Run::counts`] (per-report
    /// accounting) plus `warnings`: pytest's order and wording (`1 error`,
    /// `2 errors`, `1 warning`), then rstest's own buckets (flaky,
    /// quarantined), which pytest would append as unknown categories. Like
    /// pytest's line, collection errors count as errors and deselected items
    /// are shown. Nothing counted reads "no tests ran", like pytest.
    pub fn summary_line_with(&self, warnings: u64) -> String {
        let counts = self.counts();
        let n = |key: &str| {
            counts.get(key).copied().unwrap_or(0)
                + self.shown_subtests.get(key).copied().unwrap_or(0)
        };
        let parts = [
            (n("failed"), "failed", "failed"),
            (n("passed"), "passed", "passed"),
            (n("skipped"), "skipped", "skipped"),
            (
                self.deselected + self.budget_skipped.len() as u64,
                "deselected",
                "deselected",
            ),
            (n("xfailed"), "xfailed", "xfailed"),
            (n("xpassed"), "xpassed", "xpassed"),
            (warnings, "warning", "warnings"),
            (n("errors") + n("collect_errors"), "error", "errors"),
            // pytest's fixed category name: `1 subtests passed` too.
            (n("subtests passed"), "subtests passed", "subtests passed"),
            (n("flaky"), "flaky", "flaky"),
            (n("quarantined"), "quarantined", "quarantined"),
        ];
        let line = parts
            .iter()
            .filter(|(v, _, _)| *v > 0)
            .map(|(v, one, many)| format!("{v} {}", if *v == 1 { one } else { many }))
            .collect::<Vec<_>>()
            .join(", ");
        if line.is_empty() {
            "no tests ran".to_string()
        } else {
            line
        }
    }

    /// Outcome counts with pytest accounting: the single source of truth for
    /// the summary line AND the report-json envelope (never re-derive by
    /// walking `tests`). All keys always present (zeros) for a stable shape.
    /// Like pytest's terminal summary these count phase reports, not tests
    /// (see [`report_categories`]): a test that passes and then errors in
    /// teardown adds to both `passed` and `errors`. For one bucket per test
    /// use [`TestEntry::outcome`].
    pub fn counts(&self) -> BTreeMap<&'static str, u64> {
        let mut counts: BTreeMap<&'static str, u64> = [
            ("passed", 0),
            ("failed", 0),
            ("errors", 0),
            ("skipped", 0),
            ("xfailed", 0),
            ("xpassed", 0),
            ("flaky", 0),
            ("quarantined", 0),
            ("collect_errors", 0),
        ]
        .into();
        // A flaky test (passed only after a rerun) counts once, as `flaky`,
        // not also as `passed`: the buckets partition the tests.
        for entry in self.tests.values() {
            // pytest counts each failed subtest as a failure and the parent
            // by its own call outcome (unittest leaves it passed; the
            // `subtests` fixture fails it too).
            let call = if entry.subtests_failed > 0 && !entry.quarantined {
                *counts.entry("failed").or_default() += entry.subtests_failed;
                entry.own_call.as_deref()
            } else {
                entry.call.as_deref()
            };
            for category in report_categories(entry, call) {
                let category = match category {
                    "passed" if entry.flaky => "flaky",
                    c => c,
                };
                *counts.entry(category).or_default() += 1;
            }
        }
        *counts.entry("skipped").or_default() += self.collect_skips;
        *counts.entry("collect_errors").or_default() += self.collect_errors.len() as u64;
        counts
    }

    /// The schema-5 report document: the single typed source shared by the
    /// `--report-json` file writer and the HTML report's embedded blob, so the
    /// two can never drift. Field order is alphabetical throughout, matching the
    /// historical `serde_json::Map` output (no `preserve_order`).
    fn snapshot<'a>(&'a self, run_meta: &'a RunMeta) -> Snapshot<'a> {
        Snapshot {
            collect_error_reprs: self.collect_errors.iter().map(|(p, r)| (p, r)).collect(),
            collect_errors: self.collect_errors.iter().map(|(p, _)| p).collect(),
            failure_groups: self.failure_groups(),
            meta: SnapshotMeta {
                argv: &run_meta.argv,
                counts: self.counts(),
                // Two-decimal rounding preserved from the original emitter.
                duration_seconds: (run_meta.duration_seconds * 100.0).round() / 100.0,
                exitstatus: run_meta.exitstatus,
                plugins: &self.plugins,
                runner: "rstest",
                schema: REPORT_SCHEMA,
                // Sharding identity (only under --shard): lets `shard-verify`
                // reconcile the per-shard reports. Optional, no schema bump.
                shard: run_meta.shard.as_ref().map(|s| ShardJson {
                    collection_hash: &s.collection_hash,
                    collection_size: s.collection_size,
                    k: s.k,
                    n: s.n,
                    budget_skipped: &self.budget_skipped,
                }),
                shard_files: self.shard_files.as_ref(),
                started_at_epoch: run_meta.started_at_epoch,
                warm_template: run_meta.warm.as_ref().map(|w| WarmTemplateJson {
                    denied: w.denied,
                    import_seconds: (w.seconds * 100.0).round() / 100.0,
                    modules: w.modules,
                }),
                workers: run_meta.workers,
            },
            tests: &self.tests,
        }
    }

    /// The schema-5 report as a JSON value (the shared surface for the HTML
    /// embed and the tests). Serializing the typed [`Snapshot`] through a
    /// `Value` alphabetizes every key, exactly as the previous hand-built map
    /// did, so the bytes are unchanged.
    pub fn snapshot_value(&self, run_meta: &RunMeta) -> serde_json::Value {
        serde_json::to_value(self.snapshot(run_meta)).unwrap_or_default()
    }

    pub fn write_snapshot(&self, path: &Path, run_meta: &RunMeta) -> Result<()> {
        // Serialize through the `Value` (like the HTML embed) so every key stays
        // alphabetical, byte-for-byte identical to the pre-typed-struct output.
        crate::reporting::write_output(path, serde_json::to_vec(&self.snapshot_value(run_meta))?)
    }
}

impl TestEntry {
    /// The pytest-style outcome bucket for this entry
    /// (`passed`/`failed`/`errors`/`skipped`/`xfailed`/`xpassed`/`quarantined`).
    pub fn outcome(&self) -> &'static str {
        classify(self)
    }

    /// Whether any phase (setup/call/teardown) reported `failed`. The raw
    /// phase-level signal behind `--lf`/quarantine/`all_passed`/CI annotations —
    /// distinct from `outcome()`, which buckets a setup/teardown failure as
    /// `errors` and hides a quarantined failure. Callers wanting the truth of
    /// "did this test fail in any phase" use this; callers wanting the pytest
    /// display bucket use `outcome()`.
    pub fn any_phase_failed(&self) -> bool {
        [&self.setup, &self.call, &self.teardown]
            .iter()
            .any(|p| p.as_deref() == Some("failed"))
    }

    /// Wall time of the whole test protocol (setup + call + teardown), the
    /// time the test actually occupied its worker. `None` when the call phase
    /// never reported (same population as `duration`).
    pub fn protocol_seconds(&self) -> Option<f64> {
        self.duration
            .map(|d| d + self.setup_seconds + self.teardown_seconds)
    }

    /// Setup seconds of the test's own (function-scoped) fixtures: the setup
    /// phase minus the wider fixtures it happened to set up first.
    pub fn own_setup_seconds(&self) -> f64 {
        (self.setup_seconds - self.wide_setup_seconds).max(0.0)
    }

    /// [`TestEntry::own_setup_seconds`] for the teardown phase. The last test
    /// of a scope tears down that scope's fixtures too.
    pub fn own_teardown_seconds(&self) -> f64 {
        (self.teardown_seconds - self.wide_teardown_seconds).max(0.0)
    }

    /// CPU time of the whole protocol, when the call phase's CPU was measured.
    /// A phase whose CPU was not reported counts as 0.
    pub fn protocol_cpu(&self) -> Option<f64> {
        self.cpu
            .map(|c| c + self.setup_cpu.unwrap_or(0.0) + self.teardown_cpu.unwrap_or(0.0))
    }
}

/// pytest's terminal accounting for one test (`pytest_report_teststatus` per
/// phase report), with `call` as its call outcome: every setup/call/teardown
/// report lands in its own category, so a test can count more than once. A
/// passed setup/teardown counts nowhere; a failed one is an error and a
/// skipped one is skipped (xfailed when the test is an expected failure: an
/// xfail test's teardown error is reported as xfailed). The call counts by its
/// own outcome. A quarantined test counts once, as `quarantined` (rstest's
/// bucket, no pytest twin). An entry with no countable report (a worker lost
/// it mid-test) falls back to [`classify_call`].
fn report_categories(e: &TestEntry, call: Option<&str>) -> Vec<&'static str> {
    if e.quarantined {
        return vec!["quarantined"];
    }
    let phases = [
        (false, e.setup.as_deref()),
        (true, call),
        (false, e.teardown.as_deref()),
    ];
    let categories: Vec<&'static str> = phases
        .into_iter()
        .filter_map(|(is_call, outcome)| {
            Some(match outcome? {
                "skipped" if e.wasxfail => "xfailed",
                "skipped" => "skipped",
                "passed" if is_call && e.wasxfail => "xpassed",
                "passed" if is_call => "passed",
                "failed" if is_call => "failed",
                "failed" => "errors",
                _ => return None,
            })
        })
        .collect();
    if categories.is_empty() {
        vec![classify_call(e, call)]
    } else {
        categories
    }
}

/// Bucket a `TestEntry` into its pytest-style outcome. This is the Rust twin of
/// the `outcomeOf()` function embedded in the HTML report (`html.rs`) — the two
/// implement the SAME decision tree and MUST be changed together, or the HTML
/// report will disagree with the summary/report-json/junit for the same entry.
fn classify(e: &TestEntry) -> &'static str {
    classify_call(e, e.call.as_deref())
}

/// [`classify`] with the call outcome given explicitly.
fn classify_call(e: &TestEntry, call: Option<&str>) -> &'static str {
    if e.quarantined {
        return "quarantined";
    }
    let setup = e.setup.as_deref();
    if setup == Some("failed") || e.teardown.as_deref() == Some("failed") {
        return "errors";
    }
    if setup == Some("skipped") || call == Some("skipped") {
        return if e.wasxfail { "xfailed" } else { "skipped" };
    }
    match call {
        Some("passed") => {
            if e.wasxfail {
                "xpassed"
            } else {
                "passed"
            }
        }
        Some("failed") => "failed",
        _ => "errors",
    }
}

#[cfg(test)]
mod tests;
