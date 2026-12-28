"""Unit tests for the session entrypoints and the crash-containment wrapper."""

from __future__ import annotations

from typing import Any

from rstest_worker._internal import runner_pytest
from rstest_worker._internal.dispatch import ItemDispatchPlugin, LazyDispatchPlugin
from rstest_worker._internal.stream import StreamPlugin


class FakeConn:
    def __init__(self) -> None:
        self.sent: list[tuple[str, Any]] = []

    def send(self, kind: str, payload: Any) -> None:
        self.sent.append((kind, payload))

    hold = send


def _capture_main(monkeypatch):
    captured: dict[str, Any] = {}
    monkeypatch.setattr(
        runner_pytest,
        "_pytest_main",
        lambda args, plugins: captured.update(args=args, plugins=plugins) or 0,
    )
    return captured


def test_pytest_main_names_the_program_rstest(monkeypatch):
    # pytest.main() would print `usage: pytest.main() [options]` on a usage
    # error; the worker passes prog="rstest" through pytest's _main instead.
    import _pytest.config

    seen: dict[str, Any] = {}
    monkeypatch.setattr(
        _pytest.config,
        "_main",
        lambda *, args, plugins, prog: seen.update(args=args, plugins=plugins, prog=prog) or 3,
    )
    assert runner_pytest._pytest_main(["t.py"], plugins=["p"]) == 3
    assert seen == {"args": ["t.py"], "plugins": ["p"], "prog": "rstest"}


def test_pytest_main_falls_back_without_a_prog_parameter(monkeypatch):
    import _pytest.config

    monkeypatch.setattr(_pytest.config, "_main", lambda *, args, plugins: 9)
    monkeypatch.setattr(runner_pytest.pytest, "main", lambda args, plugins: 5)
    assert runner_pytest._pytest_main(["t.py"], plugins=[]) == 5


def test_pytest_main_falls_back_when_private_main_is_gone(monkeypatch):
    import _pytest.config

    monkeypatch.delattr(_pytest.config, "_main")
    seen: dict[str, Any] = {}
    monkeypatch.setattr(
        runner_pytest.pytest, "main", lambda args, plugins: seen.update(args=args) or 6
    )
    assert runner_pytest._pytest_main(["t.py"], plugins=[]) == 6
    assert seen == {"args": ["t.py"]}


def test_usage_error_names_rstest_not_pytest_main(capsys):
    # Real vendored pytest: an unknown flag is a usage error naming rstest.
    assert runner_pytest._pytest_main(["--no-such-flag-xyz"], plugins=[]) == 4
    err = capsys.readouterr().err
    assert "usage: rstest [options]" in err
    assert "pytest.main()" not in err


def test_run_uses_stream_plugin(monkeypatch):
    captured = _capture_main(monkeypatch)
    assert runner_pytest.run(["t.py"], FakeConn()) == 0
    assert captured["args"] == ["t.py"]
    assert isinstance(captured["plugins"][0], StreamPlugin)


def test_run_reports_collected_count_for_progress(monkeypatch):
    # The single session sends its (post-deselection) item count so the
    # orchestrator can print pytest's `[ NN%]` column.
    captured = _capture_main(monkeypatch)
    runner_pytest.run(["t.py"], FakeConn())
    plugin = captured["plugins"][0]
    assert isinstance(plugin, runner_pytest.SessionStreamPlugin)
    plugin.pytest_collection_finish(type("S", (), {"items": [object(), object()]})())
    assert plugin._conn.sent == [("collection_done", {"count": 2, "hash": ""})]


class _FakeDebugpy:
    """Stand-in for the `debugpy` module: records listen/wait calls."""

    def __init__(self) -> None:
        self.listened: list[tuple[str, int]] = []
        self.waited = 0

    def listen(self, addr) -> None:
        self.listened.append(addr)

    def wait_for_client(self) -> None:
        self.waited += 1


def _clear_debug_env(monkeypatch) -> None:
    monkeypatch.delenv("RSTEST_DEBUGPY_PORT", raising=False)
    monkeypatch.delenv("RSTEST_DEBUGPY_LISTENING", raising=False)


def test_maybe_start_debugpy_noop_without_env(monkeypatch):
    # No RSTEST_DEBUGPY_PORT: must not import debugpy or block.
    _clear_debug_env(monkeypatch)
    import sys

    monkeypatch.setitem(sys.modules, "debugpy", _FakeDebugpy())
    runner_pytest._maybe_start_debugpy()
    assert sys.modules["debugpy"].waited == 0  # type: ignore[attr-defined]


def test_maybe_start_debugpy_listens_and_waits(monkeypatch, capsys):
    # With the port set and debugpy present: listen on 127.0.0.1:PORT, wait for
    # the client, and record that we are listening (idempotency marker).
    import json
    import os
    import sys

    _clear_debug_env(monkeypatch)
    monkeypatch.setenv("RSTEST_DEBUGPY_PORT", "5678")
    fake = _FakeDebugpy()
    monkeypatch.setitem(sys.modules, "debugpy", fake)
    runner_pytest._maybe_start_debugpy()
    assert fake.listened == [("127.0.0.1", 5678)]
    assert fake.waited == 1
    assert os.environ["RSTEST_DEBUGPY_LISTENING"] == "5678"
    # A machine-readable ready line rides stderr so the editor attaches
    # deterministically.
    ready = next(
        json.loads(line) for line in capsys.readouterr().err.splitlines() if line.startswith("{")
    )
    assert ready == {"event": "debugpy", "host": "127.0.0.1", "port": 5678}


def test_maybe_start_debugpy_idempotent_across_children(monkeypatch):
    # A re-imported child (multiprocessing spawn) already listening on this port
    # must not bind again.
    import sys

    _clear_debug_env(monkeypatch)
    monkeypatch.setenv("RSTEST_DEBUGPY_PORT", "5678")
    monkeypatch.setenv("RSTEST_DEBUGPY_LISTENING", "5678")
    fake = _FakeDebugpy()
    monkeypatch.setitem(sys.modules, "debugpy", fake)
    runner_pytest._maybe_start_debugpy()
    assert fake.listened == []
    assert fake.waited == 0


def test_maybe_start_debugpy_degrades_without_debugpy(monkeypatch, capsys):
    # No debugpy installed: print a hint to stderr and return (no raise), so the
    # session still runs without a debugger.
    import builtins
    import sys

    _clear_debug_env(monkeypatch)
    monkeypatch.setenv("RSTEST_DEBUGPY_PORT", "5678")
    monkeypatch.delitem(sys.modules, "debugpy", raising=False)
    real_import = builtins.__import__

    def no_debugpy(name, *args, **kwargs):
        if name == "debugpy":
            raise ImportError("no debugpy")
        return real_import(name, *args, **kwargs)

    monkeypatch.setattr(builtins, "__import__", no_debugpy)
    runner_pytest._maybe_start_debugpy()  # must not raise
    assert "debugpy" in capsys.readouterr().err


def test_maybe_start_debugpy_swallows_listen_errors(monkeypatch, capsys):
    # A listen() failure (e.g. port in use) is caught, reported, and never kills
    # the run.
    import sys

    _clear_debug_env(monkeypatch)
    monkeypatch.setenv("RSTEST_DEBUGPY_PORT", "5678")

    class _Boom(_FakeDebugpy):
        def listen(self, addr):
            raise RuntimeError("port in use")

    monkeypatch.setitem(sys.modules, "debugpy", _Boom())
    runner_pytest._maybe_start_debugpy()  # must not raise
    assert "could not start debugpy" in capsys.readouterr().err


def test_run_adds_maxfail_exemptions_only_with_a_quarantine(monkeypatch):
    from rstest_worker._internal.retry import MaxfailExemptions

    monkeypatch.delenv("RSTEST_AUTO_QUARANTINE", raising=False)
    monkeypatch.delenv("RSTEST_QUARANTINE", raising=False)
    captured = _capture_main(monkeypatch)
    runner_pytest.run(["t.py"], FakeConn())
    assert not any(isinstance(p, MaxfailExemptions) for p in captured["plugins"])
    monkeypatch.setenv("RSTEST_QUARANTINE", "t.py::flaky")
    runner_pytest.run(["t.py"], FakeConn())
    assert isinstance(captured["plugins"][-1], MaxfailExemptions)


def test_session_collection_done_reports_deselected(monkeypatch):
    captured = _capture_main(monkeypatch)
    runner_pytest.run(["t.py"], FakeConn())
    plugin = captured["plugins"][0]
    plugin.pytest_deselected([object(), object(), object()])
    plugin.pytest_collection_finish(type("S", (), {"items": [object()]})())
    assert plugin._conn.sent == [("collection_done", {"count": 1, "hash": "", "deselected": 3})]


def test_session_tells_the_orchestrator_about_a_real_sigint_only():
    import pytest

    plugin = runner_pytest.SessionStreamPlugin(FakeConn())
    # pytest's own Interrupted (-x, collection errors) is not a SIGINT.
    plugin.pytest_keyboard_interrupt(type("E", (), {"type": pytest.Session.Interrupted})())
    assert plugin._conn.sent == []
    plugin.pytest_keyboard_interrupt(type("E", (), {"type": KeyboardInterrupt})())
    assert plugin._conn.sent == [("interrupted", {})]


def test_run_session_uses_item_dispatch_plugin(monkeypatch):
    captured = _capture_main(monkeypatch)
    runner_pytest.run_session(["t.py"], FakeConn())
    assert isinstance(captured["plugins"][0], ItemDispatchPlugin)


def test_run_lazy_session_uses_lazy_dispatch_plugin(monkeypatch):
    captured = _capture_main(monkeypatch)
    runner_pytest.run_lazy_session(["t.py"], FakeConn())
    assert isinstance(captured["plugins"][0], LazyDispatchPlugin)


def test_run_copies_args_not_aliases(monkeypatch):
    captured = _capture_main(monkeypatch)
    original = ["t.py"]
    runner_pytest.run(original, FakeConn())
    assert captured["args"] == original
    assert captured["args"] is not original  # list(args) defensively copied


def test_contained_returns_session_exit_status():
    assert runner_pytest._contained(lambda: 3, FakeConn()) == 3


def test_prime_coverage_core_sets_ctrace_for_cov_context(monkeypatch):
    monkeypatch.delenv("COVERAGE_CORE", raising=False)
    runner_pytest._prime_coverage_core(["--cov-context=test"])
    import os

    assert os.environ["COVERAGE_CORE"] == "ctrace"


def test_prime_coverage_core_respects_user_choice(monkeypatch):
    monkeypatch.setenv("COVERAGE_CORE", "sysmon")
    runner_pytest._prime_coverage_core(["--cov-context=test"])
    import os

    assert os.environ["COVERAGE_CORE"] == "sysmon"


def test_prime_coverage_core_noop_without_cov_context(monkeypatch):
    monkeypatch.delenv("COVERAGE_CORE", raising=False)
    runner_pytest._prime_coverage_core(["t.py"])
    import os

    assert "COVERAGE_CORE" not in os.environ


def test_contained_maps_keyboard_interrupt_to_2():
    # pytest's Interrupted subclasses KeyboardInterrupt -> exit 2, no crash.
    def raise_interrupt():
        raise KeyboardInterrupt

    conn = FakeConn()
    assert runner_pytest._contained(raise_interrupt, conn) == 2
    assert conn.sent == []  # errors already reported via collectreport


def test_contained_reports_base_exception_as_collect_error():
    # A config-time Skipped (importorskip) escaping pytest.main must be caught,
    # reported once, and downgraded to exit 1 instead of killing the worker.
    def raise_skipped():
        raise BaseException("config-time boom")

    conn = FakeConn()
    assert runner_pytest._contained(raise_skipped, conn) == 1
    assert len(conn.sent) == 1
    kind, payload = conn.sent[0]
    assert kind == "collect_error"
    assert payload["path"] == "<session: BaseException>"
    assert "config-time boom" in payload["longrepr"]


def _early_cov(monkeypatch, worker_id, erase=None, **opts):
    """Run KeepEarlyCoverage's early hook on a fake early config; return
    (parsed options after the hook, config files gw0 erased)."""
    from types import SimpleNamespace

    if worker_id is None:
        monkeypatch.delenv("RSTEST_WORKER_ID", raising=False)
    else:
        monkeypatch.setenv("RSTEST_WORKER_ID", worker_id)
    erased: list[str] = []
    monkeypatch.setattr(runner_pytest, "_erase_coverage_data", erase or erased.append)
    ns = SimpleNamespace(**{"cov_source": ["."], "cov_append": False, "no_cov": False, **opts})
    gen = runner_pytest.KeepEarlyCoverage().pytest_load_initial_conftests(
        SimpleNamespace(known_args_namespace=ns)
    )
    next(gen)
    return ns, erased


def test_early_cov_standalone_untouched(monkeypatch):
    ns, erased = _early_cov(monkeypatch, None)
    assert ns.cov_append is False and erased == []


def test_early_cov_without_cov_untouched(monkeypatch):
    ns, erased = _early_cov(monkeypatch, "gw0", cov_source=None)
    assert ns.cov_append is False and erased == []


def test_early_cov_honors_user_append_and_no_cov(monkeypatch):
    ns, erased = _early_cov(monkeypatch, "gw0", cov_append=True)
    assert erased == []
    ns, erased = _early_cov(monkeypatch, "gw0", no_cov=True)
    assert ns.cov_append is False and erased == []


def test_early_cov_only_gw0_erases(monkeypatch):
    # Every worker skips pytest-cov's own (parallel) erase; gw0 alone erases
    # .coverage up front. The options are pytest's parsed ones, so --cov from
    # ini addopts counts the same as one on the command line.
    ns, erased = _early_cov(monkeypatch, "gw1")
    assert ns.cov_append is True and erased == []
    ns, erased = _early_cov(monkeypatch, "gw0", cov_config="setup.cfg")
    assert ns.cov_append is True and erased == ["setup.cfg"]


def test_early_cov_without_coverage_installed_leaves_options(monkeypatch):
    # gw0 cannot erase without coverage: no cov_append either, so
    # pytest-cov reports the missing dependency its own way.
    def no_coverage(config_file):
        raise ImportError("No module named 'coverage'")

    ns, _ = _early_cov(monkeypatch, "gw0", erase=no_coverage)
    assert ns.cov_append is False


def test_erase_coverage_data_retries_transient_lock(monkeypatch, tmp_path):
    import coverage

    monkeypatch.chdir(tmp_path)
    monkeypatch.setattr("time.sleep", lambda _s: None)
    calls = []

    def flaky_erase(self):
        calls.append(1)
        if len(calls) < 3:
            raise PermissionError("[WinError 5] Access is denied")

    monkeypatch.setattr(coverage.Coverage, "erase", flaky_erase)
    runner_pytest._erase_coverage_data(".coveragerc")
    assert len(calls) == 3


def test_erase_coverage_data_warns_when_lock_persists(monkeypatch, tmp_path, capsys):
    import coverage

    monkeypatch.chdir(tmp_path)
    monkeypatch.setattr("time.sleep", lambda _s: None)

    def locked(self):
        raise PermissionError("[WinError 5] Access is denied")

    monkeypatch.setattr(coverage.Coverage, "erase", locked)
    runner_pytest._erase_coverage_data(".coveragerc")
    assert "could not erase stale coverage data" in capsys.readouterr().err


def test_erase_coverage_data_removes_stale_file(monkeypatch, tmp_path):
    monkeypatch.chdir(tmp_path)
    # Set by an outer coverage session (`fermut coverage`), it would redirect
    # the erase to that session's live data file.
    monkeypatch.delenv("COVERAGE_FILE", raising=False)
    (tmp_path / ".coverage").write_bytes(b"stale")
    runner_pytest._erase_coverage_data(".coveragerc")
    assert not (tmp_path / ".coverage").exists()


class _FakeCov:
    def __init__(self) -> None:
        self.calls: list[str] = []

    def stop(self) -> None:
        self.calls.append("stop")

    def save(self) -> None:
        import warnings

        warnings.warn("No data was collected", stacklevel=1)
        self.calls.append("save")


def _cov_session(cov, *, workerinput=True, no_cov=False):
    from types import SimpleNamespace

    plugin = SimpleNamespace(
        cov_controller=SimpleNamespace(cov=cov), options=SimpleNamespace(no_cov=no_cov)
    )
    config = SimpleNamespace(pluginmanager=SimpleNamespace(get_plugin=lambda name: plugin))
    if workerinput:
        config.workerinput = {}
    return SimpleNamespace(config=config)


def test_keep_early_coverage_saves_the_central_data_in_a_pool_worker():
    import warnings

    cov = _FakeCov()
    with warnings.catch_warnings():
        warnings.simplefilter("error")  # a suite's filterwarnings=error
        runner_pytest.KeepEarlyCoverage().pytest_sessionstart(_cov_session(cov))
    assert cov.calls == ["stop", "save"]


def test_keep_early_coverage_leaves_other_sessions_alone():
    cov = _FakeCov()
    keep = runner_pytest.KeepEarlyCoverage()
    keep.pytest_sessionstart(_cov_session(cov, workerinput=False))
    keep.pytest_sessionstart(_cov_session(cov, no_cov=True))
    keep.pytest_sessionstart(_cov_session(None))
    assert cov.calls == []
