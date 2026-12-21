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
"""

from __future__ import annotations

import importlib
import json
import os
import sys
import warnings
from typing import Any

import pytest

ENV = "RSTEST_REPLAY_SPOOL"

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


def maybe_register(config: Any) -> None:
    """Spool this pool worker's reports when the orchestrator asked for it."""
    spool = os.environ.get(ENV)
    if not spool or os.environ.get("RSTEST_WORKER_ID") is None:
        return
    if not any(name in sys.modules for name in PLUGINS):
        return
    config.pluginmanager.register(Spool(spool, config), "rstest-report-spool")


class Spool:
    """Appends one JSON line per event, flushed, so a worker that crashes
    mid-run has already spooled every report before the crash. A respawned
    worker gets its own file (the pid differs)."""

    def __init__(self, spool: str, config: Any) -> None:
        name = f"{os.environ.get('RSTEST_WORKER_ID', 'gw')}-{os.getpid()}.jsonl"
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


def load(spool: str) -> tuple[list[dict], list[dict], list[dict], list[dict]]:
    """The spooled events, as (collect reports, test reports, crashes,
    warnings). Every pool worker collects the whole suite, so a collect report
    or a collection warning arrives once per worker: keep the first. Test
    reports are ordered by when they finished, across workers."""
    collect: dict[str, dict] = {}
    tests: list[dict] = []
    crashes: list[dict] = []
    seen_warnings: dict[str, dict] = {}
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
                elif data.get("$report_type") == "CollectReport":
                    collect.setdefault(data.get("nodeid", ""), data)
                else:
                    tests.append(data)
    tests.sort(key=lambda d: d.get("stop") or 0.0)
    _mark_reruns(tests)
    return list(collect.values()), tests, crashes, list(seen_warnings.values())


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


class Replay:
    """The replay session's plugin: no collection, the spool as the run."""

    def __init__(self, spool: str) -> None:
        self._spool = spool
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
        hook = config.hook
        collect, tests, crashes, recorded = load(self._spool)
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
