"""Run tests through the vendored pytest core, streaming reports to the wire.

The vendored `pytest`/`_pytest` (see python/VENDOR.md) provide full test
semantics: fixtures, parametrize, classes, marks, conftest, plugin loading.
rstest owns what happens around the session: scheduling, output, exit codes.

This module is the session entrypoint. The moving parts live alongside it:
  _wire         - wire-serialization helper
  _plugincompat - neutralizing third-party plugins under the pool
  _xdistnode    - XdistNodeMixin: xdist identity + master-side node hooks
  fixtureprofile - FixtureProfileMixin: fixture timing, scope costs, doctor
  stream        - StreamPlugin (report streaming, on the two mixins above)
  dispatch      - ItemDispatchPlugin / LazyDispatchPlugin (on-command running)
"""

from __future__ import annotations

import json
import os
import sys
from typing import TYPE_CHECKING

import pytest

from rstest_worker._internal import fixturecompat

if TYPE_CHECKING:
    # Annotations only: the TypedDict schema costs ~2ms to import.
    from rstest_worker._internal import messages as m
from rstest_worker._internal import workerenv
from rstest_worker._internal.dispatch import (
    ItemDispatchPlugin,
    LazyDispatchPlugin,
)
from rstest_worker._internal.isolate import IsolatedTests
from rstest_worker._internal.retry import FlakyReruns, MaxfailExemptions, PoolMarkReruns
from rstest_worker._internal.stream import StreamPlugin

fixturecompat.install()

# Re-exported for callers that reach for the plugin classes by their historical
# import path (rstest_worker._internal.runner_pytest.StreamPlugin, ...).
__all__ = [
    "ItemDispatchPlugin",
    "LazyDispatchPlugin",
    "SessionStreamPlugin",
    "StreamPlugin",
    "run",
    "run_lazy_session",
    "run_session",
]


def _prime_coverage_core(args: list[str]) -> None:
    """Force coverage's C trace core when per-test contexts are requested.

    Python 3.14 makes `sysmon` (sys.monitoring) coverage's default measurement
    core. sysmon does NOT support DYNAMIC contexts (`--cov-context=test`): a
    line executed by two tests keeps only the FIRST test's context and coverage
    emits a `no-sysmon-context` warning. That silently corrupts the line->test
    index rstest builds for coverage-based `--changed` selection. The C tracer
    (`ctrace`, coverage's default before 3.14) supports dynamic contexts, so
    pin it here unless the user chose a core themselves.
    """
    if os.environ.get("COVERAGE_CORE"):
        return
    if any(a == "--cov-context" or a.startswith("--cov-context=") for a in args):
        os.environ["COVERAGE_CORE"] = "ctrace"


def _cov_config(args: list[str]) -> str:
    """The `--cov-config` value pytest-cov would hand coverage (its default)."""
    for i, a in enumerate(args):
        if a.startswith("--cov-config="):
            return a.split("=", 1)[1]
        if a == "--cov-config" and i + 1 < len(args):
            return args[i + 1]
    return ".coveragerc"


def _erase_coverage_data(config_file: str) -> None:
    """Erase the run's `.coverage` data, riding out transient Windows locks.

    A just-written data file can be briefly held (antivirus scan, a sibling's
    handle closing) and `os.remove` then fails with WinError 5. Retry briefly;
    if it never clears, warn and keep the worker alive.
    """
    import time

    import coverage

    for delay in (0.05, 0.1, 0.2, 0.4, 0.8, None):
        try:
            coverage.Coverage(config_file=config_file).erase()
            return
        except PermissionError as exc:
            if delay is None:
                print(
                    f"rstest: could not erase stale coverage data: {exc}",
                    file=sys.stderr,
                    flush=True,
                )
                return
            time.sleep(delay)


class KeepEarlyCoverage:
    """Save what pytest-cov measured before the pool worker's own coverage.

    pytest-cov's Central controller starts before conftests load; at
    sessionstart it sees `workerinput` and starts a DistWorker controller in
    its place, dropping the Central data unsaved. That data is every line run
    while conftests imported the project, so without it a package a conftest
    imports has no measured import-time lines. Saved to its own suffixed file,
    the orchestrator's combine merges it with the rest (context-free lines).

    It also makes exactly one pool worker erase the previous run's data.
    pytest-cov's Central controller erases at start, and its suffixed data
    file makes that a parallel erase: it deletes every `.coverage.*`,
    including the file a sibling worker is writing right then (which dies
    with "no such table"; on Windows the erase itself can lose to a sibling's
    handle with WinError 5). So gw0 erases `.coverage` up front and every
    worker runs with cov_append. Decided on the parsed options, so `--cov`
    from addopts/PYTEST_ADDOPTS counts. The erase is load-bearing: covtool's
    combine merges any `.coverage` left on disk. A user `--cov-append` /
    `--no-cov` is honored.
    """

    @pytest.hookimpl(wrapper=True)
    def pytest_load_initial_conftests(self, early_config):
        # Wrapper: runs before pytest-cov's tryfirst impl builds its controller.
        opts = early_config.known_args_namespace
        worker_id = workerenv.get().worker_id
        if (
            worker_id is not None
            and getattr(opts, "cov_source", None)
            and not getattr(opts, "cov_append", False)
            and not getattr(opts, "no_cov", False)
        ):
            try:
                if worker_id == "gw0":
                    _erase_coverage_data(getattr(opts, "cov_config", ".coveragerc"))
                opts.cov_append = True
            except ImportError:
                pass  # no coverage installed: pytest-cov will report it
        return (yield)

    @pytest.hookimpl(tryfirst=True)
    def pytest_sessionstart(self, session):
        if getattr(session.config, "workerinput", None) is None:
            return
        plugin = session.config.pluginmanager.get_plugin("_cov")
        controller = getattr(plugin, "cov_controller", None)
        cov = getattr(controller, "cov", None)
        if cov is None or getattr(plugin.options, "no_cov", False):
            return
        import warnings

        cov.stop()
        # Nothing measured yet is normal (no conftest imports the project);
        # coverage's "No data was collected" must not hit filterwarnings=error.
        with warnings.catch_warnings():
            warnings.simplefilter("ignore")
            cov.save()


def _pytest_main(args: list[str], plugins: list) -> int:
    """`pytest.main`, but with argparse's prog set to `rstest`.

    `pytest.main()` names itself `pytest.main()` in usage errors
    (`usage: pytest.main() [options] ...`), which reads as a bug to someone who
    typed `rstest`. pytest's private `_main` takes the prog explicitly; fall
    back to the public entry point if a pytest without it is ever in use.
    """
    import inspect

    from rstest_worker._internal.pytest_private import config_main

    main = config_main()
    if main is None or "prog" not in inspect.signature(main).parameters:
        return pytest.main(args, plugins=plugins)
    return main(args=args, plugins=plugins, prog="rstest")


def run_session(args: list[str], conn) -> int:
    """Item-dispatch session (pool mode)."""
    _prime_coverage_core(args)
    plugins = [
        ItemDispatchPlugin(conn),
        MaxfailExemptions(pool=True),
        PoolMarkReruns(prune=True),
        IsolatedTests(prune=True),
        KeepEarlyCoverage(),
    ]
    return _contained(lambda: _pytest_main(list(args), plugins=plugins), conn)


def run_lazy_session(args: list[str], conn) -> int:
    """Lazy-collection session (pool mode, --collect lazy)."""
    _prime_coverage_core(args)
    plugins = [
        LazyDispatchPlugin(conn),
        MaxfailExemptions(pool=True),
        PoolMarkReruns(),
        IsolatedTests(),
        KeepEarlyCoverage(),
    ]
    return _contained(lambda: _pytest_main(list(args), plugins=plugins), conn)


def _maybe_start_debugpy() -> None:
    """Under `rstest --debug`, block until an editor (VS Code) attaches.

    The orchestrator forces single-worker mode with inherited stdio for a debug
    run (like --pdb) and sets RSTEST_DEBUGPY_PORT on this worker. We start
    debugpy's listener and wait for the client BEFORE collection, so breakpoints
    in conftest, collection, and tests are all honored. No-op when the env var is
    unset. A missing/failed debugpy degrades to a stderr note rather than killing
    the worker — the session still runs, just without a debugger attached.
    """
    port = workerenv.get().debugpy_port
    if not port:
        return
    # Idempotent across re-imported children (multiprocessing spawn / anyio
    # to_process re-exec this module): only the first call binds the port.
    if os.environ.get("RSTEST_DEBUGPY_LISTENING") == port:
        return
    # Silence debugpy's pydevd file-validation warning (frozen modules are
    # already disabled via `-X frozen_modules=off` at worker launch). setdefault
    # so an explicit user value wins.
    os.environ.setdefault("PYDEVD_DISABLE_FILE_VALIDATION", "1")
    try:
        import debugpy  # ty: ignore[unresolved-import]
    except ImportError:
        print(
            "rstest --debug: the target interpreter has no `debugpy` installed; "
            "run `pip install debugpy` in the test environment. Continuing "
            "without a debugger.",
            file=sys.stderr,
            flush=True,
        )
        return
    try:
        debugpy.listen(("127.0.0.1", int(port)))
        os.environ["RSTEST_DEBUGPY_LISTENING"] = port
        # Machine-readable ready signal on stderr: the editor watches for this
        # line and attaches a DAP client deterministically, instead of grepping
        # human text or polling the port. Emitted before wait_for_client so it
        # arrives while we block. stderr, not stdout, so it never mixes into the
        # inherited pytest stdout stream.
        print(
            json.dumps({"event": "debugpy", "host": "127.0.0.1", "port": int(port)}),
            file=sys.stderr,
            flush=True,
        )
        print(
            f"rstest: debugpy listening on 127.0.0.1:{port}; waiting for client...",
            file=sys.stderr,
            flush=True,
        )
        debugpy.wait_for_client()
    except Exception as exc:
        print(
            f"rstest --debug: could not start debugpy on {port}: {exc}. "
            "Continuing without a debugger.",
            file=sys.stderr,
            flush=True,
        )


def run(args: list[str], conn) -> int:
    """One pytest session over `args`. Returns the session exit status.

    The terminal plugin stays REGISTERED: it owns option definitions
    (`verbose`, `-r`, ...) and the TerminalReporter object that plugins reach
    into (pytest-django, sugar, instafail...). Its output is harmless: worker
    stdout is /dev/null by orchestrator decree.
    """
    _prime_coverage_core(args)
    # `rstest --debug` routes here (single-worker passthrough): wait for the
    # editor to attach before pytest collects, so early breakpoints hold.
    _maybe_start_debugpy()
    # No orchestrator retry loop here: the session reruns flaky-marked tests
    # itself, and keeps quarantined failures out of -x / --maxfail. Both are
    # inert for a suite without flaky marks or a quarantine list.
    plugins = [SessionStreamPlugin(conn), FlakyReruns(), IsolatedTests(prune=True)]
    exemptions = MaxfailExemptions(pool=False)
    if exemptions.active():
        plugins.append(exemptions)
    return _contained(lambda: _pytest_main(list(args), plugins=plugins), conn)


class SessionStreamPlugin(StreamPlugin):
    """StreamPlugin for the single-session path (`run`): also reports the
    collected count so the orchestrator can print pytest's `[ NN%]` column.
    The dispatch plugins send their own (hash-verified) collection_done."""

    def pytest_collection_finish(self, session):
        payload: m.CollectionDonePayload = {"count": len(session.items), "hash": ""}
        if self._deselected:
            payload["deselected"] = self._deselected
        self._conn.send("collection_done", payload)

    @pytest.hookimpl(tryfirst=True)
    def pytest_keyboard_interrupt(self, excinfo):
        # A SIGINT reached the session: tell the orchestrator, which
        # otherwise passes on one sent to its pid alone (`kill -INT PID`).
        # pytest's own Interrupted (-x, collection errors) is a subclass.
        # First, so a slow hook ahead of it (the terminal reporter formatting
        # the traceback) cannot outlast the orchestrator's grace period.
        if excinfo.type is KeyboardInterrupt:
            self._conn.send("interrupted", {})


def _contained(session_fn, conn) -> int:
    """Run a session, never letting exceptions kill the worker process.

    pytest.main can be escaped by BaseExceptions: a conftest's module-level
    `pytest.importorskip(...)` raises Skipped at CONFIG time (file-granular
    dispatch hits this; pandas/tests/io/pytables is the canonical case). We
    contain it so one poisoned session never kills the worker or the protocol.
    """
    import traceback

    try:
        return int(session_fn())
    except KeyboardInterrupt:
        # pytest's Interrupted (collection errors, --maxfail interrupts)
        # subclasses KeyboardInterrupt; the per-module errors were already
        # reported via collectreport. Exit code 2, like pytest.
        return 2
    except BaseException as exc:
        conn.send(
            "collect_error",
            {
                "path": f"<session: {type(exc).__name__}>",
                "longrepr": traceback.format_exc(),
            },
        )
        return 1  # observed real-pytest exit for config-time Skipped
