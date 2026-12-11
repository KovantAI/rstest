//! Orchestrator<->worker protocol: msgpack values over dedicated pipes
//! (never stdio - workers must keep fd 0/1/2 free for capture; see
//! research D4 / xdist execnet fd-steal lesson).
//!
//! Wire shape: every message is a msgpack map `{"kind": ..., "payload": ...}`.
//!
//! This enum is the source of truth for the protocol. The Python worker mirrors
//! it as TypedDicts in `python/rstest_worker/_internal/messages.py`; the parity
//! test `python/tests/test_protocol_parity.py` fails if the two `kind` sets
//! diverge, so add/rename a variant on both sides together.

use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(Clone))]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum Command {
    /// One self-contained pytest session over `args` (single-worker mode).
    RunTests {
        args: Vec<String>,
    },
    /// Item-dispatch mode: collect per `args`, then await RunItems batches.
    /// Every pool worker gets IDENTICAL args to preserve pytest config/conftest
    /// semantics (file-granular args do not; see pandas pytables importorskip).
    RunItemsSession {
        args: Vec<String>,
    },
    /// Append collected-item indices to the worker's pending queue.
    RunItems {
        indices: Vec<u64>,
    },
    /// Lazy-collection mode: session over `args` with NO initial
    /// collection; work arrives as RunFiles/RunIds (D5 single-point
    /// collection - each file is collected by exactly one worker).
    RunLazySession {
        args: Vec<String>,
    },
    /// Lazy mode: collect these files on demand and run their items.
    RunFiles {
        paths: Vec<String>,
    },
    /// Lazy mode: (re-)run items by nodeid - reruns, crash
    /// redistribution, and the serial phase. The worker re-collects a
    /// nodeid it has never seen.
    RunIds {
        ids: Vec<String>,
    },
    /// The queue is exhausted FOR NOW: drain pending (last item runs with
    /// nextitem=None, releasing fixture finalizers), then keep listening -
    /// failed items elsewhere may rerun here (--reruns).
    NoMoreItems,
    /// Run-wide `-x`/`--maxfail` tripped (or lazy collection aborted): start
    /// nothing more. The worker drops its queued items, held lookahead
    /// included, reports them via `Stopped`/`StoppedIds`, and waits for
    /// EndSession. Checked between tests, so only the in-flight one finishes.
    StopRun,
    /// Run pytest_testnodedown for a CRASHED worker: `workerinput` is
    /// the dead worker's snapshot (shipped via NodeInput while it was
    /// alive), so cleanup hooks see the exact idents it provisioned.
    NodeDown {
        workerinput: serde_json::Value,
        error: String,
    },
    /// Every item's outcome is final: finish the session (Done follows).
    EndSession,
    Shutdown,
}

/// What a worker saw the project read that coverage can't measure, for
/// `--incremental` to decide which docs and repo files may leave the config
/// fingerprint (`rstest_worker._internal.inputs`). Paths are absolute, with
/// symlinks resolved, and under the worker's rootdir.
#[derive(Debug, Default, Clone, Deserialize, Serialize, PartialEq)]
pub struct Inputs {
    /// Files opened in the worker process (at any time).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reads: Vec<String>,
    /// Directories listed while a test ran.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dirs: Vec<String>,
    /// `"call"`: this report's test spawned a process in its call phase;
    /// `"outside"`: something did outside any test's call phase.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn: Option<String>,
}

/// xdist-shaped per-phase test report (subset; grows toward the full
/// `_report_to_json` schema as the vendored core lands).
#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(test, derive(PartialEq))]
pub struct Report {
    pub nodeid: String,
    pub when: String,
    pub outcome: String,
    pub duration: f64,
    pub longrepr: Option<String>,
    #[serde(default)]
    pub wasxfail: bool,
    #[serde(default)]
    pub skip_reason: Option<String>,
    /// Doctor mode: this phase's CPU time (the worker's process_time plus
    /// reaped child processes). wall >> cpu means the test was waiting, not
    /// computing.
    #[serde(default)]
    pub cpu: Option<f64>,
    /// Wall-clock start / stop of this phase (epoch seconds, pytest's
    /// `TestReport.start` / `.stop`), sent only when a live stream is on, for
    /// a per-worker timeline. `None` on a report rstest made up (a crash, a
    /// lost test).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<f64>,
    /// Setup report: seconds of this phase spent setting up session, package,
    /// module and class fixtures. The rest of `duration` is the test's own
    /// (function fixture) setup, which the duration cache learns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wide_setup: Option<f64>,
    /// Setup report: the test's declared fixtures (`baseid::argname`, its
    /// fixture closure, autouse included), for `rstest explain`. `None` on a
    /// report no worker sent (a crash, a lost test): unknown, not empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixtures: Option<Vec<String>>,
    /// Leak check: Python threads the test created that are still alive after
    /// its teardown (on the teardown report).
    #[serde(default)]
    pub thread_delta: Option<i64>,
    /// Leak check: file descriptors the test opened that are still open after
    /// its teardown.
    #[serde(default)]
    pub fd_delta: Option<i64>,
    /// Captured stdout/stderr/log sections (any outcome that produced output);
    /// empty when the test emitted nothing or capture is disabled.
    #[serde(default)]
    pub sections: Vec<(String, String)>,
    /// Source line of the test (0-based, from pytest's report.location);
    /// None when pytest reports no location. Used for editor mapping.
    #[serde(default)]
    pub lineno: Option<u64>,
    /// A subtest's report (unittest `subTest` / the `subtests` fixture): it
    /// shares the parent's nodeid and `when="call"`, so it must not stand in
    /// for the parent's own call outcome.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub subtest: bool,
    /// A failure's one-line cause for the short test summary (pytest's
    /// `reprcrash.message`, or the text of a plain-string longrepr).
    #[serde(default)]
    pub crash: Option<String>,
    /// An xfail/xpass report's reason (pytest's `report.wasxfail`), when set.
    #[serde(default)]
    pub xfail_reason: Option<String>,
    /// A skip's `(path, line)` in the short test summary, as pytest folds
    /// skips (`SKIPPED [N] path:line: reason`); the line is absent for a
    /// skip marker pytest folds per file.
    #[serde(default)]
    pub skip_location: Option<(String, Option<u64>)>,
    /// A failed report's exception and the project frame it went through,
    /// for grouping failures by cause. Absent when the worker couldn't tell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<Cause>,
    /// Teardown report under the network guard: outbound destinations
    /// (`host:port`, with the IP when resolved from a name) the test reached.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub network: Vec<String>,
    /// Teardown report under `--incremental`: what the worker saw read,
    /// listed or spawned since its previous report (see [`Inputs`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs: Option<Inputs>,
    /// Call report: the test's `@pytest.mark.timeout`, in seconds, when it
    /// has one (the doctor's TIMEOUTS section skips a test it covers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marker_timeout: Option<f64>,
    /// Failed report: the test's `@pytest.mark.flaky` `only_rerun` /
    /// `rerun_except` rule out a rerun for this failure.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_rerun: bool,
    /// A subtest's description as pytest prints it after `SUBFAILED`
    /// (`(i=1)`, `[msg] (i=1)`); absent on any other report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtest_desc: Option<String>,
    /// A subtest pytest shows even when it passed or skipped
    /// (`verbosity_subtests` > 0, which follows -v): `SUBPASSED` lines and
    /// `N subtests passed` in the summary.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub subtest_shown: bool,
    /// Leak check, on the teardown report: the test's `@pytest.mark.xleak`
    /// reason (empty when it gave none), sent when the marker covers what the
    /// test leaked (or it leaked nothing: a stale marker).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xleak: Option<String>,
}

/// What a failure raised and where (see [`Report::cause`]).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct Cause {
    /// Exception type name, e.g. `ConnectionRefusedError`.
    pub exc: String,
    /// First line of the exception message.
    pub message: String,
    /// `path:line` (rootdir-relative, 1-based) of the deepest traceback frame
    /// in project code, outside site-packages.
    pub at: Option<String>,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[cfg_attr(test, derive(PartialEq, Serialize))]
pub struct WarningEntry {
    /// pytest phase: "config" / "collect" / "runtest" - config+collect
    /// warnings repeat in every worker session and must be counted once.
    pub when: String,
    pub category: String,
    pub message: String,
    pub filename: String,
    pub lineno: u64,
    pub count: u64,
    /// pytest's location line for the warnings summary: the test's nodeid,
    /// else `path:line` relative to the invocation directory.
    #[serde(default)]
    pub location: String,
    /// The warning as pytest prints it: `path:line: Category: message` and
    /// the source line. Empty from a worker that predates it.
    #[serde(default)]
    pub text: String,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[cfg_attr(test, derive(PartialEq, Serialize))]
pub struct FixtureStat {
    pub name: String,
    pub scope: String,
    pub count: u64,
    pub total: f64,
    /// Scope-promotion advisor: this fixture is function-scoped and produced a
    /// value-identical result on every call this worker session saw (one call
    /// counts as "no evidence against", so it cannot veto the merge).
    /// `#[serde(default)]` keeps older/absent payloads decoding to `false`.
    #[serde(default)]
    pub constant: bool,
    /// `constant`, and some session ran it at least twice: actual evidence,
    /// counted per session so respawned workers can't fake it.
    #[serde(default)]
    pub repeated: bool,
    /// Setup seconds session scope would skip, `(count - 1) * mean` for one
    /// session. Merged as the max over sessions: the saving on the worker
    /// that benefits most, a wall-time estimate that holds whether calls were
    /// spread over the pool or pinned to one worker by `--dist loadfile`.
    #[serde(default)]
    pub redundant: f64,
    /// Digest of the constant value (`None` unless `constant`). Merged
    /// sessions that report different fingerprints are not constant: the
    /// value depends on which tests a worker got, not just on the fixture.
    #[serde(default)]
    pub fingerprint: Option<String>,
}

/// One fixture's setups and their setup and teardown seconds over one worker
/// session, sent on every run for the run history.
#[derive(Debug, Clone, serde::Deserialize)]
#[cfg_attr(test, derive(PartialEq, Serialize))]
pub struct FixtureTime {
    /// `baseid::argname` (a bare argname for a plugin or root-conftest
    /// fixture), so same-named fixtures from two conftests stay apart.
    pub fixture: String,
    pub scope: String,
    pub count: u64,
    pub setup: f64,
    pub teardown: f64,
}

/// Setup seconds of one scope node's session/package/module/class-scoped
/// fixtures over one worker session. The session's key is "".
#[derive(Debug, Clone, serde::Deserialize)]
#[cfg_attr(test, derive(PartialEq, Serialize))]
pub struct ScopeCost {
    /// The scope node's nodeid: "" for the session, else a package, module or
    /// class (`tests`, `tests/test_db.py`, `tests/test_db.py::TestUsers`).
    pub key: String,
    pub total: f64,
    /// Times the scope was set up in the session.
    pub count: u64,
}

/// Leak check: a class/module/package fixture whose threads/fds outlived its
/// scope end in at least two of its setups, over one worker session.
#[derive(Debug, Clone, serde::Deserialize)]
#[cfg_attr(test, derive(PartialEq, Serialize))]
pub struct FixtureLeak {
    /// `baseid::argname` (argname alone for root-conftest/plugin fixtures).
    pub fixture: String,
    pub scope: String,
    /// Still alive after its finalizers, summed over the setups that leaked.
    pub threads: i64,
    pub fds: i64,
    /// Setups that leaked.
    pub instances: u64,
}

#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(PartialEq, Serialize))]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum Event {
    Report(Report),
    CollectError {
        path: String,
        longrepr: String,
    },
    /// A collector (module/dir) was skipped wholesale (importorskip,
    /// skip marks at module level). pytest counts these in "skipped".
    CollectSkip {
        path: String,
    },
    /// A collector the previous lastfailed recorded as failed collected now;
    /// `ids` are the nodeids it yielded (`report.result`), which pytest's
    /// LFPlugin records as failed in its place until they run.
    LfRecollected {
        path: String,
        ids: Vec<String>,
    },
    /// Doctor mode: per-fixture setup timing, sent at session finish.
    DoctorFixtures {
        fixtures: Vec<FixtureStat>,
    },
    /// Module/class fixture setup cost per scope, sent at session finish
    /// (always, not only under the doctor) for fixture-cost-aware dispatch.
    ScopeCosts {
        costs: Vec<ScopeCost>,
    },
    /// Every fixture's setup and teardown time, sent at session finish on
    /// every run for the run history.
    FixtureTimes {
        fixtures: Vec<FixtureTime>,
    },
    /// Leak check: wide fixtures that leaked past their scope end, sent at
    /// session finish.
    FixtureLeaks {
        leaks: Vec<FixtureLeak>,
    },
    /// Aggregated warnings, sent at session finish.
    Warnings {
        entries: Vec<WarningEntry>,
    },
    /// Item-dispatch mode: collection finished. Workers verify by count+hash;
    /// `ids` (session order) ride from one designated worker only - the
    /// orchestrator needs the list once, for duration-cache ordering (D5).
    CollectionDone {
        count: u64,
        hash: String,
        #[serde(default)]
        ids: Option<Vec<String>>,
        /// Source location per item (rootdir-relative file, 0-based lineno),
        /// aligned to `ids`; rides with `ids`. For --collect-only discovery
        /// and editor mapping. lineno is None when pytest reports none.
        #[serde(default)]
        locations: Option<Vec<(String, Option<u64>)>>,
        /// All marker names per item (own + inherited), aligned to `ids`.
        /// For --collect-only discovery; serial/flaky/groups below stay
        /// separate because the scheduler keys on them.
        #[serde(default)]
        marks: Option<Vec<Vec<String>>>,
        /// Indices of @pytest.mark.serial items (rides with `ids`, from the
        /// designated worker only). These run exclusively, after the
        /// parallel phase.
        #[serde(default)]
        serial: Option<Vec<u64>>,
        /// pytest's cache directory (rides with `ids`): the orchestrator
        /// writes the merged lastfailed cache there after the run.
        #[serde(default)]
        cache_dir: Option<String>,
        /// @pytest.mark.flaky(reruns=N) per-item budgets (index -> N),
        /// keys stringified for msgpack-map friendliness.
        #[serde(default)]
        flaky: Option<std::collections::HashMap<String, u32>>,
        /// @pytest.mark.xdist_group names (index -> group), for
        /// --dist loadgroup affinity.
        #[serde(default)]
        groups: Option<std::collections::HashMap<String, String>>,
        /// pytest's rootdir (`config.rootpath`, rides with `ids`): what every
        /// nodeid is relative to.
        #[serde(default)]
        rootdir: Option<String>,
        /// Where the session's initial args came from (`config.args_source`):
        /// "args" (positional paths/nodeids), "invocation_dir", "testpaths".
        #[serde(default)]
        args_source: Option<String>,
        /// The absolute roots a no-arg run from the rootdir would collect
        /// (globbed `testpaths`, else the rootdir). Lets `bisect` collect the
        /// whole suite even when invoked from a subdirectory.
        #[serde(default)]
        root_args: Option<Vec<String>>,
        /// The config file in effect (`config.inipath`), when there is one.
        #[serde(default)]
        inifile: Option<String>,
        /// Active cache-driven order flags (`--nf`, `--ff`, `--lf`, `--sw`,
        /// `--sw-skip`), however they were given (command line or addopts).
        #[serde(default)]
        order_flags: Option<Vec<String>>,
        /// The conftest cutoff pytest used (absolute), when it reported one.
        #[serde(default)]
        confcutdir: Option<String>,
        /// pytest's resolved `-x`/`--maxfail` (`config.option.maxfail`, so
        /// ini `addopts` and `PYTEST_ADDOPTS` included), sent only when > 0.
        #[serde(default)]
        maxfail: Option<u64>,
        /// Items pytest deselected (`-k`/`-m`, `pytest_deselected` hooks).
        /// Every worker collects and deselects the same items.
        #[serde(default)]
        deselected: u64,
        /// Seconds this worker spent in pytest's collection phase: the
        /// whole-suite collection every full-pool worker repeats, which lazy
        /// collection saves (auto-lazy weighs it).
        #[serde(default)]
        collect_seconds: Option<f64>,
    },
    /// Lazy mode: session configured, ready for RunFiles. `cache_dir`
    /// rides from every worker; the orchestrator keeps the first.
    LazyReady {
        #[serde(default)]
        cache_dir: Option<String>,
        /// pytest's rootdir (`config.rootpath`): what every nodeid is
        /// relative to. The duration cache resolves source files against it.
        #[serde(default)]
        rootdir: Option<String>,
        /// pytest's resolved `-x`/`--maxfail`, as on `CollectionDone`.
        #[serde(default)]
        maxfail: Option<u64>,
    },
    /// Lazy mode: one file collected (by exactly one worker). `ids` in
    /// collection order; serial/flaky ride along, keyed by nodeid.
    FileCollected {
        #[allow(dead_code)]
        path: String,
        ids: Vec<String>,
        #[serde(default)]
        serial: Vec<String>,
        #[serde(default)]
        flaky: std::collections::HashMap<String, u32>,
        /// Items pytest deselected while collecting this file.
        #[serde(default)]
        deselected: u64,
    },
    /// Lazy-mode twins of ItemStart/ItemDone, keyed by nodeid (lazy
    /// workers share no index space).
    ItemStartId {
        id: String,
        /// The item's effective per-test timeout (see `ItemStart::timeout`).
        #[serde(default)]
        timeout: Option<f64>,
    },
    ItemDoneId {
        id: String,
    },
    /// Lazy-mode twin of Stopped: unrun nodeids.
    StoppedIds {
        unrun: Vec<String>,
    },
    /// Snapshot of the worker's workerinput after configure_node hooks
    /// ran (msgpack-serializable subset). Held by the orchestrator so a
    /// crash can still fire pytest_testnodedown with the right idents.
    NodeInput {
        workerinput: serde_json::Value,
    },
    /// The worker is about to run item `index`. If the worker process dies
    /// before the matching ItemDone, this is the item that killed it.
    ItemStart {
        index: u64,
        /// The item's effective per-test timeout in seconds: its
        /// `@pytest.mark.timeout`, else `--timeout`; absent when neither is set.
        /// Sizes the orchestrator's hang watchdog for this item.
        #[serde(default)]
        timeout: Option<f64>,
    },
    /// Item at `index` finished its full runtest protocol (scheduling
    /// signal - distinct from its phase Reports, per xdist lesson).
    ItemDone {
        index: u64,
    },
    /// Session-local -x/--maxfail tripped: the worker stopped early.
    /// `unrun` = pending indices it never ran.
    Stopped {
        unrun: Vec<u64>,
    },
    /// `pytest.exit()` in a test: the whole run stops (every worker gets
    /// stop_run), as under pytest. The worker then ends its session the
    /// usual way and sends `Done` with `returncode` as its exit status.
    SessionExit {
        reason: String,
        returncode: i32,
    },
    /// Single session: a SIGINT reached pytest (KeyboardInterrupt), so the
    /// orchestrator must not pass on the one it caught.
    Interrupted {},
    Done {
        exitstatus: i32,
        /// The worker's peak RSS in bytes over its session (memory-aware
        /// `-n auto`); absent where it can't be read (Windows).
        #[serde(default)]
        peak_rss: Option<u64>,
        /// `--fork-pool=app` recording: the modules this worker imported that
        /// a warm template may import ahead of the fork, in import order.
        #[serde(default)]
        imported: Vec<String>,
        /// `--fork-pool=app` recording: the worker's `sys.path` at session end.
        #[serde(default)]
        sys_path: Vec<String>,
        /// `--fork-pool=app` recording: coverage was tracing in the worker.
        #[serde(default)]
        coverage: bool,
        /// `--fork-pool=app` recording: names pytest marks for assertion
        /// rewriting; the template must not import them, even transitively.
        #[serde(default)]
        rewrite: Vec<String>,
        /// `--fork-pool=app` recording: environment keys the worker's session
        /// changed; the template must not read them at import.
        #[serde(default)]
        env: Vec<String>,
    },
    /// `--junitxml`: pytest's own serialized `<testcase>` element(s) for one
    /// test attempt (a call failure plus a teardown error is two), streamed as
    /// each test finishes. The last attempt per nodeid wins (reruns).
    JunitCase {
        nodeid: String,
        cases: Vec<String>,
    },
    /// `--junitxml`, at session finish: suite attributes, serialized
    /// `record_testsuite_property` elements, and never-finalized testcases
    /// (collection and internal errors).
    JunitSuite {
        name: String,
        #[serde(default)]
        timestamp: String,
        #[serde(default)]
        hostname: String,
        #[serde(default)]
        properties: Vec<String>,
        #[serde(default)]
        extra: Vec<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Commands are sent with to_vec_named (worker.rs); the worker matches
    /// on the literal "kind" string. These names ARE the wire protocol -
    /// renaming a variant breaks every worker silently.
    fn kind_of(cmd: &Command) -> String {
        let bytes = rmp_serde::encode::to_vec_named(cmd).unwrap();
        let value: serde_json::Value = rmp_serde::from_slice(&bytes).unwrap();
        value["kind"].as_str().unwrap().to_string()
    }

    #[test]
    fn command_kind_strings_are_stable() {
        assert_eq!(kind_of(&Command::RunTests { args: vec![] }), "run_tests");
        assert_eq!(
            kind_of(&Command::RunItemsSession { args: vec![] }),
            "run_items_session"
        );
        assert_eq!(
            kind_of(&Command::RunItems { indices: vec![1] }),
            "run_items"
        );
        assert_eq!(kind_of(&Command::NoMoreItems), "no_more_items");
        assert_eq!(kind_of(&Command::StopRun), "stop_run");
        assert_eq!(kind_of(&Command::EndSession), "end_session");
        assert_eq!(kind_of(&Command::Shutdown), "shutdown");
    }

    /// Events arrive as Python msgpack maps {"kind": ..., "payload": ...}.
    /// Build byte-identical frames and decode them like the reader does.
    fn from_python(value: serde_json::Value) -> Event {
        let bytes = rmp_serde::encode::to_vec_named(&value).unwrap();
        rmp_serde::from_slice(&bytes).unwrap()
    }

    #[test]
    fn event_report_decodes_with_defaults() {
        let e = from_python(serde_json::json!({
            "kind": "report",
            "payload": {
                "nodeid": "a.py::t",
                "when": "call",
                "outcome": "passed",
                "duration": 0.5,
                "longrepr": null,
            }
        }));
        match e {
            Event::Report(r) => {
                assert_eq!(r.nodeid, "a.py::t");
                assert!(!r.wasxfail); // optional fields default
                assert!(r.sections.is_empty());
                assert!(r.network.is_empty());
            }
            other => panic!("wrong event: {other:?}"),
        }
    }

    #[test]
    fn event_report_carries_network_destinations() {
        let e = from_python(serde_json::json!({
            "kind": "report",
            "payload": {
                "nodeid": "a.py::t", "when": "teardown", "outcome": "passed",
                "duration": 0.0, "longrepr": null,
                "network": ["api.example.com:443 (93.184.215.14)"],
            }
        }));
        let Event::Report(r) = e else {
            panic!("wrong event: {e:?}")
        };
        assert_eq!(r.network, ["api.example.com:443 (93.184.215.14)"]);
        // Replay journals stay lean: an empty list isn't written.
        let json = serde_json::to_value(Report {
            network: Vec::new(),
            inputs: None,
            marker_timeout: None,
            no_rerun: false,
            subtest_desc: None,
            subtest_shown: false,
            xleak: None,
            ..r
        })
        .unwrap();
        assert!(json.get("network").is_none(), "{json}");
    }

    #[test]
    fn event_collection_done_minimal_and_full() {
        // Non-designate workers send only count+hash.
        let e = from_python(serde_json::json!({
            "kind": "collection_done",
            "payload": {"count": 3, "hash": "abc"}
        }));
        match e {
            Event::CollectionDone {
                count,
                ids,
                serial,
                flaky,
                groups,
                ..
            } => {
                assert_eq!(count, 3);
                assert!(ids.is_none() && serial.is_none());
                assert!(flaky.is_none() && groups.is_none());
            }
            other => panic!("wrong event: {other:?}"),
        }
        // The designate ships the full payload.
        let e = from_python(serde_json::json!({
            "kind": "collection_done",
            "payload": {
                "count": 2, "hash": "h", "ids": ["a", "b"], "serial": [1],
                "cache_dir": "/tmp/c", "flaky": {"0": 2}, "groups": {"1": "g"},
            }
        }));
        match e {
            Event::CollectionDone {
                ids, serial, flaky, ..
            } => {
                assert_eq!(ids.unwrap().len(), 2);
                assert_eq!(serial.unwrap(), vec![1]);
                assert_eq!(flaky.unwrap()["0"], 2);
            }
            other => panic!("wrong event: {other:?}"),
        }
    }

    #[test]
    fn event_lifecycle_kinds() {
        assert!(matches!(
            from_python(serde_json::json!({"kind": "item_start", "payload": {"index": 7}})),
            Event::ItemStart {
                index: 7,
                timeout: None
            }
        ));
        assert!(matches!(
            from_python(serde_json::json!({"kind": "item_done", "payload": {"index": 7}})),
            Event::ItemDone { index: 7 }
        ));
        assert!(matches!(
            from_python(serde_json::json!({"kind": "done", "payload": {"exitstatus": 5}})),
            Event::Done {
                exitstatus: 5,
                peak_rss: None,
                ..
            }
        ));
        assert!(matches!(
            from_python(
                serde_json::json!({"kind": "done", "payload": {"exitstatus": 0, "peak_rss": 1024}})
            ),
            Event::Done {
                exitstatus: 0,
                peak_rss: Some(1024),
                ..
            }
        ));
        assert!(matches!(
            from_python(serde_json::json!({"kind": "stopped", "payload": {"unrun": [1, 2]}})),
            Event::Stopped { .. }
        ));
        assert_eq!(
            from_python(serde_json::json!({
                "kind": "session_exit",
                "payload": {"reason": "bye", "returncode": 2}
            })),
            Event::SessionExit {
                reason: "bye".into(),
                returncode: 2
            }
        );
    }
}

/// Property tests: the invariants that must hold across ALL wire values, not
/// just the hand-picked ones above. Roundtrip guards encode/decode symmetry;
/// the arbitrary-bytes test is a fuzz-lite crash check that runs in CI; the
/// command-kind test guards the wire tag set the Python worker matches on.
#[cfg(test)]
mod property {
    use super::*;
    use proptest::prelude::*;

    /// Finite only: NaN would break the roundtrip PartialEq (NaN != NaN),
    /// and the protocol never carries non-finite durations anyway.
    fn finite_f64() -> impl Strategy<Value = f64> {
        -1.0e9f64..1.0e9f64
    }

    /// Small arbitrary strings (proptest reads the literal as a regex).
    fn small_str() -> impl Strategy<Value = String> {
        ".{0,16}"
    }

    fn small_strs() -> impl Strategy<Value = Vec<String>> {
        prop::collection::vec(small_str(), 0..4)
    }

    prop_compose! {
        fn arb_report()(
            nodeid in small_str(),
            when in small_str(),
            outcome in small_str(),
            duration in finite_f64(),
            longrepr in prop::option::of(small_str()),
            wasxfail in any::<bool>(),
            skip_reason in prop::option::of(small_str()),
            cpu in prop::option::of(finite_f64()),
            wide_setup in prop::option::of(finite_f64()),
            thread_delta in prop::option::of(any::<i64>()),
            fd_delta in prop::option::of(any::<i64>()),
            sections in prop::collection::vec((small_str(), small_str()), 0..4),
            lineno in prop::option::of(any::<u64>()),
        ) -> Report {
            Report { start: None, stop: None,
                nodeid, when, outcome, duration, longrepr, wasxfail,
                skip_reason, cpu, wide_setup, thread_delta, fd_delta, sections, lineno,
                fixtures: None,
                subtest: false,
                crash: None,
                cause: None,
                xfail_reason: None,
                skip_location: None,
                network: Vec::new(),
                inputs: None,
                marker_timeout: None,
                no_rerun: false,
                subtest_desc: None,
                subtest_shown: false,
                xleak: None,
            }
        }
    }

    prop_compose! {
        fn arb_fixture()(
            name in small_str(), scope in small_str(),
            count in any::<u64>(), total in finite_f64(),
            constant in any::<bool>(), repeated in any::<bool>(),
            redundant in finite_f64(),
            fingerprint in proptest::option::of(small_str()),
        ) -> FixtureStat {
            FixtureStat { name, scope, count, total, constant, repeated, redundant, fingerprint }
        }
    }

    prop_compose! {
        fn arb_warning()(
            when in small_str(), category in small_str(), message in small_str(),
            filename in small_str(), lineno in any::<u64>(), count in any::<u64>(),
            location in small_str(), text in small_str(),
        ) -> WarningEntry {
            WarningEntry { when, category, message, filename, lineno, count, location, text }
        }
    }

    prop_compose! {
        fn arb_collection_done()(
            count in any::<u64>(),
            hash in small_str(),
            ids in prop::option::of(small_strs()),
            locations in prop::option::of(prop::collection::vec(
                (small_str(), prop::option::of(any::<u64>())), 0..4)),
            marks in prop::option::of(prop::collection::vec(small_strs(), 0..4)),
            serial in prop::option::of(prop::collection::vec(any::<u64>(), 0..4)),
            cache_dir in prop::option::of(small_str()),
            flaky in prop::option::of(prop::collection::hash_map(small_str(), any::<u32>(), 0..4)),
            groups in prop::option::of(prop::collection::hash_map(small_str(), small_str(), 0..4)),
            // Grouped: proptest's tuple strategies stop at 12 elements.
            (rootdir, args_source, root_args, inifile, order_flags, confcutdir, maxfail, deselected) in (
                prop::option::of(small_str()),
                prop::option::of(small_str()),
                prop::option::of(small_strs()),
                prop::option::of(small_str()),
                prop::option::of(small_strs()),
                prop::option::of(small_str()),
                prop::option::of(any::<u64>()),
                any::<u64>(),
            ),
        ) -> Event {
            Event::CollectionDone {
                count, hash, ids, locations, marks, serial, cache_dir, flaky, groups,
                rootdir, args_source, root_args, inifile, order_flags, confcutdir, maxfail,
                deselected, collect_seconds: None,
            }
        }
    }

    prop_compose! {
        fn arb_file_collected()(
            path in small_str(),
            ids in small_strs(),
            serial in small_strs(),
            flaky in prop::collection::hash_map(small_str(), any::<u32>(), 0..4),
            deselected in any::<u64>(),
        ) -> Event {
            Event::FileCollected { path, ids, serial, flaky, deselected }
        }
    }

    /// A representative Event value. Skips NodeInput/NodeDown: their
    /// `serde_json::Value` payloads roundtrip through msgpack with ambiguous
    /// integer typing, which is a Value quirk, not a protocol invariant.
    fn arb_event() -> impl Strategy<Value = Event> {
        let group_a = prop_oneof![
            arb_report().prop_map(Event::Report),
            (small_str(), small_str())
                .prop_map(|(path, longrepr)| Event::CollectError { path, longrepr }),
            small_str().prop_map(|path| Event::CollectSkip { path }),
            (small_str(), small_strs()).prop_map(|(path, ids)| Event::LfRecollected { path, ids }),
            prop::collection::vec(arb_fixture(), 0..4)
                .prop_map(|fixtures| Event::DoctorFixtures { fixtures }),
            prop::collection::vec(
                (small_str(), finite_f64(), any::<u64>())
                    .prop_map(|(key, total, count)| ScopeCost { key, total, count }),
                0..4
            )
            .prop_map(|costs| Event::ScopeCosts { costs }),
            prop::collection::vec(
                (
                    small_str(),
                    small_str(),
                    any::<u64>(),
                    finite_f64(),
                    finite_f64()
                )
                    .prop_map(|(fixture, scope, count, setup, teardown)| {
                        FixtureTime {
                            fixture,
                            scope,
                            count,
                            setup,
                            teardown,
                        }
                    }),
                0..4
            )
            .prop_map(|fixtures| Event::FixtureTimes { fixtures }),
            prop::collection::vec(
                (
                    small_str(),
                    small_str(),
                    any::<i64>(),
                    any::<i64>(),
                    any::<u64>()
                )
                    .prop_map(|(fixture, scope, threads, fds, instances)| {
                        FixtureLeak {
                            fixture,
                            scope,
                            threads,
                            fds,
                            instances,
                        }
                    }),
                0..4
            )
            .prop_map(|leaks| Event::FixtureLeaks { leaks }),
            prop::collection::vec(arb_warning(), 0..4)
                .prop_map(|entries| Event::Warnings { entries }),
            arb_collection_done(),
            (
                prop::option::of(small_str()),
                prop::option::of(small_str()),
                prop::option::of(any::<u64>()),
            )
                .prop_map(|(cache_dir, rootdir, maxfail)| Event::LazyReady {
                    cache_dir,
                    rootdir,
                    maxfail,
                }),
            arb_file_collected(),
        ];
        let group_b = prop_oneof![
            (small_str(), proptest::option::of(0.0f64..1e6))
                .prop_map(|(id, timeout)| Event::ItemStartId { id, timeout }),
            small_str().prop_map(|id| Event::ItemDoneId { id }),
            small_strs().prop_map(|unrun| Event::StoppedIds { unrun }),
            (any::<u64>(), proptest::option::of(0.0f64..1e6))
                .prop_map(|(index, timeout)| Event::ItemStart { index, timeout }),
            any::<u64>().prop_map(|index| Event::ItemDone { index }),
            prop::collection::vec(any::<u64>(), 0..4).prop_map(|unrun| Event::Stopped { unrun }),
            (small_str(), any::<i32>())
                .prop_map(|(reason, returncode)| Event::SessionExit { reason, returncode }),
            (any::<i32>(), proptest::option::of(any::<u64>())).prop_map(
                |(exitstatus, peak_rss)| Event::Done {
                    exitstatus,
                    peak_rss,
                    imported: vec![],
                    sys_path: vec![],
                    coverage: false,
                    rewrite: vec![],
                    env: vec![],
                }
            ),
            (small_str(), small_strs())
                .prop_map(|(nodeid, cases)| Event::JunitCase { nodeid, cases }),
            (
                small_str(),
                small_str(),
                small_str(),
                small_strs(),
                small_strs()
            )
                .prop_map(|(name, timestamp, hostname, properties, extra)| {
                    Event::JunitSuite {
                        name,
                        timestamp,
                        hostname,
                        properties,
                        extra,
                    }
                }),
        ];
        prop_oneof![group_a, group_b]
    }

    const KNOWN_COMMAND_KINDS: &[&str] = &[
        "run_tests",
        "run_items_session",
        "run_items",
        "run_lazy_session",
        "run_files",
        "run_ids",
        "no_more_items",
        "stop_run",
        "node_down",
        "end_session",
        "shutdown",
    ];

    fn arb_command() -> impl Strategy<Value = Command> {
        prop_oneof![
            small_strs().prop_map(|args| Command::RunTests { args }),
            small_strs().prop_map(|args| Command::RunItemsSession { args }),
            prop::collection::vec(any::<u64>(), 0..4)
                .prop_map(|indices| Command::RunItems { indices }),
            small_strs().prop_map(|args| Command::RunLazySession { args }),
            small_strs().prop_map(|paths| Command::RunFiles { paths }),
            small_strs().prop_map(|ids| Command::RunIds { ids }),
            Just(Command::NoMoreItems),
            Just(Command::StopRun),
            small_str().prop_map(|error| Command::NodeDown {
                workerinput: serde_json::Value::Null,
                error,
            }),
            Just(Command::EndSession),
            Just(Command::Shutdown),
        ]
    }

    proptest! {
        /// Encode -> decode is the identity for every event the workers emit.
        #[test]
        fn event_roundtrips_through_msgpack(e in arb_event()) {
            let bytes = rmp_serde::encode::to_vec_named(&e).unwrap();
            let back: Event = rmp_serde::from_slice(&bytes)
                .expect("re-decoding our own encoding must succeed");
            prop_assert_eq!(e, back);
        }

        /// Hostile/garbage bytes must decode to Ok or Err - never panic, never
        /// hang. This is the same surface the fuzz target explores, kept in the
        /// unit suite so regressions surface without the fuzzing toolchain.
        #[test]
        fn arbitrary_bytes_never_panic(bytes in prop::collection::vec(any::<u8>(), 0..1024)) {
            let _ = rmp_serde::from_slice::<Event>(&bytes);
        }

        /// The `kind` tag is the wire contract the Python worker matches on;
        /// every command must serialize to one of the known strings.
        #[test]
        fn command_kind_is_always_known(c in arb_command()) {
            let bytes = rmp_serde::encode::to_vec_named(&c).unwrap();
            let v: serde_json::Value = rmp_serde::from_slice(&bytes).unwrap();
            let kind = v["kind"].as_str().expect("kind must be a string");
            prop_assert!(KNOWN_COMMAND_KINDS.contains(&kind), "unknown kind: {kind}");
        }
    }
}
