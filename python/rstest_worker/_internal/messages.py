"""Typed schema for the orchestrator<->worker wire protocol.

The RUST side is the source of truth: `crates/rstest-cli/src/proto.rs`
defines `Command`/`Event` (adjacently tagged `{"kind", "payload"}` msgpack maps,
snake_case discriminants) and the `Report`/`WarningEntry`/`FixtureStat` structs.
This module mirrors that contract as TypedDicts so `ty` checks every message the
worker builds and consumes. Keep it in sync with proto.rs: the parity test in
`python/tests/test_protocol_parity.py` fails if kinds, payload keys or their
required-ness diverge, and Rust decodes a frame per event kind strictly.

TypedDicts are plain dicts at runtime: annotating a payload changes nothing about
what goes on the wire, it only lets the type checker validate field names/types.
Mixed required/optional fields use the base-class + `total=False` pattern (rather
than `NotRequired`, which is stdlib only on 3.11+; the worker targets 3.10).
"""

from __future__ import annotations

from typing import Literal, TypedDict

# ---- shared structs (mirror the Rust structs of the same name) -------------


class WarningEntry(TypedDict):
    when: str  # "config" | "collect" | "runtest"
    category: str
    message: str
    filename: str
    lineno: int
    count: int
    location: str  # pytest's summary location line: the nodeid, else relpath:line
    text: str  # the warning as pytest prints it, source line included


class FixtureStat(TypedDict):
    name: str
    scope: str
    count: int
    total: float
    # Scope-promotion advisor: function-scoped, and value-identical on every
    # call in this worker session (a single call counts as "no evidence against").
    constant: bool
    # `constant` and this session ran it at least twice (actual evidence).
    repeated: bool
    # Setup seconds session scope would skip in this session: (count-1) * mean.
    redundant: float
    # Digest of the constant value (None unless `constant`), compared across
    # workers so a per-worker-varying value is not reported constant.
    fingerprint: str | None


class CauseInfo(TypedDict):
    exc: str  # exception type name
    message: str  # first line of the exception message (<= 300 chars)
    at: str | None  # "path:line" of the deepest rootdir frame outside site-packages


class InputsInfo(TypedDict, total=False):
    reads: list[str]  # files under the rootdir opened in this process (absolute, real)
    dirs: list[str]  # directories under the rootdir listed while a test ran (absolute, real)
    spawn: str  # "call": this test spawned a process; "outside": spawned outside a call


class _ReportRequired(TypedDict):
    nodeid: str
    when: str  # "setup" | "call" | "teardown"
    outcome: str  # "passed" | "failed" | "skipped" | "rerun" (a retried attempt, -n 0)
    duration: float
    longrepr: str | None  # present but nullable
    wasxfail: bool  # the worker always sends this


class ReportPayload(_ReportRequired, total=False):
    lineno: int  # 0-based source line
    cpu: float  # doctor/stream mode: phase CPU time (self + reaped children)
    start: float  # live stream: phase wall-clock start (epoch seconds)
    stop: float  # live stream: phase wall-clock stop (epoch seconds)
    wide_setup: float  # setup: seconds of session/package/module/class fixture setup in it
    wide_teardown: float  # teardown: the same for their teardown
    fixtures: list[str]  # setup: the test's declared fixtures (baseid::argname), [] for none
    thread_delta: int  # leak-check: threads the test created, alive after teardown
    fd_delta: int  # leak-check: fds the test opened, still open after teardown
    xleak: str  # leak-check: the @pytest.mark.xleak reason covering this leak (or stale)
    sections: list[list[str]]  # [name, content] pairs; wire arrays
    skip_reason: str
    subtest: bool  # a subtest's report (shares the parent's nodeid/phase)
    crash: str  # failure: the short test summary's message (reprcrash.message)
    xfail_reason: str  # xfail/xpass: report.wasxfail, when non-empty
    skip_location: list[str | int | None]  # skip: [relpath, lineno|None] as pytest folds it
    cause: CauseInfo  # failed reports: what raised and where (grouping by cause)
    network: list[str]  # teardown: outbound destinations ("host:port") the test reached
    inputs: InputsInfo  # teardown, --incremental: files read / dirs listed / spawns since last
    marker_timeout: float  # call: the test's @pytest.mark.timeout in seconds, when it has one
    no_rerun: bool  # failed: the flaky mark's only_rerun / rerun_except rule out a rerun
    subtest_desc: str  # subtest: its description as pytest prints it ("(i=1)")
    subtest_shown: bool  # subtest: pytest shows passed/skipped ones (verbosity_subtests > 0)


# ---- Event payloads (worker -> orchestrator) -------------------------------


class _CollectionDoneRequired(TypedDict):
    count: int
    hash: str  # sha256 of the newline-joined nodeids


class SessionRootsPayload(TypedDict, total=False):
    rootdir: str  # pytest's config.rootpath
    args_source: str  # config.args_source: "args" | "invocation_dir" | "testpaths"
    root_args: list[str]  # what a no-arg run from the rootdir would collect
    inifile: str  # config.inipath, when a config file is in effect
    confcutdir: str  # the conftest cutoff in effect, absolute
    order_flags: list[str]  # active "--nf" "--ff" "--lf" "--sw" "--sw-skip" "--maxfail"
    maxfail: int  # resolved -x/--maxfail (argv + addopts), only when > 0


class CollectionDonePayload(SessionRootsPayload, _CollectionDoneRequired, total=False):
    deselected: int  # items pytest deselected (-k/-m, hooks), only when > 0
    collect_seconds: float  # this worker's whole collection phase
    # Only worker 0 (RSTEST_SEND_IDS=1) ships the id-bearing fields.
    ids: list[str]
    # Discovery's lone worker only (no RSTEST_WORKER_ID), not the pool's gw0.
    locations: list[list[str | int | None]]  # [relpath, lineno] per item
    marks: list[list[str]]  # marker names per item
    cache_dir: str
    serial: list[int]  # indices of @pytest.mark.serial items
    flaky: dict[str, int]  # stringified index -> rerun budget
    groups: dict[str, str]  # stringified index -> xdist_group name
    chains: dict[str, int]  # stringified index -> dependency/order chain root index


class _FileCollectedRequired(TypedDict):
    path: str
    ids: list[str]


class FileCollectedPayload(_FileCollectedRequired, total=False):
    serial: list[str]  # nodeids with the serial marker
    flaky: dict[str, int]  # nodeid -> rerun budget
    deselected: int  # items deselected while collecting this file, only when > 0


class LazyReadyPayload(TypedDict, total=False):
    cache_dir: str
    rootdir: str  # pytest's config.rootpath
    maxfail: int  # resolved -x/--maxfail (argv + addopts), only when > 0


class _DoneRequired(TypedDict):
    exitstatus: int


class DonePayload(_DoneRequired, total=False):
    peak_rss: int  # the worker's peak RSS in bytes (memory-aware -n auto)
    imported: list[str]  # --fork-pool=app: warmable modules, import order
    sys_path: list[str]  # --fork-pool=app: sys.path the modules were imported with
    coverage: bool  # --fork-pool=app: coverage was tracing (template unsafe)
    rewrite: list[str]  # --fork-pool=app: names pytest marks for assertion rewriting
    env: list[str]  # --fork-pool=app: environment keys the worker's session changed


class ItemStartPayload(TypedDict):
    index: int
    # Effective per-test timeout (marker, else --timeout); sizes the watchdog.
    timeout: float | None


class ItemDonePayload(TypedDict):
    index: int


class StoppedPayload(TypedDict):
    unrun: list[int]


class SessionExitPayload(TypedDict):
    # pytest.exit(reason, returncode) in a test: the whole run stops.
    reason: str
    returncode: int


class InterruptedPayload(TypedDict):
    # A SIGINT reached the single session (KeyboardInterrupt); nothing to carry.
    pass


class ItemStartIdPayload(TypedDict):
    id: str
    timeout: float | None


class ItemDoneIdPayload(TypedDict):
    id: str


class StoppedIdsPayload(TypedDict):
    unrun: list[str]


class WarningsPayload(TypedDict):
    entries: list[WarningEntry]


class DoctorFixturesPayload(TypedDict):
    fixtures: list[FixtureStat]


class FixtureTime(TypedDict):
    fixture: str  # baseid::argname (bare argname for a plugin or root-conftest fixture)
    scope: str
    count: int  # setups in this worker session
    setup: float  # seconds, summed over the setups
    teardown: float  # seconds, summed over the teardowns that ran


class FixtureTimesPayload(TypedDict):
    fixtures: list[FixtureTime]


class ScopeCost(TypedDict):
    key: str  # nodeid of the scope the fixtures were set up for ("" = session)
    total: float  # setup seconds of its session/package/module/class-scoped fixtures
    count: int  # times that scope was set up in this session


class ScopeCostsPayload(TypedDict):
    costs: list[ScopeCost]


class FixtureLeak(TypedDict):
    fixture: str  # baseid::argname (argname alone for root/plugin fixtures)
    scope: str  # class, module or package
    threads: int  # still alive after its finalizers, summed over leaky setups
    fds: int
    instances: int  # setups that leaked (reported only from 2)


class FixtureLeaksPayload(TypedDict):
    leaks: list[FixtureLeak]


class PluginSummaryPayload(TypedDict):
    text: str  # one plugin's pytest_terminal_summary output, as it painted it


class PluginsPayload(TypedDict):
    dists: list[str]  # "<name> <version>" of each loaded entry-point plugin


class CollectErrorPayload(TypedDict):
    path: str
    longrepr: str


class CollectSkipPayload(TypedDict):
    path: str


class LfRecollectedPayload(TypedDict):
    path: str  # collector the previous lastfailed recorded as failed
    ids: list[str]  # nodeids it yielded now (report.result)


class NodeInputPayload(TypedDict):
    workerinput: dict[str, object]  # _wire_safe'd, arbitrary map


class JunitCasePayload(TypedDict):
    nodeid: str
    cases: list[str]  # serialized <testcase> elements of one test attempt


class JunitSuitePayload(TypedDict):
    name: str  # junit_suite_name
    timestamp: str  # session start, local ISO 8601 (pytest's format)
    hostname: str
    properties: list[str]  # serialized record_testsuite_property <property>s
    extra: list[str]  # never-finalized <testcase>s (collection/internal errors)


EventKind = Literal[
    "report",
    "collect_error",
    "collect_skip",
    "lf_recollected",
    "doctor_fixtures",
    "fixture_times",
    "scope_costs",
    "fixture_leaks",
    "terminal_summary",
    "plugins",
    "warnings",
    "collection_done",
    "lazy_ready",
    "file_collected",
    "item_start_id",
    "item_done_id",
    "stopped_ids",
    "node_input",
    "item_start",
    "item_done",
    "stopped",
    "session_exit",
    "interrupted",
    "done",
    "junit_case",
    "junit_suite",
]


# ---- Command payloads + envelopes (orchestrator -> worker) -----------------


class RunArgsPayload(TypedDict):
    args: list[str]


class RunItemsPayload(TypedDict):
    indices: list[int]


class RunFilesPayload(TypedDict):
    paths: list[str]


class RunIdsPayload(TypedDict):
    ids: list[str]


class NodeDownPayload(TypedDict):
    workerinput: dict[str, object]
    error: str


# Full inbound envelopes, for discriminated-union narrowing on `kind`.
class CmdRunTests(TypedDict):
    kind: Literal["run_tests"]
    payload: RunArgsPayload


class CmdRunItemsSession(TypedDict):
    kind: Literal["run_items_session"]
    payload: RunArgsPayload


class CmdRunLazySession(TypedDict):
    kind: Literal["run_lazy_session"]
    payload: RunArgsPayload


class CmdRunItems(TypedDict):
    kind: Literal["run_items"]
    payload: RunItemsPayload


class CmdRunFiles(TypedDict):
    kind: Literal["run_files"]
    payload: RunFilesPayload


class CmdRunIds(TypedDict):
    kind: Literal["run_ids"]
    payload: RunIdsPayload


class CmdNodeDown(TypedDict):
    kind: Literal["node_down"]
    payload: NodeDownPayload


# Unit commands carry only `kind` (Rust serializes the unit variant with no
# `payload` field).
class CmdNoMoreItems(TypedDict):
    kind: Literal["no_more_items"]


class CmdStopRun(TypedDict):
    kind: Literal["stop_run"]


class CmdEndSession(TypedDict):
    kind: Literal["end_session"]


class CmdShutdown(TypedDict):
    kind: Literal["shutdown"]


Command = (
    CmdRunTests
    | CmdRunItemsSession
    | CmdRunLazySession
    | CmdRunItems
    | CmdRunFiles
    | CmdRunIds
    | CmdNodeDown
    | CmdNoMoreItems
    | CmdStopRun
    | CmdEndSession
    | CmdShutdown
)

CommandKind = Literal[
    "run_tests",
    "run_items_session",
    "run_lazy_session",
    "run_items",
    "run_files",
    "run_ids",
    "node_down",
    "no_more_items",
    "stop_run",
    "end_session",
    "shutdown",
]
