//! CLI surface: the `Cli` clap struct, the pre-scan that partitions
//! rstest-owned flags from pytest session args (clap can't mirror pytest's
//! plugin-extensible flag surface).

use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand};

mod argv;
mod flags_json;

pub(crate) use argv::*;
pub(crate) use flags_json::*;

/// Run-less subcommands: modes that do their own thing and exit without the
/// normal run pipeline. Selected by a leading token (`rstest verify-vendor`),
/// recognized by [`split_args`] before the flag pre-scan; `None` is the default
/// (run the suite). The paired option flags (`--migrate-check-json`, etc.) stay
/// `global` on [`Cli`] so they parse after the subcommand token.
#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub(crate) enum Command {
    /// Verify the vendored pytest tree is byte-identical to what shipped
    /// (rehash `_vendor/` against the packaged `vendor.lock`). Prints a report
    /// and exits 0 if intact, non-zero on any drift.
    VerifyVendor,

    /// Zero-config proof: run the suite under plain pytest and under rstest
    /// (-n auto), then report whether outcomes are identical and how much
    /// faster rstest is. The one-command "should I switch?" answer (costs one
    /// serial pytest run plus one rstest run).
    Try,

    /// Adoption benchmark: run the suite under pytest (serial), pytest-xdist
    /// (-n auto, when installed), and rstest -n auto cold (empty private
    /// cache) then warm, and print a markdown table of wall time, speedup and
    /// per-test parity against pytest, ready to paste. Costs all of those runs.
    Evaluate,

    /// Plugin compatibility row, run inside a pytest plugin's repo: run the
    /// plugin's own test suite under pytest, under rstest in a real pool and,
    /// when the pool differs, at -n 0, then print one row in the top-100
    /// compatibility table format. Exits 0 when it works as-is, 1 for any other
    /// verdict, 2 with no verdict. `--plugin-check-json` writes the result.
    PluginCheck,

    /// Parallel-readiness preflight: collect twice and report tests with
    /// unstable ids, then run in parallel and classify any parallel-only failure
    /// (polluter bisected). Exits non-zero on any such finding. Combine with
    /// `--migrate-check-json` / `--migrate-allow`.
    MigrateCheck {
        /// Not supported: migrate-check's findings are code changes. The
        /// config fixes come from `xdist-removal-check --fix`.
        #[arg(long)]
        fix: bool,
    },

    /// Readiness check for uninstalling pytest-xdist: scan the pytest config,
    /// `PYTEST_ADDOPTS`, the project's sources and the installed plugins for
    /// what breaks or changes once xdist is gone (xdist-only flags, `-n` /
    /// `--dist` in addopts, `import xdist`, xdist hook implementations,
    /// `hasplugin("xdist")` gates), with the fix per finding. Exits non-zero on
    /// any blocking finding. `--xdist-trial` also runs the suite with xdist
    /// hidden; `--xdist-removal-json` writes the findings for CI.
    XdistRemovalCheck {
        /// Rewrite the pytest config in place first: drop the xdist flags
        /// from `addopts` (carrying `-n` / `--dist` over to `[tool.rstest]`),
        /// `pytest-xdist` from `required_plugins`, and xdist's ini keys.
        /// Source findings and `PYTEST_ADDOPTS` are left as reported.
        #[arg(long)]
        fix: bool,
    },

    /// Auto parallel-safety audit: run the suite in parallel (repeat with
    /// `--audit-repeat` to catch probabilistic flakes), diff against the -n 0
    /// oracle, and print the tests that fail ONLY in parallel with a
    /// ready-to-paste `@pytest.mark.serial` fix-list. Exits non-zero on any
    /// parallel-only failure. `--audit-json` writes the findings for CI.
    Audit,

    /// Order-dependency bisect: for a test that fails only when run after some
    /// other test, delta-debug the predecessor set at -n 0 to the minimal set of
    /// earlier tests that reproduce the failure — the polluter(s). Prints the
    /// culprits and a minimal reproducing command. `--bisect-json` writes it.
    Bisect {
        /// The failing test's nodeid (`path::test[param]`), rootdir- or
        /// cwd-relative.
        #[arg(value_name = "NODEID")]
        nodeid: String,
        /// pytest options after `--` (`-p plugin`, `-o key=val`, `-m expr`),
        /// applied to the collection and every child run. Not test paths:
        /// bisect selects tests by nodeid itself.
        #[arg(last = true, value_name = "PYTEST_ARGS")]
        pytest_args: Vec<String>,
    },

    /// Maintenance: fold remote segments into a fresh base and prune them, then
    /// exit without running tests. Needs `--cache-remote`. With no retention
    /// flags it folds all; `--keep-last` / `--max-age` leave a recent window so
    /// the segment set stays bounded without discarding fresh history.
    CacheCompact {
        /// Keep the newest N segments loose; fold only older ones into the
        /// base. Unset folds all. Env: `RSTEST_CACHE_KEEP_LAST`.
        #[arg(long, value_name = "N")]
        keep_last: Option<usize>,
        /// Keep segments younger than this loose; fold older ones. Accepts a
        /// bare number (seconds) or a `s`/`m`/`h`/`d`/`w` suffix (e.g. `30d`).
        /// Unset folds all. Env: `RSTEST_CACHE_MAX_AGE`.
        #[arg(long, value_name = "DURATION")]
        max_age: Option<String>,
    },

    /// Verify a sharded run covered the whole suite. Reads the per-shard
    /// report-json files (each written with `--report-json` while `--shard`
    /// was active) and checks the shards agree on one collection and that
    /// every collected test ran on exactly one shard. `--collect lazy` shards
    /// are checked by test file: each on one shard and fully collected. Exits
    /// non-zero if any test was dropped or ran on two shards, or if the shards
    /// disagree. Reads only the files, so it needs no interpreter.
    ShardVerify {
        /// The per-shard report-json files (one per shard, in any order).
        #[arg(value_name = "REPORT_JSON", required = true, num_args = 1..)]
        reports: Vec<PathBuf>,
    },

    /// Re-run a recorded parallel schedule. Every pool run (`-n >= 2`) journals
    /// its exact per-worker assignment + order to `.rstest_cache/replay/`;
    /// `replay` pins that schedule so a parallel-only failure reproduces. The
    /// journal keys on nodeid, so a run journaled on CI replays locally: upload
    /// `.rstest_cache/replay/latest.json` as an artifact and pass it with
    /// `--journal`. Reruns and work-stealing are off; the recorded shuffle is
    /// already baked into the pinned order.
    Replay {
        /// Which recorded run to replay: a run-uid (the journal file stem under
        /// `.rstest_cache/replay/`). Omit to replay the most recent local run.
        #[arg(value_name = "RUN_ID")]
        run_id: Option<String>,
        /// Replay a journal FILE directly (typically a downloaded CI artifact)
        /// instead of one from the local cache. Takes precedence over RUN_ID.
        #[arg(long, value_name = "FILE")]
        journal: Option<PathBuf>,
        /// Fetch the journal of a failed GitHub Actions run (its id, or its
        /// URL) with the `gh` CLI and replay it: the `rstest-replay-*`
        /// artifact the rstest action uploads on failure.
        #[arg(long, value_name = "RUN", conflicts_with_all = ["run_id", "journal"])]
        ci: Option<String>,
        /// With `--ci`, which journal when a matrix or shards uploaded several:
        /// any part of the artifact name, e.g. `py3.12` or `shard-1`.
        #[arg(long, value_name = "NAME", requires = "ci")]
        leg: Option<String>,
    },

    /// Print one test's dossier from the caches without running anything:
    /// last recorded duration, flake/fail history, last-green outcome, and the
    /// coverage footprint (files it covered). Merges `durations.json`,
    /// `flakes.json`, `incremental_outcomes.json`, and `coverage_index.json`
    /// for the given nodeid. Reads only cache files, so it needs no interpreter.
    Explain {
        /// The test nodeid to explain, e.g. `tests/test_x.py::test_y`.
        #[arg(value_name = "NODEID", required = true)]
        nodeid: String,
        /// Emit the dossier as JSON (schema-stamped) to stdout for tooling,
        /// instead of the human-readable report.
        #[arg(long)]
        json: bool,
    },

    /// Rank the suite's flaky tests from the per-test run history
    /// (`.rstest_cache/history.msgpack`) without running anything: flips
    /// (a pass only on rerun, or a failure right after a pass), the recent
    /// outcome strip, whether it is getting worse, and which tests
    /// `--auto-quarantine` catches on the next run. Needs no interpreter.
    Flaky {
        /// Show the N most-flipping tests; 0 shows all.
        #[arg(long, value_name = "N", default_value_t = 20)]
        top: usize,
        /// Emit the ranking as JSON (schema-stamped) to stdout for
        /// dashboards, instead of the table.
        #[arg(long)]
        json: bool,
    },

    /// Write a self-contained HTML dashboard of the per-test run history
    /// (`.rstest_cache/history.msgpack`) without running anything: failing and
    /// flaky tests per run, test time per run, the flaky ranking, the slowest
    /// tests, duration drift and the runs. Needs no interpreter.
    /// With `--timeline`, print instead when each worker of one parallel run
    /// was busy, from its replay journal; with `--cost`, what the runs cost.
    #[command(group(clap::ArgGroup::new("report_mode").args(["timeline", "cost", "fleet"])))]
    Report {
        /// Where to write it (default `.rstest_cache/report.html`). With
        /// `--fleet`: write the fleet report as HTML there.
        #[arg(long, value_name = "PATH", conflicts_with_all = ["timeline", "cost"])]
        out: Option<PathBuf>,
        /// Print a per-worker timeline of one parallel run (busy, idle,
        /// startup) from its replay journal, instead of the HTML dashboard.
        #[arg(long)]
        timeline: bool,
        /// Which run to draw: a run-uid (a journal under
        /// `.rstest_cache/replay/`). Omit for the most recent parallel run.
        #[arg(value_name = "RUN_ID", requires = "timeline")]
        run_id: Option<String>,
        /// Read a journal FILE (a downloaded CI artifact) instead of the local
        /// cache. Takes precedence over RUN_ID.
        #[arg(long, value_name = "FILE", requires = "timeline")]
        journal: Option<PathBuf>,
        /// Print what the recorded runs cost instead, per runner size: wall,
        /// billed core-minutes, idle workers and a right-sizing `-n`.
        #[arg(long)]
        cost: bool,
        /// One report across many suites' shared caches instead: each SPEC is
        /// `[name=]REMOTE`, any `--cache-remote` value or a local
        /// `.rstest_cache` dir, or `gh:OWNER` / `gh:OWNER/REPO` for a GitHub
        /// org's or repo's `rstest-seg-*` artifacts (through `gh`), or
        /// `gl:GROUP` / `gl:GROUP/PROJECT` for GitLab's (through `glab`). No
        /// SPEC: this job's or checkout's GitHub owner or GitLab top-level
        /// group. Prints the suites by median
        /// wall with the newest run's trend, the flakiest tests across them
        /// and each suite's fixture hotspots.
        #[arg(long, value_name = "SPEC", num_args = 0..)]
        fleet: Option<Vec<String>>,
        /// With `--fleet`: order suites by `slowest` median wall (default) or
        /// by the newest run's wall rise (`regress`).
        #[arg(long, value_name = "ORDER", requires = "fleet", value_parser = ["slowest", "regress"])]
        sort: Option<String>,
        /// With `--timeline`, `--cost` or `--fleet`: emit it as JSON
        /// (schema-stamped) to stdout.
        #[arg(long, requires = "report_mode")]
        json: bool,
    },

    /// What changed since the last green run, without running tests: commits,
    /// interpreter version, installed packages and a few test-relevant
    /// environment variables. Every whole-suite run that exits 0 on a clean
    /// tree records the state it compares against
    /// (`.rstest_cache/green_env.json`).
    SinceGreen {
        /// Emit the diff as JSON (schema-stamped) to stdout.
        #[arg(long)]
        json: bool,
    },

    /// Install the rstest agent skills (`migrate-to-rstest`, `rstest-triage`)
    /// bundled with this binary, so they match its flags and subcommands.
    /// Writes `.claude/skills/` in the current directory by default (commit it
    /// to share with the team). A skill already installed with different
    /// contents is left alone unless `--force`. Needs no interpreter.
    InstallSkills {
        /// Install for every project: `~/.claude/skills/` (or
        /// `~/.agents/skills/` with `--agents`).
        #[arg(long)]
        user: bool,
        /// Write `.agents/skills/` instead of `.claude/skills/`, for Codex and
        /// other agents that read the Agent Skills layout.
        #[arg(long)]
        agents: bool,
        /// Install into DIR instead (each skill lands in `DIR/<skill>/`).
        /// Overrides `--user` / `--agents`.
        #[arg(long, value_name = "DIR")]
        dir: Option<PathBuf>,
        /// Overwrite installed skills that differ from the bundled copy. Files
        /// you added to a skill directory are kept.
        #[arg(long)]
        force: bool,
    },

    /// Serve rstest to a coding agent over the Model Context Protocol (stdio):
    /// `run`, `explain`, `flaky`, `bisect` and `replay` as tools with
    /// structured results. Register it with the agent, e.g.
    /// `claude mcp add rstest -- rstest mcp`; it runs until the agent closes
    /// stdin. Each tool call runs rstest in the current directory.
    Mcp,
}

// Unrecognized flags are split off by our own argv pre-scan: clap can't mirror
// pytest's large, plugin-extensible flag surface.
/// rstest: a fast, pytest-compatible test runner. Unrecognized flags are
/// forwarded to the test session verbatim.
#[derive(Parser, Debug, Clone)]
#[command(
    name = "rstest",
    version,
    disable_help_flag = false,
    disable_help_subcommand = true
)]
pub struct Cli {
    /// Run-less mode selected by a leading subcommand token; `None` runs the
    /// suite. See [`Command`].
    #[command(subcommand)]
    pub(crate) command: Option<Command>,

    /// Number of worker processes (logical cores); rstest is parallel by
    /// design. Use 0 or 1 for single-worker mode (byte-exact pytest semantics).
    /// Config: `[tool.rstest] numprocesses`. [default: auto]
    #[arg(short = 'n', long = "numprocesses", value_parser = numprocesses_arg)]
    pub(crate) numprocesses: Option<String>,

    /// Fork-prewarm the worker pool (Unix only): import once in a template
    /// process, then fork the workers off it instead of paying that import in
    /// every freshly spawned worker. `core` (bare `--fork-pool`) imports the
    /// vendored pytest core; `app` also imports your app's modules, and
    /// under `--watch` keeps the template for the session. No effect on
    /// Windows or single-worker runs. [default: off; `app` under `--watch`]
    #[arg(
        long = "fork-pool",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "core",
        value_enum
    )]
    pub(crate) fork_pool: Option<crate::scheduling::warm::ForkPool>,

    /// Python interpreter to run workers with: a path, or a version request
    /// (`3.12`, `>=3.12,<3.13`, `pypy@3.10`, `3.13t`). Defaults to the active
    /// venv / a discovered `.venv` / `.python-version` / PATH. A comma list
    /// (`3.10,3.12,3.13t`) runs the suite once per interpreter, in parallel.
    #[arg(long, global = true)]
    pub(crate) python: Option<String>,

    /// Write a per-test outcome snapshot (compat-harness recorder shape).
    #[arg(long)]
    pub(crate) report_json: Option<PathBuf>,

    /// Diagnose the suite after running: wait-bound tests, parallel
    /// floor, fixture hotspots, slowest files.
    #[arg(long)]
    pub(crate) doctor: bool,

    /// Write the doctor analysis as JSON (stable, versioned schema) for
    /// CI trending. Implies doctor instrumentation; combine with
    /// --doctor for the human report too.
    #[arg(long)]
    pub(crate) doctor_json: Option<PathBuf>,

    /// Write the doctor analysis as GitHub-flavored markdown (job-summary
    /// ready; implies doctor instrumentation). In CI a doctor run auto-publishes
    /// to the job summary; the flag is for a custom path or GitLab/TeamCity.
    #[arg(long)]
    pub(crate) doctor_md: Option<PathBuf>,

    /// Fail the run when a doctor metric breaches a threshold (repeatable),
    /// turning the advisory signal into a CI gate. Grammar `metric OP value`,
    /// e.g. `--doctor-fail-on 'parallel_efficiency<30'`. Implies instrumentation.
    #[arg(long = "doctor-fail-on", value_name = "COND")]
    pub(crate) doctor_fail_on: Vec<String>,

    /// Fail the run if any test leaks a thread or file descriptor (one it
    /// created that is still open after its teardown). Turns the leak signal into a CI gate; enables
    /// the leak-check instrumentation on its own (no --doctor needed).
    #[arg(long = "fail-on-leak")]
    pub(crate) fail_on_leak: bool,

    /// Nodeid glob (`*`) whose leaks are expected (repeatable): listed as
    /// xleaked, not failed by --fail-on-leak. A fixture leak matches on
    /// `baseid::name`. Adds to `[tool.rstest] xleak`.
    #[arg(long = "xleak", value_name = "PATTERN")]
    pub(crate) xleak: Vec<String>,

    /// Opt-in: scan installed plugins and loaded conftests for code that only
    /// works on an xdist controller (rstest has none) and warn about the ones
    /// that will crash or silently do nothing at `-n >= 2`. `rstest try` turns
    /// it on for its rstest run.
    #[arg(long = "warn-on-dead-master-path")]
    pub(crate) warn_on_dead_master_path: bool,

    /// Internal: turn on the workers' cpu/fixture instrumentation without the
    /// doctor report. Passed only by a parent rstest (migrate-check's
    /// classifier runs); a flag rather than an env var so a user's shell or CI
    /// environment can never switch it on. Also marks the run as a probe that
    /// records no flip history.
    #[arg(long = "instrument-workers", hide = true)]
    pub(crate) instrument_workers: bool,

    /// Write the migrate-check findings as JSON (stable, versioned schema) for
    /// CI gating. Used with the `migrate-check` subcommand.
    #[arg(long, global = true)]
    pub(crate) migrate_check_json: Option<PathBuf>,

    /// Substring of a nodeid/site to accept as a known migrate-check finding
    /// (repeatable): it is still reported (marked "allowed") but does not fail
    /// the exit code, so CI can gate on NEW issues while tolerating known ones.
    #[arg(long = "migrate-allow", global = true)]
    pub(crate) migrate_allow: Vec<String>,

    /// Write the `xdist-removal-check` findings as JSON (stable, versioned
    /// schema) for CI gating. Used with the `xdist-removal-check` subcommand.
    #[arg(long, global = true)]
    pub(crate) xdist_removal_json: Option<PathBuf>,

    /// With `xdist-removal-check`: also run the suite with pytest-xdist hidden
    /// from the plugin manager (`-p no:xdist`, which drops its options and
    /// hook specs like an uninstall; `import xdist` still succeeds),
    /// and, when xdist is installed, once with it loaded, to name the tests
    /// that only pass with it.
    #[arg(long, global = true)]
    pub(crate) xdist_trial: bool,

    /// Write the `audit` findings as JSON (stable, versioned schema) for CI
    /// gating. Used with the `audit` subcommand.
    #[arg(long, global = true)]
    pub(crate) audit_json: Option<PathBuf>,

    /// Write the `plugin-check` result (verdict, legs, table row) as JSON for
    /// CI. Used with the `plugin-check` subcommand.
    #[arg(long, global = true)]
    pub(crate) plugin_check_json: Option<PathBuf>,

    /// How many times `audit` repeats the parallel run; a parallel flake is
    /// probabilistic, so more repeats catch more of them. [default: 1]
    #[arg(long, global = true, value_name = "N")]
    pub(crate) audit_repeat: Option<u32>,

    /// Write the `bisect` result as JSON (culprits + reproduce command) for
    /// tooling. Used with the `bisect` subcommand.
    #[arg(long, global = true)]
    pub(crate) bisect_json: Option<PathBuf>,

    /// Distribution mode: "load" (dynamic, duration-aware), "loadfile",
    /// "loadscope", "loadgroup" (xdist_group marker affinity), or "each"
    /// (every test on every worker). pytest-xdist's "worksteal" runs as
    /// "load", and "no" as "load" with -n, single-worker mode without it.
    /// [default: load]
    #[arg(long)]
    pub(crate) dist: Option<String>,

    /// Dispatch ordering under `--dist load`: "throughput" (slow tests first,
    /// to pack workers — the default) or "fail-fast" (recently-failed, then
    /// tests near changed code, then flaky tests first, then the throughput
    /// order for the rest, for the earliest possible red signal). Pairs with `--maxfail`/`-x` for true
    /// early exit. Auto-selects fail-fast under `--watch` and `--budget`.
    /// Config `[tool.rstest] order`.
    #[arg(long, value_name = "MODE")]
    pub(crate) order: Option<String>,

    /// Write merged results as junit XML (intercepted: per-worker sessions
    /// would clobber a shared file). `--junit-xml` is pytest's alias.
    #[arg(long, alias = "junit-xml")]
    pub(crate) junitxml: Option<PathBuf>,

    /// Write a self-contained HTML report of the merged run, rendered
    /// orchestrator-side (pytest-html's own report takes `-- --html=...`).
    #[arg(long)]
    pub(crate) html: Option<PathBuf>,

    /// Watch the project and rerun on change: only-test-file changes rerun
    /// just those files; any other .py change reruns the tests that import
    /// the changed module (import-graph selection).
    #[arg(long)]
    pub(crate) watch: bool,

    /// Rerun failed tests up to N times; tests that then pass are
    /// reported flaky (run stays green). Crash-aware: a test that killed
    /// its worker gets retried on the replacement, within this budget.
    #[arg(long)]
    pub(crate) reruns: Option<u32>,

    /// Quarantine list: a file of nodeids or glob patterns (one per line,
    /// # comments). Matching failures are demoted to a non-fatal outcome
    /// (own section, flagged, never the exit code); others still fail.
    /// End an entry with `until=YYYY-MM-DD` to make it expire after that day.
    #[arg(long, value_name = "FILE")]
    pub(crate) quarantine: Option<PathBuf>,

    /// Quarantine tests whose recent history (`.rstest_cache/
    /// history.msgpack`) flipped at least N times: a failure right after a
    /// pass on the same clean commit, or a pass only on rerun. On by default
    /// (N=3); =0 turns it off.
    /// A test that broke and stays broken flips once and still fails the
    /// run; one whose last 3 results all failed is released whatever its past
    /// flips. Unions with --quarantine; a test is also released once its
    /// flips age out. Attach N with `=`.
    #[arg(long, num_args = 0..=1, default_missing_value = "3", value_name = "N")]
    pub(crate) auto_quarantine: Option<u32>,

    /// Ceiling for --auto-quarantine: when more auto-quarantined tests fail
    /// than PCT percent of this run's tests (default 5, at least one test),
    /// none of them is quarantined and the run warns: that many flappers
    /// failing at once points at a broken environment, not flaky tests.
    #[arg(long, value_name = "PCT", value_parser = clap::value_parser!(u32).range(0..=100))]
    pub(crate) auto_quarantine_max: Option<u32>,

    /// With reruns active, retry only failures whose error text matches
    /// this regex (repeatable). pytest-rerunfailures' --only-rerun.
    #[arg(long = "only-rerun", value_name = "REGEX")]
    pub(crate) only_rerun: Vec<String>,

    /// With reruns active, retry only tests that have a prior *flaky* history
    /// in `.rstest_cache/flakes.json` (passed-after-rerun on some earlier
    /// run). A first-time failure with no flaky history is reported failed
    /// without spending the budget — so a deterministic mass-failure (one
    /// cause failing many tests identically) no longer burns reruns for zero
    /// recovery. `@pytest.mark.flaky` tests are always retried (the marker is
    /// an explicit declaration). Composes with `--only-rerun` (both gates
    /// must pass).
    #[arg(long = "reruns-only-known-flaky")]
    pub(crate) reruns_only_known_flaky: bool,

    /// Kill a worker stuck on ONE test longer than this many seconds
    /// (hang backstop; the test is reported failed, the worker replaced).
    /// Off by default; catches what in-process timeouts can't (blocked C exts).
    #[arg(long, value_name = "SECS")]
    pub(crate) worker_timeout: Option<u64>,

    /// Per-test timeout: fail any test whose call phase runs longer than SECS.
    /// Interrupted in-process, so the failure's traceback points at the stuck
    /// line (pytest-timeout-style; no plugin needed). `@pytest.mark.timeout(N)`
    /// overrides per test. Fractional seconds allowed. A blocked C extension
    /// that never returns to Python is caught by the --worker-timeout backstop
    /// instead (auto-armed from this value when --worker-timeout is unset).
    #[arg(long, value_name = "SECS")]
    pub(crate) timeout: Option<f64>,

    /// Whole-run deadline (`25m`, `90s`, `1h`; a bare number is seconds),
    /// counted from rstest's start. When it passes, rstest stops the run as a
    /// first Ctrl+C would: it names and fails each running test, then writes
    /// the summary, the replay journal and the reports, and exits 2. Set it a
    /// few minutes under the CI job limit so a hung run still leaves its
    /// artifacts. Not with `--watch`.
    #[arg(long, value_name = "DURATION")]
    pub(crate) deadline: Option<String>,

    /// Run only tests affected by changed files. Coverage-aware when a warm
    /// coverage map is present (any prior `--cov --cov-context=test` run writes
    /// it): changed lines map to the exact covering tests, and the run reports
    /// how many of the mapped tests are affected. A cold map degrades to
    /// import-graph reachability with a one-line hint. Without a value: working
    /// tree + untracked vs HEAD. With a value: vs that git rev (e.g.
    /// --changed=origin/main in CI).
    #[arg(long, num_args = 0..=1, default_missing_value = "HEAD", value_name = "REV")]
    pub(crate) changed: Option<String>,

    /// Strict --changed for gating CI: an unconnectable changed source file
    /// forces a FULL run (no silent skip), and "nothing affected" exits 5
    /// instead of 0. Implies --changed (vs HEAD) when not given.
    #[arg(long)]
    pub(crate) changed_strict: bool,

    /// After the run, rerun the tests that are new or edited in the diff N
    /// more times (fresh processes, in parallel, a different order each time)
    /// and fail the run if any of them ever fails: a flaky test is caught
    /// before it merges. The diff base is --changed's REV if given, else the
    /// PR base in CI, else HEAD (uncommitted work). Needs git and `-n 2` or more.
    #[arg(long = "stress-new", value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
    pub(crate) stress_new: Option<u32>,

    /// Diff-coverage gate: fail the run when the percentage of ADDED/CHANGED
    /// lines (vs the --changed base, else HEAD) that are covered by tests falls
    /// below PCT. Requires --cov. Reports the uncovered added lines per file.
    #[arg(long = "cov-diff-fail-under", value_name = "PCT")]
    pub(crate) cov_diff_fail_under: Option<f64>,

    /// Write the diff-coverage report as JSON to PATH:
    /// {"pct","covered","uncovered","files":{"<path>":[<uncovered line>...]}}.
    /// Scores coverage of ADDED/CHANGED lines vs the --changed base (else HEAD).
    /// Requires --cov. Independent of --cov-diff-fail-under (no gate implied).
    #[arg(long = "cov-diff-json", value_name = "PATH")]
    pub(crate) cov_diff_json: Option<PathBuf>,

    /// Incremental testing: run only what changed since the last GREEN run,
    /// re-using --changed's coverage-aware selection with an auto-managed
    /// baseline (the commit of the last all-passing run, stored in the cache).
    /// The baseline advances only when a run is fully green on a clean working
    /// tree (no uncommitted or untracked changes), so a failing test keeps being
    /// selected until it passes at a commit. First run (no baseline) runs
    /// everything. Ignored when --changed is given explicitly.
    #[arg(long = "since-green")]
    pub(crate) since_green: bool,

    /// Dispatch-level incremental testing: collect the whole suite, then SKIP
    /// running any test that was green last run and whose covered source and
    /// transitively imported modules are byte-identical now (content-addressed
    /// via the coverage index; git not required). Skipped tests are carried
    /// forward as cached passes. Needs a warm coverage index (a prior
    /// `--cov-context=test` run); full collection + `--dist load` only. A
    /// config-file or git-tracked non-Python file change disables skipping for
    /// that run, except a documentation file (`*.md`, `docs/`, ...) that no test
    /// read.
    #[arg(long)]
    pub(crate) incremental: bool,

    /// Collection strategy: "full" (every worker collects the whole suite,
    /// verified by hash) or "lazy" (each file collected by one worker on
    /// demand). Config `[tool.rstest] collect`. [default: auto — lazy for a
    /// big-enough parallel run (>=2000 known tests and tests*workers>=16000 on
    /// a file-affine dist), else full; first/cold-cache run stays full]
    #[arg(long, value_name = "MODE")]
    pub(crate) collect: Option<String>,

    /// Gate CI on per-test duration regressions: compare each test's wall time
    /// against the duration cache and exit non-zero when any test grew past
    /// RATIO x baseline (e.g. 2.0). Jitter-floored below 50ms / 0.5s growth.
    #[arg(long, value_name = "RATIO")]
    pub(crate) durations_regress: Option<f64>,

    /// Run tests in a seeded random order (pytest-randomly-style) to flush
    /// order dependencies. No value: per-run seed, printed; --shuffle=SEED
    /// reproduces. Parallel pool with full collection only.
    #[arg(long, num_args = 0..=1, default_missing_value = "random", value_name = "SEED")]
    pub(crate) shuffle: Option<String>,

    /// Output style: "dots", "verbose" (like -v), or "bar" (pytest-sugar-style
    /// live progress) for terminals; "github", "gitlab", "buildkite",
    /// "teamcity", or "azure" for CI annotations; "tap" or "json" for
    /// machine-readable streams. Config `[tool.rstest] output`. Default at
    /// -n 0/1 (no --reruns): pytest's own terminal output. Default in the
    /// parallel pool: "bar" on a tty ("verbose" with -v), "dots" off-tty. Any
    /// other value is not rstest's: `--output VALUE` goes to the pytest
    /// session unchanged (a plugin's own `--output`, e.g. pytest-playwright's
    /// artifacts dir).
    #[arg(long, value_name = "STYLE")]
    pub(crate) output: Option<String>,

    /// Split the suite across N independent CI jobs and run only shard K
    /// (`--shard K/N`, K 1-based), balanced by the duration cache. Buckets are
    /// disjoint when every job sees the same collection and duration cache;
    /// `rstest shard-verify` proves it after the fact. Needs `-n 2` or more.
    #[arg(long, value_name = "K/N")]
    pub(crate) shard: Option<String>,

    /// Run the tests most worth running in this much wall time (`90s`, `5m`),
    /// from recorded durations: test files changed since the last green run
    /// always, then recently failed, near-change and flaky tests, then the
    /// shortest of the rest. An estimate that picks tests, not a timeout. A
    /// budget run is never a green baseline. Under `--shard` each shard gets
    /// the whole budget. Needs `-n 2` or more; implies `--order fail-fast`.
    #[arg(long, value_name = "DURATION")]
    pub(crate) budget: Option<String>,

    /// Shared-cache remote: a directory / `file://` path (local, an NFS/EFS
    /// mount, or a dir a CI step materializes), an `s3://` / `gs://` bucket
    /// URL driven through the `aws` / `gcloud` CLI already on the runner, or an
    /// `http(s)://` endpoint (bearer token from `RSTEST_CACHE_REMOTE_TOKEN`;
    /// needs the default `http-cache` build feature). Also
    /// settable via `RSTEST_CACHE_REMOTE`. Enables `--cache-pull` /
    /// `--cache-push` / the `cache-compact` subcommand.
    #[arg(long, value_name = "URL|DIR", global = true)]
    pub(crate) cache_remote: Option<String>,

    /// Before the run, merge the remote's segments + base into the local
    /// `.rstest_cache` (durations, flake history). Warms scheduling and the
    /// regression baseline. Needs `--cache-remote`.
    #[arg(long)]
    pub(crate) cache_pull: bool,

    /// After the run, publish THIS run's contribution as one immutable segment
    /// on the remote (durations + flake events). Concurrent shards never
    /// conflict. Needs `--cache-remote`.
    #[arg(long)]
    pub(crate) cache_push: bool,

    /// With a baseline-dependent gate active (`--durations-regress`), treat a
    /// successful pull that returns NO baseline as a hard error instead of a
    /// silent skip — the steady-state guard against a cache that never
    /// restored. A failed pull is always an error.
    #[arg(long)]
    pub(crate) require_baseline: bool,

    /// After a `--cache-push`, if the remote holds more than N loose segments,
    /// fold them into the base inline so the set stays bounded without a
    /// separate `cache-compact` job. The retention window is taken from
    /// `RSTEST_CACHE_KEEP_LAST` / `RSTEST_CACHE_MAX_AGE`. Best-effort: any
    /// failure warns and never fails the run. Env:
    /// `RSTEST_CACHE_COMPACT_THRESHOLD`.
    #[arg(long, value_name = "N", global = true)]
    pub(crate) cache_compact_threshold: Option<usize>,

    /// Run under debugpy for editor (VS Code) debugging: force single-worker
    /// mode with inherited stdio (like `--pdb`), start debugpy in the worker,
    /// and block until a client attaches before collecting. Bare `--debug`
    /// listens on 127.0.0.1:5678; `--debug=PORT` overrides. The target
    /// interpreter must have `debugpy` installed.
    #[arg(long, num_args = 0..=1, default_missing_value = "5678", value_name = "PORT")]
    pub(crate) debug: Option<String>,

    /// Stream per-test results as newline-delimited JSON (one object per test
    /// phase report) to FILE as the run progresses — the live surface a Test
    /// Explorer / editor consumes. FILE may be a regular file or a named pipe
    /// (fifo). Works in every run mode; human output is unaffected.
    #[arg(long = "stream-json", value_name = "FILE")]
    pub(crate) stream_json: Option<PathBuf>,

    /// Print rstest's own flags as JSON (names, whether each takes a value,
    /// whether it is accepted after a subcommand) and exit, for tools that
    /// must tell rstest's flags apart from the pytest options it forwards.
    #[arg(long = "help-json")]
    pub(crate) help_json: bool,

    /// Not a flag: set by `--watch` after its first cycle, so each later cycle
    /// appends to the `--stream-json` FILE instead of truncating it.
    #[arg(skip)]
    pub(crate) stream_json_append: bool,

    /// Not a flag: the rstest-owned argv tokens this was parsed from (program
    /// name dropped), so a monorepo / matrix child gets them as typed.
    #[arg(skip)]
    pub(crate) own_argv: Vec<String>,

    /// Not flags: `[tool.rstest]` keys with no flag of their own, set by
    /// [`Cli::apply_settings`].
    #[arg(skip)]
    pub(crate) config: ConfigOnly,
}

/// `[tool.rstest]` keys a [`Cli`] has no flag for, carried beside the merged
/// flags so nothing below the merge reads the settings again.
#[derive(Debug, Clone, Default)]
pub(crate) struct ConfigOnly {
    pub(crate) network_allow: Vec<String>,
    pub(crate) shared_fixtures: Vec<String>,
    pub(crate) xleak_strict: bool,
    /// The order came from `[tool.rstest]`, not `--order`.
    pub(crate) order_from_config: bool,
}

impl Cli {
    /// Merge `[tool.rstest]` in, once per run: a flag wins over its setting,
    /// a setting over the built-in default. `deadline` is left out under
    /// `--watch` (it bounds one CI run). `projects` is read by the monorepo
    /// check, before the merge.
    pub(crate) fn apply_settings(&mut self, s: &crate::config::RstestSettings) {
        // No `..`: a new setting must be handled here to compile.
        let crate::config::RstestSettings {
            numprocesses,
            dist,
            reruns,
            reruns_only_known_flaky,
            worker_timeout,
            deadline,
            projects: _,
            collect,
            order,
            output,
            quarantine,
            auto_quarantine,
            auto_quarantine_max,
            network_allow,
            shared_fixtures,
            fail_on_leak,
            xleak_strict,
            xleak,
        } = s.clone();
        self.config.order_from_config = self.order.is_none() && order.is_some();
        fn or<T>(flag: &mut Option<T>, setting: Option<T>) {
            if flag.is_none() {
                *flag = setting;
            }
        }
        or(&mut self.numprocesses, numprocesses);
        or(&mut self.dist, dist);
        or(&mut self.reruns, reruns);
        or(&mut self.worker_timeout, worker_timeout);
        if !self.watch {
            or(&mut self.deadline, deadline);
        }
        or(&mut self.collect, collect);
        or(&mut self.order, order);
        or(&mut self.output, output);
        or(&mut self.quarantine, quarantine);
        or(&mut self.auto_quarantine, auto_quarantine);
        or(&mut self.auto_quarantine_max, auto_quarantine_max);
        self.reruns_only_known_flaky |= reruns_only_known_flaky.unwrap_or(false);
        self.fail_on_leak |= fail_on_leak.unwrap_or(false);
        self.xleak.extend(xleak.unwrap_or_default());
        self.config.network_allow = network_allow.unwrap_or_default();
        self.config.shared_fixtures = shared_fixtures.unwrap_or_default();
        self.config.xleak_strict = xleak_strict.unwrap_or(false);
    }

    /// Parse the rstest-owned half of [`split_args`] and keep its tokens.
    pub(crate) fn parse_own(own: Vec<String>) -> Self {
        let mut cli = Self::parse_from(&own);
        cli.own_argv = own.into_iter().skip(1).collect();
        cli
    }

    /// Map pytest-xdist `--dist` spellings rstest has no mode of its own for,
    /// so every reader of `dist` sees an rstest mode. `worksteal` is `load`
    /// (already slowest-first from the duration cache). `no` follows xdist:
    /// `load` when `-n` is given, one process (`-n 0`) when it is not.
    pub(crate) fn accept_xdist_spellings(&mut self) {
        match self.dist.as_deref() {
            Some("worksteal") => self.dist = Some("load".into()),
            Some("no") => {
                self.dist = Some("load".into());
                self.numprocesses.get_or_insert_with(|| "0".into());
            }
            _ => {}
        }
    }

    /// The files a run writes itself. The clean-tree checks skip them, or a
    /// report left untracked in the checkout would mark every later run dirty.
    pub(crate) fn run_outputs(&self) -> Vec<&Path> {
        [
            &self.report_json,
            &self.doctor_json,
            &self.doctor_md,
            &self.junitxml,
            &self.html,
            &self.cov_diff_json,
            &self.stream_json,
        ]
        .into_iter()
        .filter_map(|p| p.as_deref())
        .collect()
    }
}

/// clap validator for `-n`: reject a non-count up front as a usage error
/// (naming the flag and value) instead of failing later with a bare
/// `invalid digit found in string`. The value stays a string (`auto` kept
/// verbatim for the banner).
fn numprocesses_arg(s: &str) -> Result<String, String> {
    // pytest-xdist's `-n logical` (logical cores) is what rstest's `auto`
    // starts from, so copy-pasted xdist lines run unchanged.
    if s == "logical" {
        Ok("auto".to_string())
    } else if crate::config::is_valid_numprocesses(s) {
        Ok(s.to_string())
    } else {
        Err(format!("expected {}", crate::config::NUMPROCESSES_EXPECTED))
    }
}

#[cfg(test)]
mod tests;
