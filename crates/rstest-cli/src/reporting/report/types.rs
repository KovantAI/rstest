//! The plain data of a run's report: per-test entries, run metadata and the
//! `--report-json` document shape. [`super::Run`] folds worker reports into them.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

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
    /// The same part of `teardown_seconds`, see
    /// [`TestEntry::own_teardown_seconds`]. Not serialized.
    #[serde(skip)]
    pub wide_teardown_seconds: f64,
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
    /// Position in the order the run's first reports arrived, so tests one
    /// worker ran sort the way it ran them. Not serialized.
    #[serde(skip)]
    pub(crate) seq: usize,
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
    #[serde(default, skip_serializing_if = "crate::text::is_zero")]
    pub subtests_failed: u64,
    /// The parent's own call outcome once a subtest failed (`call` then reads
    /// "failed"): pytest counts the parent by it, apart from its subtests.
    #[serde(skip)]
    pub(crate) own_call: Option<String>,
    /// Short test summary only: the xfail/xpass reason and where a skip
    /// happened (see [`crate::proto::Report`]). Not serialized.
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

/// What the `--fork-pool=app` template imported; the `--doctor` summary.
#[derive(Clone, Debug, PartialEq)]
pub struct WarmStats {
    pub modules: usize,
    pub denied: usize,
    pub seconds: f64,
}

/// A test that ended with more threads / open fds than it started: a resource
/// it opened and never released (its own teardown included). Or a class,
/// module or package fixture whose resources outlived its scope end in at
/// least two of its setups (`scope` set).
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct Leak {
    /// The test that leaked, or the fixture (`baseid::name`) when `scope` is
    /// set.
    pub nodeid: String,
    /// The fixture's scope (`class`, `module`, `package`); absent for a test.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// Threads the test created that outlived its teardown (0 if only fds
    /// leaked).
    pub threads: i64,
    /// Fds the test opened that are still open after its teardown (0 if only
    /// threads leaked).
    pub fds: i64,
    /// Why the leak is expected (`xfail: <reason>` for an xfailed test), so
    /// `--fail-on-leak` does not gate on it; absent for an unexpected leak.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed: Option<String>,
}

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
    pub warm: Option<WarmStats>,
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
    /// `--stress-new`, `--cov-fail-under`, `--cov-diff-fail-under`) can raise
    /// the process exit to 1.
    pub exitstatus: i32,
    /// The `pytest11` entry-point plugins the workers loaded, as
    /// `<name> <version>`. Absent when none were, or no worker reported them
    /// (nothing ran, or the reporting worker crashed).
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub plugins: &'a BTreeSet<String>,
    /// Constant producer tag: always `"rstest"`.
    pub runner: &'static str,
    /// Document schema version.
    pub schema: u32,
    /// Sharding identity; present only under `--shard K/N` with full collection.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(with = "ShardJson<'a>"))]
    pub shard: Option<ShardJson<'a>>,
    /// The shard's files; present only under `--shard K/N` with `--collect lazy`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(with = "ShardFiles"))]
    pub shard_files: Option<&'a ShardFiles>,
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
#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize)]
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

/// What a `--collect lazy --shard K/N` run covered. Lazy shards split files and
/// never build the full test list, so `shard-verify` checks them by file.
#[derive(Debug, Clone, Default, PartialEq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ShardFiles {
    /// This shard's index (1-based).
    pub k: usize,
    /// Total shard count.
    pub n: usize,
    /// sha256 of every test file's path before the split, sorted (identical
    /// across shards).
    pub files_hash: String,
    /// Number of test files before the split.
    pub files_total: u64,
    /// The files this shard took, relative to the rootdir.
    pub files: Vec<String>,
    /// Those of `files` the run ended without collecting.
    pub uncollected: Vec<String>,
    /// Number of tests this shard collected.
    pub collected: u64,
}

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

/// [`crate::proto::Inputs`] folded over every report of a run.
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
