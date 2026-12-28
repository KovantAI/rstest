"""Report plugins under the pool: spool on the workers, replay once after.

pytest-html, pytest-json-report, pytest-json-ctrf, pytest-reportlog,
pytest-md, pytest-nunit, pytest-csv and pytest-azurepipelines build one
whole-suite file (or `##vso` lines) from the hooks an xdist controller fires
with its workers' reports, and write nothing on a worker. rstest has no
controller, so under the pool each worker spools what one would receive:
every test report, each failed or skipped collect report (what xdist
forwards), and each recorded warning. After the run the orchestrator starts
one plain session (`python -m rstest_worker --replay-reports <spool> <args>`)
that collects nothing and feeds the spool to those hooks. It has no
`workerinput`, so every plugin takes its controller branch.

pytest-profiling combines per-test `.prof` files at sessionfinish. A worker
spools each file's path instead, and the replay session's own plugin writes
the one combined profile, svg and table.

pytest-reportportal needs more: a controller alive before the workers start,
which starts one launch and hands it to each worker through
`pytest_configure_node` (`workerinput["py_test_service"]`), then finishes the
launch at the end. pytest-pytestrail likewise creates and closes its TestRail
run in every process that configures it. For both the orchestrator starts
this session before the pool (`--controller`): it runs those hooks (and adds
`plugincompat.controller_keys`), writes the keys per worker to a file the
workers read at configure (`RSTEST_CONTROLLER_INPUT`), and waits. After the
run it replays the spool, if any, and its sessionfinish finishes the launch
(and closes the TestRail run).
"""

from __future__ import annotations

import base64
import importlib
import json
import os
import pickle
import sys
import warnings
from typing import Any

import pytest

from rstest_worker._internal import workerenv
from rstest_worker._internal.plugincompat import profiling_plugins

ENV = "RSTEST_REPLAY_SPOOL"
CONTROLLER_ENV = "RSTEST_CONTROLLER_INPUT"

# Plugins whose `pytest_configure_node` the controller runs, by top module.
# A worker leaves theirs alone when the controller is up.
CONTROLLER_PLUGINS = ("pytest_reportportal",)

# The controller's line on its saved stdout once the workers' input is written.
READY = b"rstest-controller-ready\n"

# The plugins the replay serves, by module. A worker spools only when one is
# loaded: under Azure Pipelines the orchestrator asks every run, and
# pytest-azurepipelines may not be installed.
PLUGINS = (
    "pytest_html",
    "pytest_jsonreport",
    "ctrf",
    "pytest_reportlog",
    "pytest_md",
    "pytest_nunit",
    "pytest_csv",
    "pytest_azurepipelines",
)

# Served by the replay too, but not in PLUGINS: those never have their terminal
# summary forwarded, and this one's table must be at `-n 0`. A spooling worker
# has no table (see `_SpooledProfs`).
PROFILING = "pytest_profiling"


def maybe_register(config: Any) -> None:
    """Spool this pool worker's reports when the orchestrator asked for it."""
    env = workerenv.get()
    spool = env.replay_spool
    if not spool or env.worker_id is None:
        return
    if not any(name in sys.modules for name in (*PLUGINS, PROFILING)):
        return
    config.pluginmanager.register(Spool(spool, config), "rstest-report-spool")


class _SpooledProfs(list):
    """A worker's stand-in for pytest-profiling's `profs`: spools each path
    and stays empty, so the plugin's sessionfinish has nothing to combine and
    its summary nothing to print. Per test, so a crash loses only its own."""

    def __init__(self, spool: Spool) -> None:
        super().__init__()
        self._spool = spool

    def append(self, path: str) -> None:
        self._spool._write("prof", os.path.abspath(path))


class Spool:
    """Appends one JSON line per event, flushed, so a worker that crashes
    mid-run has already spooled every report before the crash. A respawned
    worker gets its own file (the pid differs)."""

    def __init__(self, spool: str, config: Any) -> None:
        name = f"{workerenv.get().worker_id or 'gw'}-{os.getpid()}.jsonl"
        self._file = open(os.path.join(spool, name), "a", encoding="utf-8")  # noqa: SIM115
        self._config = config

    def _write(self, kind: str, data: Any) -> None:
        self._file.write(json.dumps({"kind": kind, "data": data}, default=repr) + "\n")
        self._file.flush()

    def _report(self, report: Any) -> None:
        hook = self._config.hook
        self._write(
            "report", hook.pytest_report_to_serializable(config=self._config, report=report)
        )

    def pytest_sessionstart(self, session: Any) -> None:
        for plugin in profiling_plugins(session.config):
            plugin.profs = _SpooledProfs(self)

    def pytest_runtest_logreport(self, report: Any) -> None:
        self._report(report)

    def pytest_collectreport(self, report: Any) -> None:
        if not report.passed:
            self._report(report)

    def pytest_warning_recorded(self, warning_message, when, nodeid, location) -> None:
        m = warning_message
        self._write(
            "warning",
            {
                "message": str(m.message),
                "category": f"{m.category.__module__}.{m.category.__qualname__}",
                "filename": m.filename,
                "lineno": m.lineno,
                "when": when,
                "nodeid": nodeid,
                "location": location,
            },
        )


def load(spool: str) -> tuple[list[dict], list[dict], list[dict], list[dict], list[str]]:
    """The spooled events, as (collect reports, test reports, crashes,
    warnings, profile paths). Every pool worker collects the whole suite, so a collect report
    or a collection warning arrives once per worker: keep the first. Test
    reports are ordered by when they finished, across workers. A profile path
    comes once: a rerun or a same-named test overwrote the file."""
    collect: dict[str, dict] = {}
    tests: list[dict] = []
    crashes: list[dict] = []
    seen_warnings: dict[str, dict] = {}
    profs: dict[str, None] = {}
    for name in sorted(os.listdir(spool)):
        if not name.endswith(".jsonl"):
            continue
        with open(os.path.join(spool, name), encoding="utf-8") as f:
            for line in f:
                try:
                    event = json.loads(line)
                except ValueError:
                    continue  # the torn last line of a worker killed mid-write
                kind, data = event.get("kind"), event.get("data")
                if kind == "crash":
                    crashes.append(data)
                elif kind == "warning":
                    seen_warnings.setdefault(json.dumps(data, sort_keys=True), data)
                elif kind == "prof":
                    profs[data] = None
                elif data.get("$report_type") == "CollectReport":
                    collect.setdefault(data.get("nodeid", ""), data)
                else:
                    tests.append(data)
    tests.sort(key=lambda d: d.get("stop") or 0.0)
    _mark_reruns(tests)
    return list(collect.values()), tests, crashes, list(seen_warnings.values()), list(profs)


def _merge_profiles(paths: list[str], out: str) -> bool:
    """Sum the `.prof` files into `out`; False when none was readable. A
    worker killed while writing leaves a torn file: skip it with a warning."""
    import pstats

    merged: Any = pstats.Stats()
    for path in paths:
        try:
            merged.add(path)
        except (OSError, EOFError, ValueError, TypeError) as e:
            print(f"rstest: warning: skipped unreadable profile {path}: {e}", file=sys.stderr)
    if not merged.stats:
        return False
    merged.dump_stats(out)
    return True


def _mark_reruns(tests: list[dict]) -> None:
    """A test the orchestrator retried (`--reruns`) arrives as one attempt per
    run of its protocol, each ending in a teardown report. A failure in any
    attempt but the last becomes `rerun`, the outcome pytest-rerunfailures
    gives it under xdist, so plugins count the test once."""
    attempts: dict[str, int] = {}
    for d in tests:
        if d.get("when") == "teardown":
            attempts[d["nodeid"]] = attempts.get(d["nodeid"], 0) + 1
    done: dict[str, int] = {}
    for d in tests:
        nodeid = d["nodeid"]
        if done.get(nodeid, 0) < attempts.get(nodeid, 0) - 1 and d.get("outcome") == "failed":
            d["outcome"] = "rerun"
        if d.get("when") == "teardown":
            done[nodeid] = done.get(nodeid, 0) + 1


def _warning_message(d: dict) -> warnings.WarningMessage:
    module, _, name = d["category"].rpartition(".")
    try:
        category = getattr(importlib.import_module(module), name)
        message = category(d["message"])
    except Exception:
        category, message = UserWarning, UserWarning(d["message"])
    return warnings.WarningMessage(message, category, d["filename"], d["lineno"])


def _crash_reports(d: dict) -> list[Any]:
    """Reports for a test whose worker died running it (or that no worker
    could run): its failed phase, then a passed teardown. xdist's controller
    sends one report with `when="???"`, which pytest-html and pytest-md drop,
    as html lists a test only once its teardown arrives."""
    from _pytest.reports import TestReport

    nodeid = d["nodeid"]
    location = (nodeid.split("::")[0], None, nodeid)
    return [
        TestReport(nodeid, location, {}, "failed", d["longrepr"], d["when"]),
        TestReport(nodeid, location, {}, "passed", None, "teardown"),
    ]


def _top(plugin: Any) -> str:
    return str(getattr(plugin, "__name__", None) or type(plugin).__module__).split(".", 1)[0]


def controller_owns(plugin: Any) -> bool:
    """A worker must not run this plugin's `pytest_configure_node`: the
    controller did, as xdist's does."""
    return bool(workerenv.get().controller_input) and _top(plugin) in CONTROLLER_PLUGINS


def load_controller_input(config: Any, worker_id: str) -> None:
    """Add the keys the controller's `pytest_configure_node` hooks set for this
    worker to its `workerinput`, before any plugin's own configure reads them."""
    path = workerenv.get().controller_input
    if not path:  # callers check first; open("") would land in the except
        return
    try:
        with open(path, encoding="utf-8") as f:
            per_worker = json.load(f)
    except (OSError, ValueError):
        return
    # One entry per gwN the run planned; a worker beyond them takes gw0's.
    keys = per_worker.get(worker_id) or per_worker.get("gw0") or {}
    for key, value in keys.items():
        config.workerinput[key] = pickle.loads(base64.b64decode(value))


class Controller:
    """The pre-run half of the controller session: run each controller
    plugin's `pytest_configure_node` once per planned worker, write what they
    set, report ready, then wait for the orchestrator. `replay` on the command
    fd means the run is over and the spool is to be replayed; EOF means over,
    nothing to replay."""

    def __init__(self, out_path: str, workers: int, ready_fd: int, command_fd: int) -> None:
        self._out_path = out_path
        self._workers = workers
        self._ready_fd = ready_fd
        self._command_fd = command_fd

    def worker_input(self, config: Any) -> dict[str, dict[str, str]]:
        from rstest_worker._internal.plugincompat import controller_keys
        from rstest_worker._internal.xdistnode import (
            _call_node_impl,
            _XdistGatewayShim,
            _XdistNodeShim,
        )

        impls = [
            impl
            for plugin in config.pluginmanager.get_plugins()
            if _top(plugin) in CONTROLLER_PLUGINS
            if (impl := getattr(plugin, "pytest_configure_node", None)) is not None
        ]
        shared = controller_keys(config)
        out: dict[str, dict[str, str]] = {}
        for i in range(self._workers):
            wid = f"gw{i}"
            node = _XdistNodeShim.__new__(_XdistNodeShim)
            node.config = config
            node.workerinput = {**shared, "workerid": wid, "workercount": self._workers}
            node.gateway = _XdistGatewayShim(wid)
            for impl in impls:
                _call_node_impl(impl, node)
            out[wid] = {
                k: base64.b64encode(pickle.dumps(v)).decode()
                for k, v in node.workerinput.items()
                if k not in ("workerid", "workercount")
            }
        return out

    def serve(self, config: Any) -> bool:
        """True when the orchestrator asks for the spool's replay."""
        tmp = self._out_path + ".tmp"
        with open(tmp, "w", encoding="utf-8") as f:
            json.dump(self.worker_input(config), f)
        os.replace(tmp, self._out_path)
        os.write(self._ready_fd, READY)
        os.close(self._ready_fd)
        command = b""
        while not command.endswith(b"\n"):
            chunk = os.read(self._command_fd, 64)
            if not chunk:
                break
            command += chunk
        return command.strip() == b"replay"


class Replay:
    """The replay session's plugin: no collection, the spool as the run.
    With a `Controller`, first the controller's pre-run half; no spool means
    only that."""

    def __init__(self, spool: str | None, controller: Controller | None = None) -> None:
        self._spool = spool
        self._controller = controller
        self._reporter: Any = None

    @pytest.hookimpl(wrapper=True)
    def pytest_cmdline_main(self, config):
        # `addopts = -n 4` must not start xdist's own controller here.
        from rstest_worker._internal.stream import StreamPlugin

        StreamPlugin._disable_xdist_distribution(config)
        return (yield)

    @pytest.hookimpl(wrapper=True)
    def pytest_load_initial_conftests(self, early_config, parser, args):
        # pytest-cov would erase the run's combined `.coverage` at start and
        # report an empty one at the end.
        ns = early_config.known_args_namespace
        if hasattr(ns, "no_cov"):
            ns.no_cov = True
        return (yield)

    @pytest.hookimpl(trylast=True)
    def pytest_configure(self, config):
        # rstest already printed the run: drop pytest's header, progress and
        # summary. The plugins' own summary lines still print (sessionfinish).
        pm = config.pluginmanager
        self._reporter = pm.get_plugin("terminalreporter")
        if self._reporter is not None:
            pm.unregister(self._reporter)

    @pytest.hookimpl(tryfirst=True)
    def pytest_collection(self, session):
        return True

    @pytest.hookimpl(tryfirst=True)
    def pytest_runtestloop(self, session):
        config = session.config
        if self._controller is not None and not self._controller.serve(config):
            return True
        if self._spool is None:
            return True
        hook = config.hook
        collect, tests, crashes, recorded, profs = load(self._spool)
        plugins = profiling_plugins(config) if profs else []
        merged = os.path.join(self._spool, "merged.prof")
        if plugins and _merge_profiles(profs, merged):
            for plugin in plugins:
                plugin.profs = [merged]  # its sessionfinish writes the rest
        session.testscollected = len({d["nodeid"] for d in tests} | {d["nodeid"] for d in crashes})
        for data in collect:
            report = hook.pytest_report_from_serializable(config=config, data=data)
            hook.pytest_collectreport(report=report)
        for data in tests:
            report = hook.pytest_report_from_serializable(config=config, data=data)
            hook.pytest_runtest_logreport(report=report)
        for data in crashes:
            for report in _crash_reports(data):
                hook.pytest_runtest_logreport(report=report)
        for d in recorded:
            location = d.get("location")
            hook.pytest_warning_recorded.call_historic(
                kwargs={
                    "warning_message": _warning_message(d),
                    "when": d["when"],
                    "nodeid": d["nodeid"],
                    "location": tuple(location) if location else None,
                }
            )
        return True

    @pytest.hookimpl(wrapper=True)
    def pytest_sessionfinish(self, session, exitstatus):
        result = yield
        if self._reporter is not None:
            session.config.hook.pytest_terminal_summary(
                terminalreporter=self._reporter, exitstatus=exitstatus, config=session.config
            )
        return result


def main(argv: list[str]) -> int:
    """`--replay-reports <spool> <pytest args...>`: the session's exit code."""
    spool, args = argv[0], argv[1:]
    # The replay's cache goes to the spool: the run's own lastfailed is
    # rstest's to write, and stepwise state must not move.
    args = [*args, "-o", f"cache_dir={os.path.join(spool, 'cache')}"]
    return int(pytest.main(args, plugins=[Replay(spool)]))


def controller_main(argv: list[str]) -> int:
    """`--controller <input file> <workers> <spool or -> <pytest args...>`."""
    out_path, workers, spool, args = argv[0], int(argv[1]), argv[2], argv[3:]
    # pytest's capture takes fds 0 and 1 over for the session: keep the
    # orchestrator's pipes on fds of our own first.
    ready_fd, command_fd = os.dup(1), os.dup(0)
    scratch = os.path.dirname(os.path.abspath(out_path))
    args = [*args, "-o", f"cache_dir={os.path.join(scratch, 'cache')}"]
    controller = Controller(out_path, workers, ready_fd, command_fd)
    return int(pytest.main(args, plugins=[Replay(None if spool == "-" else spool, controller)]))
