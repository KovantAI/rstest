"""Unit tests for StreamPlugin seams not covered by the leakcheck/timeout
suites: cmdline_main, xdist node-hook plumbing, warning aggregation,
sessionfinish emission, the doctor fixture timer, and report payloads."""

from __future__ import annotations

import contextlib
import os
import sys
import time
import warnings
from types import SimpleNamespace
from typing import Any, cast

import pytest
from rstest_worker._internal import fixtureprofile, stream, xdistnode
from rstest_worker._internal.plugincompat import PROVISIONED_KEYS
from rstest_worker._internal.stream import StreamPlugin


class FakeConn:
    def __init__(self) -> None:
        self.sent: list[tuple[str, Any]] = []

    def send(self, kind: str, payload: Any) -> None:
        self.sent.append((kind, payload))

    hold = send


def _plugin() -> StreamPlugin:
    return StreamPlugin(FakeConn())


def mk_report(
    when,
    outcome,
    *,
    nodeid="t.py::a",
    failed=False,
    skipped=False,
    longreprtext="",
    longrepr=None,
    sections=None,
    location=("t.py", 1, "a"),
):
    return SimpleNamespace(
        nodeid=nodeid,
        when=when,
        outcome=outcome,
        duration=0.0,
        longreprtext=longreprtext,
        longrepr=longrepr,
        failed=failed,
        skipped=skipped,
        sections=sections or [],
        location=location,
    )


# ── pytest_cmdline_main: rerunfailures + xdist neutralization ──────────────


def _run_cmdline_main(config: Any, result: Any = 0) -> Any:
    """Drive the wrapper: run its pre-yield part, then hand back `result` as
    the inner impls' outcome and return what the wrapper passes through."""
    gen = _plugin().pytest_cmdline_main(config)
    next(gen)
    try:
        gen.send(result)
    except StopIteration as stop:
        return stop.value
    raise AssertionError("wrapper yielded twice")


def _fd(**kw: Any) -> SimpleNamespace:
    """A fake FixtureDef: the attributes the timing hook reads, plus `kw`."""
    kw.setdefault("baseid", "")
    kw.setdefault("addfinalizer", lambda fin: None)
    return SimpleNamespace(**kw)


def _xdist_config(**option: Any) -> SimpleNamespace:
    return SimpleNamespace(option=SimpleNamespace(**option))


def test_cmdline_main_neutralizes_rerunfailures_in_worker(monkeypatch):
    seen: list[Any] = []
    monkeypatch.setattr(stream, "_neutralize_rerunfailures", lambda c: seen.append(c))
    monkeypatch.setenv("RSTEST_WORKER_ID", "gw0")
    config = _xdist_config()
    assert _run_cmdline_main(config, result=3) == 3
    assert seen == [config]


def test_cmdline_main_noop_outside_worker(monkeypatch):
    seen: list[Any] = []
    monkeypatch.setattr(stream, "_neutralize_rerunfailures", lambda c: seen.append(c))
    monkeypatch.delenv("RSTEST_WORKER_ID", raising=False)
    _run_cmdline_main(_xdist_config())
    assert seen == []


def test_cmdline_main_disables_xdist_distribution_before_xdist_sees_it(monkeypatch):
    # `addopts = -n 4 --dist loadgroup` with pytest-xdist installed: xdist's own
    # tryfirst cmdline_main would raise on --pdb, so the wrapper zeroes these
    # before any impl runs, in the pool and in single sessions alike.
    monkeypatch.delenv("RSTEST_WORKER_ID", raising=False)
    config = _xdist_config(numprocesses=4, dist="loadgroup", distload=True)
    _run_cmdline_main(config)
    assert config.option.numprocesses == 0
    assert config.option.dist == "no"
    assert config.option.distload is False


def test_cmdline_main_without_xdist_options_is_harmless(monkeypatch):
    monkeypatch.delenv("RSTEST_WORKER_ID", raising=False)
    config = _xdist_config()
    _run_cmdline_main(config)
    assert vars(config.option) == {}


def test_cmdline_main_switches_off_looponfail(monkeypatch):
    # `--looponfail` from ini addopts: xdist's cmdline_main would loop forever,
    # so it is off before xdist reads it, in the pool and at -n 0 alike.
    monkeypatch.setattr(stream, "_neutralize_rerunfailures", lambda c: None)
    for worker_id in ("gw0", None):
        if worker_id is None:
            monkeypatch.delenv("RSTEST_WORKER_ID", raising=False)
        else:
            monkeypatch.setenv("RSTEST_WORKER_ID", worker_id)
        config = _xdist_config(looponfail=True)
        assert _run_cmdline_main(config, result=0) == 0
        assert config.option.looponfail is False


# ── pytest_load_initial_conftests: pytest-cov erase race ────────────────────


def _cov_append_during_hook(worker_id, monkeypatch, *, cov_source=".", cov_append=False):
    """cov_append as pytest-cov's impl sees it inside the wrapper, and after."""
    if worker_id is None:
        monkeypatch.delenv("RSTEST_WORKER_ID", raising=False)
    else:
        monkeypatch.setenv("RSTEST_WORKER_ID", worker_id)
    ns = SimpleNamespace(cov_source=cov_source, cov_append=cov_append)
    gen = _plugin().pytest_load_initial_conftests(
        SimpleNamespace(known_args_namespace=ns), None, []
    )
    next(gen)
    during = ns.cov_append
    with contextlib.suppress(StopIteration):
        gen.send(None)
    return during, ns.cov_append


def test_load_initial_conftests_non_first_worker_skips_cov_erase(monkeypatch):
    assert _cov_append_during_hook("gw1", monkeypatch) == (True, False)


def test_load_initial_conftests_gw0_still_erases(monkeypatch):
    assert _cov_append_during_hook("gw0", monkeypatch) == (False, False)


def test_load_initial_conftests_noop_outside_worker(monkeypatch):
    assert _cov_append_during_hook(None, monkeypatch) == (False, False)


def test_load_initial_conftests_noop_without_cov(monkeypatch):
    assert _cov_append_during_hook("gw1", monkeypatch, cov_source=None) == (False, False)


def test_load_initial_conftests_keeps_user_cov_append(monkeypatch):
    assert _cov_append_during_hook("gw1", monkeypatch, cov_append=True) == (True, True)


# ── worker_id / testrun_uid native fixtures ─────────────────────────────────


def _fixture_fn(name):
    """The function pytest registers for one of the plugin's fixtures."""
    return getattr(_plugin(), name)._get_wrapped_function()


@pytest.mark.parametrize("name", ["worker_id", "testrun_uid"])
def test_identity_fixtures_are_not_instance_methods(name):
    # pytest warns on a session fixture bound to an instance, which `-W error`
    # turns into an error in every test that requests it.
    assert not hasattr(_fixture_fn(name), "__self__")


def test_worker_id_returns_workerid_from_workerinput():
    request = SimpleNamespace(config=SimpleNamespace(workerinput={"workerid": "gw3"}))
    assert _fixture_fn("worker_id")(request) == "gw3"


def test_worker_id_falls_back_to_master_without_workerinput():
    request = SimpleNamespace(config=SimpleNamespace())  # no workerinput attr
    assert _fixture_fn("worker_id")(request) == "master"


def test_worker_id_is_master_in_one_worker_pool():
    # --reruns below -n 2 runs a one-worker pool that still builds workerinput.
    request = SimpleNamespace(
        config=SimpleNamespace(workerinput={"workerid": "gw0", "workercount": 1})
    )
    assert _fixture_fn("worker_id")(request) == "master"


def test_testrun_uid_returns_uid_from_workerinput():
    request = SimpleNamespace(config=SimpleNamespace(workerinput={"testrun_uid": "abc123"}))
    assert _fixture_fn("testrun_uid")(request) == "abc123"


def test_testrun_uid_is_fresh_in_one_worker_pool():
    request = SimpleNamespace(
        config=SimpleNamespace(workerinput={"testrun_uid": "abc123", "workercount": 1})
    )
    uid = _fixture_fn("testrun_uid")(request)
    assert uid != "abc123" and len(uid) == 32


def test_testrun_uid_generates_fresh_hex_without_workerinput():
    request = SimpleNamespace(config=SimpleNamespace())  # no workerinput attr
    uid = _fixture_fn("testrun_uid")(request)
    assert len(uid) == 32 and int(uid, 16) >= 0  # valid uuid4 hex
    # fresh each call
    assert uid != _fixture_fn("testrun_uid")(request)


def test_build_workerinput_exposes_run_uid_under_both_spellings(monkeypatch):
    # xdist's `testrun_uid` fixture reads workerinput["testrunuid"] and xdist
    # workers export PYTEST_XDIST_TESTRUNUID; both must carry the run uid.
    monkeypatch.setenv("RSTEST_WORKER_COUNT", "4")
    monkeypatch.setenv("RSTEST_RUN_UID", "abc123")
    monkeypatch.setenv("PYTEST_XDIST_TESTRUNUID", "inherited")
    monkeypatch.setenv("PYTEST_XDIST_WORKER", "gw9")
    monkeypatch.setenv("PYTEST_XDIST_WORKER_COUNT", "99")
    config = _WiConfig()
    StreamPlugin._build_workerinput(config, "gw1")
    assert config.workerinput is not None
    assert config.workerinput["testrunuid"] == "abc123"
    assert config.workerinput["testrun_uid"] == "abc123"
    import os

    assert os.environ["PYTEST_XDIST_TESTRUNUID"] == "abc123"


def _fdef(func):
    """Minimal FixtureDef stand-in: only `func` matters to the reorder."""
    return SimpleNamespace(func=func)


def _bound(p, name):
    """The bound method pytest's parsefactories stores as FixtureDef.func."""
    return getattr(p, name)._get_wrapped_function()


def _session_with_defs(node2defs_by_name):
    # pytest 9.2: name -> {defining node: defs, newest (winning) first}.
    fm = SimpleNamespace(_arg2node2fixturedefs=node2defs_by_name)
    return SimpleNamespace(_fixturemanager=fm)


def test_identity_fixtures_moved_after_other_global_plugins():
    # rstest's plugin registers before setuptools plugins, so xdist's global
    # `worker_id` is the newer one on the session node and would win. The
    # trylast sessionstart hook must make ours the newest there.
    p = _plugin()
    ours_wid, ours_uid = _fdef(_bound(p, "worker_id")), _fdef(_bound(p, "testrun_uid"))
    xdist_wid, xdist_uid = _fdef(lambda request: "gw0"), _fdef(lambda request: "x")
    defs = {
        "worker_id": {"session": [xdist_wid, ours_wid]},
        "testrun_uid": {"session": [xdist_uid, ours_uid]},
    }
    p.pytest_sessionstart_identity_fixtures(_session_with_defs(defs))
    assert defs["worker_id"]["session"] == [ours_wid, xdist_wid]
    assert defs["testrun_uid"]["session"] == [ours_uid, xdist_uid]


def test_identity_fixtures_still_yield_to_conftest_override():
    # A conftest/module-level override sits on a deeper node, which pytest
    # treats as more specific: it must stay untouched and keep winning.
    p = _plugin()
    ours = _fdef(_bound(p, "worker_id"))
    xdist = _fdef(lambda request: "gw0")
    conftest = _fdef(lambda request: "mine")
    defs = {"worker_id": {"session": [xdist, ours], "tests": [conftest]}}
    p.pytest_sessionstart_identity_fixtures(_session_with_defs(defs))
    assert defs["worker_id"] == {"session": [ours, xdist], "tests": [conftest]}


def test_identity_fixtures_reorder_tolerates_missing_state():
    p = _plugin()
    p.pytest_sessionstart_identity_fixtures(SimpleNamespace())  # no fixture manager
    defs = {"worker_id": {"session": [_fdef(lambda request: "x")]}}
    p.pytest_sessionstart_identity_fixtures(_session_with_defs(defs))  # none of ours
    assert len(defs["worker_id"]["session"]) == 1


class _FakeXdistPlugin:
    """Mirrors pytest-xdist's fixtures: identity whenever `workerinput` exists,
    uid from workerinput["testrunuid"]. Its pytest_configure stands in for the
    `--reruns` one-worker pool, which builds workerinput with workercount 1."""

    def pytest_configure(self, config):
        config.workerinput = {
            "workerid": "gw0",
            "workercount": 1,
            "testrunuid": "pooluid",
            "testrun_uid": "pooluid",
        }

    @pytest.fixture(scope="session")
    def worker_id(self, request):
        if hasattr(request.config, "workerinput"):
            return request.config.workerinput["workerid"]
        return "master"

    @pytest.fixture(scope="session")
    def testrun_uid(self, request):
        if hasattr(request.config, "workerinput"):
            return request.config.workerinput["testrunuid"]
        return "fresh"


def test_identity_fixtures_win_over_xdist_in_real_session(tmp_path, monkeypatch):
    # End to end through a real pytest session: the xdist-like plugin is
    # registered after StreamPlugin (as setuptools plugins are), yet the test
    # sees rstest's single-worker answer.
    monkeypatch.delenv("RSTEST_WORKER_ID", raising=False)
    monkeypatch.chdir(tmp_path)
    (tmp_path / "test_ids.py").write_text(
        "def test_ids(worker_id, testrun_uid):\n"
        "    assert worker_id == 'master'\n"
        "    assert testrun_uid != 'pooluid' and len(testrun_uid) == 32\n"
    )
    rc = pytest.main(
        ["-q", "-p", "no:cacheprovider", str(tmp_path / "test_ids.py")],
        plugins=[_plugin(), _FakeXdistPlugin()],
    )
    assert rc == 0


# ── _call_configure_node / plugin_registered ───────────────────────────────


def test_call_configure_node_invokes_once_and_marks(monkeypatch):
    monkeypatch.setattr(xdistnode, "_is_dist_internal", lambda pl: False)
    p = _plugin()
    p._xdist_node = SimpleNamespace()  # truthy shim
    seen: list[Any] = []
    plugin = SimpleNamespace(pytest_configure_node=lambda node: seen.append(node))

    p._call_configure_node(plugin)
    assert seen == [p._xdist_node]
    assert id(plugin) in p._node_configured

    p._call_configure_node(plugin)  # already configured -> skipped
    assert len(seen) == 1


def test_call_configure_node_skips_without_shim():
    p = _plugin()  # _xdist_node is None
    plugin = SimpleNamespace(pytest_configure_node=lambda node: pytest.fail("called"))
    p._call_configure_node(plugin)  # returns early, no call


def test_call_configure_node_skips_plugin_without_hook(monkeypatch):
    monkeypatch.setattr(xdistnode, "_is_dist_internal", lambda pl: False)
    p = _plugin()
    p._xdist_node = SimpleNamespace()
    p._call_configure_node(SimpleNamespace())  # no pytest_configure_node attr


def test_call_configure_node_lenient_swallows_error(monkeypatch):
    monkeypatch.setattr(xdistnode, "_is_dist_internal", lambda pl: False)
    p = _plugin()
    p._xdist_node = SimpleNamespace()

    def boom(node):
        raise RuntimeError("state not ready")

    plugin = SimpleNamespace(pytest_configure_node=boom)
    p._call_configure_node(plugin, lenient=True)  # swallowed
    assert id(plugin) not in p._node_configured
    with pytest.raises(RuntimeError):  # strict re-raises
        p._call_configure_node(plugin)


def test_call_configure_node_lenient_may_add_but_not_clobber_workerinput(monkeypatch):
    # pytest-randomly's XdistHooks copies its unresolved "default" seed over the
    # one rstest broadcast when called at registration time; that write must
    # be undone and the hook retried at sessionstart. New keys (sqlalchemy's
    # follower_ident) are kept.
    monkeypatch.setattr(xdistnode, "_is_dist_internal", lambda pl: False)
    p = _plugin()
    p._xdist_node = SimpleNamespace(workerinput={"randomly_seed": 1234})

    def hook(node):
        node.workerinput["randomly_seed"] = "default"
        node.workerinput["follower_ident"] = "test_gw0"

    plugin = SimpleNamespace(pytest_configure_node=hook)
    p._call_configure_node(plugin, lenient=True)
    assert p._xdist_node.workerinput == {"randomly_seed": 1234, "follower_ident": "test_gw0"}
    assert id(plugin) not in p._node_configured  # retried at sessionstart

    p._call_configure_node(plugin)  # strict: the hook's write stands
    assert p._xdist_node.workerinput["randomly_seed"] == "default"
    assert id(plugin) in p._node_configured


def test_call_configure_node_lenient_marks_hook_that_only_adds(monkeypatch):
    monkeypatch.setattr(xdistnode, "_is_dist_internal", lambda pl: False)
    p = _plugin()
    p._xdist_node = SimpleNamespace(workerinput={"workerid": "gw0"})
    plugin = SimpleNamespace(
        pytest_configure_node=lambda node: node.workerinput.update(follower_ident="x")
    )
    p._call_configure_node(plugin, lenient=True)
    assert id(plugin) in p._node_configured


def test_plugin_registered_defers_to_configure_node(monkeypatch):
    p = _plugin()
    seen: list[Any] = []
    monkeypatch.setattr(
        p, "_call_configure_node", lambda pl, lenient=False: seen.append((pl, lenient))
    )
    plugin = object()
    p.pytest_plugin_registered(plugin, manager=None)
    assert seen == [(plugin, True)]


# ── _call_node_hooks / run_foreign_node_down ───────────────────────────────


def test_call_node_hooks_noop_without_shim():
    p = _plugin()  # _xdist_node None
    config = SimpleNamespace(pluginmanager=SimpleNamespace(get_plugins=lambda: [1 / 0]))
    p._call_node_hooks(config, "pytest_testnodeready")  # returns before touching plugins


def test_call_node_hooks_invokes_local_hook(monkeypatch):
    monkeypatch.setattr(xdistnode, "_is_dist_internal", lambda pl: False)
    p = _plugin()
    p._xdist_node = SimpleNamespace(workerid="gw0")
    seen: list[Any] = []
    plugin = SimpleNamespace(pytest_testnodeready=lambda node: seen.append(node))
    config = SimpleNamespace(pluginmanager=SimpleNamespace(get_plugins=lambda: [plugin]))
    p._call_node_hooks(config, "pytest_testnodeready")
    assert seen == [p._xdist_node]


def test_run_foreign_node_down_calls_testnodedown(monkeypatch):
    monkeypatch.setattr(xdistnode, "_is_dist_internal", lambda pl: False)
    p = _plugin()
    seen: list[Any] = []
    plugin = SimpleNamespace(
        pytest_testnodedown=lambda node, error=None: seen.append((node.workerinput, error))
    )
    config = SimpleNamespace(pluginmanager=SimpleNamespace(get_plugins=lambda: [plugin]))
    p.run_foreign_node_down(config, {"workerinput": {"workerid": "gw3"}, "error": "boom"})
    assert seen == [({"workerid": "gw3"}, "boom")]


def test_run_foreign_node_down_swallows_hook_error(monkeypatch):
    monkeypatch.setattr(xdistnode, "_is_dist_internal", lambda pl: False)
    p = _plugin()

    def boom(node, error=None):
        raise RuntimeError("dead sibling hook blew up")

    plugin = SimpleNamespace(pytest_testnodedown=boom)
    config = SimpleNamespace(pluginmanager=SimpleNamespace(get_plugins=lambda: [plugin]))
    # Must not propagate (cleanup for a dead sibling can't poison this worker).
    p.run_foreign_node_down(config, {"workerinput": {}, "error": None})


def test_run_foreign_node_down_skips_dist_internal(monkeypatch):
    monkeypatch.setattr(xdistnode, "_is_dist_internal", lambda pl: True)
    p = _plugin()
    plugin = SimpleNamespace(pytest_testnodedown=lambda node, error=None: pytest.fail("called"))
    config = SimpleNamespace(pluginmanager=SimpleNamespace(get_plugins=lambda: [plugin]))
    p.run_foreign_node_down(config, {"workerinput": {}})  # skipped, no call


def test_sweep_configure_node_retries_all_plugins(monkeypatch):
    p = _plugin()
    plugin = object()
    p._xdist_node = SimpleNamespace(
        config=SimpleNamespace(pluginmanager=SimpleNamespace(get_plugins=lambda: [plugin]))
    )
    seen: list[Any] = []
    monkeypatch.setattr(p, "_call_configure_node", lambda pl: seen.append(pl))
    p._sweep_configure_node()
    assert seen == [plugin]  # strict retry of each plugin


def test_sweep_configure_node_noop_without_shim():
    p = _plugin()  # _xdist_node None
    p._sweep_configure_node()  # returns early, no crash


# ── pytest_sessionstart: node_input snapshot for crash cleanup ─────────────


def test_sessionstart_ships_node_input_snapshot(monkeypatch):
    monkeypatch.delenv("RSTEST_WORKER_ID", raising=False)
    p = _plugin()
    monkeypatch.setattr(p, "_sweep_configure_node", lambda: None)
    monkeypatch.setattr(p, "_call_node_hooks", lambda *a, **k: None)
    p._xdist_node = SimpleNamespace(workerinput={"workerid": "gw0", "workercount": 4})
    session = SimpleNamespace(config=SimpleNamespace(cache=None))
    p.pytest_sessionstart(session)
    node_inputs = [pl for k, pl in p._conn.sent if k == "node_input"]
    assert node_inputs == [{"workerinput": {"workerid": "gw0", "workercount": 4}}]


# ── _build_workerinput: dead-master-path seed coverage (no-xdist) ───────────


class _WiConfig:
    """Minimal config for _build_workerinput: settable workerinput/workeroutput
    plus getoption (consumed by _random_order_seed)."""

    def __init__(self):
        self.workerinput = None
        self.workeroutput = None

    def getoption(self, name):
        return None


# Keys in PROVISIONED_KEYS that another mechanism owns, not _build_workerinput.
_OTHER_MECHANISM_KEYS = frozenset(
    {"server_port", "mypy_config_stash_serialized", "follower_ident", "sock_port", "statusdb_token"}
)


def test_build_workerinput_seeds_exactly_the_provisioned_keys(monkeypatch):
    # Two-way guard on the dead-master-path key list: every key the detector
    # treats as provisioned really is seeded (no-xdist KeyError otherwise), and
    # every seeded key is known to the detector (else it flags a safe read).
    monkeypatch.setenv("RSTEST_WORKER_COUNT", "4")
    monkeypatch.setenv("RSTEST_RUN_UID", "abc123")
    config = _WiConfig()
    StreamPlugin._build_workerinput(config, "gw0")
    assert config.workerinput is not None
    assert set(config.workerinput) == PROVISIONED_KEYS - _OTHER_MECHANISM_KEYS
    # workeroutput must exist too — plugins (pytest-cov) write into it.
    assert config.workeroutput == {}


# ── pytest_warning_recorded: aggregation ───────────────────────────────────


def _warning(message, category=DeprecationWarning, filename="f.py", lineno=5, line=None):
    return warnings.WarningMessage(message, category, filename, lineno, line=line)


def test_warning_recorded_aggregates_duplicates():
    p = _plugin()
    wm = _warning("deprecated thing", line="old_api()")
    p.pytest_warning_recorded(wm, "runtest", "t.py::a", ("f.py", 5, ""))
    p.pytest_warning_recorded(wm, "runtest", "t.py::a", ("f.py", 5, ""))
    assert list(p._warnings.values()) == [2]  # same key -> counted twice
    (key,) = p._warnings
    # pytest's summary location (the nodeid) and text (with the source line).
    assert key == (
        "runtest",
        "DeprecationWarning",
        "deprecated thing",
        "f.py",
        5,
        "t.py::a",
        "f.py:5: DeprecationWarning: deprecated thing\n  old_api()\n",
    )


def test_warning_recorded_outside_a_test_is_located_by_file(tmp_path):
    p = _plugin()
    p._config = SimpleNamespace(invocation_params=SimpleNamespace(dir=tmp_path))
    wm = _warning("at import", filename=str(tmp_path / "pkg" / "m.py"), lineno=2)
    p.pytest_warning_recorded(wm, "collect", "", None)
    (key,) = p._warnings
    assert key[5] == "pkg/m.py:2"  # relative to the invocation dir, as pytest


def test_warning_recorded_uses_message_type_for_nonstring():
    p = _plugin()

    class MyWarning(Warning):
        pass

    wm = _warning(MyWarning("x"), category=Warning, filename="g.py", lineno=1)
    p.pytest_warning_recorded(wm, "collect", "t.py", ("g.py", 1, ""))
    (key,) = p._warnings
    assert key[1] == "MyWarning"  # type(message).__name__, not category


# ── pytest_sessionfinish: warnings + doctor fixtures emission ───────────────


def test_sessionfinish_emits_warnings():
    p = _plugin()  # _xdist_node None -> node hooks are a no-op
    p._warnings = {("runtest", "UserWarning", "msg", "f.py", 3, "t.py::a", "f.py:3: msg\n"): 4}
    p.pytest_sessionfinish(session=SimpleNamespace(config=SimpleNamespace()), exitstatus=0)
    kinds = {k for k, _ in p._conn.sent}
    assert "warnings" in kinds
    entries = next(pl for k, pl in p._conn.sent if k == "warnings")["entries"]
    assert entries == [
        {
            "when": "runtest",
            "category": "UserWarning",
            "message": "msg",
            "filename": "f.py",
            "lineno": 3,
            "count": 4,
            "location": "t.py::a",
            "text": "f.py:3: msg\n",
        }
    ]


@pytest.mark.parametrize("fails", [False, True])
def test_sessionfinish_records_the_warm_manifest(monkeypatch, fails):
    # Best-effort: a record() that raises leaves no manifest, never a failure.
    from rstest_worker._internal import warm

    monkeypatch.setenv("RSTEST_WARM_RECORD", "1")
    monkeypatch.setattr(warm, "recorded", "stale")

    def record(session):
        if fails:
            raise RuntimeError("boom")
        return ["app"]

    monkeypatch.setattr(warm, "record", record)
    _plugin().pytest_sessionfinish(session=SimpleNamespace(config=SimpleNamespace()), exitstatus=0)
    assert warm.recorded == (None if fails else ["app"])


def test_sessionfinish_emits_doctor_fixtures(monkeypatch):
    monkeypatch.setenv("RSTEST_DOCTOR", "1")
    p = _plugin()  # _doctor read from env at init
    # [count, secs, all_constant, first_fingerprint]; session scope is never a
    # promotion candidate, so `constant` in the payload is False regardless.
    p._fixtures = {("db", "session"): [3, 1.23456, True, "fp"]}
    p.pytest_sessionfinish(session=SimpleNamespace(config=SimpleNamespace()), exitstatus=0)
    fixtures = next(pl for k, pl in p._conn.sent if k == "doctor_fixtures")["fixtures"]
    assert fixtures == [
        {
            "name": "db",
            "scope": "session",
            "count": 3,
            "total": 1.2346,
            "constant": False,
            "repeated": False,
            "redundant": 0.0,
            "fingerprint": None,
        }
    ]


def test_sessionfinish_drops_unfinished_fingerprint(monkeypatch):
    monkeypatch.setenv("RSTEST_DOCTOR", "1")
    p = _plugin()
    # A setup interrupted before fingerprinting leaves the _UNSET sentinel.
    p._fixtures[("cfg", "function")] = [1, 0.1, True, fixtureprofile._UNSET]
    p.pytest_sessionfinish(session=SimpleNamespace(config=SimpleNamespace()), exitstatus=0)
    (stat,) = next(pl for k, pl in p._conn.sent if k == "doctor_fixtures")["fixtures"]
    assert stat["constant"] is False and stat["fingerprint"] is None


def test_sessionfinish_flags_constant_function_fixture(monkeypatch):
    monkeypatch.setenv("RSTEST_DOCTOR", "1")
    p = _plugin()
    # function scope, ran twice, value-constant => promotion candidate.
    p._fixtures = {
        ("cfg", "function"): [4, 2.0, True, "fp"],
        ("varies", "function"): [2, 0.5, False, "fp"],  # value changed => not
        # One call is "no evidence against": reported constant so it can't veto
        # the cross-worker merge, but not `repeated`, so it is no evidence for.
        ("once", "function"): [1, 0.5, True, "fp"],
    }
    p.pytest_sessionfinish(session=SimpleNamespace(config=SimpleNamespace()), exitstatus=0)
    fixtures = next(pl for k, pl in p._conn.sent if k == "doctor_fixtures")["fixtures"]
    got = {
        f["name"]: (f["constant"], f["repeated"], f["redundant"], f["fingerprint"])
        for f in fixtures
    }
    # cfg: 4 calls, mean 0.5s => 3 redundant setups = 1.5s. The fingerprint
    # ships only for constant fixtures, for the CLI's cross-worker check.
    assert got == {
        "cfg": (True, True, 1.5, "fp"),
        "varies": (False, False, 0.0, None),
        "once": (True, False, 0.0, "fp"),
    }


def test_sessionfinish_quiet_when_nothing_to_report():
    p = _plugin()
    p.pytest_sessionfinish(session=SimpleNamespace(config=SimpleNamespace()), exitstatus=0)
    assert p._conn.sent == []  # no warnings, doctor off -> nothing sent


# ── _fixture_fingerprint: scope-promotion value comparison ─────────────────


@pytest.mark.parametrize(
    "value",
    ["prod", b"k", 7, 1.5, True, 2j, ("a", 1, None), frozenset({1, 2}), ((1,), frozenset())],
)
def test_fixture_fingerprint_accepts_immutable_builtins(value):
    fp = fixtureprofile._fixture_fingerprint(value)
    assert fp is not None
    assert fp == fixtureprofile._fixture_fingerprint(value)


def test_fixture_fingerprint_distinguishes_values_and_types():
    fp = fixtureprofile._fixture_fingerprint
    assert fp(("a", 1)) != fp(("a", 2))
    # Equal-comparing values of different types are different values.
    assert len({fp(1), fp(1.0), fp(True)}) == 3


def test_fixture_fingerprint_frozenset_ignores_iteration_order():
    a = frozenset(["x", "y", "z"])
    b = frozenset(["z", "y", "x"])
    assert fixtureprofile._fixture_fingerprint(a) == fixtureprofile._fixture_fingerprint(b)


class _Settings:
    def __repr__(self) -> str:
        return "Settings(mode='prod')"


class _Str(str):
    pass


@pytest.mark.parametrize(
    "value",
    [
        None,  # side-effect-only fixtures return None every call
        [],  # fresh mutable containers look identical but must not be shared
        {},
        {"k": 1},
        set(),
        bytearray(b"x"),
        _Settings(),  # user objects: repr proves nothing and runs user code
        _Str("prod"),  # subclasses may override behaviour
        ("a", []),  # immutable shell around a mutable
        object(),
    ],
)
def test_fixture_fingerprint_rejects_everything_else(value):
    assert fixtureprofile._fixture_fingerprint(value) is None


def test_fixture_fingerprint_never_calls_user_repr():
    class Loud:
        def __repr__(self) -> str:
            pytest.fail("repr must not run")

    from unittest import mock

    assert fixtureprofile._fixture_fingerprint(Loud()) is None
    assert fixtureprofile._fixture_fingerprint(("a", Loud())) is None
    assert fixtureprofile._fixture_fingerprint(mock.MagicMock()) is None


def test_fixture_fingerprint_caps_walked_items(monkeypatch):
    monkeypatch.setattr(fixtureprofile, "_FP_MAX_ITEMS", 3)
    assert fixtureprofile._fixture_fingerprint((1, 2, 3)) is not None
    assert fixtureprofile._fixture_fingerprint((1, 2, 3, 4)) is None
    assert fixtureprofile._fixture_fingerprint(((1, 2), (3, 4))) is None  # nested items count


def test_fixture_fingerprint_rejects_int_past_str_digit_limit():
    # 3.11+ caps int->str conversion; repr raises ValueError past the limit.
    if not getattr(sys, "get_int_max_str_digits", lambda: 0)():
        pytest.skip("no int str-digit limit (pre-3.11, or disabled)")
    huge = 10 ** (sys.get_int_max_str_digits() + 1)
    assert fixtureprofile._fixture_fingerprint(huge) is None
    assert fixtureprofile._fixture_fingerprint((1, huge)) is None


def test_fixture_fingerprint_survives_deep_nesting():
    v: tuple = ()
    for _ in range(5000):
        v = (v,)
    assert fixtureprofile._fixture_fingerprint(v) is None


# ── pytest_fixture_setup: doctor timing wrapper ────────────────────────────


def test_fixture_setup_records_under_doctor(monkeypatch):
    monkeypatch.setenv("RSTEST_DOCTOR", "1")
    p = _plugin()
    fd = _fd(argname="db", scope="function")
    gen = p.pytest_fixture_setup(fd, request=None)
    assert next(gen) is None  # wrapper yields to the real setup
    with pytest.raises(StopIteration):
        gen.send("result")
    count, total, _const, _fp = p._fixtures[("db", "function")]
    assert count == 1 and total >= 0.0


def test_fixture_setup_tracks_constant_value(monkeypatch):
    monkeypatch.setenv("RSTEST_DOCTOR", "1")
    p = _plugin()
    # Two setups returning the SAME value (via cached_result) keep all_constant.
    for _ in range(2):
        fd = _fd(argname="cfg", scope="function", cached_result=(42, 0, None))
        gen = p.pytest_fixture_setup(fd, request=None)
        next(gen)
        with pytest.raises(StopIteration):
            gen.send(42)
    count, _total, const, _fp = p._fixtures[("cfg", "function")]
    assert count == 2 and const is True

    # A differing value on the second call clears the flag.
    for val in (1, 2):
        fd = _fd(argname="rnd", scope="function", cached_result=(val, 0, None))
        gen = p.pytest_fixture_setup(fd, request=None)
        next(gen)
        with pytest.raises(StopIteration):
            gen.send(val)
    assert p._fixtures[("rnd", "function")][2] is False


def test_fixture_setup_yield_fixture_is_not_constant(monkeypatch):
    monkeypatch.setenv("RSTEST_DOCTOR", "1")
    p = _plugin()

    def gen_fixture():
        yield 42

    async def agen_fixture():
        yield 42

    # Same value every call, but a yield fixture's teardown may do per-test
    # work, so neither sync nor async generator fixtures are candidates.
    for name, func in (("sync", gen_fixture), ("async", agen_fixture)):
        for _ in range(2):
            fd = _fd(argname=name, scope="function", func=func, cached_result=(42, 0, None))
            gen = p.pytest_fixture_setup(fd, request=None)
            next(gen)
            with pytest.raises(StopIteration):
                gen.send(42)
        assert p._fixtures[(name, "function")][2] is False, name


def test_fixture_setup_parametrize_pseudo_fixture_is_not_constant(monkeypatch):
    from _pytest.python import get_direct_param_fixture_func

    monkeypatch.setenv("RSTEST_DOCTOR", "1")
    p = _plugin()
    # `@pytest.mark.parametrize("backend", ["sqlite"])` is served by a synthetic
    # function-scoped fixturedef; same value every call, nothing to promote.
    for _ in range(2):
        fd = _fd(
            argname="backend",
            scope="function",
            func=get_direct_param_fixture_func,
            cached_result=("sqlite", 0, None),
        )
        gen = p.pytest_fixture_setup(fd, request=None)
        next(gen)
        with pytest.raises(StopIteration):
            gen.send("sqlite")
    assert p._fixtures[("backend", "function")][2] is False


def _run_setup(p, fd, request=None, register_finalizer=False):
    gen = p.pytest_fixture_setup(fd, request=request)
    next(gen)
    if register_finalizer:
        fd._finalizers.append(lambda: None)  # what request.addfinalizer does
    with pytest.raises(StopIteration):
        gen.send(fd.cached_result[0])


def test_fixture_setup_addfinalizer_fixture_is_not_constant(monkeypatch):
    monkeypatch.setenv("RSTEST_DOCTOR", "1")
    p = _plugin()
    # `request.addfinalizer(rollback); return "ready"`: same value, but the
    # per-test teardown would become once-per-worker if promoted.
    for _ in range(2):
        fd = _fd(argname="txn", scope="function", cached_result=("ready", 0, None), _finalizers=[])
        _run_setup(p, fd, register_finalizer=True)
    assert p._fixtures[("txn", "function")][2] is False


def test_fixture_setup_without_new_finalizer_stays_constant(monkeypatch):
    monkeypatch.setenv("RSTEST_DOCTOR", "1")
    p = _plugin()
    for _ in range(2):
        # pytest pre-registers its post-finalizer before the hook runs.
        fd = _fd(
            argname="cfg", scope="function", cached_result=("x", 0, None), _finalizers=[object()]
        )
        _run_setup(p, fd)
    assert p._fixtures[("cfg", "function")][2] is True


@pytest.mark.parametrize(
    ("dep_scope", "expected"),
    [("session", True), ("module", False), ("function", False), (None, False)],
)
def test_fixture_setup_requires_session_scoped_dependencies(monkeypatch, dep_scope, expected):
    monkeypatch.setenv("RSTEST_DOCTOR", "1")
    p = _plugin()
    # `def env(monkeypatch): ...; return "prod"` would raise ScopeMismatch if
    # promoted; only session-scoped inputs (plus `request`) allow it.
    active = {} if dep_scope is None else {"dep": SimpleNamespace(scope=dep_scope)}
    request = SimpleNamespace(_fixture_defs=active)
    for _ in range(2):
        fd = _fd(
            argname="env",
            scope="function",
            argnames=("request", "dep"),
            cached_result=("prod", 0, None),
        )
        _run_setup(p, fd, request=request)
    assert p._fixtures[("env", "function")][2] is expected


def test_fixture_setup_dynamic_narrower_dependency_taints_parent(monkeypatch):
    monkeypatch.setenv("RSTEST_DOCTOR", "1")
    p = _plugin()
    # `def cfg_name(request): request.getfixturevalue("tmp_path"); return "c.ini"`:
    # the nested setup runs while cfg_name's hook frame is open.
    for _ in range(2):
        outer = _fd(argname="cfg_name", scope="function", cached_result=("c.ini", 0, None))
        inner = _fd(argname="tmp_path", scope="function", cached_result=("/t", 0, None))
        g_outer = p.pytest_fixture_setup(outer, request=None)
        next(g_outer)
        _run_setup(p, inner)
        with pytest.raises(StopIteration):
            g_outer.send("c.ini")
    assert p._fixtures[("cfg_name", "function")][2] is False
    assert p._setup_stack == []


class _FakeRequest:
    """Stands in for pytest's SubRequest: getfixturevalue serves from
    ``_fixture_defs`` without running a setup hook (the cached path)."""

    def __init__(self, active):
        self._fixture_defs = active

    def getfixturevalue(self, argname):
        return self._fixture_defs[argname].cached_result[0]


@pytest.mark.parametrize(("dep_scope", "expected"), [("function", False), ("session", True)])
def test_fixture_setup_cached_dynamic_fetch_checks_scope(monkeypatch, dep_scope, expected):
    monkeypatch.setenv("RSTEST_DOCTOR", "1")
    p = _plugin()
    # `def test(tmp_path, cfg_name)` with cfg_name calling
    # request.getfixturevalue("tmp_path"): tmp_path is already set up, so
    # pytest returns it from cache and no nested setup hook fires.
    dep = _fd(scope=dep_scope, cached_result=("/t", 0, None))
    request = _FakeRequest({"dep": dep})
    for _ in range(2):
        fd = _fd(argname="cfg_name", scope="function", cached_result=("c.ini", 0, None))
        gen = p.pytest_fixture_setup(fd, request=request)
        next(gen)
        assert request.getfixturevalue("dep") == "/t"  # the fixture body's fetch
        with pytest.raises(StopIteration):
            gen.send("c.ini")
        assert "getfixturevalue" not in vars(request)  # spy removed after setup
    assert p._fixtures[("cfg_name", "function")][2] is expected


def test_fixture_setup_dynamic_session_dependency_keeps_parent(monkeypatch):
    monkeypatch.setenv("RSTEST_DOCTOR", "1")
    p = _plugin()
    for _ in range(2):
        outer = _fd(argname="url", scope="function", cached_result=("http://x", 0, None))
        inner = _fd(argname="server", scope="session", cached_result=("x", 0, None))
        g_outer = p.pytest_fixture_setup(outer, request=None)
        next(g_outer)
        _run_setup(p, inner)
        with pytest.raises(StopIteration):
            g_outer.send("http://x")
    assert p._fixtures[("url", "function")][2] is True


def test_fixture_setup_failed_setup_is_not_constant(monkeypatch):
    monkeypatch.setenv("RSTEST_DOCTOR", "1")
    p = _plugin()
    # pytest caches (None, key, exc_info) for a setup that raised or skipped;
    # an always-failing fixture must not look value-constant.
    for _ in range(2):
        exc = pytest.skip.Exception("no gpu")
        fd = _fd(argname="gpu", scope="function", cached_result=(None, 0, (exc, None)))
        gen = p.pytest_fixture_setup(fd, request=None)
        next(gen)
        with pytest.raises(StopIteration):
            gen.send(None)
    assert p._fixtures[("gpu", "function")][2] is False


def test_fixture_setup_passthrough_without_doctor():
    p = _plugin()  # doctor off
    fd = _fd(argname="db", scope="function")
    gen = p.pytest_fixture_setup(fd, request=None)
    next(gen)
    with pytest.raises(StopIteration):
        gen.send("result")
    assert p._fixtures == {}  # nothing timed


def test_fixture_setup_ignores_request_fixture(monkeypatch):
    monkeypatch.setenv("RSTEST_DOCTOR", "1")
    p = _plugin()
    fd = _fd(argname="request", scope="function")
    gen = p.pytest_fixture_setup(fd, request=None)
    next(gen)
    with pytest.raises(StopIteration):
        gen.send("result")
    assert p._fixtures == {}  # the built-in request fixture is not measured


# ── pytest_runtest_logreport: payload branches ─────────────────────────────


def test_logreport_basic_report_payload():
    p = _plugin()
    p.pytest_runtest_logreport(mk_report("call", "passed"))
    kind, payload = p._conn.sent[0]
    assert kind == "report"
    assert payload["nodeid"] == "t.py::a"
    assert payload["when"] == "call"
    assert payload["outcome"] == "passed"
    assert payload["lineno"] == 1  # from location[1]


def test_logreport_marks_subtest_reports():
    # A subtest report shares the parent's nodeid and phase: the marker keeps
    # the orchestrator from taking it for the parent's own call outcome.
    SubtestReport = pytest.importorskip("_pytest.subtests").SubtestReport

    class FakeSubtestReport(SubtestReport):
        def __init__(self, **kw):
            # pytest 9.2's nodeid is a property over a structured id.
            nodeid = kw.pop("nodeid")
            self.__dict__.update(kw)
            self.nodeid = nodeid

    p = _plugin()
    rep = mk_report("call", "failed", failed=True)
    context = SimpleNamespace(msg="m", kwargs={"i": 1})
    p.pytest_runtest_logreport(FakeSubtestReport(**vars(rep), context=context))
    p.pytest_runtest_logreport(mk_report("call", "passed"))
    sub, parent = (payload for _, payload in p._conn.sent)
    assert sub["subtest"] is True
    # pytest's description, for the short summary's `SUBFAILED[m] (i=1)`.
    assert sub["subtest_desc"] == "[m] (i=1)"
    assert "subtest" not in parent and "subtest_desc" not in parent
    # No config: verbosity unknown, so passed subtests stay hidden.
    assert "subtest_shown" not in sub


@pytest.mark.parametrize(("verbosity", "shown"), [(0, False), (1, True)])
def test_logreport_marks_subtests_pytest_shows(verbosity, shown):
    # pytest prints SUBPASSED / counts `N subtests passed` only at
    # verbosity_subtests > 0 (-v): the orchestrator follows this flag.
    SubtestReport = pytest.importorskip("_pytest.subtests").SubtestReport

    class FakeSubtestReport(SubtestReport):
        def __init__(self, **kw):
            # pytest 9.2's nodeid is a property over a structured id.
            nodeid = kw.pop("nodeid")
            self.__dict__.update(kw)
            self.nodeid = nodeid

    p = _plugin()
    p._config = SimpleNamespace(get_verbosity=lambda kind: verbosity)
    rep = mk_report("call", "passed")
    context = SimpleNamespace(msg=None, kwargs={"i": 0})
    p.pytest_runtest_logreport(FakeSubtestReport(**vars(rep), context=context))
    (_, sub), *_ = p._conn.sent
    assert sub.get("subtest_shown", False) is shown


def test_logreport_fails_a_subtests_fixture_parent_with_failed_subtests():
    # pytest fails such a parent only while rendering its status line, which
    # may run after this hook: ship the outcome pytest ends up with.
    from _pytest.stash import Stash

    failed_subtests_key = pytest.importorskip("_pytest.subtests").failed_subtests_key

    p = _plugin()
    p._config = SimpleNamespace(stash=Stash())
    p._config.stash[failed_subtests_key] = {"t.py::a": 2}
    p.pytest_runtest_logreport(mk_report("call", "passed"))
    p.pytest_runtest_logreport(mk_report("call", "passed", nodeid="t.py::b"))
    flipped, other = (payload for _, payload in p._conn.sent)
    assert flipped["outcome"] == "failed"
    assert flipped["longrepr"] == "contains 2 failed subtests"
    assert other["outcome"] == "passed"


def test_logreport_leaves_parent_passed_on_pytest_without_core_subtests(monkeypatch):
    # pytest < 9 has no `_pytest.subtests`: nothing to count, the parent's
    # own outcome stands.
    from _pytest.stash import Stash

    failed_subtests_key = pytest.importorskip("_pytest.subtests").failed_subtests_key
    p = _plugin()
    p._config = SimpleNamespace(stash=Stash())
    p._config.stash[failed_subtests_key] = {"t.py::a": 2}
    monkeypatch.setitem(sys.modules, "_pytest.subtests", None)
    p.pytest_runtest_logreport(mk_report("call", "passed"))
    assert p._conn.sent[0][1]["outcome"] == "passed"


def test_logreport_attaches_cpu_on_call(monkeypatch):
    monkeypatch.setenv("RSTEST_DOCTOR", "1")
    p = _plugin()
    p._cpu["t.py::a"] = 0.123456
    p.pytest_runtest_logreport(mk_report("call", "passed"))
    payload = p._conn.sent[0][1]
    assert payload["cpu"] == 0.1235  # rounded to 4 places
    assert "t.py::a" not in p._cpu  # popped


def _drive_runtest_call(p, item):
    # Drive the wrapper=True generator: advance to the yield, then resume so its
    # `finally` (cpu recording) runs.
    gen = p._per_test.pytest_runtest_call(item)
    next(gen)
    with contextlib.suppress(StopIteration):
        gen.send(None)


def test_runtest_call_measures_cpu_under_stream_output(monkeypatch):
    # A live JSON consumer opens cpu measurement even without --doctor.
    monkeypatch.delenv("RSTEST_DOCTOR", raising=False)
    monkeypatch.setenv("RSTEST_STREAM_OUTPUT", "1")
    p = _plugin()
    assert p._measure_cpu
    monkeypatch.setattr(p, "_effective_timeout", lambda it: None)
    _drive_runtest_call(p, SimpleNamespace(nodeid="t.py::a"))
    assert "t.py::a" in p._cpu


def test_runtest_call_skips_cpu_by_default(monkeypatch):
    # Plain run (no doctor, no stream): no cpu measured, so --report-json stays
    # byte-comparable to the pytest baseline.
    monkeypatch.delenv("RSTEST_DOCTOR", raising=False)
    monkeypatch.delenv("RSTEST_STREAM_OUTPUT", raising=False)
    p = _plugin()
    assert not p._measure_cpu
    monkeypatch.setattr(p, "_effective_timeout", lambda it: None)
    _drive_runtest_call(p, SimpleNamespace(nodeid="t.py::a"))
    assert "t.py::a" not in p._cpu


def test_logreport_ships_sections_only_on_failure():
    p = _plugin()
    big = "x" * 30000
    p.pytest_runtest_logreport(
        mk_report("call", "failed", failed=True, sections=[("Captured stdout", big)])
    )
    payload = p._conn.sent[0][1]
    assert payload["sections"] == [["Captured stdout", big[-20000:]]]  # tail-truncated


def test_logreport_omits_passing_sections_without_stream_output(monkeypatch):
    # Default (no live JSON consumer): a passing test's captured output is NOT
    # shipped, keeping the wire lean.
    monkeypatch.delenv("RSTEST_STREAM_OUTPUT", raising=False)
    p = _plugin()
    p.pytest_runtest_logreport(
        mk_report("call", "passed", sections=[("Captured stdout call", "hi\n")])
    )
    assert "sections" not in p._conn.sent[0][1]


def test_logreport_ships_passing_sections_under_stream_output(monkeypatch):
    # With RSTEST_STREAM_OUTPUT=1 (--output json / --stream-json), a passing
    # test's captured output rides along so editors can show it.
    monkeypatch.setenv("RSTEST_STREAM_OUTPUT", "1")
    p = _plugin()
    p.pytest_runtest_logreport(
        mk_report("call", "passed", sections=[("Captured stdout call", "hi\n")])
    )
    assert p._conn.sent[0][1]["sections"] == [["Captured stdout call", "hi\n"]]


def test_logreport_omits_sections_when_empty():
    p = _plugin()
    p.pytest_runtest_logreport(mk_report("call", "passed", sections=[]))
    assert "sections" not in p._conn.sent[0][1]


def test_logreport_extracts_skip_reason():
    p = _plugin()
    p.pytest_runtest_logreport(
        mk_report("setup", "skipped", skipped=True, longrepr=("f.py", 3, "needs network"))
    )
    payload = p._conn.sent[0][1]
    assert payload["skip_reason"] == "needs network"


def test_logreport_omits_lineno_when_location_lineno_none():
    p = _plugin()
    p.pytest_runtest_logreport(mk_report("call", "passed", location=("t.py", None, "a")))
    assert "lineno" not in p._conn.sent[0][1]


# ── _init_xdist_node: per-plugin configure_node sweep ──────────────────────


def test_init_xdist_node_configures_each_plugin(monkeypatch):
    p = _plugin()
    seen: list[Any] = []
    monkeypatch.setattr(p, "_call_configure_node", lambda pl, lenient=False: seen.append(pl))
    a, b = object(), object()
    config = SimpleNamespace(
        workerinput={},
        pluginmanager=SimpleNamespace(get_plugins=lambda: [a, b]),
    )
    p._init_xdist_node(config, "gw0")
    assert seen == [a, b]


# ── _call_node_hooks: dist-internal plugins are skipped ────────────────────


def test_call_node_hooks_skips_dist_internal(monkeypatch):
    monkeypatch.setattr(xdistnode, "_is_dist_internal", lambda pl: True)
    p = _plugin()
    p._xdist_node = SimpleNamespace(workerid="gw0")
    plugin = SimpleNamespace(pytest_testnodeready=lambda node: pytest.fail("called"))
    config = SimpleNamespace(pluginmanager=SimpleNamespace(get_plugins=lambda: [plugin]))
    p._call_node_hooks(config, "pytest_testnodeready")  # skipped, no call


# ── pytest_collectreport / pytest_internalerror: collect wire messages ─────


def test_collectreport_ships_error_on_failure():
    p = _plugin()
    p.pytest_collectreport(
        SimpleNamespace(failed=True, skipped=False, nodeid="t.py", longreprtext="boom")
    )
    assert p._conn.sent == [("collect_error", {"path": "t.py", "longrepr": "boom"})]


def test_collectreport_ships_skip_on_skipped():
    p = _plugin()
    p.pytest_collectreport(
        SimpleNamespace(failed=False, skipped=True, nodeid="t.py", longreprtext="")
    )
    assert p._conn.sent == [("collect_skip", {"path": "t.py"})]


def test_internalerror_ships_collect_error():
    p = _plugin()
    p.pytest_internalerror("kaboom")
    assert p._conn.sent == [("collect_error", {"path": "<internalerror>", "longrepr": "kaboom"})]


# ── longrepr_text: failure text as pytest's terminal prints it ─────────────


def _failing_call_report() -> pytest.TestReport:
    def helper(v):
        assert v == 0, "helper says no"

    with pytest.raises(AssertionError) as excinfo:
        helper(3)
    longrepr = excinfo.getrepr(style="long")
    return pytest.TestReport("t.py::a", ("t.py", 0, "a"), {}, "failed", longrepr, "call")


def test_longrepr_text_keeps_first_line_indent():
    report = _failing_call_report()
    text = stream.longrepr_text(report)
    assert text is not None
    # longreprtext strips this indent; pytest's terminal does not.
    assert report.longreprtext.startswith("def ")
    assert text.startswith("    def ")
    assert text.strip() == report.longreprtext


def test_longrepr_text_line_style_appends_crash_line():
    report = _failing_call_report()
    text = stream.longrepr_text(report, "line")
    assert text is not None
    *_, last = text.split("\n")
    assert last.endswith(": AssertionError: helper says no")
    assert ".py:" in last
    # Only the call phase of a failure gets it.
    report.when = "setup"
    assert stream.longrepr_text(report, "line") == stream.longrepr_text(report)


def test_longrepr_text_absent_and_non_pytest_reports():
    assert stream.longrepr_text(mk_report("call", "passed")) is None
    fake = mk_report("call", "failed", failed=True, longrepr="x", longreprtext="\n  boom  \n")
    assert stream.longrepr_text(fake) == "  boom"


# ── doctor CPU timing: setup/teardown phases and child processes ───────────


def test_cpu_now_counts_reaped_child_processes(monkeypatch):
    monkeypatch.setattr(stream.sys, "platform", "linux")
    times = SimpleNamespace(children_user=1.5, children_system=0.5)
    monkeypatch.setattr(stream.os, "times", lambda: times)
    monkeypatch.setattr("time.process_time", lambda: 2.0)
    assert stream._cpu_now() == pytest.approx(4.0)


def test_cpu_now_counts_child_processes_on_every_platform():
    # A CPU-bound child the test waits for is computing, not waiting: on
    # Windows os.times() has no child counters, so this reads the job object.
    import subprocess

    t0 = stream._cpu_now()
    spin = "import time\nend = time.process_time() + 0.5\nwhile time.process_time() < end: pass"
    subprocess.run([sys.executable, "-c", spin], check=True)
    assert stream._cpu_now() - t0 >= 0.4


def test_setup_and_teardown_reports_carry_phase_cpu(monkeypatch):
    clock = iter([10.0, 10.25, 10.3, 10.3, 10.4, 10.45])
    monkeypatch.setattr(stream, "_cpu_now", lambda: next(clock))
    p = _plugin()
    p._measure_cpu = True
    p._per_test.pytest_runtest_logstart("t.py::a", ("t.py", 1, "a"))  # mark 10.0
    p.pytest_runtest_logreport(mk_report("setup", "passed"))  # 0.25, mark 10.3
    p._cpu["t.py::a"] = 0.01
    p.pytest_runtest_logreport(mk_report("call", "passed"))  # call keeps its own, mark 10.3
    p.pytest_runtest_logreport(mk_report("teardown", "passed"))  # 0.1, mark 10.45
    cpus = [(pl["when"], pl.get("cpu")) for kind, pl in p._conn.sent if kind == "report"]
    assert cpus == [("setup", 0.25), ("call", 0.01), ("teardown", 0.1)]


def test_no_phase_cpu_when_not_measured():
    p = _plugin()
    p._measure_cpu = False
    p._per_test.pytest_runtest_logstart("t.py::a", ("t.py", 1, "a"))
    p.pytest_runtest_logreport(mk_report("setup", "passed"))
    p.pytest_runtest_logreport(mk_report("teardown", "passed"))
    assert all("cpu" not in pl for kind, pl in p._conn.sent if kind == "report")


def _load(path, name):
    import importlib.util

    spec = importlib.util.spec_from_file_location(name, path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def test_cause_of_names_the_project_frame_not_site_packages(tmp_path):
    from rstest_worker._internal.stream import cause_of

    # A library in the venv raises; the project's own db.py made the call.
    lib = tmp_path / ".venv" / "lib" / "site-packages" / "netlib.py"
    lib.parent.mkdir(parents=True)
    lib.write_text("def dial(port):\n    raise ConnectionRefusedError(111, f'refused {port}')\n")
    db = tmp_path / "app" / "db.py"
    db.parent.mkdir()
    db.write_text("def connect(dial):\n    return dial(5432)\n")
    netlib = _load(lib, "netlib_fake")
    app_db = _load(db, "app_db_fake")
    with pytest.raises(ConnectionRefusedError) as excinfo:
        app_db.connect(netlib.dial)
    cause = cause_of(excinfo, tmp_path)
    assert cause == {
        "exc": "ConnectionRefusedError",
        "message": "[Errno 111] refused 5432",
        "at": "app/db.py:2",
    }


def test_cause_of_skips_generated_code_frames(tmp_path, monkeypatch):
    import dataclasses

    from rstest_worker._internal.stream import cause_of

    # A frozen dataclass raises from its generated `<string>` __setattr__,
    # which resolves inside the rootdir when the cwd is there.
    monkeypatch.chdir(tmp_path)
    model = tmp_path / "app" / "model.py"
    model.parent.mkdir()
    model.write_text("def rename(obj):\n    obj.name = 'b'\n")
    app_model = _load(model, "app_model_fake")
    Frozen = dataclasses.make_dataclass("Frozen", ["name"], frozen=True)
    with pytest.raises(dataclasses.FrozenInstanceError) as excinfo:
        app_model.rename(Frozen("a"))
    cause = cause_of(excinfo, tmp_path)
    assert cause is not None
    assert cause["at"] == "app/model.py:2"


def test_cause_of_without_a_project_frame_and_on_surprises(tmp_path):
    from rstest_worker._internal.stream import cause_of

    with pytest.raises(ValueError) as excinfo:
        raise ValueError("bad\nsecond line")
    # Raised from this test file, which is outside tmp_path: no project frame.
    assert cause_of(excinfo, tmp_path) == {"exc": "ValueError", "message": "bad", "at": None}
    # Anything unexpected is no cause, never an exception in the worker.
    assert cause_of(object(), tmp_path) is None


# ── a real session through StreamPlugin ────────────────────────────────────

SESSION_SRC = """
import socket
import pytest


@pytest.fixture(scope="session")
def everywhere():
    return 1


@pytest.fixture(scope="module")
def shared(everywhere):
    return 1


def test_uses_module_fixture(shared):
    pass


def test_fails():
    raise ValueError("no good")


@pytest.mark.xfail(reason="known bug")
def test_xfails():
    assert False


def test_reaches_out():
    s = socket.socket()
    s.setblocking(False)
    try:
        s.connect_ex(("198.51.100.7", 9))
    finally:
        s.close()
"""


def _real_session(tmp_path, monkeypatch, *, env=None):
    import socket
    import uuid

    from rstest_worker._internal import runner_pytest

    # NetGuard.install patches these for good: restore them after the test.
    monkeypatch.setattr(socket, "getaddrinfo", socket.getaddrinfo)
    monkeypatch.setattr(socket.socket, "connect", socket.socket.connect)
    monkeypatch.setattr(socket.socket, "connect_ex", socket.socket.connect_ex)
    for key in ("RSTEST_NETWORK", "RSTEST_LEAKCHECK", "RSTEST_DOCTOR", "RSTEST_WORKER_ID"):
        monkeypatch.delenv(key, raising=False)
    for key, value in (env or {}).items():
        monkeypatch.setenv(key, value)
    name = f"test_streamsess_{uuid.uuid4().hex[:8]}"
    (tmp_path / f"{name}.py").write_text(SESSION_SRC)
    monkeypatch.syspath_prepend(str(tmp_path))
    plugin = StreamPlugin(FakeConn())
    registered: list[Any] = []

    class Probe:
        def pytest_sessionstart(self, session):
            registered.append(session.config.pluginmanager.get_plugin("rstest-leakcheck"))

    runner_pytest._pytest_main(
        [str(tmp_path / f"{name}.py"), "-q", "-p", "no:cacheprovider", "-p", "no:randomly"],
        plugins=[plugin, Probe()],
    )
    sys.modules.pop(name, None)
    reports = {
        (p["nodeid"].split("::", 1)[1], p["when"]): p for k, p in plugin._conn.sent if k == "report"
    }
    return plugin, reports, registered


def test_session_failure_payload_carries_crash_and_cause(tmp_path, monkeypatch):
    _, reports, _ = _real_session(tmp_path, monkeypatch)
    failed = reports[("test_fails", "call")]
    assert failed["outcome"] == "failed"
    assert failed["crash"] == "ValueError: no good"
    assert failed["cause"]["exc"] == "ValueError"
    assert failed["cause"]["message"] == "no good"
    # The raise inside the test module, not pytest's frames.
    assert failed["cause"]["at"].endswith(".py:21")
    xfailed = reports[("test_xfails", "call")]
    assert xfailed["outcome"] == "skipped"
    assert xfailed["xfail_reason"] == "known bug"
    assert "cause" not in xfailed and "crash" not in xfailed
    assert "crash" not in reports[("test_uses_module_fixture", "call")]


def test_session_ships_session_and_module_scope_setup_costs(tmp_path, monkeypatch):
    plugin, _, _ = _real_session(tmp_path, monkeypatch)
    (costs,) = [p["costs"] for k, p in plugin._conn.sent if k == "scope_costs"]
    by_key = {c["key"]: c for c in costs}
    # The session's nodeid is "": its fixtures are charged once per worker.
    assert by_key[""]["count"] == 1
    (module,) = [c for k, c in by_key.items() if k.endswith(".py")]
    assert module["count"] == 1
    assert module["total"] >= 0


WIDE_SETUP_SRC = """
import time
import pytest

@pytest.fixture(scope="module")
def db():
    time.sleep(0.02)

@pytest.fixture
def row(db):
    time.sleep(0.01)

def test_first(row):
    pass

def test_second(row):
    pass
"""


@pytest.mark.parametrize("doctor", [False, True])
def test_setup_report_ships_the_wide_fixture_share_of_its_first_setup(
    tmp_path, monkeypatch, doctor
):
    from rstest_worker._internal import runner_pytest

    monkeypatch.delenv("RSTEST_DOCTOR", raising=False)
    if doctor:
        monkeypatch.setenv("RSTEST_DOCTOR", "1")
    (tmp_path / "test_widesetup.py").write_text(WIDE_SETUP_SRC)
    plugin = StreamPlugin(FakeConn())
    runner_pytest._pytest_main(
        [str(tmp_path / "test_widesetup.py"), "-q", "-p", "no:cacheprovider", "-p", "no:randomly"],
        plugins=[plugin],
    )
    sys.modules.pop("test_widesetup", None)
    setups = {
        p["nodeid"].split("::", 1)[1]: p
        for k, p in plugin._conn.sent
        if k == "report" and p["when"] == "setup"
    }
    first, second = setups["test_first"], setups["test_second"]
    # The module fixture is charged to the test that set it up, and its
    # share leaves the function fixture's 10ms as the test's own setup.
    assert 0.02 <= first["wide_setup"] <= first["duration"] - 0.01
    assert "wide_setup" not in second


NESTED_WIDE_SETUP_SRC = """
import time
import pytest

@pytest.fixture(scope="session")
def engine():
    time.sleep(0.05)

@pytest.fixture(scope="module")
def db(request):
    request.getfixturevalue("engine")

@pytest.fixture
def row(db):
    time.sleep(0.03)

def test_first(row):
    pass
"""


@pytest.mark.parametrize("doctor", [False, True])
def test_wide_fixture_fetched_inside_another_is_counted_once(tmp_path, monkeypatch, doctor):
    from rstest_worker._internal import runner_pytest

    monkeypatch.delenv("RSTEST_DOCTOR", raising=False)
    if doctor:
        monkeypatch.setenv("RSTEST_DOCTOR", "1")
    (tmp_path / "test_nestedwide.py").write_text(NESTED_WIDE_SETUP_SRC)
    plugin = StreamPlugin(FakeConn())
    runner_pytest._pytest_main(
        [str(tmp_path / "test_nestedwide.py"), "-q", "-p", "no:cacheprovider", "-p", "no:randomly"],
        plugins=[plugin],
    )
    sys.modules.pop("test_nestedwide", None)
    (setup,) = (p for k, p in plugin._conn.sent if k == "report" and p["when"] == "setup")
    # engine's 50ms runs inside db's setup: counted twice it would eat the
    # function fixture's 30ms out of the test's own setup.
    assert 0.05 <= setup["wide_setup"] <= setup["duration"] - 0.03


WIDE_TEARDOWN_SRC = """
import time
import pytest

@pytest.fixture(scope="session")
def engine():
    yield
    time.sleep(0.05)

@pytest.fixture(scope="module", params=[0, 1])
def db(engine, request):
    yield
    time.sleep(0.04)

@pytest.fixture
def row(db):
    yield
    time.sleep(0.03)

def test_only(row):
    pass
"""


@pytest.mark.parametrize("doctor", [False, True])
def test_teardown_report_ships_the_wide_fixture_share_of_its_last_teardown(
    tmp_path, monkeypatch, doctor
):
    from rstest_worker._internal import runner_pytest

    monkeypatch.delenv("RSTEST_DOCTOR", raising=False)
    if doctor:
        monkeypatch.setenv("RSTEST_DOCTOR", "1")
    (tmp_path / "test_wideteardown.py").write_text(WIDE_TEARDOWN_SRC)
    plugin = StreamPlugin(FakeConn())
    runner_pytest._pytest_main(
        [
            str(tmp_path / "test_wideteardown.py"),
            "-q",
            "-p",
            "no:cacheprovider",
            "-p",
            "no:randomly",
        ],
        plugins=[plugin],
    )
    sys.modules.pop("test_wideteardown", None)
    first, last = (p for k, p in plugin._conn.sent if k == "report" and p["when"] == "teardown")
    # db[0] ends when db[1] is set up, or with the first test, depending on the
    # pytest version. Either way the test's own teardown is `row`'s 30ms.
    for report in (first, last):
        own = report["duration"] - report.get("wide_teardown", 0.0)
        assert own >= 0.03, report
    # The last test also ends its module and the session.
    assert last["wide_teardown"] >= 0.09


def test_session_installs_network_recorder_and_leak_tracker_from_env(tmp_path, monkeypatch):
    plugin, reports, registered = _real_session(
        tmp_path, monkeypatch, env={"RSTEST_NETWORK": "record", "RSTEST_LEAKCHECK": "1"}
    )
    assert reports[("test_reaches_out", "teardown")]["network"] == ["198.51.100.7:9"]
    assert "network" not in reports[("test_fails", "teardown")]
    assert registered == [plugin._leaks]
    assert plugin._leaks is not None


def test_session_without_env_installs_neither(tmp_path, monkeypatch):
    import socket

    connect = socket.socket.connect
    plugin, reports, registered = _real_session(tmp_path, monkeypatch)
    assert socket.socket.connect is connect
    assert plugin._net is None
    assert registered == [None]
    assert "network" not in reports[("test_reaches_out", "teardown")]


# ── small helpers and branches ─────────────────────────────────────────────


def test_collectreport_tells_the_orchestrator_a_lastfailed_file_recollected():
    p = _plugin()
    cache = {"cache/lastfailed": {"t.py": True}}
    p._config = SimpleNamespace(cache=SimpleNamespace(get=lambda key, default: cache[key]))
    ok = SimpleNamespace(
        failed=False,
        skipped=False,
        nodeid="t.py",
        result=[SimpleNamespace(nodeid="t.py::a"), SimpleNamespace(nodeid="t.py::b")],
    )
    p.pytest_collectreport(ok)
    p.pytest_collectreport(SimpleNamespace(failed=False, skipped=False, nodeid="u.py", result=[]))
    assert p._conn.sent == [("lf_recollected", {"path": "t.py", "ids": ["t.py::a", "t.py::b"]})]


def test_warning_outside_a_test_without_config_keeps_the_raw_filename():
    p = _plugin()  # before pytest_configure: no config yet
    wm = _warning("early", filename="/abs/m.py", lineno=9)
    p.pytest_warning_recorded(wm, "config", "", None)
    (key,) = p._warnings
    assert key[5] == "/abs/m.py:9"


def test_disable_xdist_distribution_tolerates_a_config_without_options():
    config = SimpleNamespace()
    StreamPlugin._disable_xdist_distribution(config)
    assert vars(config) == {}


def test_crashline_falls_back_to_the_longrepr_text_then_nothing():
    reprcrash = SimpleNamespace(longrepr=SimpleNamespace(reprcrash="/a.py:3: boom"))
    assert stream._crashline(reprcrash) == "/a.py:3: boom"
    long = "E" * 80
    assert stream._crashline(SimpleNamespace(longrepr=long)) == "E" * 50
    assert stream._crashline(SimpleNamespace()) == ""


def test_spy_dynamic_fetches_skips_a_request_it_cannot_shadow():
    class Frozen:
        __slots__ = ()

        def getfixturevalue(self, name):
            return name

    assert fixtureprofile._spy_dynamic_fetches(Frozen(), [False]) is False
    assert fixtureprofile._spy_dynamic_fetches(SimpleNamespace(), [False]) is False


def _drive_fixture_setup(p, fd, request):
    gen = p.pytest_fixture_setup(fd, request=request)
    next(gen)
    with pytest.raises(StopIteration):
        gen.send("value")


def test_wider_scope_fixture_setups_are_costed_per_scope_node(monkeypatch):
    # Each setup reads the clock twice for the per-fixture timing (outer) and
    # twice for the scope cost (inner): start, start, end, end.
    clock = iter(
        [
            t
            for a, b in [(10.0, 10.5), (20.0, 20.25), (30.0, 31.0), (40.0, 42.0), (50.0, 53.0)]
            for t in (a, a, b, b)
        ]
        # The function-scoped setup: per-fixture timing only.
        + [60.0, 60.125]
    )
    # Only around the setups: under rstest the outer worker reads the same clock
    # to time this test's own teardown.
    with monkeypatch.context() as patched:
        patched.setattr("time.perf_counter", lambda: next(clock))
        p = _plugin()  # doctor off: only wider scopes are timed
        mod = SimpleNamespace(node=SimpleNamespace(nodeid="t.py"))
        _drive_fixture_setup(p, _fd(argname="db", scope="module"), mod)
        _drive_fixture_setup(p, _fd(argname="db", scope="module"), mod)
        _drive_fixture_setup(p, _fd(argname="cfg", scope="class"), mod)
        sess = SimpleNamespace(node=SimpleNamespace(nodeid=""))
        _drive_fixture_setup(p, _fd(argname="env", scope="session"), sess)
        pkg = SimpleNamespace(node=SimpleNamespace(nodeid="tests/pkg"))
        _drive_fixture_setup(p, _fd(argname="srv", scope="package"), pkg)
        # No scope cost: function scope, and a scope with no node to charge
        # (fixture_times still times `f`, below).
        _drive_fixture_setup(p, _fd(argname="f", scope="function"), mod)
        p._add_scope_cost(_fd(argname="x", scope="module"), SimpleNamespace(), 1.0)
    assert p._scope_costs == {
        "t.py": {"db": [2, 0.75], "cfg": [1, 1.0]},
        "": {"env": [1, 2.0]},
        "tests/pkg": {"srv": [1, 3.0]},
    }
    p.pytest_sessionfinish(session=SimpleNamespace(config=SimpleNamespace()), exitstatus=0)
    # Every fixture, any scope, is timed for the run history.
    times = [m for m in p._conn.sent if m[0] == "fixture_times"]
    assert times == [
        (
            "fixture_times",
            {
                "fixtures": [
                    {
                        "fixture": "db",
                        "scope": "module",
                        "count": 2,
                        "setup": 0.75,
                        "teardown": 0.0,
                    },
                    {"fixture": "cfg", "scope": "class", "count": 1, "setup": 1.0, "teardown": 0.0},
                    {
                        "fixture": "env",
                        "scope": "session",
                        "count": 1,
                        "setup": 2.0,
                        "teardown": 0.0,
                    },
                    {
                        "fixture": "srv",
                        "scope": "package",
                        "count": 1,
                        "setup": 3.0,
                        "teardown": 0.0,
                    },
                    {
                        "fixture": "f",
                        "scope": "function",
                        "count": 1,
                        "setup": 0.125,
                        "teardown": 0.0,
                    },
                ]
            },
        )
    ]
    # Two fixtures on one scope: setups counted by the most-set-up one.
    assert [m for m in p._conn.sent if m[0] != "fixture_times"] == [
        (
            "scope_costs",
            {
                "costs": [
                    {"key": "t.py", "total": 1.75, "count": 2},
                    {"key": "", "total": 2.0, "count": 1},
                    {"key": "tests/pkg", "total": 3.0, "count": 1},
                ]
            },
        )
    ]


def test_logreport_crash_line_for_string_and_structured_longreprs():
    p = _plugin()
    p.pytest_runtest_logreport(mk_report("call", "failed", failed=True, longrepr="x" * 1200))
    assert p._conn.sent[-1][1]["crash"] == "x" * 1000
    structured = SimpleNamespace(reprcrash=SimpleNamespace(message="AssertionError: nope"))
    p.pytest_runtest_logreport(mk_report("call", "failed", failed=True, longrepr=structured))
    assert p._conn.sent[-1][1]["crash"] == "AssertionError: nope"
    p.pytest_runtest_logreport(
        mk_report("call", "failed", failed=True, longrepr=SimpleNamespace(reprcrash=None))
    )
    assert "crash" not in p._conn.sent[-1][1]


def test_logreport_ships_no_rerun_and_cause_tags():
    p = _plugin()
    report = mk_report("call", "failed", failed=True, longrepr="boom")
    report._rstest_no_rerun = True
    report._rstest_cause = {"exc": "E", "message": "m", "at": None}
    p.pytest_runtest_logreport(report)
    payload = p._conn.sent[-1][1]
    assert payload["no_rerun"] is True
    assert payload["cause"] == {"exc": "E", "message": "m", "at": None}
    p.pytest_runtest_logreport(mk_report("call", "failed", failed=True, longrepr="boom"))
    assert "no_rerun" not in p._conn.sent[-1][1]
    assert "cause" not in p._conn.sent[-1][1]


def test_fixture_times_cover_teardown_and_ride_with_declared_fixtures(tmp_path, monkeypatch):
    # A real session: setup and teardown are timed per `baseid::argname`, and
    # each test's setup report lists the fixtures it declares.
    monkeypatch.chdir(tmp_path)
    (tmp_path / "sub").mkdir()
    (tmp_path / "sub" / "conftest.py").write_text(
        "import time, pytest\n"
        "@pytest.fixture(scope='module')\n"
        "def db():\n"
        "    time.sleep(0.05)\n"
        "    yield 1\n"
        "    time.sleep(0.1)\n"
    )
    (tmp_path / "sub" / "test_db.py").write_text(
        "def test_a(db, tmp_path):\n    pass\ndef test_b(db):\n    pass\n"
    )
    p = _plugin()
    rc = pytest.main(["-q", "-p", "no:cacheprovider", str(tmp_path / "sub")], plugins=[p])
    assert rc == 0
    times = next(payload for kind, payload in p._conn.sent if kind == "fixture_times")
    db = next(f for f in times["fixtures"] if f["fixture"] == "sub::db")
    assert db["scope"] == "module" and db["count"] == 1
    assert db["setup"] >= 0.05 and db["teardown"] >= 0.1, db
    setups = {
        payload["nodeid"]: payload.get("fixtures")
        for kind, payload in p._conn.sent
        if kind == "report" and payload["when"] == "setup"
    }
    # The closure: what each test requests and what those request in turn.
    assert set(setups["sub/test_db.py::test_a"]) == {"sub::db", "tmp_path", "tmp_path_factory"}
    assert setups["sub/test_db.py::test_b"] == ["sub::db"]


def test_declared_fixtures_follow_the_override_chain(tmp_path, monkeypatch):
    # An override that requests its own name runs the overridden fixture too:
    # both are declared, so an overridden autouse fixture keeps its users. An
    # override that doesn't request it replaces it outright.
    monkeypatch.chdir(tmp_path)
    (tmp_path / "conftest.py").write_text(
        "import pytest\n@pytest.fixture(autouse=True)\ndef db():\n    return 'root'\n"
    )
    (tmp_path / "test_chain.py").write_text(
        "import pytest\n"
        "@pytest.fixture\n"
        "def db(db):\n    return db + '!'\n"
        "def test_a(db):\n    pass\n"
    )
    (tmp_path / "test_replace.py").write_text(
        "import pytest\n@pytest.fixture\ndef db():\n    return 'own'\ndef test_b():\n    pass\n"
    )
    p = _plugin()
    rc = pytest.main(["-q", "-p", "no:cacheprovider", str(tmp_path)], plugins=[p])
    assert rc == 0
    setups = {
        payload["nodeid"]: payload.get("fixtures")
        for kind, payload in p._conn.sent
        if kind == "report" and payload["when"] == "setup"
    }
    assert setups["test_chain.py::test_a"] == ["test_chain.py::db", "db"]
    assert setups["test_replace.py::test_b"] == ["test_replace.py::db"]


def test_doctor_bookkeeping_stays_out_of_fixture_times(tmp_path, monkeypatch):
    # Under --doctor the worker fingerprints each function fixture's value:
    # that time is the doctor's, not the fixture's setup.
    monkeypatch.setenv("RSTEST_DOCTOR", "1")
    monkeypatch.chdir(tmp_path)

    def slow_fingerprint(value):
        time.sleep(0.2)
        return "fp"

    monkeypatch.setattr(fixtureprofile, "_fixture_fingerprint", slow_fingerprint)
    (tmp_path / "test_cfg.py").write_text(
        "import pytest\n@pytest.fixture\ndef cfg():\n    return 1\ndef test_a(cfg):\n    pass\n"
    )
    p = _plugin()
    rc = pytest.main(["-q", "-p", "no:cacheprovider", str(tmp_path)], plugins=[p])
    assert rc == 0
    times = next(payload for kind, payload in p._conn.sent if kind == "fixture_times")
    cfg = next(f for f in times["fixtures"] if f["fixture"] == "test_cfg.py::cfg")
    assert cfg["count"] == 1
    assert cfg["setup"] < 0.1, cfg


def test_parametrize_args_are_not_fixtures(tmp_path, monkeypatch):
    # The synthetic fixturedef behind a parametrize arg is neither timed nor
    # listed among the test's declared fixtures.
    monkeypatch.chdir(tmp_path)
    (tmp_path / "test_p.py").write_text(
        "import pytest\n"
        "@pytest.fixture\n"
        "def db():\n"
        "    return 1\n"
        "@pytest.mark.parametrize('backend', ['a', 'b'])\n"
        "def test_a(db, backend):\n    pass\n"
        "def test_none():\n    pass\n"
    )
    p = _plugin()
    rc = pytest.main(["-q", "-p", "no:cacheprovider", str(tmp_path)], plugins=[p])
    assert rc == 0
    times = next(payload for kind, payload in p._conn.sent if kind == "fixture_times")
    assert [f["fixture"] for f in times["fixtures"]] == ["test_p.py::db"]
    setups = [
        payload.get("fixtures")
        for kind, payload in p._conn.sent
        if kind == "report" and payload["when"] == "setup"
    ]
    # A test declaring none says so (`[]`), so its old entry is dropped.
    assert setups == [["test_p.py::db"], ["test_p.py::db"], []]


def test_session_ships_each_tests_inputs_on_teardown(tmp_path, monkeypatch):
    # No audit hook here (it can't be removed): the test feeds the tracker the
    # events the hook would, to check the plugin scopes them per test.
    import uuid

    from rstest_worker._internal import inputs, runner_pytest

    doc = tmp_path / "doc.md"
    doc.write_text("x")
    tracker = inputs.InputTracker()
    monkeypatch.setattr(inputs, "TRACKER", tracker)
    monkeypatch.delenv("RSTEST_NETWORK", raising=False)
    name = f"test_inputsess_{uuid.uuid4().hex[:8]}"
    (tmp_path / f"{name}.py").write_text(
        "from rstest_worker._internal import inputs\n"
        "def test_reads():\n"
        f"    inputs.TRACKER.hook('open', ({str(doc)!r}, 'r', 0))\n"
        "    inputs.TRACKER.hook('subprocess.Popen', ('echo',))\n"
        "def test_plain():\n"
        "    assert inputs.TRACKER.in_call\n"
    )
    plugin = StreamPlugin(FakeConn())
    runner_pytest._pytest_main(
        [
            str(tmp_path / f"{name}.py"),
            "-q",
            "-p",
            "no:cacheprovider",
            "-p",
            "no:randomly",
            "--rootdir",
            str(tmp_path),
        ],
        plugins=[plugin],
    )
    sys.modules.pop(name, None)
    teardown = {
        p["nodeid"].split("::", 1)[1]: p
        for k, p in plugin._conn.sent
        if k == "report" and p["when"] == "teardown"
    }
    assert teardown["test_reads"]["inputs"] == {
        "reads": [os.path.realpath(doc)],
        "spawn": "call",
    }
    assert "inputs" not in teardown["test_plain"]
    assert plugin._conn.sent and not tracker.in_call
    assert tracker.current is None


class _Conn:
    def __init__(self):
        self.sent = []

    def send(self, kind, payload):
        self.sent.append((kind, payload))

    hold = send


def _timed_report(start, stop):
    return SimpleNamespace(
        nodeid="t.py::t",
        when="call",
        outcome="passed",
        duration=0.019,
        longrepr=None,
        location=("t.py", 1, "t"),
        failed=False,
        skipped=False,
        sections=[],
        start=start,
        stop=stop,
    )


@pytest.mark.parametrize(
    ("stream", "start", "sent"),
    [
        ("1", 1797001344.5123456, True),  # a live stream gets the phase bounds
        ("", 1797001344.5123456, False),  # a plain run doesn't pay for them
        ("1", 0, False),  # pytest's default 0: unknown, not epoch
    ],
)
def test_report_payload_carries_phase_bounds_only_on_a_live_stream(
    monkeypatch, stream, start, sent
):
    monkeypatch.setenv("RSTEST_STREAM_OUTPUT", stream)
    p = StreamPlugin(_Conn())
    p.pytest_runtest_logreport(_timed_report(start, start + 0.019 if start else 0))
    _, payload = p._conn.sent[-1]
    if sent:
        assert payload["start"] == 1797001344.512346  # rounded to microseconds
        assert payload["stop"] == pytest.approx(payload["start"] + 0.019, abs=1e-6)
    else:
        assert "start" not in payload and "stop" not in payload


# ── per-test cost: batched writes, lean reports, droppable hooks ────────────


class _SplitConn:
    """Records sent and held frames apart, to tell what was written at once."""

    def __init__(self) -> None:
        self.sent: list[tuple[str, Any]] = []
        self.held: list[tuple[str, Any]] = []

    def send(self, kind: str, payload: Any) -> None:
        self.sent.append((kind, payload))

    def hold(self, kind: str, payload: Any) -> None:
        self.held.append((kind, payload))


def test_connection_writes_held_frames_with_the_next_send_in_order():
    from rstest_worker._internal import mpack
    from rstest_worker._internal.protocol import Connection

    r, w = os.pipe()
    try:
        conn = Connection(-1, w)
        conn.hold("report", {"n": 1})
        conn.hold("report", {"n": 2})
        assert not _readable(r)  # nothing written yet
        conn.send("item_done", {"index": 0})
        data = os.read(r, 65536)
    finally:
        os.close(r)
        os.close(w)
    unpacker = mpack.Unpacker()
    unpacker.feed(data)
    frames = [cast("dict[str, Any]", m) for m in unpacker]
    assert [f["kind"] for f in frames] == ["report", "report", "item_done"]


def _readable(fd: int) -> bool:
    import select

    return bool(select.select([fd], [], [], 0)[0])


def test_passed_setup_and_teardown_reports_are_lean_and_held():
    p = StreamPlugin(_SplitConn())
    p._uses["t.py::a"] = ["t.py::fx"]
    p.pytest_runtest_logreport(mk_report("setup", "passed"))
    p.pytest_runtest_logreport(mk_report("teardown", "passed"))
    assert p._conn.sent == []
    (_, setup), (_, teardown) = p._conn.held
    assert setup == {
        "nodeid": "t.py::a",
        "when": "setup",
        "outcome": "passed",
        "duration": 0.0,
        "longrepr": None,
        "wasxfail": False,
        "fixtures": ["t.py::fx"],
    }
    assert set(teardown) == {"nodeid", "when", "outcome", "duration", "longrepr", "wasxfail"}


def test_a_failed_report_goes_out_at_once_and_a_passed_call_is_held():
    p = StreamPlugin(_SplitConn())
    p.pytest_runtest_logreport(mk_report("call", "passed"))
    assert [k for k, _ in p._conn.held] == ["report"]
    assert p._conn.held[0][1]["lineno"] == 1  # the full payload
    p.pytest_runtest_logreport(mk_report("call", "failed", failed=True, longreprtext="boom"))
    assert [k for k, _ in p._conn.sent] == ["report"]


def test_live_stream_sends_setup_at_once_and_holds_passed_call_and_teardown(monkeypatch):
    # An editor marks a test running on its setup report; the passed call
    # and teardown ride with `item_done`, so a test costs two writes, not three.
    monkeypatch.setenv("RSTEST_STREAM_OUTPUT", "1")
    p = StreamPlugin(_SplitConn())
    for when in ("setup", "call", "teardown"):
        p.pytest_runtest_logreport(mk_report(when, "passed"))
    assert [r["when"] for _, r in p._conn.sent] == ["setup"]
    assert [r["when"] for _, r in p._conn.held] == ["call", "teardown"]


def _session_with(items):
    unregistered = []
    pm = SimpleNamespace(unregister=unregistered.append)
    return SimpleNamespace(items=items, config=SimpleNamespace(pluginmanager=pm)), unregistered


def test_per_test_hooks_are_dropped_when_no_feature_needs_them(monkeypatch):
    monkeypatch.delenv("RSTEST_TIMEOUT", raising=False)
    monkeypatch.setattr(stream.inputs, "TRACKER", None)
    p = _plugin()
    session, gone = _session_with([SimpleNamespace(keywords={"a": 1})])
    p._per_test.pytest_collection_finish(session)
    assert gone == [p._per_test]


def test_per_test_hooks_stay_for_a_timeout_marker_a_global_timeout_or_lazy(monkeypatch):
    monkeypatch.delenv("RSTEST_TIMEOUT", raising=False)
    monkeypatch.setattr(stream.inputs, "TRACKER", None)
    p = _plugin()
    session, gone = _session_with([SimpleNamespace(keywords={"timeout": 1})])
    p._per_test.pytest_collection_finish(session)
    assert gone == []

    monkeypatch.setenv("RSTEST_TIMEOUT", "5")
    p = _plugin()
    session, gone = _session_with([SimpleNamespace(keywords={})])
    p._per_test.pytest_collection_finish(session)
    assert gone == []

    monkeypatch.delenv("RSTEST_TIMEOUT")
    p = _plugin()
    p._prune_per_test = False  # a lazy session collects file by file
    session, gone = _session_with([SimpleNamespace(keywords={})])
    p._per_test.pytest_collection_finish(session)
    assert gone == []


def test_network_recorder_alone_turns_lean_reports_off(tmp_path, monkeypatch):
    # The recorder starts at configure, after the lean / full decision made at
    # construction; configure must decide again or a passed teardown goes out
    # lean and drops its destinations.
    plugin, reports, _ = _real_session(tmp_path, monkeypatch, env={"RSTEST_NETWORK": "record"})
    assert plugin._leaks is None and plugin._net is not None
    assert reports[("test_reaches_out", "teardown")]["network"] == ["198.51.100.7:9"]


# ── hook layout: the R25 mixin split must not move a hook ──────────────────

# StreamPlugin's hookimpls in pluggy's order: (hook, method, flags), F tryfirst,
# L trylast, W wrapper. Taken before the split into XdistNodeMixin /
# FixtureProfileMixin; a hook that moves, changes flags or reorders fails here.
STREAM_HOOKIMPLS = [
    ("pytest_cmdline_main", "pytest_cmdline_main", "W"),
    ("pytest_collectreport", "pytest_collectreport", ""),
    ("pytest_configure", "pytest_configure", "F"),
    ("pytest_deselected", "pytest_deselected", ""),
    ("pytest_fixture_post_finalizer", "pytest_fixture_post_finalizer", ""),
    ("pytest_fixture_setup", "pytest_fixture_setup", "W"),
    ("pytest_internalerror", "pytest_internalerror", ""),
    ("pytest_load_initial_conftests", "pytest_load_initial_conftests", "W"),
    ("pytest_plugin_registered", "pytest_plugin_registered", ""),
    ("pytest_runtest_logreport", "pytest_runtest_logreport", ""),
    ("pytest_runtest_makereport", "pytest_runtest_makereport", "W"),
    ("pytest_sessionfinish", "pytest_sessionfinish", ""),
    ("pytest_sessionfinish", "pytest_sessionfinish_stdout", "FW"),
    ("pytest_sessionstart", "pytest_sessionstart_identity_fixtures", "L"),
    ("pytest_sessionstart", "pytest_sessionstart", ""),
    ("pytest_warning_recorded", "pytest_warning_recorded", ""),
]


def _hookimpls(plugin) -> list[tuple[str, str, str]]:
    from _pytest.config import PytestPluginManager

    pm = PytestPluginManager()
    pm.register(plugin, "rstest-stream")
    out = []
    for name in sorted(n for n in dir(pm.hook) if n.startswith("pytest_")):
        for impl in getattr(pm.hook, name).get_hookimpls():
            if impl.plugin is plugin:
                flags = "F" * impl.tryfirst + "L" * impl.trylast + "W" * impl.wrapper
                out.append((name, impl.function.__name__, flags))
    return out


def test_stream_plugin_hookimpls_keep_their_order_and_flags():
    assert _hookimpls(_plugin()) == STREAM_HOOKIMPLS


def test_stream_plugin_mixins_define_disjoint_hooks_and_fixtures():
    # Two bases defining one hook name would silently shadow one of them.
    seen: dict[str, str] = {}
    for cls in StreamPlugin.__mro__[:-1]:
        for name, attr in vars(cls).items():
            is_fixture = hasattr(attr, "_get_wrapped_function")
            if name.startswith("pytest_") or is_fixture:
                assert name not in seen, f"{name} in both {seen[name]} and {cls.__name__}"
                seen[name] = cls.__name__
    assert seen["worker_id"] == seen["testrun_uid"] == "XdistNodeMixin"
