use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;
use serde::Serialize;

use crate::scheduling::proto;

/// Terminal rendering (`print_*`) lives here; the data model stays in this module.
mod render;
pub(crate) use render::{trim_message, wcswidth};

/// Per-test phase outcomes, mirroring the compat-harness recorder schema
/// (rstest-research/harness/recorder.py) so `diff_snapshots.py` can gate
/// rstest output directly against pytest baselines.
#[derive(Debug, Default, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct TestEntry {
    /// Setup-phase outcome: `"passed"`, `"failed"` or `"skipped"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(with = "String"))]
    pub setup: Option<String>,
    /// Call-phase outcome: `"passed"`, `"failed"` or `"skipped"`. Absent when
    /// the test was skipped at setup; an xfail test records `"skipped"` with
    /// `wasxfail`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(with = "String"))]
    pub call: Option<String>,
    /// Teardown-phase outcome: `"passed"`, `"failed"` or `"skipped"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(with = "String"))]
    pub teardown: Option<String>,
    /// Call-phase wall time in seconds, 4 decimal places.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(with = "f64"))]
    pub duration: Option<f64>,
    /// `true` when the test was an expected failure (xfail or xpass); absent
    /// otherwise.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wasxfail: bool,
    /// Worker that produced the final outcome (pool runs only).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(with = "String"))]
    pub worker: Option<String>,
    /// pytest's skip message (first 200 characters), keeping its `Skipped: `
    /// prefix.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(with = "String"))]
    pub skip_reason: Option<String>,
    /// Call-phase CPU time (process_time plus reaped child processes), present
    /// only when measured (`--doctor` or a live-stream run). Serialized when
    /// present so a report-json consumer can spot wait-bound tests (wall ≫
    /// cpu); omitted on a plain run so the snapshot stays byte-comparable to
    /// the pytest baseline.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(with = "f64"))]
    pub cpu: Option<f64>,
    /// Leak check: threads / open fds the test created that are still open
    /// after its teardown (from the teardown report). Doctor-internal; not serialized to report-json.
    #[serde(skip)]
    pub thread_delta: Option<i64>,
    #[serde(skip)]
    pub fd_delta: Option<i64>,
    /// Leak check: the test's `@pytest.mark.xleak` reason when the marker
    /// covered its leak, or marks it stale (no delta). Not serialized.
    #[serde(skip)]
    pub(crate) xleak: Option<String>,
    /// Setup / teardown phase wall time (latest attempt). Doctor-internal: the
    /// doctor counts a test's whole protocol (fixtures included), not only its
    /// call phase. Not serialized to report-json.
    #[serde(skip)]
    pub setup_seconds: f64,
    #[serde(skip)]
    pub teardown_seconds: f64,
    /// The part of `setup_seconds` spent setting up session, package, module
    /// and class fixtures; the rest is the test's own (function fixture)
    /// setup, see [`TestEntry::own_setup_seconds`]. Not serialized.
    #[serde(skip)]
    pub wide_setup_seconds: f64,
    /// Setup / teardown phase CPU time, present only when measured (the same
    /// runs that measure `cpu`). Doctor-internal; not serialized.
    #[serde(skip)]
    pub setup_cpu: Option<f64>,
    #[serde(skip)]
    pub teardown_cpu: Option<f64>,
    /// The test's `@pytest.mark.timeout` in seconds, when it has one.
    /// Doctor-internal; not serialized.
    #[serde(skip)]
    pub marker_timeout: Option<f64>,
    /// Passed only after one or more reruns (--reruns or @pytest.mark.flaky).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub flaky: bool,
    /// Failure text (assertion repr / traceback), failures only.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(with = "String"))]
    pub longrepr: Option<String>,
    /// The outcome was fabricated because the worker died on this test
    /// (crash or --worker-timeout kill), or the test was running when
    /// SIGINT/SIGTERM stopped the run; not produced by pytest.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub crashed: bool,
    /// The run was interrupted (SIGINT/SIGTERM) while this test was running:
    /// its failure is the fabricated `crashed` one, not a real outcome, so the
    /// run history (lastfailed, flakes, durations) leaves it out. Not
    /// serialized: report-json shows it as `crashed`.
    #[serde(skip)]
    pub interrupted: bool,
    /// `--durations-regress` flagged this test: the baseline it was compared
    /// against and this run's time. Its duration is kept out of the duration
    /// cache so the baseline stays in place (the gate keeps firing until the
    /// test is back under the threshold). Absent unless flagged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_regressed: Option<DurationRegression>,
    /// Set when the test ran right after a known absorbed-wait culprit on its
    /// worker and its call carried that wait (see
    /// [`crate::reporting::absorbed`]): the culprit, and the test's fastest
    /// recorded passing call, which is learned instead of this run's time.
    #[serde(skip)]
    pub absorbed: Option<(String, f64)>,
    /// Source line of the test (0-based, from pytest's report.location),
    /// for editor mapping. Absent when pytest reports no location.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(with = "u64"))]
    pub lineno: Option<u64>,
    /// Failed, but matched the --quarantine list or the --auto-quarantine
    /// set: reported distinctly, never fatal to the run.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub quarantined: bool,
    /// Not executed this run: unchanged since the last green run, so its prior
    /// pass was carried forward (`--incremental`). Still counts as passed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cached: bool,
    /// Failed subtests (unittest `subTest` / the `subtests` fixture). Any
    /// makes `call` "failed"; each also counts as one `failed`, as in pytest.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub subtests_failed: u64,
    /// The parent's own call outcome once a subtest failed (`call` then reads
    /// "failed"): pytest counts the parent by it, apart from its subtests.
    #[serde(skip)]
    pub(crate) own_call: Option<String>,
    /// Short test summary only: the xfail/xpass reason and where a skip
    /// happened (see [`proto::Report`]). Not serialized.
    #[serde(skip)]
    pub(crate) xfail_reason: Option<String>,
    #[serde(skip)]
    pub(crate) skip_location: Option<(String, Option<u64>)>,
    /// Leak check (`--fail-on-leak` / `--doctor`): threads / fds the test
    /// left open after its teardown, the same record as the doctor report's
    /// `leaks` entry. Absent unless the check ran and the test leaked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leaked: Option<TestLeak>,
}

/// A `--durations-regress` hit on one test: call seconds before and now.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct DurationRegression {
    /// What the test was compared against: its history median, or the last
    /// recorded time when the history is short.
    pub baseline: f64,
    /// This run's call seconds.
    pub new: f64,
}

/// A test's leaked resources, as `--report-json` records them.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct TestLeak {
    /// Threads the test created that outlived its teardown.
    pub threads: i64,
    /// Fds the test opened that are still open after its teardown.
    pub fds: i64,
    /// Why the leak is expected (`xfail: ...` / `xleak: ...`), so
    /// `--fail-on-leak` does not gate on it; absent for an unexpected leak.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(with = "String"))]
    pub allowed: Option<String>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Sharding identity stamped into report-json meta when `--shard K/N` is active,
/// so `rstest shard-verify` can prove the shards covered the whole suite without
/// a separate collection pass. `collection_hash`/`collection_size` are the
/// sha256 of the full ordered nodeid list and its length, as agreed by every
/// worker (identical across shards of the same run).
#[derive(Default, Clone)]
pub struct ShardMeta {
    pub k: usize,
    pub n: usize,
    pub collection_hash: String,
    pub collection_size: u64,
}

/// Current report-json document version (`meta.schema`). Shared by the
/// single-run writer and the monorepo merge so the two can't disagree.
/// History: 2 added longrepr/crashed+version; 3 added the envelope (counts,
/// duration_seconds, started_at_epoch, workers, argv); 4 added per-test
/// lineno; 5 added quarantined.
pub const REPORT_SCHEMA: u32 = 5;

/// Run-level metadata for the report-json envelope (schema 5).
pub struct RunMeta {
    pub exitstatus: i32,
    pub duration_seconds: f64,
    pub started_at_epoch: u64,
    pub workers: usize,
    pub argv: Vec<String>,
    /// Present only for a `--shard K/N` run; drives `shard-verify`.
    pub shard: Option<ShardMeta>,
    /// What the `--fork-pool=app` template imported, when one ran.
    pub warm: Option<crate::scheduling::warm::Stats>,
}

/// The `--report-json` document (schema 5). Fields are declared alphabetically
/// to match the historical output; borrows the run's data so the writer and the
/// HTML embed serialize the same source without cloning.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct Snapshot<'a> {
    /// Each collect error's traceback, keyed by its `collect_errors` path,
    /// including `<session: ...>` errors that escaped the whole session.
    /// Absent when there are none.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub collect_error_reprs: BTreeMap<&'a String, &'a String>,
    /// Paths of collectors that failed to import/collect.
    pub collect_errors: Vec<&'a String>,
    /// Failures that share a cause (same exception, message and project
    /// frame), largest group first. Only groups of two or more; absent when
    /// there are none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failure_groups: Vec<FailureGroup>,
    /// Run metadata: argv, counts, exit status, schema version, shard.
    pub meta: SnapshotMeta<'a>,
    /// Per-test outcomes, keyed by node id.
    pub tests: &'a BTreeMap<String, TestEntry>,
}

/// Run-level envelope for the report document.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct SnapshotMeta<'a> {
    /// The process argv the run was invoked with.
    pub argv: &'a [String],
    /// Outcome counts (pytest accounting); all keys always present.
    pub counts: BTreeMap<&'static str, u64>,
    /// Wall-clock run duration, rounded to two decimals.
    pub duration_seconds: f64,
    /// Test-session exit status, recorded before the post-run gates
    /// (`--fail-on-leak`, `--durations-regress`, `--doctor-fail-on`,
    /// `--cov-fail-under`, `--cov-diff-fail-under`) can raise the process
    /// exit to 1.
    pub exitstatus: i32,
    /// Constant producer tag: always `"rstest"`.
    pub runner: &'static str,
    /// Document schema version.
    pub schema: u32,
    /// Sharding identity; present only under `--shard K/N`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(with = "ShardJson<'a>"))]
    pub shard: Option<ShardJson<'a>>,
    /// Unix epoch (seconds) the run started.
    pub started_at_epoch: u64,
    /// The `--fork-pool=app` warm template this run's workers were forked
    /// from; present only when one imported the app this run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warm_template: Option<WarmTemplateJson>,
    /// Worker count for the run (`-n`).
    pub workers: usize,
}

/// `meta.warm_template`: what the `--fork-pool=app` template imported.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct WarmTemplateJson {
    /// Modules on the warm manifest's deny list: imported per worker instead.
    pub denied: usize,
    /// Wall time of the template's imports, in seconds (two decimals).
    pub import_seconds: f64,
    /// Modules the template imported before forking the workers.
    pub modules: usize,
}

/// Failures with one cause: the same exception type, message (numbers and
/// addresses masked) and deepest project frame.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct FailureGroup {
    /// Exception type name.
    pub exception: String,
    /// The first member's exception message (first line).
    pub message: String,
    /// `path:line` of the deepest traceback frame in project code, or null
    /// when every frame was outside the project.
    pub at: Option<String>,
    /// Number of failed tests in the group.
    pub count: usize,
    /// The failed tests, sorted.
    pub nodeids: Vec<String>,
}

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

/// Sharding identity block (only under `--shard`).
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ShardJson<'a> {
    /// sha256 of the full ordered nodeid list (identical across shards).
    pub collection_hash: &'a str,
    /// Number of collected nodeids.
    pub collection_size: u64,
    /// This shard's index (1-based).
    pub k: usize,
    /// Total shard count.
    pub n: usize,
    /// Tests in this shard's bucket that `--budget` left out, so
    /// `shard-verify` counts them as covered rather than dropped.
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    pub budget_skipped: &'a [String],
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

/// Byte cap on any failure/collection-error text we persist. junit/html embed
/// it and the console failures block prints it, so an uncapped copy would let a
/// multi-MB traceback (pandas scale) land unbounded in those artifacts. One cap
/// applied at every recording site keeps all persisted failure text bounded.
const FAILURE_TEXT_CAP: usize = 20_000;

/// How the failures block wraps each failure - CI log UIs fold on
/// vendor-specific markers.
#[derive(Clone, Copy, PartialEq)]
pub enum FailureWrap {
    Plain,
    /// GitLab `section_start`/`section_end`, collapsed by default.
    GitlabSection,
    /// Buildkite `+++` group header, expanded by default.
    BuildkiteGroup,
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
            let switches = crate::cli::short_switches(a);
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
    /// `--incremental`: what the workers saw the project read, list and spawn
    /// (see [`proto::Inputs`]), over the whole run.
    pub inputs: SeenInputs,
    /// Every fixture's setups and their setup and teardown seconds, by
    /// (`baseid::argname`, scope), summed over the workers: kept in the run
    /// history.
    pub fixture_times: BTreeMap<(String, String), FixtureTotals>,
    /// Each test's declared fixtures (`baseid::argname`), from the setup
    /// report its worker sent (empty: it declares none): kept in
    /// `fixture_uses.json` for `rstest explain`.
    pub fixture_uses: BTreeMap<String, Vec<String>>,
}

/// [`proto::Inputs`] folded over every report of a run.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct SeenInputs {
    pub reads: std::collections::BTreeSet<String>,
    pub dirs: std::collections::BTreeSet<String>,
    /// Tests that spawned a process in their call phase.
    pub spawners: std::collections::BTreeSet<String>,
    /// A process was spawned outside any test's call phase.
    pub spawned_outside: bool,
}

/// One fixture's setups in a run and their summed setup and teardown seconds.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FixtureTotals {
    pub count: u64,
    pub setup: f64,
    pub teardown: f64,
}

/// A `pytest.exit(reason, returncode)` that stopped the run.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionExit {
    pub reason: String,
    /// The run's exit code, as under pytest (2 when none was given).
    pub returncode: i32,
}

impl SessionExit {
    /// pytest's `!!! _pytest.outcomes.Exit: <reason> !!!` banner.
    pub fn banner(&self) -> String {
        format!(
            "!!!!!!!!!! _pytest.outcomes.Exit: {} !!!!!!!!!!",
            self.reason
        )
    }
}

/// How a SIGINT/SIGTERM stopped the run, for the closing summary.
#[derive(Debug, Clone, PartialEq)]
pub struct Interruption {
    /// The signal's name (`SIGINT`).
    pub signal: String,
    /// Selected tests that never started; `None` when the total is unknown
    /// (a lazy run stopped before collection finished).
    pub not_run: Option<u64>,
}

impl Interruption {
    /// pytest's `!!! Interrupted: ... !!!` banner, with how many tests did not
    /// run when that is known.
    pub fn banner(&self) -> String {
        let what = match self.not_run {
            Some(1) => format!("Interrupted by {}: 1 test did not run", self.signal),
            Some(n) => format!("Interrupted by {}: {n} tests did not run", self.signal),
            None => format!("Interrupted by {}", self.signal),
        };
        format!("!!!!!!!!!!!!!!!!!!!! {what} !!!!!!!!!!!!!!!!!!!!")
    }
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

    pub fn record(&mut self, worker: Option<usize>, r: proto::Report) {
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
        if let Some(fx) = &r.fixtures {
            self.fixture_uses.insert(r.nodeid.clone(), fx.clone());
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
        let entry = self.tests.entry(r.nodeid).or_default();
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
    /// Each comes with its own setup seconds
    /// ([`TestEntry::own_setup_seconds`]): `(nodeid, call, setup)`.
    pub fn learned_timings(&self) -> impl Iterator<Item = (&String, f64, f64)> {
        self.durations().filter_map(|(id, d)| {
            let e = self.tests.get(id)?;
            (!e.any_phase_failed() && e.duration_regressed.is_none()).then(|| {
                let call = e.absorbed.as_ref().map_or(d, |(_, fast)| *fast);
                (id, call, e.own_setup_seconds())
            })
        })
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
    pub fn mark_leaks(&mut self, leaks: &[crate::doctor::Leak]) {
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

    /// (nodeid, longrepr) pairs for failed tests (junit rendering).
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
mod tests {
    use super::*;

    #[test]
    fn report_chars_resolve_like_pytest_getreportopt() {
        let r = |opts: &[&str]| super::report_chars(opts.iter().copied());
        assert_eq!(r(&[]), "fE");
        assert_eq!(r(&["-rA"]), "PpsxXEf");
        assert_eq!(r(&["-r", "a"]), "sxXEf");
        assert_eq!(r(&["-vrA"]), "PpsxXEf", "a cluster ending in -r");
        assert_eq!(r(&["--report-chars=fs"]), "fs");
        assert_eq!(r(&["--report-chars", "FS"]), "fs", "old aliases lowered");
        assert_eq!(r(&["-rN"]), "");
        assert_eq!(r(&["-rNf"]), "f", "N resets what came before");
        assert_eq!(
            r(&["-rffw"]),
            "f",
            "deduped, w left to the warnings summary"
        );
        assert_eq!(r(&["-rA", "-k", "x", "-rs"]), "s", "the last -r wins");
        assert_eq!(r(&["-ksmoke"]), "fE", "-k's value is not -r");
    }

    #[test]
    fn tb_style_last_flag_wins_in_both_forms() {
        assert_eq!(TbStyle::from_opts([]), TbStyle::Full);
        assert_eq!(TbStyle::from_opts(["--tb=line"]), TbStyle::Line);
        assert_eq!(TbStyle::from_opts(["--tb", "no", "-q"]), TbStyle::No);
        assert_eq!(TbStyle::from_opts(["--tb=no", "--tb=short"]), TbStyle::Full);
        // A trailing bare --tb (pytest rejects it) changes nothing.
        assert_eq!(TbStyle::from_opts(["--tb=line", "--tb"]), TbStyle::Line);
    }

    fn report(nodeid: &str, when: &str, outcome: &str) -> proto::Report {
        proto::Report {
            start: None,
            stop: None,
            nodeid: nodeid.into(),
            when: when.into(),
            outcome: outcome.into(),
            duration: 0.123456,
            longrepr: (outcome == "failed").then(|| "boom".into()),
            wasxfail: false,
            skip_reason: None,
            cpu: None,
            wide_setup: None,
            thread_delta: None,
            fd_delta: None,
            sections: Vec::new(),
            lineno: None,
            subtest: false,
            crash: None,
            cause: None,
            xfail_reason: None,
            skip_location: None,
            network: Vec::new(),
            inputs: None,
            fixtures: None,
            marker_timeout: None,
            no_rerun: false,
            subtest_desc: None,
            subtest_shown: false,
            xleak: None,
        }
    }

    #[test]
    fn a_plugin_phase_failure_is_a_failure_not_an_error() {
        // pytest-forked reports a crashed child as one `when="???"` report
        // (no setup/teardown); pytest counts it as failed, so must rstest.
        let mut run = Run::default();
        run.record(None, report("t.py::test_segv", "???", "failed"));
        let c = run.counts();
        assert_eq!((c["failed"], c["errors"]), (1, 0));
    }

    fn full(run: &mut Run, nodeid: &str, outcome: &str) {
        run.record(None, report(nodeid, "setup", "passed"));
        run.record(None, report(nodeid, "call", outcome));
        run.record(None, report(nodeid, "teardown", "passed"));
    }

    /// A test whose call failed with `exc: message`, raised through `at`.
    fn crashed(run: &mut Run, nodeid: &str, exc: &str, message: &str, at: Option<&str>) {
        run.record(None, report(nodeid, "setup", "passed"));
        let mut r = report(nodeid, "call", "failed");
        r.cause = Some(proto::Cause {
            exc: exc.into(),
            message: message.into(),
            at: at.map(String::from),
        });
        run.record(None, r);
        run.record(None, report(nodeid, "teardown", "passed"));
    }

    #[test]
    fn cause_key_masks_numbers_and_addresses() {
        assert_eq!(
            cause_key("[Errno 111] Connection refused: 127.0.0.1:5432"),
            "[Errno N] Connection refused: N.N.N.N:N"
        );
        assert_eq!(
            cause_key("<Session object at 0x7f3a2b1c> is closed"),
            "<Session object at <addr>> is closed"
        );
    }

    #[test]
    fn failure_groups_share_exception_message_and_frame() {
        let mut run = Run::default();
        let refused = |port: u32| format!("[Errno 111] Connection refused: port {port}");
        for (i, id) in ["t/a.py::x", "t/b.py::y", "t/c.py::z"].iter().enumerate() {
            crashed(
                &mut run,
                id,
                "ConnectionRefusedError",
                &refused(5432 + i as u32),
                Some("app/db.py:12"),
            );
        }
        // Same exception, other frame: its own cause.
        crashed(
            &mut run,
            "t/d.py::w",
            "ConnectionRefusedError",
            &refused(1),
            Some("app/cache.py:3"),
        );
        crashed(
            &mut run,
            "t/e.py::v",
            "ConnectionRefusedError",
            &refused(2),
            Some("app/cache.py:3"),
        );
        // Unique assertion in a test body: no group of one.
        crashed(
            &mut run,
            "t/f.py::u",
            "AssertionError",
            "assert 1 == 2",
            Some("t/f.py:7"),
        );
        // Quarantined and flaky members don't count.
        crashed(
            &mut run,
            "t/g.py::q",
            "ConnectionRefusedError",
            &refused(9),
            Some("app/db.py:12"),
        );
        run.quarantine(|id| id == "t/g.py::q");
        // A failure with no crash info (an old worker) is never grouped.
        full(&mut run, "t/h.py::old", "failed");

        let groups = run.failure_groups();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].count, 3);
        assert_eq!(groups[0].at.as_deref(), Some("app/db.py:12"));
        assert_eq!(groups[0].nodeids, ["t/a.py::x", "t/b.py::y", "t/c.py::z"]);
        assert_eq!(groups[0].message, refused(5432));
        assert_eq!(groups[1].nodeids, ["t/d.py::w", "t/e.py::v"]);

        // report-json carries them, and leaves the key out when there are none.
        let meta = RunMeta {
            exitstatus: 1,
            duration_seconds: 1.0,
            started_at_epoch: 0,
            workers: 2,
            argv: Vec::new(),
            warm: None,
            shard: None,
        };
        let v = run.snapshot_value(&meta);
        assert_eq!(
            v["failure_groups"][0]["exception"],
            "ConnectionRefusedError"
        );
        assert_eq!(v["failure_groups"][0]["count"], 3);
        let mut quiet = Run::default();
        full(&mut quiet, "t/a.py::x", "failed");
        assert!(quiet.snapshot_value(&meta).get("failure_groups").is_none());
    }

    #[test]
    fn report_json_carries_the_warm_template_only_when_one_ran() {
        let mut run = Run::default();
        full(&mut run, "t/a.py::x", "passed");
        let mut meta = RunMeta {
            exitstatus: 0,
            duration_seconds: 1.0,
            started_at_epoch: 0,
            workers: 4,
            argv: Vec::new(),
            warm: None,
            shard: None,
        };
        assert!(run.snapshot_value(&meta)["meta"]
            .get("warm_template")
            .is_none());
        meta.warm = Some(crate::scheduling::warm::Stats {
            modules: 312,
            denied: 4,
            seconds: 1.8349,
        });
        let w = &run.snapshot_value(&meta)["meta"]["warm_template"];
        assert_eq!(w["modules"], 312);
        assert_eq!(w["denied"], 4);
        assert_eq!(w["import_seconds"], 1.83);
    }

    #[test]
    fn failure_group_cause_matches_failure_text() {
        let mut run = Run::default();
        let refused = |r: &mut proto::Report| {
            r.cause = Some(proto::Cause {
                exc: "ConnectionRefusedError".into(),
                message: "[Errno 111] Connection refused".into(),
                at: Some("app/db.py:12".into()),
            });
        };
        for id in ["t/a.py::x", "t/b.py::y"] {
            run.record(None, report(id, "setup", "passed"));
            let mut call = report(id, "call", "failed");
            refused(&mut call);
            run.record(None, call);
        }
        // Its own assertion first, then the shared teardown error: it keeps
        // the assertion as its cause, matching its failure text.
        run.record(None, report("t/c.py::z", "setup", "passed"));
        let mut call = report("t/c.py::z", "call", "failed");
        call.longrepr = Some("assert 1 == 2".into());
        call.cause = Some(proto::Cause {
            exc: "AssertionError".into(),
            message: "assert 1 == 2".into(),
            at: Some("t/c.py:7".into()),
        });
        run.record(None, call);
        let mut teardown = report("t/c.py::z", "teardown", "failed");
        refused(&mut teardown);
        run.record(None, teardown);
        // A first failure without a cause (a crash report) isn't grouped by a
        // later attempt's cause either.
        run.record(None, report("t/d.py::w", "call", "failed"));
        let mut rerun = report("t/d.py::w", "call", "failed");
        refused(&mut rerun);
        run.record(None, rerun);

        let groups = run.failure_groups();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].nodeids, ["t/a.py::x", "t/b.py::y"]);
        assert_eq!(run.failure_text("t/c.py::z"), Some("assert 1 == 2"));
    }

    #[test]
    fn quarantine_demotes_only_matching_failures() {
        let mut run = Run::default();
        full(&mut run, "a.py::known_flake", "failed");
        full(&mut run, "a.py::real_bug", "failed");
        full(&mut run, "a.py::listed_but_green", "passed");
        let demoted =
            run.quarantine(|id| id == "a.py::known_flake" || id == "a.py::listed_but_green");
        assert_eq!(demoted, vec!["a.py::known_flake"]);
        let counts = run.counts();
        assert_eq!(counts["quarantined"], 1);
        assert_eq!(counts["failed"], 1);
        assert_eq!(counts["passed"], 1); // green listed test stays a pass
        assert!(!run.all_passed()); // the real bug still fails the run
        run.quarantine(|_| true);
        assert!(run.all_passed()); // everything quarantined -> green
        assert!(run.summary_line().contains("2 quarantined"));
        // lastfailed still remembers quarantined failures (--lf must rerun them)
        assert_eq!(run.failed_nodeids().count(), 2);
    }

    #[test]
    fn teardown_report_carries_leak_deltas_onto_entry() {
        let mut run = Run::default();
        run.record(None, report("a.py::leaker", "setup", "passed"));
        run.record(None, report("a.py::leaker", "call", "passed"));
        // Deltas ride the teardown report (measured after teardown runs).
        let mut td = report("a.py::leaker", "teardown", "passed");
        td.thread_delta = Some(3);
        td.fd_delta = Some(2);
        run.record(None, td);

        let entry = run.tests().get("a.py::leaker").expect("entry recorded");
        assert_eq!(entry.thread_delta, Some(3));
        assert_eq!(entry.fd_delta, Some(2));
    }

    #[test]
    fn summary_counts_by_phase() {
        let mut run = Run::default();
        full(&mut run, "a.py::pass1", "passed");
        full(&mut run, "a.py::pass2", "passed");
        full(&mut run, "a.py::fail", "failed");
        full(&mut run, "a.py::skip", "skipped");
        // setup failure counts as error, not failure
        run.record(None, report("a.py::err", "setup", "failed"));
        assert_eq!(run.summary_line(), "1 failed, 2 passed, 1 skipped, 1 error");
        assert!(!run.all_passed());
    }

    #[test]
    fn all_passed_and_lastfailed() {
        let mut run = Run::default();
        full(&mut run, "a.py::ok", "passed");
        assert!(run.all_passed());
        full(&mut run, "a.py::bad", "failed");
        let failed: Vec<&String> = run.failed_nodeids().collect();
        assert_eq!(failed, vec!["a.py::bad"]);
    }

    #[test]
    fn teardown_error_counts_alongside_call_outcome() {
        // pytest counts reports, not tests: a passing (or failing) call plus a
        // teardown error is one passed (failed) AND one error.
        let mut run = Run::default();
        full(&mut run, "a.py::ok", "passed");
        for (id, call) in [("a.py::pass_td", "passed"), ("a.py::fail_td", "failed")] {
            run.record(None, report(id, "setup", "passed"));
            run.record(None, report(id, "call", call));
            run.record(None, report(id, "teardown", "failed"));
        }
        // setup + teardown both erroring is two errors, as in pytest.
        run.record(None, report("a.py::both", "setup", "failed"));
        run.record(None, report("a.py::both", "teardown", "failed"));
        let counts = run.counts();
        assert_eq!(counts["passed"], 2);
        assert_eq!(counts["failed"], 1);
        assert_eq!(counts["errors"], 4);
        assert_eq!(run.summary_line(), "1 failed, 2 passed, 4 errors");
        // One display bucket per test is unchanged: teardown error wins.
        assert_eq!(run.tests()["a.py::pass_td"].outcome(), "errors");
        assert!(!run.green_nodeids().contains("a.py::pass_td"));
    }

    #[test]
    fn xfail_teardown_error_counts_as_xfailed() {
        // pytest's skipping plugin turns an xfail test's teardown exception
        // into an xfailed report, so xfail+td error is 2 xfailed and
        // xpass+td error is 1 xpassed + 1 xfailed.
        let mut run = Run::default();
        for (id, call) in [("a.py::xf", "skipped"), ("a.py::xp", "passed")] {
            run.record(None, report(id, "setup", "passed"));
            let mut c = report(id, "call", call);
            c.wasxfail = true;
            run.record(None, c);
            let mut td = report(id, "teardown", "skipped");
            td.wasxfail = true;
            run.record(None, td);
        }
        assert_eq!(run.summary_line(), "3 xfailed, 1 xpassed");
        assert!(run.all_passed());
    }

    #[test]
    fn quarantined_and_orphan_entries_count_once() {
        let mut run = Run::default();
        run.record(None, report("a.py::q", "call", "failed"));
        run.record(None, report("a.py::q", "teardown", "failed"));
        run.quarantine(|id| id == "a.py::q");
        // Only a passed setup arrived (worker lost the test): still counted.
        run.record(None, report("a.py::lost", "setup", "passed"));
        let counts = run.counts();
        assert_eq!(counts["quarantined"], 1);
        assert_eq!(counts["errors"], 1);
        assert_eq!(counts["failed"], 0);
    }

    #[test]
    fn summary_line_uses_pytest_order_and_wording() {
        let mut run = Run::default();
        full(&mut run, "a.py::ok", "passed");
        full(&mut run, "a.py::bad", "failed");
        full(&mut run, "a.py::bad2", "failed");
        run.record(None, report("a.py::err", "setup", "failed"));
        run.deselected = 3;
        run.collect_error("b.py".into(), "ImportError".into());
        assert_eq!(
            run.summary_line_with(1),
            "2 failed, 1 passed, 3 deselected, 1 warning, 2 errors"
        );
        assert!(run.summary_line_with(2).contains("2 warnings, 2 errors"));
        // Tests --budget left out count as deselected, as pytest would say.
        run.budget_skipped = vec!["c.py::x".into(), "c.py::y".into()];
        assert!(run.summary_line().contains("1 passed, 5 deselected"));
    }

    #[test]
    fn collect_errors_block_all_passed() {
        let mut run = Run::default();
        full(&mut run, "a.py::ok", "passed");
        run.collect_error("b.py".into(), "ImportError".into());
        assert!(!run.all_passed());
        // pytest's summary counts a collection error among its errors.
        assert_eq!(run.summary_line(), "1 passed, 1 error");
        assert_eq!(run.counts()["collect_errors"], 1);
        // Plural from two on, as pytest words it.
        run.collect_error("c.py".into(), "ImportError".into());
        assert_eq!(run.summary_line(), "1 passed, 2 errors");
    }

    #[test]
    fn collect_error_counts_once_however_many_workers_report_it() {
        let mut run = Run::default();
        assert!(run.collect_error("b.py".into(), "ImportError gw0".into()));
        assert!(!run.collect_error("b.py".into(), "ImportError gw1".into()));
        assert!(run.collect_error("c.py".into(), "SyntaxError".into()));
        // Synthetic paths repeat only on identical text.
        assert!(run.collect_error("<internalerror>".into(), "a".into()));
        assert!(!run.collect_error("<internalerror>".into(), "a".into()));
        assert!(run.collect_error("<internalerror>".into(), "b".into()));
        assert_eq!(run.counts()["collect_errors"], 4);
        let paths: Vec<&str> = run
            .collect_errors()
            .iter()
            .map(|(p, _)| p.as_str())
            .collect();
        assert_eq!(
            paths,
            ["b.py", "c.py", "<internalerror>", "<internalerror>"]
        );
    }

    #[test]
    fn summary_shows_deselected_like_pytest() {
        let mut run = Run::default();
        full(&mut run, "a.py::ok", "passed");
        run.deselected = 12;
        assert_eq!(run.summary_line(), "1 passed, 12 deselected");
        // Not an outcome bucket: the report-json counts are unchanged.
        assert!(!run.counts().contains_key("deselected"));
        let none = Run {
            deselected: 2,
            ..Run::default()
        };
        assert_eq!(none.summary_line(), "2 deselected");
    }

    fn subtest(nodeid: &str, outcome: &str) -> proto::Report {
        proto::Report {
            subtest: true,
            crash: None,
            network: Vec::new(),
            inputs: None,
            fixtures: None,
            marker_timeout: None,
            no_rerun: false,
            subtest_desc: None,
            subtest_shown: false,
            xleak: None,
            ..report(nodeid, "call", outcome)
        }
    }

    #[test]
    fn failed_unittest_subtest_fails_the_test_and_counts_like_pytest() {
        // unittest subTest: pytest leaves the parent passed and counts the
        // failed subtest on its own ("1 failed, 2 passed").
        let mut run = Run::default();
        run.record(None, report("t.py::T::sub", "setup", "passed"));
        run.record(None, subtest("t.py::T::sub", "passed"));
        run.record(None, subtest("t.py::T::sub", "failed"));
        run.record(None, subtest("t.py::T::sub", "passed"));
        run.record(None, report("t.py::T::sub", "call", "passed"));
        run.record(None, report("t.py::T::sub", "teardown", "passed"));
        full(&mut run, "t.py::ok", "passed");

        let e = &run.tests()["t.py::T::sub"];
        assert_eq!(e.call.as_deref(), Some("failed"));
        assert_eq!(e.subtests_failed, 1);
        assert_eq!(e.longrepr.as_deref(), Some("boom"));
        assert_eq!(e.outcome(), "failed");
        assert!(e.any_phase_failed());
        assert!(!run.all_passed());
        assert_eq!(run.summary_line(), "1 failed, 2 passed");
        assert!(!run.green_nodeids().contains("t.py::T::sub"));
        assert_eq!(run.failed_nodeids().count(), 1);
    }

    #[test]
    fn failed_subtests_fixture_counts_parent_and_subtest() {
        // The `subtests` fixture: pytest fails the parent too ("2 failed").
        let mut run = Run::default();
        run.record(None, subtest("t.py::native", "failed"));
        run.record(None, report("t.py::native", "call", "failed"));
        full(&mut run, "t.py::ok", "passed");
        assert_eq!(run.summary_line(), "2 failed, 1 passed");
    }

    #[test]
    fn passing_subtests_leave_the_test_alone() {
        let mut run = Run::default();
        run.record(None, subtest("t.py::t", "passed"));
        run.record(None, report("t.py::t", "call", "passed"));
        let e = &run.tests()["t.py::t"];
        assert_eq!(e.call.as_deref(), Some("passed"));
        assert_eq!(e.subtests_failed, 0);
        assert_eq!(run.summary_line(), "1 passed");
    }

    #[test]
    fn shown_subtests_join_the_summary_like_pytest_verbose() {
        // At -v pytest counts passed subtests as `subtests passed` and a
        // skipped one as `skipped`; the report-json counts are unchanged.
        let shown = |outcome| proto::Report {
            subtest_shown: true,
            xleak: None,
            ..subtest("t.py::t", outcome)
        };
        let mut run = Run::default();
        run.record(None, shown("passed"));
        run.record(None, shown("passed"));
        run.record(None, shown("skipped"));
        run.record(None, shown("failed"));
        run.record(None, report("t.py::t", "call", "failed"));
        assert_eq!(run.summary_line(), "2 failed, 1 skipped, 2 subtests passed");
        assert_eq!(run.counts()["skipped"], 0);
    }

    #[test]
    fn duration_regression_and_leaks_serialized_only_when_flagged() {
        let meta = RunMeta {
            exitstatus: 1,
            duration_seconds: 0.0,
            started_at_epoch: 0,
            workers: 1,
            argv: vec![],
            warm: None,
            shard: None,
        };
        let leak = |nodeid: &str, scope: Option<&str>, allowed: Option<&str>| crate::doctor::Leak {
            nodeid: nodeid.into(),
            scope: scope.map(Into::into),
            threads: 1,
            fds: 2,
            allowed: allowed.map(Into::into),
        };
        let mut run = Run::default();
        for id in ["t.py::slow", "t.py::leaker", "t.py::xleaker", "t.py::plain"] {
            full(&mut run, id, "passed");
        }
        run.mark_duration_regressed("t.py::slow", 0.12, 0.41);
        run.mark_leaks(&[
            leak("t.py::leaker", None, None),
            leak("t.py::xleaker", None, Some("xleak: tqdm")),
            // A fixture leak belongs to no test entry, even one of the same name.
            leak("t.py::plain", Some("module"), None),
        ]);
        let doc = run.snapshot_value(&meta);
        let t = &doc["tests"];
        assert_eq!(
            t["t.py::slow"]["duration_regressed"],
            serde_json::json!({"baseline": 0.12, "new": 0.41})
        );
        assert_eq!(
            t["t.py::leaker"]["leaked"],
            serde_json::json!({"threads": 1, "fds": 2})
        );
        assert_eq!(t["t.py::xleaker"]["leaked"]["allowed"], "xleak: tqdm");
        for absent in ["duration_regressed", "leaked"] {
            assert!(
                t["t.py::plain"].get(absent).is_none(),
                "{absent} on an unflagged test"
            );
        }
    }

    #[test]
    fn subtests_failed_serialized_only_when_nonzero() {
        let meta = RunMeta {
            exitstatus: 1,
            duration_seconds: 0.0,
            started_at_epoch: 0,
            workers: 2,
            argv: vec![],
            warm: None,
            shard: None,
        };
        let mut run = Run::default();
        run.record(None, subtest("t.py::a", "failed"));
        run.record(None, report("t.py::a", "call", "passed"));
        full(&mut run, "t.py::b", "passed");
        let doc = run.snapshot_value(&meta);
        assert_eq!(doc["tests"]["t.py::a"]["subtests_failed"], 1);
        assert_eq!(doc["tests"]["t.py::a"]["call"], "failed");
        assert!(doc["tests"]["t.py::b"].get("subtests_failed").is_none());
        assert_eq!(doc["meta"]["counts"]["failed"], 1);
        assert_eq!(doc["meta"]["counts"]["passed"], 2);
    }

    #[test]
    fn empty_run_summary_reads_no_tests_ran() {
        assert_eq!(Run::default().summary_line(), "no tests ran");
    }

    #[test]
    fn xfail_accounting() {
        let mut run = Run::default();
        run.record(None, report("a.py::xf", "setup", "passed"));
        let mut r = report("a.py::xf", "call", "skipped");
        r.wasxfail = true;
        run.record(None, r);
        run.record(None, report("a.py::xf", "teardown", "passed"));
        assert_eq!(run.summary_line(), "1 xfailed");
        assert!(run.all_passed());
    }

    #[test]
    fn duration_rounding_and_worker_attribution() {
        let mut run = Run::default();
        run.record(Some(3), report("a.py::t", "call", "passed"));
        let entry = &run.tests()["a.py::t"];
        assert_eq!(entry.duration, Some(0.1235));
        assert_eq!(entry.worker.as_deref(), Some("gw3"));
    }

    #[test]
    fn lineno_recorded_from_any_phase() {
        let mut run = Run::default();
        let mut setup = report("a.py::t", "setup", "passed");
        setup.lineno = Some(11);
        run.record(None, setup);
        // A later phase without a lineno must not clobber the recorded one.
        run.record(None, report("a.py::t", "call", "passed"));
        assert_eq!(run.tests()["a.py::t"].lineno, Some(11));
    }

    #[test]
    fn failure_text_is_truncated_at_source() {
        // junit/html embed failure_text(); a multi-MB traceback must be capped
        // there, not just on the report-json (entry.longrepr) path.
        let mut run = Run::default();
        let mut r = report("a.py::big", "call", "failed");
        r.longrepr = Some("x".repeat(50_000));
        run.record(None, r);
        assert_eq!(run.failure_text("a.py::big").unwrap().len(), 20_000);
        // Same cap on the report-json path (entry.longrepr), from the one
        // truncation now shared by both.
        assert_eq!(
            run.tests()["a.py::big"].longrepr.as_deref().unwrap().len(),
            20_000
        );
    }

    #[test]
    fn failed_report_without_longrepr_leaves_entry_none() {
        // Capping shares one string, but an absent pytest longrepr must stay
        // `None` on the entry, not collapse to an empty string.
        let mut run = Run::default();
        let mut r = report("a.py::t", "call", "failed");
        r.longrepr = None;
        run.record(None, r);
        assert_eq!(run.tests()["a.py::t"].longrepr, None);
        assert_eq!(run.failure_text("a.py::t"), Some(""));
    }

    #[test]
    fn collect_error_is_truncated_at_source() {
        // html embeds collect_errors() verbatim, so a giant collection-error
        // traceback must be capped like failure text.
        let mut run = Run::default();
        run.collect_error("a.py".into(), "x".repeat(50_000));
        assert_eq!(run.collect_errors()[0].1.len(), 20_000);
    }

    #[test]
    fn flaky_marks_entry_and_summary() {
        let mut run = Run::default();
        full(&mut run, "a.py::wobbly", "passed");
        run.mark_flaky("a.py::wobbly".into(), 2);
        assert!(run.tests()["a.py::wobbly"].flaky);
        assert!(run.summary_line().contains("1 flaky"));
    }

    #[test]
    fn flaky_counts_once_not_also_as_passed() {
        let mut run = Run::default();
        full(&mut run, "a.py::wobbly", "passed");
        full(&mut run, "a.py::steady", "passed");
        run.mark_flaky("a.py::wobbly".into(), 1);
        let counts = run.counts();
        assert_eq!(counts["flaky"], 1);
        assert_eq!(counts["passed"], 1);
        assert_eq!(run.summary_line(), "1 passed, 1 flaky");
    }

    #[test]
    fn cpu_serialized_in_snapshot_only_when_measured() {
        let meta = RunMeta {
            exitstatus: 0,
            duration_seconds: 0.0,
            started_at_epoch: 0,
            workers: 1,
            argv: vec![],
            warm: None,
            shard: None,
        };
        // Measured (doctor / stream run): cpu rides the call report and lands in
        // the snapshot entry.
        let mut run = Run::default();
        run.record(None, report("a.py::t", "setup", "passed"));
        let mut call = report("a.py::t", "call", "passed");
        call.cpu = Some(0.01);
        run.record(None, call);
        assert_eq!(run.snapshot_value(&meta)["tests"]["a.py::t"]["cpu"], 0.01);

        // Plain run (cpu None): the key is omitted, so the document stays
        // byte-comparable to the pytest baseline.
        let mut plain = Run::default();
        full(&mut plain, "a.py::t", "passed");
        let doc = plain.snapshot_value(&meta);
        assert!(doc["tests"]["a.py::t"].get("cpu").is_none());
    }

    #[test]
    fn shard_meta_emitted_only_when_present() {
        let run = Run::default();
        let base = RunMeta {
            exitstatus: 0,
            duration_seconds: 0.0,
            started_at_epoch: 0,
            workers: 2,
            argv: vec![],
            warm: None,
            shard: None,
        };
        // Absent on a non-shard run: document shape unchanged.
        assert!(run.snapshot_value(&base)["meta"].get("shard").is_none());
        // Present and correctly shaped under --shard.
        let meta = RunMeta {
            warm: None,
            shard: Some(ShardMeta {
                k: 2,
                n: 4,
                collection_hash: "deadbeef".into(),
                collection_size: 42,
            }),
            ..base
        };
        let s = run.snapshot_value(&meta);
        let s = &s["meta"]["shard"];
        assert_eq!(s["k"], 2);
        assert_eq!(s["n"], 4);
        assert_eq!(s["collection_hash"], "deadbeef");
        assert_eq!(s["collection_size"], 42);
        // No --budget: no list.
        assert!(s.get("budget_skipped").is_none());
        let run = Run {
            budget_skipped: vec!["t.py::slow".into()],
            ..Default::default()
        };
        let s = run.snapshot_value(&meta);
        assert_eq!(
            s["meta"]["shard"]["budget_skipped"],
            serde_json::json!(["t.py::slow"])
        );
    }

    #[test]
    fn phase_durations_only_tracked_on_request() {
        let mut run = Run::default();
        run.record(
            None,
            proto::Report {
                start: None,
                stop: None,
                nodeid: "a.py::t".into(),
                when: "call".into(),
                outcome: "passed".into(),
                duration: 1.0,
                longrepr: None,
                wasxfail: false,
                skip_reason: None,
                cpu: None,
                wide_setup: None,
                thread_delta: None,
                fd_delta: None,
                sections: Vec::new(),
                lineno: None,
                subtest: false,
                crash: None,
                cause: None,
                xfail_reason: None,
                skip_location: None,
                network: Vec::new(),
                inputs: None,
                fixtures: None,
                marker_timeout: None,
                no_rerun: false,
                subtest_desc: None,
                subtest_shown: false,
                xleak: None,
            },
        );
        assert!(run.phase_durations.is_empty());
        run.track_phase_durations = true;
        run.record(
            None,
            proto::Report {
                start: None,
                stop: None,
                nodeid: "a.py::t2".into(),
                when: "setup".into(),
                outcome: "passed".into(),
                duration: 0.5,
                longrepr: None,
                wasxfail: false,
                skip_reason: None,
                cpu: None,
                wide_setup: None,
                thread_delta: None,
                fd_delta: None,
                sections: Vec::new(),
                lineno: None,
                subtest: false,
                crash: None,
                cause: None,
                xfail_reason: None,
                skip_location: None,
                network: Vec::new(),
                inputs: None,
                fixtures: None,
                marker_timeout: None,
                no_rerun: false,
                subtest_desc: None,
                subtest_shown: false,
                xleak: None,
            },
        );
        assert_eq!(run.phase_durations.len(), 1);
        assert_eq!(run.phase_durations[0].1, "setup");
    }

    #[test]
    fn forget_unfinished_drops_only_a_test_with_no_outcome() {
        let mut run = Run::default();
        // pytest.exit() mid-call: setup passed, no call report.
        run.record(None, report("a.py::exits", "setup", "passed"));
        // pytest.exit() in teardown: the call outcome stands.
        run.record(None, report("a.py::exits_late", "setup", "passed"));
        run.record(None, report("a.py::exits_late", "call", "passed"));
        // A failed setup is a real error and stays.
        run.record(None, report("a.py::setup_err", "setup", "failed"));
        for id in [
            "a.py::exits",
            "a.py::exits_late",
            "a.py::setup_err",
            "a.py::absent",
        ] {
            run.forget_unfinished(id);
        }
        assert!(!run.tests().contains_key("a.py::exits"));
        assert!(run.tests().contains_key("a.py::exits_late"));
        assert!(run.tests().contains_key("a.py::setup_err"));
        assert_eq!(run.summary_line(), "1 passed, 1 error");
    }

    #[test]
    fn record_merges_network_destinations_per_test() {
        let net = |nodeid: &str, dests: &[&str]| proto::Report {
            network: dests.iter().map(|d| d.to_string()).collect(),
            ..report(nodeid, "teardown", "passed")
        };
        let mut run = Run::default();
        run.record(None, report("a.py::quiet", "teardown", "passed"));
        run.record(None, net("a.py::net", &["x:80"]));
        // A rerun reaching the same host again, plus a new one.
        run.record(None, net("a.py::net", &["x:80", "y:443"]));
        assert_eq!(
            run.network.into_iter().collect::<Vec<_>>(),
            [(
                "a.py::net".to_string(),
                vec!["x:80".to_string(), "y:443".into()]
            )]
        );
    }

    #[test]
    fn session_exit_banner_is_pytests() {
        let exit = SessionExit {
            reason: "bye".into(),
            returncode: 2,
        };
        assert_eq!(
            exit.banner(),
            "!!!!!!!!!! _pytest.outcomes.Exit: bye !!!!!!!!!!"
        );
    }
}
