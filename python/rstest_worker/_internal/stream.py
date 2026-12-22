"""Translate pytest report hooks into wire events, and emulate the xdist
master-side node hooks each pool worker must play for itself."""

from __future__ import annotations

import hashlib
import inspect
import io
import logging
import os
import sys
import time
from pathlib import Path
from typing import TYPE_CHECKING, Any

import pytest
from _pytest.terminal import _folded_skips

from rstest_worker._internal import inputs
from rstest_worker._internal.leakcheck import XLEAK_HELP, LeakTracker, _fixture_key
from rstest_worker._internal.marks import closest_marker
from rstest_worker._internal.plugincompat import (
    _adopt_pytestrail_run,
    _is_dist_internal,
    _neutralize_rerunfailures,
    _patch_pytest_benchmark,
    _random_order_seed,
    _randomly_workerinput_seed,
    _seed_pytest_mypy,
    _seed_pytest_retry,
    _warn_pytest_pins,
    forward_terminal_summaries,
)
from rstest_worker._internal.subtests import failed_subtests, is_subtest_report
from rstest_worker._internal.wire import _wire_safe
from rstest_worker._internal.xdistnode import (
    _call_node_impl,
    _XdistGatewayShim,
    _XdistNodeShim,
)

if TYPE_CHECKING:
    from rstest_worker._internal import messages as m
    from rstest_worker._internal.netguard import NetGuard

log = logging.getLogger("rstest.worker")

# Identity fixtures StreamPlugin defines that pytest-xdist also defines; ours
# must win the override chain (see pytest_sessionstart_identity_fixtures).
_IDENTITY_FIXTURES = ("worker_id", "testrun_uid")

# Sentinel for "no value fingerprinted yet" in the scope-promotion tracker.
_UNSET = object()

# Fixture scopes whose setup is costed per scope node (`scope_costs`). The
# session's nodeid is "" (a rootdir package's too), so its cost is what each
# worker pays once.
_COSTED_SCOPES = ("session", "package", "module", "class")

# Scope-promotion fingerprinting only accepts immutable builtin values:
# exact scalar types, and tuples/frozensets of them. Anything else (a fresh
# `[]`, a mock, a DataFrame, a lazy QuerySet, a user object) can't be proven
# safe to share by looking at it, and calling its repr runs user code.
_FP_SCALARS = frozenset({str, bytes, int, float, bool, complex, type(None)})
# Total items walked per value (cost cap).
_FP_MAX_ITEMS = 10_000


def _fp_encode(value: Any, budget: list[int]) -> str | None:
    t = type(value)
    if t in _FP_SCALARS:
        # Type-tagged so 1, 1.0 and True stay distinct; builtin reprs are
        # deterministic and run no user code.
        return f"{t.__name__}:{value!r}"
    if t is tuple or t is frozenset:
        budget[0] -= len(value)
        if budget[0] < 0:
            return None
        parts = []
        for item in value:
            enc = _fp_encode(item, budget)
            if enc is None:
                return None
            parts.append(enc)
        if t is frozenset:
            parts.sort()  # iteration order is not part of the value
        return f"{t.__name__}({','.join(parts)})"
    return None


def _fixture_fingerprint(value: Any) -> str | None:
    """A stable-across-calls fingerprint of a fixture's produced value, for
    the scope-promotion advisor, or None when the value can't be proven safe
    to share. Only immutable builtin values qualify (see ``_FP_SCALARS``);
    everything else, and ``None`` itself, returns None. ``None`` is excluded
    because side-effect-only fixtures (reset a global, truncate tables)
    return it every call. None is conservative: the fixture is then never
    flagged constant."""
    if value is None:
        return None
    try:
        enc = _fp_encode(value, [_FP_MAX_ITEMS])
    except (RecursionError, ValueError):
        # ValueError: int repr past sys.get_int_max_str_digits() (3.11+).
        return None
    if enc is None:
        return None
    return hashlib.blake2b(enc.encode("utf-8", "surrogatepass"), digest_size=16).hexdigest()


def _promotable_setup(fixturedef: Any, request: Any, finalizers_before: int | None) -> bool:
    """Whether this successful function-scoped setup could run once per
    session instead: no per-test teardown and no narrower-scoped inputs."""
    # cached_result is (value, cache_key, exc_info). A failed or skipped
    # setup stores (None, key, exc_info): no real value to judge.
    cached = getattr(fixturedef, "cached_result", None)
    if cached is None or cached[2] is not None:
        return False
    func = getattr(fixturedef, "func", None)
    if _is_param_arg(fixturedef):
        return False
    # Per-test teardown (yield, or request.addfinalizer) does work a constant
    # value can't vouch for. pytest queues both on fixturedef._finalizers
    # during setup; fall back to the yield check if that's unavailable.
    if inspect.isgeneratorfunction(func) or inspect.isasyncgenfunction(func):
        return False
    finalizers = getattr(fixturedef, "_finalizers", None)
    if (
        finalizers_before is not None
        and finalizers is not None
        and len(finalizers) != finalizers_before
    ):
        return False
    # Promoting to session scope requires session-scoped inputs; anything
    # narrower (monkeypatch, tmp_path, a per-test DB) would raise
    # ScopeMismatch, and its per-test effects are the point.
    active = getattr(request, "_fixture_defs", None)
    for name in getattr(fixturedef, "argnames", ()):
        if name == "request":
            continue
        dep = active.get(name) if isinstance(active, dict) else None
        if dep is None or dep.scope != "session":
            return False
    return True


def _is_param_arg(fixturedef: Any) -> bool:
    """`@pytest.mark.parametrize` args are served by a synthetic
    function-scoped fixturedef: not a fixture anyone wrote."""
    func = getattr(fixturedef, "func", None)
    return getattr(func, "__name__", "") == "get_direct_param_fixture_func"


def _declared_fixtures(item: Any) -> list[str]:
    """The fixtures `item` requests (its closure, autouse included), as
    `baseid::argname`: the definition that wins the override chain, plus each
    overridden one it reaches by requesting its own name (`def db(db)`), so
    an overridden autouse fixture still counts the tests it serves. A
    fixture fetched with `request.getfixturevalue` is not listed, nor are
    parametrize args."""
    info = getattr(item, "_fixtureinfo", None)
    if info is None:
        return []
    out = []
    for name in info.names_closure:
        defs = info.name2fixturedefs.get(name)
        if not defs or name == "request" or _is_param_arg(defs[-1]):
            continue
        i = len(defs) - 1
        out.append(_fixture_key(defs[i])[0])
        while i > 0 and name in defs[i].argnames:
            i -= 1
            out.append(_fixture_key(defs[i])[0])
    return out


def _spy_dynamic_fetches(request: Any, frame: list[bool]) -> bool:
    """Shadow ``request.getfixturevalue`` so a fixture body fetching a
    narrower-scoped fixture taints ``frame``. The nested-setup check in
    ``pytest_fixture_setup`` misses a fetch pytest serves from its cache (the
    test already requested ``tmp_path``), since no setup hook fires. Returns
    whether the spy was installed (undo with ``del request.getfixturevalue``)."""
    orig = getattr(request, "getfixturevalue", None)
    if not callable(orig):
        return False

    def getfixturevalue(argname: str) -> Any:
        value = orig(argname)
        if argname != "request":
            active = getattr(request, "_fixture_defs", None)
            dep = active.get(argname) if isinstance(active, dict) else None
            if dep is None or dep.scope != "session":
                frame[0] = True
        return value

    try:
        request.getfixturevalue = getfixturevalue
    except AttributeError:
        return False
    return True


class Timeout(BaseException):
    """Raised in the test's own thread when `--timeout` / `@pytest.mark.timeout`
    fires, so pytest reports it as a failure whose traceback points at the line
    the test was stuck on.

    Derives from `BaseException`, not `Exception`, so a test's own broad
    `except Exception` (common in retry loops) can't swallow the deadline —
    matching pytest-timeout, whose `pytest.fail` raises a `BaseException`.
    pytest's call-phase protocol still reports it as a failure with traceback."""


def _cpu_now() -> float:
    """CPU seconds used so far by this process AND its reaped children.

    `time.process_time()` alone misses work a test hands to a subprocess (a
    CLI under test, a compiler), which the doctor would then call "waiting".
    `os.times()` children counters cover every child the test waited for
    (`subprocess.run`, `check_output`); they stay 0 on Windows, which reads
    its job object instead (running children count there too).
    """
    if sys.platform == "win32":
        from rstest_worker._internal.wincpu import job_cpu_seconds

        cpu = job_cpu_seconds()
        if cpu is not None:
            return cpu
    import time

    t = os.times()
    return time.process_time() + t.children_user + t.children_system


def _parse_timeout(raw: str | float | None) -> float | None:
    """Positive float seconds, or None (disabled / unparseable / non-positive)."""
    if raw is None:
        return None
    try:
        v = float(raw)
    except (TypeError, ValueError):
        return None
    return v if v > 0 else None


def _crashline(report: Any) -> str:
    """pytest's `--tb=line` line for a failure (TerminalReporter._getcrashline):
    `/abs/path.py:LINE: message`."""
    try:
        return str(report.longrepr.reprcrash)
    except AttributeError:
        try:
            return str(report.longrepr)[:50]
        except AttributeError:
            return ""


def cause_of(excinfo: Any, rootpath: Any) -> m.CauseInfo | None:
    """What a failure raised and where, for grouping failures by cause: the
    exception type, the first line of its message, and the deepest traceback
    frame inside the rootdir and outside site-packages (`path:line`, 1-based,
    rootdir-relative). A ConnectionRefusedError raised in socket.py is thus
    attributed to the project's own db.py line that made the call. Read from
    the exception itself, so it doesn't depend on --tb. Best-effort: None on
    any surprise."""
    try:
        from pathlib import Path

        root = Path(rootpath).resolve()
        at = None
        for entry in reversed(excinfo.traceback):
            try:
                path = Path(entry.path)
                # Generated code (`<string>` from dataclasses, attrs) has no
                # file: resolved against the cwd it would pass as the rootdir's.
                if not path.is_file():
                    continue
                rel = path.resolve().relative_to(root)
            except (TypeError, ValueError, OSError):
                continue
            if "site-packages" in rel.parts:
                continue
            at = f"{rel.as_posix()}:{entry.lineno + 1}"
            break
        message = str(excinfo.value).strip().split("\n", 1)[0]
        return {"exc": excinfo.typename, "message": message[:300], "at": at}
    except Exception:
        return None


def longrepr_text(report: Any, tbstyle: str = "auto") -> str | None:
    """A report's failure text exactly as pytest's terminal prints it.

    `report.longreprtext` strips the text on both ends, which drops the first
    source line's indentation (`    def test_x():`); only trailing whitespace
    and leading blank lines go here. Under `--tb=line` a call-phase failure
    gets pytest's `path:line: message` crash line appended as its last line
    (pytest prints it after the failure's captured output; the orchestrator
    splits it off again)."""
    if not report.longrepr:
        return None
    toterminal = getattr(report, "toterminal", None)
    if toterminal is None:  # not a pytest BaseReport: its own text, as-is
        raw = getattr(report, "longreprtext", "") or ""
    else:
        from _pytest._io import TerminalWriter

        buf = io.StringIO()
        tw = TerminalWriter(buf)
        tw.hasmarkup = False
        toterminal(tw)
        raw = buf.getvalue()
    lines = raw.rstrip().split("\n")
    while lines and not lines[0].strip():
        lines.pop(0)
    text = "\n".join(lines)
    if tbstyle == "line" and report.when == "call" and report.failed:
        crash = _crashline(report).strip()
        if crash:
            text = f"{text}\n{crash}" if text else crash
    return text or None


class _PerTestHooks:
    """`StreamPlugin`'s per-test wrappers, a plugin of their own so a session
    that uses none of their features can drop them: each registered per-test
    hook costs every test a call. Needed for the network guard, the input
    tracker, doctor / live-stream CPU times and `--timeout` / the `timeout`
    marker; dropped after a full collection that has none of them."""

    def __init__(self, stream: StreamPlugin) -> None:
        self._stream = stream

    def pytest_collection_finish(self, session):
        stream = self._stream
        if stream._prune_per_test and not stream._per_test_needed(session):
            session.config.pluginmanager.unregister(self)

    @pytest.hookimpl(wrapper=True)
    def pytest_runtest_protocol(self, item, nextitem):
        return (yield from self._stream._runtest_protocol(item))

    @pytest.hookimpl(wrapper=True)
    def pytest_runtest_call(self, item):
        # A process spawned in the call phase is this test's alone (see
        # inputs.InputTracker).
        tracker = inputs.TRACKER
        if tracker is not None:
            tracker.in_call = True
        try:
            return (yield from self._stream._call_phase(item))
        finally:
            if tracker is not None:
                tracker.in_call = False

    def pytest_runtest_logstart(self, nodeid, location):
        stream = self._stream
        stream._wide_setup = 0.0
        # Doctor CPU for the setup / teardown phases: a phase's CPU is the delta
        # since the previous mark (this one, then after each sent report), so
        # fixture work is counted as computing, not waiting.
        if stream._measure_cpu:
            stream._cpu_mark = _cpu_now()


class StreamPlugin:
    """Translate pytest report hooks into wire events."""

    def __init__(self, conn: Any) -> None:
        self._conn = conn
        self._doctor = os.environ.get("RSTEST_DOCTOR") == "1"
        # Per-test timeout (--timeout): interrupt the call phase in-process at
        # the deadline. @pytest.mark.timeout(N) overrides per test.
        self._timeout = _parse_timeout(os.environ.get("RSTEST_TIMEOUT"))
        # Resource-leak check (--doctor or --fail-on-leak): a LeakTracker plugin
        # charges each test with the threads/fds it created and didn't release;
        # the counts ride the teardown report.
        self._leakcheck = os.environ.get("RSTEST_LEAKCHECK") == "1"
        self._leaks = LeakTracker() if self._leakcheck else None
        # Outbound-network recorder (--doctor): installed at configure time.
        self._net: NetGuard | None = None
        # A live JSON consumer (--output json / --stream-json) is attached, so
        # ship captured stdout/stderr/log sections on every report, not only
        # failures (editors show per-passing-test output).
        self._stream_output = os.environ.get("RSTEST_STREAM_OUTPUT") == "1"
        # Measure call-phase CPU (process_time) when doctor asks OR a live JSON
        # consumer is attached — the latter lets editors flag wait-bound tests
        # (wall ≫ cpu) inline without a separate --doctor run. Kept off by
        # default so plain --report-json stays byte-comparable to the pytest
        # baseline (`rstest try`), whose recorder emits no cpu.
        self._measure_cpu = self._doctor or self._stream_output
        self._per_test = _PerTestHooks(self)
        self._cpu: dict[str, float] = {}  # nodeid -> call-phase CPU delta (self + children)
        # Setup/teardown CPU: _cpu_now() at the last phase boundary (None until
        # the first test starts, or when CPU is not measured).
        self._cpu_mark: float | None = None
        # (baseid::argname, scope) -> [count, secs, all_constant, first_fingerprint].
        # all_constant/first_fingerprint track the scope-promotion advisor:
        # only function-scoped fixtures whose value fingerprints identically on
        # every call stay `all_constant`.
        self._fixtures: dict[tuple[str, str], list[Any]] = {}
        # Always on: module/class nodeid -> argname -> [setups, secs] of its
        # module- and class-scoped fixtures. The orchestrator keeps the tests
        # of a costly scope on one worker (fixture-cost-aware dispatch).
        self._scope_costs: dict[str, dict[str, list[Any]]] = {}
        # Always on: (baseid::argname, scope) -> [setups, setup secs, teardown
        # secs], sent at session finish for the run history (fixture_times).
        self._fixture_times: dict[tuple[str, str], list[Any]] = {}
        # id(fixturedef) -> perf_counter at the start of its teardown.
        self._teardown_started: dict[int, float] = {}
        # nodeid -> its declared fixtures (baseid::argname), for its setup report.
        self._uses: dict[str, list[str]] = {}
        # Seconds the doctor's own bookkeeping took inside fixture setup hooks
        # (fingerprinting the value, mostly), kept out of fixture_times.
        self._overhead = 0.0
        # Seconds of those setups since the current item's logstart, shipped
        # on its setup report so the orchestrator learns the test's own
        # (function fixture) setup apart from the wide fixtures it set up first.
        self._wide_setup = 0.0
        # Wide setups in progress: one fetched from another's body (a dynamic
        # request.getfixturevalue) is already inside the outer one's time.
        self._wide_depth = 0
        # Doctor: one frame per fixture setup in progress, innermost last. A
        # frame is [tainted]; a narrower-than-session setup starting inside it
        # (request.getfixturevalue in the body) taints every enclosing frame.
        self._setup_stack: list[list[bool]] = []
        # (when, category, message, filename, lineno, location, text) -> count;
        # aggregated because big suites emit thousands of duplicate warnings.
        self._warnings: dict[tuple[Any, ...], int] = {}
        # xdist master-side hook emulation (pytest_configure_node etc.):
        # the shim node standing in for xdist's WorkerController.
        self._xdist_node: Any = None
        self._node_configured: set[int] = set()  # plugin ids already given configure_node
        self._config: Any = None  # set at pytest_configure
        self._deselected = 0  # items pytest deselected (-k/-m, hooks)
        self._collect_skips = 0  # skipped collectors seen (lazy: conftest skips)
        self._lastfailed: dict[str, bool] | None = None  # cache as of session start

    # Native worker-identity fixtures. pytest-xdist ships `worker_id` /
    # `testrun_uid` fixtures; a suite migrating off xdist that removes it from
    # its config would otherwise lose them (fixture-not-found) even though
    # rstest still populates `workerinput`. We provide them ourselves, with
    # semantics byte-identical to xdist's, so `def test(worker_id)` resolves
    # with or without pytest-xdist installed. When xdist IS installed it also
    # defines these. In a real pool (>= 2 workers) both definitions return the
    # same values, but xdist's report a worker identity whenever `workerinput`
    # exists, which is wrong for the `--reruns` one-worker pool. So ours are
    # moved to the end of the override chain (see
    # `pytest_sessionstart_identity_fixtures`) and win over xdist's.
    @staticmethod
    def _pool_workerinput(config):
        """`config.workerinput` when this worker is one of >= 2 in a pool, else
        None. `--reruns` below `-n 2` runs a one-worker pool that still builds
        workerinput; it is single-worker mode all the same, so the identity
        fixtures must not report a worker identity for it."""
        workerinput = getattr(config, "workerinput", None)
        if workerinput is None or workerinput.get("workercount", 2) < 2:
            return None
        return workerinput

    @pytest.fixture(scope="session")
    def worker_id(self, request):
        """The worker this test runs on: `gw0`, `gw1`, ...; `"master"` below
        `-n 2` (single-worker mode, no worker identity)."""
        workerinput = self._pool_workerinput(request.config)
        if workerinput is not None:
            return workerinput["workerid"]
        return "master"

    @pytest.fixture(scope="session")
    def testrun_uid(self, request):
        """A uid shared by every worker in one run (xdist's `testrun_uid`
        contract). Below `-n 2` there is no run-level uid, so a fresh one is
        generated per session, matching xdist's standalone behavior."""
        workerinput = self._pool_workerinput(request.config)
        if workerinput is not None:
            return workerinput["testrun_uid"]
        import uuid

        return uuid.uuid4().hex

    @pytest.hookimpl(specname="pytest_sessionstart", trylast=True)
    def pytest_sessionstart_identity_fixtures(self, session):
        """Make our `worker_id` / `testrun_uid` win over pytest-xdist's.

        Both are global plugin fixtures, so the last one registered wins, and
        rstest's plugin is registered (via `pytest.main(plugins=...)`) before
        setuptools plugins such as xdist. trylast: the FixtureManager is built
        by pytest's own sessionstart, which must run first. pytest files plugin
        fixtures under the node they belong to, newest first, and the newest
        wins; moving ours to the front of their node's list makes them the
        newest there, while a conftest or test module override (filed under a
        deeper node) still wins over ours, as before."""
        fm = getattr(session, "_fixturemanager", None)
        if fm is None:
            return
        for name in _IDENTITY_FIXTURES:
            for defs in fm._arg2node2fixturedefs.get(name, {}).values():
                ours = [fd for fd in defs if getattr(fd.func, "__self__", None) is self]
                for fd in ours:
                    defs.remove(fd)
                defs[:0] = ours

    @pytest.hookimpl(wrapper=True)
    def pytest_cmdline_main(self, config):
        # A wrapper, so this runs before every other impl, tryfirst ones
        # included (pytest-xdist's is tryfirst).
        #
        # Unregister pytest-rerunfailures BEFORE pytest_configure: under the pool
        # its configure KeyErrors on the never-stashed sock_port, and configure
        # is call_historic (impl list snapshotted, too late to unregister).
        # cmdline_main is the one clean window; rstest owns reruns natively.
        if os.environ.get("RSTEST_WORKER_ID") is not None:
            _neutralize_rerunfailures(config)
        # Switch off xdist's distribution before xdist's own cmdline_main sees
        # it: with `addopts = -n 4` that impl raises "--pdb is incompatible with
        # distributing tests" before pytest_configure's _neutralize_xdist runs.
        # rstest owns parallelism in every session it starts.
        self._disable_xdist_distribution(config)
        return (yield)

    @staticmethod
    def _disable_xdist_distribution(config):
        opt = getattr(config, "option", None)
        if opt is None:
            return
        if hasattr(opt, "numprocesses"):
            opt.numprocesses = 0
        if hasattr(opt, "distload"):
            opt.distload = False
        if hasattr(opt, "dist"):
            opt.dist = "no"
        # `--looponfail` from ini `addopts` (rstest refuses it on its own
        # command line): xdist's cmdline_main would take the session over and
        # loop forever.
        if getattr(opt, "looponfail", False):
            opt.looponfail = False

    @pytest.hookimpl(wrapper=True)
    def pytest_load_initial_conftests(self, early_config, parser, args):
        # pytest-cov builds its plugin here, before workerinput exists, so every
        # pool worker first starts a throwaway Central controller that erases the
        # shared plain `.coverage`. N workers deleting one file at once is benign
        # on POSIX but races on Windows (a delete-pending file raises WinError 5
        # and the worker dies at collection). Only gw0 clears the stale file;
        # the rest start as if --cov-append. Workers only write suffixed files,
        # so gw0's erase never touches this run's data.
        ns = early_config.known_args_namespace
        worker_id = os.environ.get("RSTEST_WORKER_ID")
        skip_erase = (
            worker_id not in (None, "gw0")
            and getattr(ns, "cov_source", None)
            and getattr(ns, "cov_append", None) is False
        )
        if skip_erase:
            ns.cov_append = True
        try:
            return (yield)
        finally:
            if skip_erase:
                ns.cov_append = False

    @pytest.hookimpl(tryfirst=True)
    def pytest_configure(self, config):
        self._config = config
        self._neutralize_xdist(config)
        self._register_markers(config)
        _warn_pytest_pins(config)
        if os.environ.get("RSTEST_DEAD_MASTER_SCAN"):
            from rstest_worker._internal.deadmaster import warn_dead_master

            warn_dead_master(config)
        # junit (xml.etree) and netguard (socket, ipaddress) cost ~6ms to
        # import; load them only when the orchestrator turned them on.
        if os.environ.get("RSTEST_JUNITXML"):
            from rstest_worker._internal import junit

            junit.maybe_register(config, self._conn)
        if os.environ.get("RSTEST_REPLAY_SPOOL"):
            from rstest_worker._internal import reportreplay

            reportreplay.maybe_register(config)
        if os.environ.get("RSTEST_NETWORK") == "record":
            from rstest_worker._internal.netguard import NetGuard

            self._net = NetGuard.from_env()
            if self._net is not None:
                self._net.install()
        if self._leaks is not None and not config.pluginmanager.is_registered(self._leaks):
            config.pluginmanager.register(self._leaks, "rstest-leakcheck")
        if not config.pluginmanager.is_registered(self._per_test):
            config.pluginmanager.register(self._per_test, "rstest-per-test")
        worker_id = os.environ.get("RSTEST_WORKER_ID")
        if worker_id is None:
            return  # standalone run: nothing pool-specific to set up
        # Belt-and-suspenders: rerunfailures is normally neutralized earlier in
        # pytest_cmdline_main (it must be gone before configure, which snapshots
        # the impl list). This only catches a plugin registered after cmdline_main.
        _neutralize_rerunfailures(config)
        self._build_workerinput(config, worker_id)
        if os.environ.get("RSTEST_CONTROLLER_INPUT"):
            from rstest_worker._internal import reportreplay

            reportreplay.load_controller_input(config, worker_id)
            _adopt_pytestrail_run(config)
        # workerinput now exists; seed pytest-retry's server_port before its own
        # (non-tryfirst) pytest_configure reads it and KeyErrors.
        _seed_pytest_retry(config)
        # Same dead-master-path: pytest-mypy's worker branch reads
        # workerinput["mypy_config_stash_serialized"]. This tryfirst configure
        # runs before the plugin's own, so the key is present when it reads it.
        _seed_pytest_mypy(config)
        # Runs before pytest-benchmark's trylast configure builds its session.
        _patch_pytest_benchmark(config)
        self._set_basetemp(config, worker_id)
        if os.environ.get("RSTEST_SHARED_FIXTURES"):
            from rstest_worker._internal.shared import SharedFixtures

            shared = SharedFixtures.from_env(worker_id)
            if shared is not None:
                config.pluginmanager.register(shared, "rstest-shared-fixtures")
        self._init_xdist_node(config, worker_id)

    @staticmethod
    def _neutralize_xdist(config):
        # Neutralize pytest-xdist if ini/addopts pulls it in: its options must
        # PARSE but not engage (rstest owns parallelism). dist="no" keeps xdist
        # inert; numprocesses stays set so plugins that gate parallel-master
        # setup on it (pytest-retry) self-provision instead of KeyErroring.
        opt = config.option
        if hasattr(opt, "dist"):
            opt.dist = "no"
        if hasattr(opt, "numprocesses"):
            wc = os.environ.get("RSTEST_WORKER_COUNT")
            opt.numprocesses = int(wc) if (wc and os.environ.get("RSTEST_WORKER_ID")) else None

    @staticmethod
    def _register_markers(config):
        config.addinivalue_line(
            "markers",
            "serial: rstest - run exclusively on one worker, after all "
            "parallel workers have finished (for tests unsafe to parallelize)",
        )
        config.addinivalue_line(
            "markers",
            "flaky(reruns=N): rstest - rerun this test up to N times on "
            "failure (per-test override of --reruns)",
        )
        config.addinivalue_line(
            "markers",
            "xdist_group(name): tests in the same group run on the same "
            "worker under --dist loadgroup (xdist-compatible)",
        )
        config.addinivalue_line(
            "markers",
            "timeout(seconds): rstest - fail this test if its call phase runs "
            "longer than N seconds (per-test override of --timeout)",
        )
        config.addinivalue_line("markers", XLEAK_HELP)

    @staticmethod
    def _build_workerinput(config, worker_id):
        # When part of a pool, announce ourselves the way an xdist worker
        # would: plugins key per-worker resources on `config.workerinput`
        # (pytest-django suffixes test DB names with workerid, others detect
        # "am I running in parallel?"). Research track 2: 5 of the top 50
        # plugins sniff this attribute.
        import socket

        # The most-grepped xdist env vars: plugins (and conftests we
        # cannot edit) read these directly. Assigned, not setdefault: a value
        # inherited from the caller's environment would give every worker the
        # same id and collide on per-worker resources.
        os.environ["PYTEST_XDIST_WORKER"] = worker_id
        os.environ["PYTEST_XDIST_WORKER_COUNT"] = os.environ.get("RSTEST_WORKER_COUNT", "1")
        run_uid = os.environ.get("RSTEST_RUN_UID", "")
        os.environ["PYTEST_XDIST_TESTRUNUID"] = run_uid
        config.workerinput = {
            "workerid": worker_id,
            "workercount": int(os.environ.get("RSTEST_WORKER_COUNT", "1")),
            # One uid per run, shared by every worker (xdist's
            # testrun_uid contract); the orchestrator provides it. xdist's own
            # worker and `testrun_uid` fixture read the `testrunuid` key;
            # `testrun_uid` is kept for anything already reading that spelling.
            "testrunuid": run_uid,
            "testrun_uid": run_uid,
            # pytest-randomly's master broadcasts one resolved seed; absent,
            # the plugin KeyErrors at -n >= 2. rstest has no master, so we
            # broadcast an explicit --randomly-seed, else derive one run-level
            # seed from the shared uid (all workers agree).
            "randomly_seed": _randomly_workerinput_seed(config, run_uid),
            # pytest-random-order reads this key unconditionally when workerinput
            # exists (even with reordering off, its default); absent, it KeyErrors
            # at collection. Shared value so all workers agree (full-collect hash).
            "random_order_seed": _random_order_seed(config, run_uid),
            "mainargv": sys.argv,
            # pytest-cov's worker mode expects these from the xdist master.
            # Workers are collocated (same host/cwd), so they write suffixed
            # .coverage.* files and the ORCHESTRATOR combines after the run.
            "cov_master_host": socket.gethostname(),
            "cov_master_topdir": os.getcwd(),
            "cov_master_rsync_roots": [],
        }
        # xdist workers expose this channel dict; pytest-cov and others write
        # into it. Nothing reads it here - provided so plugin paths don't crash.
        config.workeroutput = {}

    @staticmethod
    def _set_basetemp(config, worker_id):
        # Disjoint per-worker tmp roots (xdist popen-gwN pattern). A user
        # --basetemp is the shared parent, as under xdist (<basetemp>/gwN):
        # pytest rm_rf's its basetemp at startup, so a shared one would let
        # each worker delete its siblings' live tmp_path dirs.
        basetemp = config.option.basetemp or os.environ.get("RSTEST_BASETEMP")
        if basetemp:
            from pathlib import Path

            # pytest mkdirs option.basetemp with parents=False, so the
            # shared parent must already exist.
            os.makedirs(basetemp, exist_ok=True)
            config.option.basetemp = Path(basetemp) / worker_id

    def _init_xdist_node(self, config, worker_id):
        # xdist MASTER-side hook emulation: real xdist calls
        # pytest_configure_node(node) before each worker, filling
        # node.workerinput. rstest has no master, so each worker plays its own.
        self._xdist_node = _XdistNodeShim(config, worker_id)
        for plugin in config.pluginmanager.get_plugins():
            self._call_configure_node(plugin, lenient=True)

    def _call_configure_node(self, plugin, lenient=False):
        """Direct-call a plugin's pytest_configure_node against our shim.

        Direct (not via config.hook) so it lands in the registration window:
        sqlalchemy reads workerinput["follower_ident"] on the line after it
        registers XDistHooks, which only a synchronous call reaches.

        pytest-retry instead stashes a ReportServer port AFTER registering, so
        its configure_node KeyErrors if called then; `lenient` swallows that and
        leaves it unmarked for the sessionstart sweep to retry once populated.

        A registration-time call may also run before the plugin resolved its own
        options: pytest-randomly registers XdistHooks first and resolves
        --randomly-seed after, so its hook copies the unresolved "default" over
        the seed rstest broadcast, and the plugin then reads that string back as
        its seed. So a lenient call may ADD workerinput keys but not overwrite
        one already set; a clobbered key is restored and the hook is retried at
        sessionstart, when (as under a real xdist master) configure is done.
        """
        if self._xdist_node is None or _is_dist_internal(plugin):
            return
        if os.environ.get("RSTEST_CONTROLLER_INPUT"):
            from rstest_worker._internal.reportreplay import controller_owns

            if controller_owns(plugin):
                return
        impl = getattr(plugin, "pytest_configure_node", None)
        if impl is None or id(plugin) in self._node_configured:
            return
        workerinput = getattr(self._xdist_node, "workerinput", None)
        if not (lenient and isinstance(workerinput, dict)):
            workerinput = None
        before = dict(workerinput) if workerinput is not None else None
        try:
            impl(self._xdist_node)
        except Exception:
            if lenient:
                return  # state not ready yet; retried strictly at sessionstart
            raise
        if workerinput is not None and before is not None:
            clobbered = [k for k, v in before.items() if workerinput.get(k, v) is not v]
            if clobbered:
                workerinput.update({k: before[k] for k in clobbered})
                return  # retried strictly at sessionstart
        self._node_configured.add(id(plugin))

    def _sweep_configure_node(self):
        """Strict retry of any configure_node hooks the registration-time
        (lenient) calls left unconfigured; by now every plugin's own
        pytest_configure has run, so the state they read is populated."""
        if self._xdist_node is None:
            return
        for plugin in self._xdist_node.config.pluginmanager.get_plugins():
            self._call_configure_node(plugin)

    def pytest_plugin_registered(self, plugin, manager):
        # Late registrations (the sqlalchemy mid-configure pattern). Lenient:
        # a hook that reads not-yet-set state (pytest-retry) is retried later.
        self._call_configure_node(plugin, lenient=True)

    def run_foreign_node_down(self, config, payload):
        """pytest_testnodedown for a CRASHED sibling: shim built from the
        dead worker's workerinput snapshot, not ours."""
        winput = payload.get("workerinput") or {}
        shim = _XdistNodeShim.__new__(_XdistNodeShim)
        shim.config = config
        shim.workerinput = winput
        shim.gateway = _XdistGatewayShim(winput.get("workerid", "gw?"))
        for plugin in config.pluginmanager.get_plugins():
            if _is_dist_internal(plugin):
                continue
            impl = getattr(plugin, "pytest_testnodedown", None)
            if impl is not None:
                # Cleanup for a dead sibling must never poison THIS worker's
                # session, so a misbehaving plugin hook is swallowed here — but
                # logged (exc_info) so a real bug leaves a trace instead of
                # vanishing silently.
                try:
                    _call_node_impl(impl, shim, error=payload.get("error"))
                except Exception:
                    log.warning(
                        "dead-sibling pytest_testnodedown hook failed for %r",
                        getattr(plugin, "__class__", type(plugin)).__name__,
                        exc_info=True,
                    )

    def _call_node_hooks(self, config, name, **kwargs):
        if self._xdist_node is None:
            return
        for plugin in config.pluginmanager.get_plugins():
            if _is_dist_internal(plugin):
                continue
            impl = getattr(plugin, name, None)
            if impl is not None:
                # Loud: this is THIS worker's own local node hook, so a genuine
                # bug should fail the session, not vanish (unlike the DEAD
                # sibling's hook that run_foreign_node_down swallows).
                _call_node_impl(impl, self._xdist_node, **kwargs)

    def pytest_sessionstart(self, session):
        # Retry any configure_node hooks deferred during configure (state they
        # read, e.g. pytest-retry's stashed server_port, is now populated).
        self._sweep_configure_node()
        self._call_node_hooks(session.config, "pytest_testnodeready")
        if self._xdist_node is not None:
            # Snapshot for crash cleanup: if this process dies, the
            # orchestrator hands the dict to a surviving worker so
            # pytest_testnodedown still fires with OUR idents.
            self._conn.send(
                "node_input",
                {"workerinput": _wire_safe(self._xdist_node.workerinput)},
            )
        # Workers must not write shared last-failed/nodeids caches: each knows
        # only ITS failures and the last writer would win. The orchestrator
        # writes merged truth. (sessionstart, not configure: cache exists by now.)
        config = session.config
        if os.environ.get("RSTEST_WORKER_ID") is not None and getattr(config, "cache", None):
            real_set = config.cache.set

            def guarded_set(key, value, _real=real_set):
                if key in ("cache/lastfailed", "cache/nodeids", "cache/stepwise"):
                    return None
                return _real(key, value)

            config.cache.set = guarded_set

    def _effective_timeout(self, item) -> float | None:
        """`@pytest.mark.timeout(N)` wins over the global `--timeout`. Accepts
        the positional `timeout(N)` and keyword `timeout(timeout=N)` forms
        (pytest-timeout-compatible)."""
        marker = closest_marker(item, "timeout")
        if marker is not None:
            if marker.args:
                return _parse_timeout(marker.args[0])
            kwargs = getattr(marker, "kwargs", {})
            if "timeout" in kwargs:
                return _parse_timeout(kwargs["timeout"])
        return self._timeout

    @staticmethod
    def _arm_timeout(secs: float):
        """Interrupt the CURRENT (main) thread after `secs` via SIGALRM, so a
        stuck test fails with a traceback at the line it blocked on. Returns a
        cancel callback, or None where it can't run (no SIGALRM, or the test
        isn't on the main thread) — the orchestrator watchdog is the backstop
        there, and for C-extension calls that never return to the interpreter."""
        import signal
        import threading

        if (
            not hasattr(signal, "SIGALRM")
            or threading.current_thread() is not threading.main_thread()
        ):
            return None

        def _fire(signum, frame):
            raise Timeout(f"test exceeded --timeout ({secs:g}s)")

        old = signal.signal(signal.SIGALRM, _fire)
        signal.setitimer(signal.ITIMER_REAL, secs)

        def cancel():
            signal.setitimer(signal.ITIMER_REAL, 0)
            signal.signal(signal.SIGALRM, old)

        return cancel

    # Whether a full collection is known when it finishes, so the per-test
    # hooks can be dropped then (see `_PerTestHooks`). Not in a lazy session,
    # which collects file by file.
    _prune_per_test = True

    def _per_test_needed(self, session) -> bool:
        """Any feature of the per-test hooks on for this session."""
        return (
            self._net is not None
            or inputs.TRACKER is not None
            or self._measure_cpu
            or self._timeout is not None
            or any("timeout" in item.keywords for item in session.items)
        )

    def _runtest_protocol(self, item):
        # Connections are checked, and directory listings and spawns tied to
        # a test, only while a test runs (setup to teardown).
        tracker = inputs.TRACKER
        if self._net is None and tracker is None:
            return (yield)
        if self._net is not None:
            self._net.start(item.nodeid)
        if tracker is not None:
            tracker.start(item.nodeid)
        try:
            return (yield)
        finally:
            if self._net is not None:
                self._net.stop()
            if tracker is not None:
                tracker.stop()

    @pytest.hookimpl(wrapper=True)
    def pytest_runtest_makereport(self, item, call):
        if call.when == "setup":
            # The setup report (logged next) ships them.
            self._uses[item.nodeid] = _declared_fixtures(item)
        # The exception is only reachable here; the report logged next carries
        # its cause to pytest_runtest_logreport.
        report = yield
        if call.excinfo is not None and report.failed:
            report._rstest_cause = cause_of(call.excinfo, item.config.rootpath)
        # The doctor's TIMEOUTS section skips a test whose marker already
        # covers its suggested limit.
        if report.when == "call" and closest_marker(item, "timeout") is not None:
            report._rstest_marker_timeout = self._effective_timeout(item)
        return report

    def _call_phase(self, item):
        # Layers two per-call-phase concerns: the --timeout interrupt (outer)
        # and doctor's cpu-vs-wall measurement (inner). wall >> cpu = the test
        # is waiting (sleep / IO), the #1 suite-content finding in the research
        # profiling (rich 74%, aiohttp 78% of test time).
        secs = self._effective_timeout(item)
        if secs is None and not self._measure_cpu:
            return (yield)
        cancel = self._arm_timeout(secs) if secs else None
        t0 = _cpu_now() if self._measure_cpu else 0.0
        try:
            return (yield)
        finally:
            if cancel is not None:
                cancel()
            if self._measure_cpu:
                self._cpu[item.nodeid] = _cpu_now() - t0

    @pytest.hookimpl(wrapper=True)
    def pytest_fixture_setup(self, fixturedef, request):
        if fixturedef.argname == "request":
            return (yield)
        if _is_param_arg(fixturedef):
            return (yield from self._fixture_setup(fixturedef, request))
        t0 = time.perf_counter()
        overhead0 = self._overhead
        try:
            return (yield from self._fixture_setup(fixturedef, request))
        finally:
            spent = time.perf_counter() - t0 - (self._overhead - overhead0)
            self._time_fixture(fixturedef, spent)

    def _time_fixture(self, fixturedef, secs: float) -> None:
        # Every run, every scope: per fixture `baseid::argname` (so same-named
        # fixtures from two conftests stay apart), setups, setup and teardown
        # seconds. Setup is self time except for fixtures it fetched with
        # request.getfixturevalue. Teardown starts with a finalizer added after
        # the fixture's own (finalizers run last-added first) and ends at
        # pytest_fixture_post_finalizer, which pytest runs after all of them.
        key = _fixture_key(fixturedef)
        entry = self._fixture_times.setdefault(key, [0, 0.0, 0.0])
        entry[0] += 1
        entry[1] += secs
        started = self._teardown_started
        fixturedef.addfinalizer(lambda: started.__setitem__(id(fixturedef), time.perf_counter()))

    def pytest_fixture_post_finalizer(self, fixturedef, request):
        t0 = self._teardown_started.pop(id(fixturedef), None)
        entry = self._fixture_times.get(_fixture_key(fixturedef))
        if t0 is not None and entry is not None:
            entry[2] += time.perf_counter() - t0

    def _fixture_setup(self, fixturedef, request):
        if not self._doctor:
            if fixturedef.scope not in _COSTED_SCOPES:
                return (yield)
            t0 = time.perf_counter()
            self._wide_depth += 1
            try:
                return (yield)
            finally:
                self._wide_depth -= 1
                self._add_scope_cost(fixturedef, request, time.perf_counter() - t0)
        t_book = time.perf_counter()
        fins = getattr(fixturedef, "_finalizers", None)
        fins_before = len(fins) if fins is not None else None
        # Declared argnames are set up before this hook runs, so anything that
        # starts while a frame is open was fetched dynamically from its body.
        if fixturedef.scope != "session":
            for frame in self._setup_stack:
                frame[0] = True
        frame = [False]
        self._setup_stack.append(frame)
        spied = fixturedef.scope == "function" and _spy_dynamic_fetches(request, frame)
        wide = fixturedef.scope in _COSTED_SCOPES
        self._wide_depth += wide
        t0 = time.perf_counter()
        self._overhead += t0 - t_book
        try:
            return (yield)
        finally:
            t_book = time.perf_counter()
            self._wide_depth -= wide
            if spied:
                del request.getfixturevalue
            self._setup_stack.pop()
            self._add_scope_cost(fixturedef, request, time.perf_counter() - t0)
            # Keyed like fixture_times, which the doctor joins this onto.
            key = _fixture_key(fixturedef)
            entry = self._fixtures.setdefault(key, [0, 0.0, True, _UNSET])
            entry[0] += 1
            entry[1] += time.perf_counter() - t0
            # Value-identity tracking only matters for function-scoped fixtures
            # (the only promotion candidates); wider scopes are already shared.
            if fixturedef.scope != "function":
                entry[2] = False
            elif entry[2]:
                ok = not frame[0] and _promotable_setup(fixturedef, request, fins_before)
                fp = _fixture_fingerprint(fixturedef.cached_result[0]) if ok else None
                if fp is None:
                    entry[2] = False
                elif entry[3] is _UNSET:
                    entry[3] = fp
                elif entry[3] != fp:
                    entry[2] = False
            self._overhead += time.perf_counter() - t_book

    def _add_scope_cost(self, fixturedef, request, secs: float) -> None:
        if fixturedef.scope not in _COSTED_SCOPES:
            return
        if not self._wide_depth:
            self._wide_setup += secs
        node = getattr(request, "node", None)
        if node is None:
            return
        entry = self._scope_costs.setdefault(node.nodeid, {}).setdefault(
            fixturedef.argname, [0, 0.0]
        )
        entry[0] += 1
        entry[1] += secs

    def pytest_warning_recorded(self, warning_message, when, nodeid, location):
        from _pytest.warnings import warning_record_to_str

        m = warning_message
        key = (
            when,
            type(m.message).__name__ if not isinstance(m.message, str) else m.category.__name__,
            str(m.message)[:400],
            m.filename,
            m.lineno,
            # What pytest's warnings summary prints: the location line
            # (WarningReport.get_location) and the formatted warning with its
            # source line.
            nodeid or self._warning_fslocation(m),
            warning_record_to_str(m)[:2000],
        )
        self._warnings[key] = self._warnings.get(key, 0) + 1

    def _warning_fslocation(self, m) -> str:
        """pytest's location for a warning outside a test: its file, relative
        to the invocation directory, and line."""
        from _pytest.pathlib import absolutepath, bestrelpath

        if self._config is None:
            return f"{m.filename}:{m.lineno}"
        start = self._config.invocation_params.dir
        return f"{bestrelpath(start, absolutepath(m.filename))}:{m.lineno}"

    def _send_terminal_summary(self, text: str) -> None:
        self._conn.send("terminal_summary", {"text": text})

    @pytest.hookimpl(specname="pytest_sessionfinish", wrapper=True, tryfirst=True)
    def pytest_sessionfinish_stdout(self, session):
        # What plugins print at sessionfinish (pytest-codspeed's results table)
        # would go to /dev/null: send it as a summary section instead. Per
        # impl, so replayed report plugins (azurepipelines' ##vso) stay dark.
        forward_terminal_summaries(
            session.config, self._send_terminal_summary, "pytest_sessionfinish"
        )
        return (yield)

    def pytest_sessionfinish(self, session, exitstatus):
        # xdist masters call testnodedown as each worker finishes (sqlalchemy
        # drops its follower DB here). Caveat: a crashed worker never reaches
        # this, and rstest has no master to fire it in its place.
        self._call_node_hooks(session.config, "pytest_testnodedown", error=None)
        # Before the terminal reporter's sessionfinish wrapper fires the summary.
        forward_terminal_summaries(session.config, self._send_terminal_summary)
        if os.environ.get("RSTEST_WARM_RECORD"):
            from rstest_worker._internal import warm

            # Best-effort: a manifest is an optimization, never a failure.
            try:
                warm.recorded = warm.record(session)
            except Exception:
                warm.recorded = None
        if self._warnings:
            entries: list[m.WarningEntry] = [
                {
                    "when": when,
                    "category": cat,
                    "message": msg,
                    "filename": fname,
                    "lineno": lineno,
                    "count": count,
                    "location": location,
                    "text": text,
                }
                for (
                    when,
                    cat,
                    msg,
                    fname,
                    lineno,
                    location,
                    text,
                ), count in self._warnings.items()
            ]
            self._conn.send("warnings", {"entries": entries})
        if self._scope_costs:
            # A scope with two costly fixtures is set up once, not twice: count
            # its setups by its most-set-up fixture, add up their seconds.
            costs: list[m.ScopeCost] = [
                {
                    "key": key,
                    "total": round(sum(t for _, t in fx.values()), 4),
                    "count": max(c for c, _ in fx.values()),
                }
                for key, fx in self._scope_costs.items()
            ]
            self._conn.send("scope_costs", {"costs": costs})
        if self._doctor and self._fixtures:
            fixtures: list[m.FixtureStat] = [
                {
                    "name": name,
                    "scope": scope,
                    "count": c,
                    "total": round(t, 4),
                    # Function-scoped and the value never varied across the
                    # calls this worker saw. Not gated on c >= 2: a worker that
                    # ran it once has no evidence against, and must not veto
                    # the merge; `repeated` carries the evidence instead.
                    # An _UNSET fingerprint means tracking never completed
                    # (setup interrupted): no evidence, and not serializable.
                    "constant": (cand := bool(scope == "function" and const and fp is not _UNSET)),
                    # This session compared at least two values.
                    "repeated": cand and c >= 2,
                    # Setup seconds session scope would have skipped in this
                    # session: every call after the first.
                    "redundant": (c - 1) * t / c if cand and c >= 2 else 0.0,
                    # The value itself, so the CLI can veto a fixture whose
                    # value differs between workers (e.g. derived from
                    # request.module under --dist loadfile). Deterministic
                    # across processes: a digest of builtin values only.
                    "fingerprint": fp if cand else None,
                }
                for (name, scope), (c, t, const, fp) in self._fixtures.items()
            ]
            self._conn.send("doctor_fixtures", {"fixtures": fixtures})
        if self._fixture_times:
            times: list[m.FixtureTime] = [
                {
                    "fixture": name,
                    "scope": scope,
                    "count": c,
                    "setup": round(su, 6),
                    "teardown": round(td, 6),
                }
                for (name, scope), (c, su, td) in self._fixture_times.items()
            ]
            self._conn.send("fixture_times", {"fixtures": times})
        self._send_fixture_leaks()

    def _send_fixture_leaks(self) -> None:
        # Wide fixtures that leaked past their scope end (leak check). Sent
        # after runtestloop's final teardown, so every class/module/package
        # fixture has been finalized.
        leaks = self._leaks.fixture_leaks() if self._leaks is not None else []
        if leaks:
            self._conn.send("fixture_leaks", {"leaks": leaks})

    def _tbstyle(self) -> str:
        option = getattr(self._config, "option", None)
        return str(getattr(option, "tbstyle", "auto") or "auto")

    def pytest_runtest_logreport(self, report):
        if report.when == "teardown":
            # Wide-fixture setup time belongs to the next test's setup report;
            # anything counted after this one's (a module fixture fetched in
            # its call phase) is not that.
            self._wide_setup = 0.0
        if (
            report.outcome == "passed"
            and report.when != "call"
            and not report.sections
            and not self._stream_output
            and self._cpu_mark is None
            and self._leaks is None
            and self._net is None
            and inputs.TRACKER is None
            and not (report.when == "setup" and self._wide_setup)
        ):
            # A plain passed setup or teardown: nothing but the outcome and
            # its duration to say (the orchestrator fills in the rest), and
            # every extra below is off. Two of every test's three reports.
            lean: m.ReportPayload = {
                "nodeid": report.nodeid,
                "when": report.when,
                "outcome": "passed",
                "duration": report.duration,
                "longrepr": None,
                "wasxfail": False,
            }
            if report.when == "setup":
                uses = self._uses.pop(report.nodeid, None)
                if uses is not None:
                    lean["fixtures"] = uses
            self._conn.hold("report", lean)
            return
        payload: m.ReportPayload = {
            "nodeid": report.nodeid,
            "when": report.when,
            "outcome": report.outcome,
            "duration": report.duration,
            "longrepr": longrepr_text(report, self._tbstyle()),
            "wasxfail": hasattr(report, "wasxfail"),
        }
        if is_subtest_report(report):
            payload["subtest"] = True
            describe = getattr(report, "_sub_test_description", None) or getattr(
                report, "sub_test_description", None
            )
            if callable(describe):
                payload["subtest_desc"] = str(describe())
            # pytest shows passed/skipped subtests (`SUBPASSED`, `N subtests
            # passed`) only at `verbosity_subtests` > 0, which follows -v.
            if self._config is not None and self._config.get_verbosity(
                pytest.Config.VERBOSITY_SUBTESTS
            ):
                payload["subtest_shown"] = True
        elif self._config is not None and report.when == "call" and report.outcome == "passed":
            # pytest fails a `subtests`-fixture parent with failed subtests
            # only when rendering its status, possibly after this hook ran.
            n = failed_subtests(self._config, report.nodeid)
            if n:
                payload["outcome"] = "failed"
                payload["longrepr"] = f"contains {n} failed subtest{'s' if n > 1 else ''}"
        # report.location is (relpath, lineno, domain); lineno is 0-based and
        # may be None. Ship it for editor mapping (file derives from nodeid).
        location = getattr(report, "location", None)
        if location is not None and location[1] is not None:
            payload["lineno"] = location[1]
        if self._stream_output:
            # Phase wall-clock bounds for an editor's per-worker timeline. Live
            # streams only: this hook runs three times per test. pytest's
            # default 0 (a plugin-made report) means unknown.
            start, stop = getattr(report, "start", 0), getattr(report, "stop", 0)
            if start and stop:
                payload["start"] = round(start, 6)
                payload["stop"] = round(stop, 6)
        if report.when == "setup" and self._wide_setup:
            payload["wide_setup"] = round(self._wide_setup, 4)
            self._wide_setup = 0.0
        if report.when == "setup":
            # Sent even when empty: "declares none" replaces what the
            # orchestrator recorded before; a report without it changes nothing.
            uses = self._uses.pop(report.nodeid, None)
            if uses is not None:
                payload["fixtures"] = uses
        if report.when == "call" and report.nodeid in self._cpu:
            payload["cpu"] = round(self._cpu.pop(report.nodeid), 4)
        elif report.when in ("setup", "teardown") and self._cpu_mark is not None:
            payload["cpu"] = round(max(_cpu_now() - self._cpu_mark, 0.0), 4)
        leaked = None
        if self._leaks is not None and report.when == "teardown":
            leaked = self._leaks.pop(report.nodeid)
            xleak = self._leaks.pop_xleak(report.nodeid)
            if xleak is not None:
                payload["xleak"] = xleak
        if leaked is not None:
            dt, df = leaked
            if dt:
                payload["thread_delta"] = dt
            if df:
                payload["fd_delta"] = df
        if report.sections and (report.failed or self._stream_output):
            # Captured stdout/stderr/log. Shipped for failures always, and for
            # every outcome when a live JSON consumer asked for it
            # (RSTEST_STREAM_OUTPUT); otherwise omitted to keep the wire lean.
            payload["sections"] = [[name, content[-20000:]] for name, content in report.sections]
        if report.skipped and isinstance(report.longrepr, tuple):
            payload["skip_reason"] = str(report.longrepr[2])[:200]
        if self._net is not None and report.when == "teardown":
            dests = self._net.pop(report.nodeid)
            if dests:
                payload["network"] = dests
        if inputs.TRACKER is not None and report.when == "teardown" and self._config is not None:
            seen = inputs.TRACKER.pop(report.nodeid, str(self._config.rootpath))
            if seen:
                payload["inputs"] = seen
        # What the orchestrator's short test summary needs, taken the way
        # pytest's terminal reporter takes it.
        if report.failed:
            if isinstance(report.longrepr, str):
                payload["crash"] = report.longrepr[:1000]
            else:
                message = getattr(getattr(report.longrepr, "reprcrash", None), "message", None)
                if message is not None:
                    payload["crash"] = str(message)[:1000]
        reason = getattr(report, "wasxfail", None)
        if reason:
            payload["xfail_reason"] = str(reason)[:200]
        if report.skipped and isinstance(report.longrepr, tuple) and len(report.longrepr) == 3:
            start = self._config.invocation_params.dir if self._config is not None else Path.cwd()
            for _, fspath, lineno, _ in _folded_skips(start, [report]):
                payload["skip_location"] = [fspath, lineno]
        marker_timeout = getattr(report, "_rstest_marker_timeout", None)
        if marker_timeout is not None:
            payload["marker_timeout"] = marker_timeout
        if getattr(report, "_rstest_no_rerun", False):
            payload["no_rerun"] = True
        cause = getattr(report, "_rstest_cause", None)
        if cause is not None and not is_subtest_report(report):
            payload["cause"] = cause
        # A passed report waits for the item's next frame (the next report or
        # `item_done`), so a test costs one pipe write. Anything the
        # orchestrator acts on (a failure for -x / --maxfail, a skip's reason)
        # or shows live goes out at once.
        if payload["outcome"] == "passed" and not self._stream_output:
            self._conn.hold("report", payload)
        else:
            self._conn.send("report", payload)
        if self._cpu_mark is not None:
            self._cpu_mark = _cpu_now()

    def pytest_deselected(self, items):
        self._deselected += len(items)

    def pytest_collectreport(self, report):
        if report.failed:
            self._conn.send(
                "collect_error",
                {"path": report.nodeid, "longrepr": report.longreprtext},
            )
        elif report.skipped:
            self._collect_skips += 1
            self._conn.send("collect_skip", {"path": report.nodeid})
        # pytest's LFPlugin swaps a once-failing collector's lastfailed key for
        # the nodeids it yields now; the orchestrator writes the merged cache,
        # so tell it (only the worker sees the collect report).
        if not report.failed and report.nodeid in self._previous_lastfailed():
            self._conn.send(
                "lf_recollected",
                {"path": report.nodeid, "ids": [x.nodeid for x in report.result]},
            )

    def _previous_lastfailed(self) -> dict[str, bool]:
        if self._lastfailed is None:
            cache = getattr(self._config, "cache", None)
            self._lastfailed = cache.get("cache/lastfailed", {}) if cache is not None else {}
        return self._lastfailed

    def pytest_internalerror(self, excrepr):
        self._conn.send(
            "collect_error",
            {"path": "<internalerror>", "longrepr": str(excrepr)},
        )
