"""`RSTEST_REPLAY_SPOOL`: pool workers spool what an xdist controller would
receive; one replay session feeds it to report plugins after the run."""

from __future__ import annotations

import base64
import json
import sys
import uuid
import warnings
from typing import ClassVar

import pytest
from rstest_worker._internal import reportreplay

SRC = """
import warnings

def test_pass():
    pass

def test_fail():
    assert False

def test_warns():
    warnings.warn("careful", DeprecationWarning)
"""


class Recorder:
    """Stands in for a report plugin on the replay side."""

    def __init__(self) -> None:
        self.reports: list[tuple[str, str, str]] = []
        self.warnings: list[str] = []
        self.collected: list[str] = []
        self.finish: tuple[int, int] | None = None

    def pytest_collection_modifyitems(self, items):
        self.collected = [i.nodeid for i in items]

    def pytest_runtest_logreport(self, report):
        self.reports.append((report.nodeid.split("::")[-1], report.when, report.outcome))

    def pytest_warning_recorded(self, warning_message, when, nodeid, location):
        self.warnings.append(str(warning_message.message))

    def pytest_sessionfinish(self, session, exitstatus):
        self.finish = (int(exitstatus), session.testscollected)


class SpoolHere:
    """Registers the worker-side spool, as `maybe_register` does in a pool."""

    def __init__(self, spool) -> None:
        self._spool = str(spool)

    def pytest_configure(self, config):
        config.pluginmanager.register(reportreplay.Spool(self._spool, config), "spool")


def _worker_session(tmp_path, monkeypatch, spool):
    name = f"test_rr_{uuid.uuid4().hex[:8]}"
    (tmp_path / f"{name}.py").write_text(SRC)
    monkeypatch.syspath_prepend(str(tmp_path))
    pytest.main(
        [str(tmp_path), "-q", "-p", "no:cacheprovider", "-p", "no:randomly"],
        plugins=[SpoolHere(spool)],
    )
    sys.modules.pop(name, None)


def _replay(tmp_path, spool):
    rec = Recorder()
    pytest.main(
        [str(tmp_path), "-q", "-p", "no:cacheprovider", "-p", "no:randomly"],
        plugins=[reportreplay.Replay(str(spool)), rec],
    )
    return rec


def test_spooled_reports_replay_into_a_session_that_collects_nothing(tmp_path, monkeypatch):
    spool = tmp_path / "spool"
    spool.mkdir()
    _worker_session(tmp_path, monkeypatch, spool)
    rec = _replay(tmp_path, spool)
    assert rec.collected == []  # no collection: the spool is the run
    calls = [(n, o) for n, w, o in rec.reports if w == "call"]
    assert calls == [("test_pass", "passed"), ("test_fail", "failed"), ("test_warns", "passed")]
    assert rec.warnings == ["careful"]
    assert rec.finish == (1, 3)


def _line(kind, data):
    return json.dumps({"kind": kind, "data": data}) + "\n"


def _report(nodeid, when, outcome, stop):
    return {
        "$report_type": "TestReport",
        "nodeid": nodeid,
        "location": [nodeid.split("::")[0], 0, nodeid],
        "keywords": {},
        "outcome": outcome,
        "longrepr": "boom" if outcome == "failed" else None,
        "when": when,
        "sections": [],
        "duration": 0.0,
        "start": stop,
        "stop": stop,
        "user_properties": [],
    }


def test_load_merges_workers_by_stop_time_and_dedups_collection(tmp_path):
    collect = {
        "$report_type": "CollectReport",
        "nodeid": "t_bad.py",
        "outcome": "failed",
        "longrepr": "x",
        "result": [],
        "sections": [],
    }
    warning = {"message": "w", "category": "builtins.UserWarning", "filename": "f", "lineno": 1}
    warning.update({"when": "collect", "nodeid": "", "location": None})
    (tmp_path / "gw0-1.jsonl").write_text(
        _line("report", collect)
        + _line("warning", warning)
        + _line("report", _report("t.py::a", "call", "passed", 3.0))
        + '{"kind": "rep'  # the torn last line of a killed worker
    )
    (tmp_path / "gw1-2.jsonl").write_text(
        _line("report", collect)
        + _line("warning", warning)
        + _line("report", _report("t.py::b", "call", "passed", 1.0))
    )
    collects, tests, crashes, recorded, _ = reportreplay.load(str(tmp_path))
    assert [c["nodeid"] for c in collects] == ["t_bad.py"]
    assert [t["nodeid"] for t in tests] == ["t.py::b", "t.py::a"]
    assert crashes == []
    assert len(recorded) == 1


def test_failures_before_the_last_attempt_become_reruns(tmp_path):
    attempt = lambda outcome, t: [  # noqa: E731
        _report("t.py::a", "setup", "passed", t),
        _report("t.py::a", "call", outcome, t + 0.1),
        _report("t.py::a", "teardown", "passed", t + 0.2),
    ]
    lines = [*attempt("failed", 1.0), *attempt("failed", 2.0), *attempt("passed", 3.0)]
    (tmp_path / "gw0-1.jsonl").write_text("".join(_line("report", r) for r in lines))
    _, tests, _, _, _ = reportreplay.load(str(tmp_path))
    calls = [t["outcome"] for t in tests if t["when"] == "call"]
    assert calls == ["rerun", "rerun", "passed"]


def test_a_crashed_test_replays_as_a_failure_then_a_teardown(tmp_path):
    spool = tmp_path / "spool"
    spool.mkdir()
    (spool / "gw0-1.jsonl").write_text(_line("report", _report("t.py::ok", "call", "passed", 1.0)))
    (spool / "~crashed.jsonl").write_text(
        _line("crash", {"nodeid": "t.py::dies", "when": "call", "longrepr": "worker gw0 crashed"})
    )
    with warnings.catch_warnings():
        warnings.simplefilter("ignore")
        rec = _replay(tmp_path, spool)
    assert ("dies", "call", "failed") in rec.reports
    assert ("dies", "teardown", "passed") in rec.reports
    assert rec.finish == (1, 2)


def test_workers_spool_only_in_a_pool_with_a_report_plugin_loaded(monkeypatch, tmp_path):
    registered = []

    class Config:
        class pluginmanager:
            register = staticmethod(lambda plugin, name: registered.append(name))

    monkeypatch.setenv(reportreplay.ENV, str(tmp_path))
    monkeypatch.delenv("RSTEST_WORKER_ID", raising=False)
    monkeypatch.setitem(sys.modules, "pytest_md", object())
    reportreplay.maybe_register(Config)
    assert registered == []  # single session: the plugin writes its own file
    monkeypatch.setenv("RSTEST_WORKER_ID", "gw0")
    reportreplay.maybe_register(Config)
    assert registered == ["rstest-report-spool"]
    for name in reportreplay.PLUGINS:
        monkeypatch.delitem(sys.modules, name, raising=False)
    registered.clear()
    reportreplay.maybe_register(Config)
    assert registered == []  # Azure Pipelines run without the plugin


def _rp_plugin(started):
    """Stands in for pytest-reportportal: its configure_node pickles the
    controller's service into the node's workerinput."""
    import pickle
    import types

    def pytest_configure_node(node):
        started.append(node.gateway.id)
        node.workerinput["py_test_service"] = pickle.dumps({"launch": "L1"})

    mod = types.SimpleNamespace(
        __name__="pytest_reportportal.plugin", pytest_configure_node=pytest_configure_node
    )
    other = types.SimpleNamespace(
        __name__="pytest_randomly",
        pytest_configure_node=lambda node: started.append("randomly"),
    )

    class Config:
        class pluginmanager:
            get_plugins = staticmethod(lambda: [mod, other])

    return Config


def test_controller_hands_each_worker_its_configure_node_keys(tmp_path, monkeypatch):
    import os
    import pickle

    started: list[str] = []
    config = _rp_plugin(started)
    out = tmp_path / "workerinput.json"
    ready_r, ready_w = os.pipe()
    cmd_r, cmd_w = os.pipe()
    os.write(cmd_w, b"replay\n")
    controller = reportreplay.Controller(str(out), 2, ready_w, cmd_r)
    assert controller.serve(config) is True
    assert os.read(ready_r, 64) == reportreplay.READY
    # Only the controller plugin's hook, once per planned worker.
    assert started == ["gw0", "gw1"]

    class Worker:
        workerinput: ClassVar[dict] = {"workerid": "gw1"}

    monkeypatch.setenv(reportreplay.CONTROLLER_ENV, str(out))
    reportreplay.load_controller_input(Worker, "gw1")
    assert pickle.loads(Worker.workerinput["py_test_service"]) == {"launch": "L1"}
    # A worker past the planned count still gets the launch.
    Worker.workerinput = {}
    reportreplay.load_controller_input(Worker, "gw7")
    assert "py_test_service" in Worker.workerinput

    # EOF on the command fd: the run ended with nothing to replay.
    _, ready_w = os.pipe()
    cmd_r, cmd_w = os.pipe()
    os.close(cmd_w)
    assert reportreplay.Controller(str(out), 1, ready_w, cmd_r).serve(config) is False


def test_workers_leave_controller_plugins_configure_node_alone(monkeypatch):
    import types

    rp = types.ModuleType("pytest_reportportal.plugin")
    monkeypatch.delenv(reportreplay.CONTROLLER_ENV, raising=False)
    assert not reportreplay.controller_owns(rp)
    monkeypatch.setenv(reportreplay.CONTROLLER_ENV, "/x/workerinput.json")
    assert reportreplay.controller_owns(rp)
    assert not reportreplay.controller_owns(types.ModuleType("pytest_randomly"))


def test_controller_hands_every_worker_the_pytestrail_run(tmp_path):
    import os
    import pickle
    import types

    config = _rp_plugin([])
    config._pytestrail = types.SimpleNamespace(_config=types.SimpleNamespace(test_run=101))
    out = tmp_path / "workerinput.json"
    _, ready_w = os.pipe()
    cmd_r, cmd_w = os.pipe()
    os.close(cmd_w)
    reportreplay.Controller(str(out), 2, ready_w, cmd_r).serve(config)
    per_worker = json.loads(out.read_text())
    runs = {
        w: pickle.loads(base64.b64decode(k["pytestrail_test_run"])) for w, k in per_worker.items()
    }
    assert runs == {"gw0": 101, "gw1": 101}


def _profile(path, func):
    import cProfile

    prof = cProfile.Profile()
    prof.runcall(func)
    prof.dump_stats(str(path))


def _helper_a():
    pass


def _helper_b():
    pass


def _calls(path):
    import pstats

    stats = pstats.Stats(str(path)).stats  # ty: ignore[unresolved-attribute]
    return {f[2]: v[1] for f, v in stats.items() if f[2].startswith("_helper")}


def test_worker_profiles_are_spooled_and_merged_once(tmp_path, capsys):
    a, b, torn = (tmp_path / f"{n}.prof" for n in ("a", "b", "torn"))
    _profile(a, _helper_a)
    _profile(b, _helper_b)
    torn.write_bytes(a.read_bytes()[:40])
    spool = tmp_path / "spool"
    spool.mkdir()
    profs = reportreplay._SpooledProfs(reportreplay.Spool(str(spool), None))
    for path in (a, b, a, torn):  # `a` twice: a rerun overwrote its file
        profs.append(str(path))
    assert not profs  # the worker's plugin has nothing to combine

    *_, paths = reportreplay.load(str(spool))
    assert paths == [str(a), str(b), str(torn)]
    out = tmp_path / "merged.prof"
    assert reportreplay._merge_profiles(paths, str(out))
    assert _calls(out) == {"_helper_a": 1, "_helper_b": 1}
    assert f"skipped unreadable profile {torn}" in capsys.readouterr().err
    assert not reportreplay._merge_profiles([str(torn)], str(tmp_path / "none.prof"))
