"""Unit tests for the on-command dispatch plugins: eager (ItemDispatchPlugin)
and lazy (LazyDispatchPlugin)."""

from __future__ import annotations

import hashlib
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest
from rstest_worker._internal import dispatch
from rstest_worker._internal.dispatch import (
    ItemDispatchPlugin,
    LazyDispatchPlugin,
    _ignored_by_recursion,
    _session_roots,
)

pytest_plugins = ["pytester"]


@pytest.fixture(autouse=True)
def _frozen_collect_clock(monkeypatch):
    # Collection timings ride the payloads only when non-zero: a frozen clock
    # keeps the exact-payload assertions below independent of machine speed.
    monkeypatch.setattr(dispatch, "_now", lambda: 0.0)


def _ticking_clock(monkeypatch, step):
    ticks = iter(range(0, 1000))
    monkeypatch.setattr(dispatch, "_now", lambda: next(ticks) * step)


class FakeConn:
    """Records send()s and replays queued recv_one() messages. `polled` holds
    (starts, message) pairs: `poll_one` hands a message out once that many
    tests have started, modelling a command that arrives mid-test."""

    def __init__(
        self,
        incoming: list[dict[str, Any]] | None = None,
        polled: list[tuple[int, dict[str, Any]]] | None = None,
    ) -> None:
        self.sent: list[tuple[str, Any]] = []
        self._incoming = list(incoming or [])
        self._polled = list(polled or [])

    def send(self, kind: str, payload: Any) -> None:
        self.sent.append((kind, payload))

    hold = send

    def recv_one(self) -> dict[str, Any] | None:
        return self._incoming.pop(0) if self._incoming else None

    def poll_one(self) -> dict[str, Any] | None:
        starts = sum(k in ("item_start", "item_start_id") for k, _ in self.sent)
        if self._polled and self._polled[0][0] <= starts:
            return self._polled.pop(0)[1]
        return None


class FakeItem:
    def __init__(self, nodeid, *, location=None, marks=None, closest=None, config=None):
        self.nodeid = nodeid
        self.location = location or (nodeid.split("::")[0], 1, "domain")
        self.path = Path(nodeid.split("::")[0]).absolute()
        self._marks = marks or []
        self._closest = closest or {}
        self.config = config
        # Hook relay; tests that drive per-item hooks set it.
        self.ihook: SimpleNamespace | None = None
        self.fixturenames: list[str] = []

    def iter_markers(self):
        return [SimpleNamespace(name=n) for n in self._marks]

    def get_closest_marker(self, name):
        return self._closest.get(name)

    @property
    def keywords(self):
        return {*self._marks, *self._closest}


def _digest(ids):
    return hashlib.sha256("\n".join(ids).encode()).hexdigest()


# ── ItemDispatchPlugin.pytest_collection_finish ─────────────────────────────


def test_collection_finish_minimal_payload_without_send_ids(monkeypatch):
    monkeypatch.delenv("RSTEST_SEND_IDS", raising=False)
    conn = FakeConn()
    session = SimpleNamespace(items=[FakeItem("t.py::a"), FakeItem("t.py::b")])
    ItemDispatchPlugin(conn).pytest_collection_finish(session)
    assert conn.sent == [("collection_done", {"count": 2, "hash": _digest(["t.py::a", "t.py::b"])})]


def test_collection_finish_reports_the_collection_time(monkeypatch):
    # The whole-suite collection each full-pool worker repeats: the saving
    # auto-lazy weighs a long pole against.
    monkeypatch.delenv("RSTEST_SEND_IDS", raising=False)
    _ticking_clock(monkeypatch, 2.5)
    conn = FakeConn()
    plugin = ItemDispatchPlugin(conn)
    plugin.pytest_collection(SimpleNamespace())
    plugin.pytest_collection_finish(SimpleNamespace(items=[FakeItem("t.py::a")]))
    assert conn.sent[0][1]["collect_seconds"] == 2.5


def test_collection_finish_reports_deselected_items(monkeypatch):
    # -k / -m / a pytest_deselected hook: the orchestrator's summary shows
    # pytest's "N deselected".
    monkeypatch.delenv("RSTEST_SEND_IDS", raising=False)
    conn = FakeConn()
    plugin = ItemDispatchPlugin(conn)
    plugin.pytest_deselected([FakeItem("t.py::x"), FakeItem("t.py::y")])
    plugin.pytest_collection_finish(SimpleNamespace(items=[FakeItem("t.py::a")]))
    assert conn.sent[0][1]["deselected"] == 2


def test_collection_finish_full_payload_with_send_ids(monkeypatch):
    monkeypatch.setenv("RSTEST_SEND_IDS", "1")
    monkeypatch.delenv("RSTEST_WORKER_ID", raising=False)
    conn = FakeConn()
    flaky_mark = SimpleNamespace(kwargs={"reruns": 3}, args=())
    group_mark = SimpleNamespace(args=("g1",), kwargs={})
    serial_mark = SimpleNamespace(args=(), kwargs={})
    items = [
        FakeItem(
            "t.py::a", location=("t.py", 10, "a"), marks=["serial"], closest={"serial": serial_mark}
        ),
        FakeItem(
            "t.py::b",
            location=("t.py", 20, "b"),
            marks=["flaky"],
            closest={"flaky": flaky_mark, "xdist_group": group_mark},
        ),
    ]
    cache = SimpleNamespace(_cachedir="/tmp/cache")
    session = SimpleNamespace(items=items, config=SimpleNamespace(cache=cache))

    ItemDispatchPlugin(conn).pytest_collection_finish(session)

    kind, payload = conn.sent[0]
    assert kind == "collection_done"
    assert payload["ids"] == ["t.py::a", "t.py::b"]
    assert payload["locations"] == [["t.py", 10], ["t.py", 20]]
    assert payload["marks"] == [["serial"], ["flaky"]]
    assert payload["cache_dir"] == "/tmp/cache"
    assert payload["serial"] == [0]  # item 0 carries the serial marker
    assert payload["flaky"] == {"1": 3}  # item 1, reruns=3
    assert payload["groups"] == {"1": "g1"}


def test_pool_designate_skips_discovery_only_fields(monkeypatch):
    # gw0 ships ids and scheduling marks, but not locations / marker names:
    # only --collect-only discovery (a lone worker) reads those, and
    # item.location is costly on the path every worker waits on.
    monkeypatch.setenv("RSTEST_SEND_IDS", "1")
    monkeypatch.setenv("RSTEST_WORKER_ID", "gw0")

    class NoLocation(FakeItem):
        @property
        def location(self):
            raise AssertionError("item.location computed for the pool")

        @location.setter
        def location(self, _value):
            pass

    conn = FakeConn()
    serial_mark = SimpleNamespace(args=(), kwargs={})
    items = [NoLocation("t.py::a", marks=["serial"], closest={"serial": serial_mark})]
    ItemDispatchPlugin(conn).pytest_collection_finish(
        SimpleNamespace(items=items, config=SimpleNamespace(cache=None))
    )
    payload = conn.sent[0][1]
    assert payload["ids"] == ["t.py::a"]
    assert payload["serial"] == [0]
    assert "locations" not in payload
    assert "marks" not in payload


def test_collection_finish_location_none_lineno_and_no_cache(monkeypatch):
    monkeypatch.setenv("RSTEST_SEND_IDS", "1")
    monkeypatch.delenv("RSTEST_WORKER_ID", raising=False)
    conn = FakeConn()
    item = FakeItem("t.py::a", location=(None, None, "a"))
    session = SimpleNamespace(items=[item], config=SimpleNamespace(cache=None))
    ItemDispatchPlugin(conn).pytest_collection_finish(session)
    payload = conn.sent[0][1]
    assert payload["locations"] == [["", None]]  # None file -> "", lineno passthrough
    assert "cache_dir" not in payload
    assert "flaky" not in payload and "groups" not in payload


def _roots_config(
    rootpath, *, testpaths=(), source="INVOCATION_DIR", pyargs=False, inipath=None, **options
):
    return SimpleNamespace(
        rootpath=rootpath,
        inipath=inipath,
        getini=lambda name: list(testpaths) if name == "testpaths" else None,
        option=SimpleNamespace(pyargs=pyargs, **options),
        args_source=SimpleNamespace(name=source),
        cache=None,
    )


def test_collection_finish_without_a_cacheprovider(monkeypatch):
    # `-p no:cacheprovider` leaves config with no `cache` attribute at all;
    # the id-bearing payload must still ship (no cache_dir), not raise.
    monkeypatch.setenv("RSTEST_SEND_IDS", "1")
    monkeypatch.delenv("RSTEST_WORKER_ID", raising=False)
    conn = FakeConn()
    session = SimpleNamespace(items=[FakeItem("t.py::a")], config=SimpleNamespace())
    ItemDispatchPlugin(conn).pytest_collection_finish(session)
    kind, payload = conn.sent[0]
    assert kind == "collection_done"
    assert payload["ids"] == ["t.py::a"]
    assert "cache_dir" not in payload


def test_session_roots_absent_without_rootpath():
    # Fake configs (and any config without rootpath) ship no roots.
    assert _session_roots(SimpleNamespace(cache=None)) == {}


def test_session_roots_globs_testpaths_against_the_rootdir(tmp_path):
    (tmp_path / "tests" / "b").mkdir(parents=True)
    (tmp_path / "tests" / "a").mkdir(parents=True)
    (tmp_path / "docs").mkdir()
    cfg = _roots_config(tmp_path, testpaths=["tests/*", "missing"], source="ARGS")
    roots = _session_roots(cfg)
    assert roots["rootdir"] == str(tmp_path)
    assert roots["args_source"] == "args"
    # Globbed from the rootdir (not the cwd), sorted, absolute; no-match
    # entries drop out.
    assert roots["root_args"] == [str(tmp_path / "tests" / "a"), str(tmp_path / "tests" / "b")]


def test_session_roots_escape_glob_characters_in_the_rootdir(tmp_path):
    # A rootdir like `proj[v2]` must be matched literally, or every testpaths
    # glob misses and bisect falls back to collecting the whole rootdir.
    root = tmp_path / "proj[v2]"
    (root / "tests").mkdir(parents=True)
    roots = _session_roots(_roots_config(root, testpaths=["tests"]))
    assert roots["root_args"] == [str(root / "tests")]


def test_session_roots_report_active_order_flags(tmp_path):
    cfg = _roots_config(
        tmp_path, newfirst=True, failedfirst=False, lf=True, stepwise=True, maxfail=1
    )
    assert _session_roots(cfg)["order_flags"] == ["--nf", "--lf", "--sw", "--maxfail"]
    # None active (or the options unknown to this config): the key is absent.
    assert "order_flags" not in _session_roots(_roots_config(tmp_path, maxfail=0))
    assert "order_flags" not in _session_roots(_roots_config(tmp_path))


def test_session_roots_report_the_loaded_config_file(tmp_path):
    ini = tmp_path / "pytest.ini"
    assert _session_roots(_roots_config(tmp_path, inipath=ini))["inifile"] == str(ini)
    # No config file in effect: the key is absent, not null.
    assert "inifile" not in _session_roots(_roots_config(tmp_path))


def test_session_roots_fall_back_to_the_rootdir(tmp_path):
    # No testpaths, or none that match: a no-arg run collects the rootdir.
    assert _session_roots(_roots_config(tmp_path))["root_args"] == [str(tmp_path)]
    cfg = _roots_config(tmp_path, testpaths=["nope/*"])
    assert _session_roots(cfg)["root_args"] == [str(tmp_path)]


def test_session_roots_pyargs_keeps_module_names(tmp_path):
    cfg = _roots_config(tmp_path, testpaths=["pkg.tests"], pyargs=True, source="TESTPATHS")
    roots = _session_roots(cfg)
    assert roots["root_args"] == ["pkg.tests"]
    assert roots["args_source"] == "testpaths"


def test_collection_finish_ships_roots_with_ids(monkeypatch, tmp_path):
    monkeypatch.setenv("RSTEST_SEND_IDS", "1")
    monkeypatch.delenv("RSTEST_WORKER_ID", raising=False)
    conn = FakeConn()
    session = SimpleNamespace(items=[FakeItem("t.py::a")], config=_roots_config(tmp_path))
    ItemDispatchPlugin(conn).pytest_collection_finish(session)
    payload = conn.sent[0][1]
    assert payload["rootdir"] == str(tmp_path)
    assert payload["args_source"] == "invocation_dir"
    assert payload["root_args"] == [str(tmp_path)]


# ── ItemDispatchPlugin.pytest_runtestloop ───────────────────────────────────


def _eager_session(items, *, collectonly=False, testsfailed=0, continue_on_errors=False):
    hook_calls: list[tuple[str, str | None]] = []

    def protocol(item, nextitem):
        hook_calls.append((item.nodeid, _next_name(session, nextitem)))

    config = SimpleNamespace(
        hook=SimpleNamespace(pytest_runtest_protocol=protocol),
        option=SimpleNamespace(
            collectonly=collectonly, continue_on_collection_errors=continue_on_errors
        ),
        getoption=lambda name, default=None: default,
    )

    class Interrupted(Exception):
        pass

    session = SimpleNamespace(
        items=items,
        config=config,
        testsfailed=testsfailed,
        shouldfail=False,
        shouldstop=False,
        Interrupted=Interrupted,
        torn=[],
    )
    session._setupstate = SimpleNamespace(teardown_exact=session.torn.append)
    for it in items:
        it.config = config
        it.session = session
    return session, hook_calls


def _next_name(session, nextitem):
    """A protocol call's nextitem as a name: '<session>' for the Session a
    drained item runs with (session fixtures stay up), else the nodeid."""
    if nextitem is session:
        return "<session>"
    return nextitem.nodeid if nextitem else None


def test_eager_runtestloop_runs_all_items_with_nextitem_scoping():
    items = [FakeItem("a"), FakeItem("b"), FakeItem("c")]
    session, calls = _eager_session(items)
    conn = FakeConn(
        [
            {"kind": "run_items", "payload": {"indices": [0, 1, 2]}},
            {"kind": "no_more_items", "payload": {}},
            {"kind": "end_session", "payload": {}},
        ]
    )
    assert ItemDispatchPlugin(conn).pytest_runtestloop(session) is True
    # nextitem is the successor; the last drained item keeps the session up
    # until end_session tears it all down.
    assert calls == [("a", "b"), ("b", "c"), ("c", "<session>")]
    assert session.torn == [None]
    starts = [p["index"] for k, p in conn.sent if k == "item_start"]
    assert starts == [0, 1, 2]
    # No --timeout and no marker: no per-test timeout, so no watchdog.
    assert [p["timeout"] for k, p in conn.sent if k == "item_start"] == [None] * 3


def test_eager_runtestloop_serial_items_after_drain_reuse_the_session():
    # The serial phase reaches the drained designate in chunks. New items end
    # the drain: each serial item waits for its successor (or the next
    # no_more_items), so s1 runs with s2 as nextitem. Running it with the
    # Session would tear down its module/class fixtures and set them up
    # again for s2, from the same module.
    items = [FakeItem("a"), FakeItem("s1"), FakeItem("s2")]
    session, calls = _eager_session(items)
    conn = FakeConn(
        [
            {"kind": "run_items", "payload": {"indices": [0]}},
            {"kind": "no_more_items", "payload": {}},
            {"kind": "run_items", "payload": {"indices": [1]}},
            {"kind": "run_items", "payload": {"indices": [2]}},
            {"kind": "no_more_items", "payload": {}},
            {"kind": "end_session", "payload": {}},
        ]
    )
    assert ItemDispatchPlugin(conn).pytest_runtestloop(session) is True
    assert calls == [("a", "<session>"), ("s1", "s2"), ("s2", "<session>")]
    assert session.torn == [None]  # the session is torn down once, at the end


def test_eager_runtestloop_session_teardown_error_reported_on_last_item():
    # A session fixture failing its deferred teardown is an error on the last
    # item, as pytest reports it.
    items = [FakeItem("a")]
    session, _ = _eager_session(items)
    logged = []

    def boom(nextitem):
        raise ValueError("teardown boom")

    session._setupstate = SimpleNamespace(teardown_exact=boom)
    items[0].ihook = SimpleNamespace(
        pytest_runtest_makereport=lambda item, call: (item.nodeid, call.when, call.excinfo),
        pytest_runtest_logreport=lambda report: logged.append(report),
    )
    conn = FakeConn(
        [
            {"kind": "run_items", "payload": {"indices": [0]}},
            {"kind": "no_more_items", "payload": {}},
            {"kind": "end_session", "payload": {}},
        ]
    )
    assert ItemDispatchPlugin(conn).pytest_runtestloop(session) is True
    [(nodeid, when, excinfo)] = logged
    assert (nodeid, when) == ("a", "teardown")
    assert excinfo.errisinstance(ValueError)


def test_item_start_reports_the_effective_timeout(monkeypatch):
    # The marker wins over the global --timeout; the orchestrator sizes each
    # test's hang watchdog from this value.
    monkeypatch.setenv("RSTEST_TIMEOUT", "2")
    marked = FakeItem("b", closest={"timeout": SimpleNamespace(args=(300,), kwargs={})})
    session, _ = _eager_session([FakeItem("a"), marked])
    conn = FakeConn(
        [
            {"kind": "run_items", "payload": {"indices": [0, 1]}},
            {"kind": "no_more_items", "payload": {}},
            {"kind": "end_session", "payload": {}},
        ]
    )
    ItemDispatchPlugin(conn).pytest_runtestloop(session)
    assert [p["timeout"] for k, p in conn.sent if k == "item_start"] == [2.0, 300.0]


def test_eager_runtestloop_collectonly_returns_early():
    session, calls = _eager_session([FakeItem("a")], collectonly=True)
    conn = FakeConn([{"kind": "run_items", "payload": {"indices": [0]}}])
    assert ItemDispatchPlugin(conn).pytest_runtestloop(session) is True
    assert calls == []  # never ran anything


def test_eager_runtestloop_aborts_on_collection_errors():
    session, _ = _eager_session([FakeItem("a")], testsfailed=2)
    with pytest.raises(session.Interrupted, match="2 errors during collection"):
        ItemDispatchPlugin(FakeConn()).pytest_runtestloop(session)


def test_eager_runtestloop_continue_on_collection_errors():
    session, _ = _eager_session([FakeItem("a")], testsfailed=2, continue_on_errors=True)
    conn = FakeConn([{"kind": "end_session", "payload": {}}])
    # continue flag suppresses the abort -> loop proceeds to end_session.
    assert ItemDispatchPlugin(conn).pytest_runtestloop(session) is True


def test_eager_runtestloop_stops_on_shouldfail():
    items = [FakeItem("a"), FakeItem("b"), FakeItem("c")]
    session, _ = _eager_session(items)
    # Trip -x after the first item runs.
    orig = session.config.hook.pytest_runtest_protocol

    def protocol(item, nextitem):
        orig(item, nextitem)
        session.shouldfail = "maxfail"

    session.config.hook.pytest_runtest_protocol = protocol
    conn = FakeConn([{"kind": "run_items", "payload": {"indices": [0, 1, 2]}}])

    assert ItemDispatchPlugin(conn).pytest_runtestloop(session) is True
    stopped = [p for k, p in conn.sent if k == "stopped"]
    assert stopped == [{"unrun": [1, 2]}]


def test_eager_runtestloop_orchestrator_vanish_finishes_cleanly():
    items = [FakeItem("a"), FakeItem("b")]
    session, calls = _eager_session(items)
    # run_items for both, then EOF (recv_one -> None) while one is still pending.
    conn = FakeConn([{"kind": "run_items", "payload": {"indices": [0, 1]}}])
    assert ItemDispatchPlugin(conn).pytest_runtestloop(session) is True
    assert calls == [("a", "b")]  # only the head ran before the queue drained


STOP_RUN = {"kind": "stop_run"}


def test_eager_runtestloop_stop_run_mid_test_starts_nothing_more():
    # -x tripped on another worker while `a` ran: b and c never start, are
    # reported unrun, and a's fixtures are torn down at end_session.
    items = [FakeItem("a"), FakeItem("b"), FakeItem("c")]
    session, calls = _eager_session(items)
    conn = FakeConn(
        [
            {"kind": "run_items", "payload": {"indices": [0, 1, 2]}},
            {"kind": "end_session", "payload": {}},
        ],
        polled=[(1, STOP_RUN)],
    )
    assert ItemDispatchPlugin(conn).pytest_runtestloop(session) is True
    assert calls == [("a", "b")]
    assert [p["unrun"] for k, p in conn.sent if k == "stopped"] == [[1, 2]]
    assert session.torn == [None]


def test_eager_runtestloop_stop_run_drops_the_held_lookahead():
    # The worker holds `b` (a's successor) waiting for more work; stop_run
    # must drop it rather than release it like no_more_items does. Work sent
    # after the stop is reported unrun too.
    items = [FakeItem("a"), FakeItem("b"), FakeItem("c")]
    session, calls = _eager_session(items)
    conn = FakeConn(
        [
            {"kind": "run_items", "payload": {"indices": [0, 1]}},
            STOP_RUN,
            {"kind": "run_items", "payload": {"indices": [2]}},
            {"kind": "no_more_items", "payload": {}},
            {"kind": "end_session", "payload": {}},
        ]
    )
    assert ItemDispatchPlugin(conn).pytest_runtestloop(session) is True
    assert calls == [("a", "b")]
    assert [p["unrun"] for k, p in conn.sent if k == "stopped"] == [[1], [2]]
    assert session.torn == [None]


def test_eager_runtestloop_end_session_seen_by_poll_finishes():
    items = [FakeItem("a"), FakeItem("b"), FakeItem("c")]
    session, calls = _eager_session(items)
    conn = FakeConn(
        [{"kind": "run_items", "payload": {"indices": [0, 1, 2]}}],
        polled=[(1, {"kind": "end_session", "payload": {}})],
    )
    assert ItemDispatchPlugin(conn).pytest_runtestloop(session) is True
    assert calls == [("a", "b")]
    assert session.torn == [None]


def test_eager_runtestloop_node_down_triggers_foreign_cleanup(monkeypatch):
    session, _ = _eager_session([FakeItem("a")])
    seen: list[Any] = []
    plugin = ItemDispatchPlugin(
        FakeConn(
            [
                {"kind": "node_down", "payload": {"workerinput": {"workerid": "gw1"}}},
                {"kind": "end_session", "payload": {}},
            ]
        )
    )
    monkeypatch.setattr(plugin, "run_foreign_node_down", lambda cfg, payload: seen.append(payload))
    assert plugin.pytest_runtestloop(session) is True
    assert seen == [{"workerinput": {"workerid": "gw1"}}]


# ── LazyDispatchPlugin ──────────────────────────────────────────────────────


def _lazy_collection_session(config, *, testscollected=0, items=None):
    """A session stub for LazyDispatchPlugin.pytest_collection, which wraps
    the session's collector-building methods."""
    return SimpleNamespace(
        testscollected=testscollected,
        items=items if items is not None else [],
        config=config,
        _collect_path=lambda path, path_cache: (),
        _collect_one_node=lambda node, handle_dupes=True: (None, False),
    )


def test_lazy_collection_announces_ready_and_short_circuits():
    conn = FakeConn()
    session = _lazy_collection_session(
        SimpleNamespace(cache=SimpleNamespace(_cachedir="/c"), rootpath="/r"),
        testscollected=1,
        items=[1],
    )
    assert LazyDispatchPlugin(conn).pytest_collection(session) is True
    assert session.testscollected == 0 and session.items == []
    assert conn.sent == [("lazy_ready", {"cache_dir": "/c", "rootdir": "/r"})]


def test_lazy_collection_without_cache():
    conn = FakeConn()
    session = _lazy_collection_session(SimpleNamespace(cache=None))
    LazyDispatchPlugin(conn).pytest_collection(session)
    assert conn.sent == [("lazy_ready", {})]


class _FakeDir(pytest.Directory):
    def collect(self):
        return []


def _fake_dir(nodeid):
    # Bypass Node construction (needs a real parent/session); only the
    # nodeid and the Directory type matter here.
    from _pytest.nodeid import NodeId

    d = object.__new__(_FakeDir)
    d._id = NodeId.parse(nodeid)
    return d


def test_lazy_collection_shares_directory_nodes_across_collects():
    # Each perform_collect builds fresh Dir/Package nodes; the wrapped
    # collectors must hand back the first node seen per nodeid (package
    # scope, conftest autouse and SetupState compare by identity), while
    # non-directory nodes and failed reports pass through untouched.
    first_root, second_root = _fake_dir("tests"), _fake_dir("tests")
    first_pkg, second_pkg = _fake_dir("tests/pkg"), _fake_dir("tests/pkg")
    module = SimpleNamespace(nodeid="tests/pkg/test_a.py")
    roots = iter([(first_root,), (second_root,)])
    reports = iter(
        [
            SimpleNamespace(passed=True, result=[first_pkg]),
            SimpleNamespace(passed=True, result=[second_pkg, module]),
            SimpleNamespace(passed=False, result=[_fake_dir("tests/pkg")]),
        ]
    )
    session = _lazy_collection_session(SimpleNamespace(cache=None))
    session._collect_path = lambda path, path_cache: next(roots)
    session._collect_one_node = lambda node, handle_dupes=True: (next(reports), False)
    LazyDispatchPlugin(FakeConn()).pytest_collection(session)

    assert session._collect_path("tests", {}) == [first_root]
    assert session._collect_path("tests", {})[0] is first_root
    rep, dup = session._collect_one_node(first_root)
    assert rep.result[0] is first_pkg and dup is False
    rep, _ = session._collect_one_node(first_root, False)
    assert rep.result[0] is first_pkg and rep.result[1] is module
    rep, _ = session._collect_one_node(first_root)
    assert rep.result[0] is not first_pkg  # failed report left alone


def test_lazy_collection_reuses_a_directory_listing_within_a_batch():
    # Regression: pytest re-collects a file arg's directory for EVERY arg
    # (handle_dupes=False), so a batch of N sibling files listed the
    # directory N times. Directories always go through the cache; other
    # nodes keep the caller's choice.
    asked: list[bool] = []
    session = _lazy_collection_session(SimpleNamespace(cache=None))
    session._collect_one_node = lambda node, handle_dupes=True: (
        asked.append(handle_dupes) or SimpleNamespace(passed=False, result=[]),
        False,
    )
    LazyDispatchPlugin(FakeConn()).pytest_collection(session)
    session._collect_one_node(_fake_dir("tests"), False)
    session._collect_one_node(SimpleNamespace(nodeid="tests/test_a.py"), False)
    assert asked == [True, False]


def _conftest_tree(pytester):
    """A rootdir whose conftest ignores `build/`; `a/` defines a fixture,
    `zz_skip/` skips at import and hides a conftest below it."""
    pytester.makeini("[pytest]\n")
    pytester.makeconftest("collect_ignore = ['build']\n")
    files = {
        "a/conftest.py": "import pytest\n\n@pytest.fixture\ndef a_fx():\n    return 'a'\n",
        "build/conftest.py": "WALKED = True\n",  # loads cleanly: a walk would show
        "zz_skip/conftest.py": "import pytest\n\npytest.importorskip('rstest_no_such_module')\n",
        "zz_skip/deeper/conftest.py": "raise RuntimeError('skipped dir descended')\n",
    }
    for rel, src in files.items():
        path = pytester.path / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(src)


def _real_session(pytester, *, started=True):
    config = pytester.parseconfigure(pytester.path)
    session = pytest.Session.from_config(config)
    if started:  # builds the FixtureManager
        config.hook.pytest_sessionstart(session=session)
    return session


def _loaded_conftest_dirs(session):
    root = session.config.rootpath
    return {
        Path(p.__file__).parent.relative_to(root).as_posix()
        for p in session.config.pluginmanager.get_plugins()
        if str(getattr(p, "__file__", "")).endswith("conftest.py")
    }


def test_preload_conftests_imports_the_tree_and_holds_their_fixtures(pytester):
    _conftest_tree(pytester)
    session = _real_session(pytester)
    held = dispatch._preload_conftests(session)
    # Ignored `build/` and the failed `zz_skip/` subtree are never imported.
    assert _loaded_conftest_dirs(session) == {".", "a"}
    # Only conftests this walk imported are held; the root one was already
    # registered when the config loaded.
    assert set(held) == {pytester.path / "a"}


def test_preload_conftests_without_a_fixture_manager_holds_nothing(pytester):
    _conftest_tree(pytester)
    session = _real_session(pytester, started=False)
    assert dispatch._preload_conftests(session) == {}
    assert _loaded_conftest_dirs(session) == {".", "a"}


def test_preload_conftests_skips_a_directory_it_cannot_list(pytester, monkeypatch):
    _conftest_tree(pytester)
    session = _real_session(pytester)

    def scandir(path):
        raise PermissionError(path)

    monkeypatch.setattr(dispatch.os, "scandir", scandir)
    assert dispatch._preload_conftests(session) == {}
    assert _loaded_conftest_dirs(session) == {"."}


def test_preload_conftests_needs_config_and_args():
    assert dispatch._preload_conftests(SimpleNamespace()) == {}
    config = SimpleNamespace(invocation_params=SimpleNamespace(dir=Path.cwd()), args=[])
    assert dispatch._preload_conftests(SimpleNamespace(config=config)) == {}


def _collect_report(plugin, collector, report):
    gen = plugin.pytest_make_collect_report(collector)
    next(gen)
    with pytest.raises(StopIteration) as stop:
        gen.send(report)
    return stop.value.value


def test_lazy_collect_report_registers_a_held_conftest_on_its_directory(pytester):
    _conftest_tree(pytester)
    session = _real_session(pytester)
    plugin = LazyDispatchPlugin(FakeConn())
    plugin._held_conftests = dispatch._preload_conftests(session)
    fm = session._fixturemanager
    sub = pytest.Dir.from_parent(session, path=pytester.path / "a")
    report = object()

    other = pytest.Dir.from_parent(session, path=pytester.path / "zz_skip")
    held_a = plugin._held_conftests[sub.path]

    assert not fm.getfixturedefs("a_fx", sub)
    # Non-directory collectors pass through and leave the held set alone.
    assert _collect_report(plugin, SimpleNamespace(path=sub.path), report) is report
    assert _collect_report(plugin, sub, report) is report
    assert fm.getfixturedefs("a_fx", sub)
    assert not fm.getfixturedefs("a_fx", other)  # scoped to a/
    assert plugin._held_conftests == {}
    # A conftest held for the rootdir registers on the session: every node sees it.
    plugin._held_conftests = {pytester.path: held_a}
    _collect_report(plugin, pytest.Dir.from_parent(session, path=pytester.path), report)
    assert fm.getfixturedefs("a_fx", other)


_CWD_CONFIG = SimpleNamespace(invocation_params=SimpleNamespace(dir=Path.cwd()))


def test_lazy_collect_file_reports_ids_serial_and_flaky():
    conn = FakeConn()
    flaky_mark = SimpleNamespace(kwargs={"reruns": 2})
    items = [
        FakeItem("t.py::a", closest={"serial": SimpleNamespace()}),
        FakeItem("t.py::b", closest={"flaky": flaky_mark}),
    ]
    session = SimpleNamespace(config=_CWD_CONFIG, perform_collect=lambda paths, genitems: items)
    by_id: dict[str, Any] = {}

    n = LazyDispatchPlugin(conn)._collect_files(session, ["t.py"], by_id)

    assert n == 2
    assert set(by_id) == {"t.py::a", "t.py::b"}
    kind, payload = conn.sent[0]
    assert kind == "file_collected"
    assert payload == {
        "path": "t.py",
        "ids": ["t.py::a", "t.py::b"],
        "serial": ["t.py::a"],
        "flaky": {"t.py::b": 2},
    }


def _recursion_session(tmp_path, args, ignored):
    """A session rooted at `tmp_path` whose ignore hook answers from
    `ignored` (paths relative to tmp_path); records every path it is asked."""
    asked: list[str] = []

    def ignore(collection_path, config):
        rel = collection_path.relative_to(tmp_path).as_posix()
        asked.append(rel)
        return rel in ignored or None

    config = SimpleNamespace(args=args, invocation_params=SimpleNamespace(dir=tmp_path))
    session = SimpleNamespace(
        config=config,
        gethookproxy=lambda p: SimpleNamespace(pytest_ignore_collect=ignore),
    )
    return session, asked


def test_ignored_by_recursion_checks_dirs_below_the_initial_arg(tmp_path):
    session, asked = _recursion_session(tmp_path, ["tests"], {"tests/build"})
    assert _ignored_by_recursion(session, "tests/build/test_copy.py")
    # The initial arg itself is exempt; checking stops at the ignored dir.
    assert asked == ["tests/build"]
    session, asked = _recursion_session(tmp_path, ["tests"], set())
    assert not _ignored_by_recursion(session, "tests/a/test_x.py")
    assert asked == ["tests/a", "tests/a/test_x.py"]


def test_ignored_by_recursion_exempts_initial_paths_and_their_parents(tmp_path):
    # An explicitly passed file (and the dirs above it) is never ignored,
    # exactly as pytest's isinitpath(with_parents=True) exemption.
    session, asked = _recursion_session(
        tmp_path, [str(tmp_path), "build/test_copy.py"], {"build", "build/test_copy.py"}
    )
    assert not _ignored_by_recursion(session, "build/test_copy.py")
    assert asked == []


def test_ignored_by_recursion_ignores_files_outside_args_or_without_config(tmp_path):
    session, _ = _recursion_session(tmp_path, ["tests"], {"other"})
    assert not _ignored_by_recursion(session, "other/test_x.py")
    assert not _ignored_by_recursion(SimpleNamespace(), "t.py")


def test_lazy_collect_file_reports_an_ignored_file_empty(tmp_path):
    session, _ = _recursion_session(tmp_path, ["."], {"build"})
    session.perform_collect = lambda paths, genitems: pytest.fail("collected")
    conn = FakeConn()
    assert LazyDispatchPlugin(conn)._collect_files(session, ["build/test_copy.py"], {}) == 0
    assert conn.sent == [("file_collected", {"path": "build/test_copy.py", "ids": []})]


def test_lazy_collect_file_reports_its_own_deselected_items(tmp_path):
    session, _ = _recursion_session(tmp_path, ["."], set())
    conn = FakeConn()
    plugin = LazyDispatchPlugin(conn)
    plugin.pytest_deselected([FakeItem("a.py::old")])  # an earlier file's

    def collect(paths, genitems):
        plugin.pytest_deselected([FakeItem("t.py::x"), FakeItem("t.py::y")])
        return [FakeItem("t.py::a")]

    session.perform_collect = collect
    assert plugin._collect_files(session, ["t.py"], {}) == 1
    assert conn.sent == [("file_collected", {"path": "t.py", "ids": ["t.py::a"], "deselected": 2})]


def test_lazy_session_items_keep_every_collected_batch():
    # Corpus regression (django-allauth, -n 8 on 4 cores): pytest's
    # perform_collect REPLACES session.items with its own batch. A worker that
    # collected a DB-free file after the first DB test's file but before
    # running it left pytest-django's django_db_setup (which picks the test
    # databases from session.items) with no DB test in view: it created no test
    # database and every DB test on that worker failed with "no such table".
    batches = iter([[FakeItem("a.py::uses_db")], [FakeItem("b.py::no_db")]])

    def perform_collect(paths, genitems):
        session.items = next(batches)  # what pytest's Session does
        return session.items

    session = SimpleNamespace(config=_CWD_CONFIG, items=[], perform_collect=perform_collect)
    plugin, by_id = LazyDispatchPlugin(FakeConn()), {}
    plugin._collect_files(session, ["a.py"], by_id)
    plugin._collect_files(session, ["b.py"], by_id)
    assert [it.nodeid for it in session.items] == ["a.py::uses_db", "b.py::no_db"]


def _lazy_session(perform_collect, *, collectonly=False):
    calls: list[tuple[str, str | None]] = []

    def protocol(item, nextitem):
        calls.append((item.nodeid, _next_name(session, nextitem)))

    config = SimpleNamespace(
        option=SimpleNamespace(collectonly=collectonly),
        cache=None,
        hook=SimpleNamespace(pytest_runtest_protocol=protocol),
        getoption=lambda name, default=None: default,
        invocation_params=_CWD_CONFIG.invocation_params,
    )

    def collect(paths, genitems):
        items = perform_collect(paths)
        for it in items:
            it.config = config
            it.session = session
        return items

    session = SimpleNamespace(
        config=config,
        perform_collect=collect,
        testscollected=0,
        items=[],
        shouldfail=False,
        shouldstop=False,
        torn=[],
    )
    session._setupstate = SimpleNamespace(teardown_exact=session.torn.append)
    return session, calls


def test_lazy_runtestloop_collectonly_returns_early():
    session, _ = _lazy_session(lambda paths: [], collectonly=True)
    assert LazyDispatchPlugin(FakeConn()).pytest_runtestloop(session) is True


def test_lazy_runtestloop_collects_file_then_runs_ids():
    def perform_collect(paths):
        return [FakeItem("t.py::a"), FakeItem("t.py::b")]

    session, calls = _lazy_session(perform_collect)
    conn = FakeConn(
        [
            {"kind": "run_files", "payload": {"paths": ["t.py"]}},
            {"kind": "run_ids", "payload": {"ids": ["t.py::a", "t.py::b"]}},
            {"kind": "no_more_items", "payload": {}},
            {"kind": "end_session", "payload": {}},
        ]
    )
    assert LazyDispatchPlugin(conn).pytest_runtestloop(session) is True
    assert calls == [("t.py::a", "t.py::b"), ("t.py::b", "<session>")]
    assert session.torn == [None]
    assert ("file_collected", {"path": "t.py", "ids": ["t.py::a", "t.py::b"]}) in conn.sent
    assert session.testscollected == 2


def test_lazy_runtestloop_run_ids_recollects_uncollected_file():
    # An id not collected here (steal/redistribution): its whole FILE is
    # collected once on demand.
    collected: list[list[str]] = []

    def perform_collect(paths):
        collected.append(paths)
        return [FakeItem("t.py::a"), FakeItem("t.py::b")]

    session, calls = _lazy_session(perform_collect)
    conn = FakeConn(
        [
            {"kind": "run_ids", "payload": {"ids": ["t.py::a"]}},  # never collected before
            {"kind": "no_more_items", "payload": {}},
            {"kind": "end_session", "payload": {}},
        ]
    )
    assert LazyDispatchPlugin(conn).pytest_runtestloop(session) is True
    assert collected == [["t.py"]]  # collected the id's file
    assert calls == [("t.py::a", "<session>")]


def test_lazy_runtestloop_collects_a_file_batch_in_one_perform_collect():
    # Regression: one perform_collect per file re-listed the whole directory
    # for every file (quadratic in files per directory). A RunFiles batch is
    # collected in ONE call and still reported per file.
    files = {"t.py": ["t.py::a", "t.py::b"], "u.py": ["u.py::x"]}
    collected: list[list[str]] = []

    def perform_collect(paths):
        collected.append(paths)
        return [FakeItem(i) for p in paths for i in files[p]]

    session, calls = _lazy_session(perform_collect)
    conn = FakeConn(
        [
            {"kind": "run_files", "payload": {"paths": ["t.py", "u.py"]}},
            {"kind": "run_ids", "payload": {"ids": ["t.py::a", "u.py::x"]}},
            {"kind": "no_more_items", "payload": {}},
            {"kind": "end_session", "payload": {}},
        ]
    )
    assert LazyDispatchPlugin(conn).pytest_runtestloop(session) is True
    assert collected == [["t.py", "u.py"]]
    assert [p for k, p in conn.sent if k == "file_collected"] == [
        {"path": "t.py", "ids": ["t.py::a", "t.py::b"]},
        {"path": "u.py", "ids": ["u.py::x"]},
    ]
    assert calls == [("t.py::a", "u.py::x"), ("u.py::x", "<session>")]
    assert session.testscollected == 3


def test_lazy_runtestloop_run_ids_recollects_all_their_files_at_once():
    files = {"t.py": ["t.py::a"], "u.py": ["u.py::x"]}
    collected: list[list[str]] = []

    def perform_collect(paths):
        collected.append(paths)
        return [FakeItem(i) for p in paths for i in files[p]]

    session, calls = _lazy_session(perform_collect)
    conn = FakeConn(
        [
            {"kind": "run_ids", "payload": {"ids": ["t.py::a", "u.py::x"]}},
            {"kind": "no_more_items", "payload": {}},
            {"kind": "end_session", "payload": {}},
        ]
    )
    assert LazyDispatchPlugin(conn).pytest_runtestloop(session) is True
    assert collected == [["t.py", "u.py"]]
    assert [c[0] for c in calls] == ["t.py::a", "u.py::x"]


def test_lazy_collect_files_isolates_a_bad_path_in_its_batch():
    # A UsageError (path gone since the walk) fails only that file: the
    # rest of the batch still collects, the bad one reports collect_error.
    def collect(paths, genitems):
        if "gone.py" in paths:
            raise pytest.UsageError("file or directory not found: gone.py")
        return [FakeItem(f"{p}::a") for p in paths]

    session = SimpleNamespace(config=_CWD_CONFIG, perform_collect=collect)
    conn = FakeConn()
    assert LazyDispatchPlugin(conn)._collect_files(session, ["t.py", "gone.py", "u.py"], {}) == 2
    assert conn.sent == [
        ("collect_error", {"path": "gone.py", "longrepr": "file or directory not found: gone.py"}),
        ("file_collected", {"path": "t.py", "ids": ["t.py::a"]}),
        ("file_collected", {"path": "gone.py", "ids": []}),
        ("file_collected", {"path": "u.py", "ids": ["u.py::a"]}),
    ]


def test_lazy_runtestloop_run_ids_missing_after_recollect_reports_gap():
    # The file re-collects but the exact nodeid isn't produced (different
    # parametrization): report a collect_error rather than silently skipping.
    session, calls = _lazy_session(lambda paths: [FakeItem("t.py::other")])
    conn = FakeConn(
        [
            {"kind": "run_ids", "payload": {"ids": ["t.py::gone"]}},
            {"kind": "end_session", "payload": {}},
        ]
    )
    assert LazyDispatchPlugin(conn).pytest_runtestloop(session) is True
    errors = [p for k, p in conn.sent if k == "collect_error"]
    assert errors and errors[0]["path"] == "t.py::gone"
    assert calls == []


def test_lazy_runtestloop_stops_on_shouldfail():
    items = [FakeItem("t.py::a"), FakeItem("t.py::b")]
    session, _ = _lazy_session(lambda paths: items)
    orig = session.config.hook.pytest_runtest_protocol

    def protocol(item, nextitem):
        orig(item, nextitem)
        session.shouldfail = True

    session.config.hook.pytest_runtest_protocol = protocol
    conn = FakeConn(
        [
            {"kind": "run_files", "payload": {"paths": ["t.py"]}},
            {"kind": "run_ids", "payload": {"ids": ["t.py::a", "t.py::b"]}},
        ]
    )
    assert LazyDispatchPlugin(conn).pytest_runtestloop(session) is True
    stopped = [p for k, p in conn.sent if k == "stopped_ids"]
    assert stopped == [{"unrun": ["t.py::b"]}]


def test_lazy_runtestloop_stop_run_starts_and_collects_nothing_more():
    items = {"t.py": ["t.py::a", "t.py::b", "t.py::c"], "u.py": ["u.py::x"]}
    collected: list[list[str]] = []

    def perform_collect(paths):
        collected.append(paths)
        return [FakeItem(i) for i in items[paths[0]]]

    session, calls = _lazy_session(perform_collect)
    conn = FakeConn(
        [
            {"kind": "run_files", "payload": {"paths": ["t.py"]}},
            {"kind": "run_ids", "payload": {"ids": ["t.py::a", "t.py::b", "t.py::c"]}},
            {"kind": "run_files", "payload": {"paths": ["u.py"]}},
            {"kind": "run_ids", "payload": {"ids": ["u.py::x"]}},
            {"kind": "end_session", "payload": {}},
        ],
        polled=[(1, STOP_RUN)],
    )
    assert LazyDispatchPlugin(conn).pytest_runtestloop(session) is True
    assert calls == [("t.py::a", "t.py::b")]
    assert collected == [["t.py"]]  # u.py, assigned after the stop, never collected
    stopped = [p["unrun"] for k, p in conn.sent if k == "stopped_ids"]
    assert stopped == [["t.py::b", "t.py::c"], ["u.py::x"]]
    assert session.torn == [None]
    assert session.testscollected == 3


def test_lazy_runtestloop_orchestrator_vanish_finishes_cleanly():
    session, _ = _lazy_session(lambda paths: [])
    assert LazyDispatchPlugin(FakeConn([])).pytest_runtestloop(session) is True
    assert session.testscollected == 0


def test_pool_debugger_guard_fails_breakpoint_with_a_hint():
    # A pool worker has no terminal: breakpoint() / pdb.set_trace() fail the
    # test with a hint instead of quitting the worker's whole session.
    import pdb

    from rstest_worker._internal.dispatch import BREAKPOINT_HINT

    cleanups: list[Any] = []
    original = pdb.set_trace
    plugin = ItemDispatchPlugin(FakeConn())
    plugin.pytest_configure_debugger_guard(SimpleNamespace(add_cleanup=cleanups.append))
    try:
        with pytest.raises(pytest.fail.Exception, match="rerun with -n 0 \\(or -s\\)"):
            pdb.set_trace()
        assert "-n 0" in BREAKPOINT_HINT
    finally:
        for fn in reversed(cleanups):
            fn()
    assert pdb.set_trace is original


def test_pool_debugger_guard_hint_in_the_one_worker_rerun_pool():
    # --reruns at -n 0/1 runs a one-worker pool: "-n 0" is what the user
    # already ran, so the hint must name -s / --reruns 0 instead.
    import pdb

    cleanups: list[Any] = []
    original = pdb.set_trace
    plugin = ItemDispatchPlugin(FakeConn())
    config = SimpleNamespace(add_cleanup=cleanups.append, workerinput={"workercount": 1})
    plugin.pytest_configure_debugger_guard(config)
    try:
        with pytest.raises(pytest.fail.Exception) as exc:
            pdb.set_trace()
        assert "--reruns 0" in str(exc.value)
        assert "rerun with -n 0" not in str(exc.value)
    finally:
        for fn in reversed(cleanups):
            fn()
    assert pdb.set_trace is original


def test_lazy_runtestloop_end_session_polled_mid_queue_starts_nothing_more():
    # end_session arriving while items are still queued (the orchestrator is
    # done with this worker): finish at once, leave the rest unstarted, and
    # still tear down what the last test left set up.
    session, calls = _lazy_session(lambda paths: [FakeItem(f"t.py::{n}") for n in "abc"])
    conn = FakeConn(
        [
            {"kind": "run_files", "payload": {"paths": ["t.py"]}},
            {"kind": "run_ids", "payload": {"ids": ["t.py::a", "t.py::b", "t.py::c"]}},
        ],
        polled=[(1, {"kind": "end_session", "payload": {}})],
    )
    assert LazyDispatchPlugin(conn).pytest_runtestloop(session) is True
    assert calls == [("t.py::a", "t.py::b")]
    assert session.torn == [None]
    assert session.testscollected == 3


def test_lazy_runs_each_collection_report_hook_once(pytester):
    # Regression: `perform_collect` per batch re-fired pytest_report_collectionfinish,
    # and tach's walks its whole test cache each time (~8s per worker on a
    # 360-file suite). pytest_collection_finish still fires per batch: plugins
    # use it to act on the newly collected items.
    pytester.makeconftest(
        """
        from pathlib import Path

        class Late:
            def pytest_report_collectionfinish(self):
                log("late")

        def log(line):
            with Path("calls.txt").open("a") as f:
                f.write(line + "\\n")

        def pytest_report_collectionfinish():
            log("report")

        def pytest_collection_finish(session):
            log("finish")

        def pytest_runtest_call(item):
            if item.name == "test_b":
                item.config.pluginmanager.register(Late())
        """
    )
    names = ["a", "b", "c", "d"]
    pytester.makepyfile(**{f"test_{n}": f"def test_{n}(): pass" for n in names})
    commands: list[dict[str, Any]] = []
    for n in names:
        commands.append({"kind": "run_files", "payload": {"paths": [f"test_{n}.py"]}})
        commands.append({"kind": "run_ids", "payload": {"ids": [f"test_{n}.py::test_{n}"]}})
    commands.append({"kind": "no_more_items", "payload": {}})
    commands.append({"kind": "end_session", "payload": {}})
    # A test runs once its successor is queued, so test_b runs (registering
    # `Late`) before test_d's batch is collected.
    result = pytester.inline_run(plugins=[LazyDispatchPlugin(FakeConn(commands))])
    result.assertoutcome(passed=4)
    calls = (pytester.path / "calls.txt").read_text().split()
    assert {c: calls.count(c) for c in set(calls)} == {"report": 1, "finish": 4, "late": 1}


def test_lazy_collection_ships_the_resolved_maxfail():
    conn = FakeConn()
    config = SimpleNamespace(cache=None, option=SimpleNamespace(maxfail=2))
    LazyDispatchPlugin(conn).pytest_collection(_lazy_collection_session(config))
    assert conn.sent == [("lazy_ready", {"maxfail": 2})]


def test_session_roots_resolve_confcutdir_against_the_invocation_dir(tmp_path):
    cfg = _roots_config(tmp_path)
    cfg.known_args_namespace = SimpleNamespace(confcutdir="sub")
    cfg.invocation_params = SimpleNamespace(dir=tmp_path / "inv")
    assert _session_roots(cfg)["confcutdir"] == str(tmp_path / "inv" / "sub")
    # No invocation dir known: the value is passed through as given.
    del cfg.invocation_params
    assert _session_roots(cfg)["confcutdir"] == "sub"
    cfg.known_args_namespace = SimpleNamespace(confcutdir=None)
    assert "confcutdir" not in _session_roots(cfg)


@pytest.mark.parametrize(("returncode", "expected"), [(None, 2), (3, 3), (0, 0)])
def test_run_protocol_pytest_exit_ends_the_whole_run(returncode, expected):
    from rstest_worker._internal.dispatch import _run_protocol

    def protocol(item, nextitem):
        pytest.exit("enough", returncode=returncode)

    conn = FakeConn()
    item = FakeItem(
        "t.py::a", config=SimpleNamespace(hook=SimpleNamespace(pytest_runtest_protocol=protocol))
    )
    with pytest.raises(pytest.exit.Exception):
        _run_protocol(conn, item, None)
    assert conn.sent == [("session_exit", {"reason": "enough", "returncode": expected})]


# ── pytest-benchmark: measured benchmark tests go to the serial tail ─────────


def _bench_items():
    a = FakeItem("t.py::a")
    a.fixturenames = ["benchmark"]
    b = FakeItem("t.py::b")
    b.fixturenames = ["tmp_path"]
    return [a, b]


@pytest.mark.parametrize(
    ("bs", "serial"),
    [
        (SimpleNamespace(disabled=False, skip=False), [0]),  # measuring
        (SimpleNamespace(disabled=True, skip=False), []),  # plain pool run
        (SimpleNamespace(disabled=False, skip=True), []),  # --benchmark-skip
        (None, []),  # pytest-codspeed's benchmark fixture, no _benchmarksession
    ],
)
def test_eager_payload_pins_measured_benchmark_tests(monkeypatch, bs, serial):
    monkeypatch.setenv("RSTEST_SEND_IDS", "1")
    monkeypatch.setenv("RSTEST_WORKER_ID", "gw0")
    conn = FakeConn()
    config = SimpleNamespace(cache=None, _benchmarksession=bs)
    ItemDispatchPlugin(conn).pytest_collection_finish(
        SimpleNamespace(items=_bench_items(), config=config)
    )
    assert conn.sent[0][1]["serial"] == serial


def test_lazy_collect_pins_measured_benchmark_tests():
    conn = FakeConn()
    config = SimpleNamespace(
        invocation_params=_CWD_CONFIG.invocation_params,
        _benchmarksession=SimpleNamespace(disabled=False, skip=False),
    )
    items = _bench_items()
    session = SimpleNamespace(config=config, perform_collect=lambda paths, genitems: items)
    LazyDispatchPlugin(conn)._collect_files(session, ["t.py"], {})
    assert conn.sent[0][1]["serial"] == ["t.py::a"]
