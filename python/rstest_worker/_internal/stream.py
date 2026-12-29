"""Translate pytest report hooks into wire events. `StreamPlugin` also
emulates the xdist master-side node hooks each pool worker must play for
itself (`XdistNodeMixin`, xdistnode.py) and profiles fixtures
(`FixtureProfileMixin`, fixtureprofile.py)."""

from __future__ import annotations

import io
import os
import sys
from pathlib import Path
from typing import TYPE_CHECKING, Any

import pytest

from rstest_worker._internal import inputs, workerenv
from rstest_worker._internal import pytest_private as pp
from rstest_worker._internal.fixtureprofile import FixtureProfileMixin, _declared_fixtures
from rstest_worker._internal.leakcheck import XLEAK_HELP, LeakTracker
from rstest_worker._internal.marks import closest_marker
from rstest_worker._internal.plugincompat import (
    _adopt_pytestrail_run,
    _neutralize_rerunfailures,
    _patch_pytest_benchmark,
    _seed_pytest_mypy,
    _seed_pytest_retry,
    _split_profiling_dir,
    _warn_pytest_pins,
    forward_terminal_summaries,
    loaded_dists,
)
from rstest_worker._internal.subtests import failed_subtests, is_subtest_report
from rstest_worker._internal.xdistnode import XdistNodeMixin

if TYPE_CHECKING:
    from rstest_worker._internal import messages as m
    from rstest_worker._internal.netguard import NetGuard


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
            stream._lean_ok = False


class StreamPlugin(XdistNodeMixin, FixtureProfileMixin):
    """Translate pytest report hooks into wire events. xdist emulation lives in
    `XdistNodeMixin` (xdistnode.py), fixture profiling in `FixtureProfileMixin`
    (fixtureprofile.py): mixins, so this stays one registered plugin."""

    def __init__(self, conn: Any) -> None:
        self._conn = conn
        env = workerenv.get()
        self._doctor = env.doctor
        # Per-test timeout (--timeout): interrupt the call phase in-process at
        # the deadline. @pytest.mark.timeout(N) overrides per test.
        self._timeout = _parse_timeout(env.timeout)
        # Resource-leak check (--doctor or --fail-on-leak): a LeakTracker plugin
        # charges each test with the threads/fds it created and didn't release;
        # the counts ride the teardown report.
        self._leakcheck = env.leakcheck
        self._leaks = LeakTracker() if self._leakcheck else None
        # Outbound-network recorder (--doctor): installed at configure time.
        self._net: NetGuard | None = None
        # A live JSON consumer (--output json / --stream-json) is attached, so
        # ship captured stdout/stderr/log sections on every report, not only
        # failures (editors show per-passing-test output).
        self._stream_output = env.stream_output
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
        self._init_fixture_profile_state()
        # (when, category, message, filename, lineno, location, text) -> count;
        # aggregated because big suites emit thousands of duplicate warnings.
        self._warnings: dict[tuple[Any, ...], int] = {}
        # xdist master-side hook emulation (pytest_configure_node etc.).
        self._init_xdist_node_state()
        self._config: Any = None  # set at pytest_configure
        self._deselected = 0  # items pytest deselected (-k/-m, hooks)
        self._collect_skips = 0  # skipped collectors seen (lazy: conftest skips)
        self._lastfailed: dict[str, bool] | None = None  # cache as of session start
        self._decide_lean()

    @pytest.hookimpl(wrapper=True)
    def pytest_cmdline_main(self, config):
        # A wrapper, so this runs before every other impl, tryfirst ones
        # included (pytest-xdist's is tryfirst).
        #
        # Unregister pytest-rerunfailures BEFORE pytest_configure: under the pool
        # its configure KeyErrors on the never-stashed sock_port, and configure
        # is call_historic (impl list snapshotted, too late to unregister).
        # cmdline_main is the one clean window; rstest owns reruns natively.
        if workerenv.get().worker_id is not None:
            _neutralize_rerunfailures(config)
        # Switch off xdist's distribution before xdist's own cmdline_main sees
        # it: with `addopts = -n 4` that impl raises "--pdb is incompatible with
        # distributing tests" before pytest_configure's _neutralize_xdist runs.
        # rstest owns parallelism in every session it starts.
        self._disable_xdist_distribution(config)
        return (yield)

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
        worker_id = workerenv.get().worker_id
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
        env = workerenv.get()
        if env.dead_master_scan:
            from rstest_worker._internal.deadmaster import warn_dead_master

            warn_dead_master(config)
        # junit (xml.etree) and netguard (socket, ipaddress) cost ~6ms to
        # import; load them only when the orchestrator turned them on.
        if env.junitxml:
            from rstest_worker._internal import junit

            junit.maybe_register(config, self._conn)
        if env.replay_spool:
            from rstest_worker._internal import reportreplay

            reportreplay.maybe_register(config)
        if env.network == "record":
            from rstest_worker._internal.netguard import NetGuard

            self._net = NetGuard.from_env()
            if self._net is not None:
                self._net.install()
        if self._leaks is not None and not config.pluginmanager.is_registered(self._leaks):
            config.pluginmanager.register(self._leaks, "rstest-leakcheck")
        if not config.pluginmanager.is_registered(self._per_test):
            config.pluginmanager.register(self._per_test, "rstest-per-test")
        self._decide_lean()
        worker_id = env.worker_id
        if worker_id is None:
            return  # standalone run: nothing pool-specific to set up
        # Belt-and-suspenders: rerunfailures is normally neutralized earlier in
        # pytest_cmdline_main (it must be gone before configure, which snapshots
        # the impl list). This only catches a plugin registered after cmdline_main.
        _neutralize_rerunfailures(config)
        self._build_workerinput(config, worker_id)
        if env.controller_input:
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
        if env.shared_fixtures:
            from rstest_worker._internal.shared import SharedFixtures

            shared = SharedFixtures.from_env(worker_id)
            if shared is not None:
                config.pluginmanager.register(shared, "rstest-shared-fixtures")
        self._init_xdist_node(config, worker_id)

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

    def pytest_sessionstart(self, session):
        self._xdist_sessionstart(session)
        # Workers must not write shared last-failed/nodeids caches: each knows
        # only ITS failures and the last writer would win. The orchestrator
        # writes merged truth. (sessionstart, not configure: cache exists by now.)
        config = session.config
        _split_profiling_dir(config)
        if workerenv.get().worker_id is not None and getattr(config, "cache", None):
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
        # Every worker loads the same plugins: one of them reports.
        if workerenv.get().worker_id in (None, "gw0") and (dists := loaded_dists(session.config)):
            self._conn.send("plugins", {"dists": dists})
        if workerenv.get().warm_record:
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
        self._send_fixture_profile()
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

    def _decide_lean(self) -> None:
        """Whether a plain passed setup / teardown may go out lean: true unless
        a session-wide extra (live stream, CPU marks, leak check, network
        recorder, input tracker) adds to every report. Decided once per
        session instead of re-checked three times per test; rerun at configure
        (the network recorder starts there), and cleared when CPU marks start."""
        self._lean_ok = (
            not self._stream_output
            and self._cpu_mark is None
            and self._leaks is None
            and self._net is None
            and inputs.TRACKER is None
        )

    def pytest_runtest_logreport(self, report):
        when = report.when
        if when == "teardown":
            # Wide-fixture setup time belongs to the next test's setup report;
            # anything counted after this one's (a module fixture fetched in
            # its call phase) is not that.
            self._wide_setup = 0.0
        else:
            # A wide fixture torn down before the teardown phase (its next
            # param's setup does that) is no part of it.
            self._wide_teardown = 0.0
        if (
            when != "call"
            and report.outcome == "passed"
            and not report.sections
            and self._lean_ok
            and not (self._wide_setup if when == "setup" else self._wide_teardown)
        ):
            # A plain passed setup or teardown: nothing but the outcome and
            # its duration to say (the orchestrator fills in the rest), and
            # every extra `_full_report` adds is off. Two of every test's
            # three reports.
            lean: m.ReportPayload = {
                "nodeid": report.nodeid,
                "when": when,
                "outcome": "passed",
                "duration": report.duration,
                "longrepr": None,
                "wasxfail": False,
            }
            if when == "setup":
                uses = self._uses.pop(report.nodeid, None)
                if uses is not None:
                    lean["fixtures"] = uses
            self._conn.hold("report", lean)
            return
        self._full_report(report)

    def _full_report(self, report) -> None:  # noqa: C901 - one branch per optional field
        """Every other report: failures, skips, call phases, and any report
        while a session-wide extra is on."""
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
            describe = pp.subtest_description(report)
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
        if report.when == "teardown" and self._wide_teardown:
            payload["wide_teardown"] = round(self._wide_teardown, 4)
            self._wide_teardown = 0.0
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
            for _, fspath, lineno, _ in pp.folded_skips(start, [report]):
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
        # goes out at once, and so does a live stream's passed setup: an
        # editor marks the test running on it. Its passed call and teardown
        # ride with `item_done` (a test is done only once teardown is in).
        if payload["outcome"] == "passed" and not (self._stream_output and report.when == "setup"):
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
