"""pytest's private surface, checked against real pytest (R13).

`rstest_worker._internal.pytest_private` is the only worker module allowed to
touch pytest privates. Unit tests fake those objects with `SimpleNamespace`,
so a re-vendor that renames one would pass them; this file runs a real session
on the VENDORED pytest (in a subprocess, since this process imported whichever
pytest runs the tests) and calls every accessor on live objects.

`pytest-upgrade-watch` overlays PyPI's latest pytest onto `_vendor/` and runs
this file, so a breaking release shows up before the re-vendor PR.

Run the probe by hand: `python python/tests/test_private_surface.py --probe`.
"""

from __future__ import annotations

import ast
import json
import os
import subprocess
import sys
from pathlib import Path

PYTHON_DIR = Path(__file__).resolve().parents[1]
WORKER = PYTHON_DIR / "rstest_worker"
MODULE = WORKER / "_internal" / "pytest_private.py"


def _private_names(tree: ast.AST) -> set[str]:
    """Private names a module reaches: `x._name`, `getattr(x, "_name")`,
    `from m import _name`. Dunders and rstest's own `_rstest_*` stamps aside."""
    out: set[str] = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Attribute):
            out.add(node.attr)
        elif isinstance(node, ast.ImportFrom):
            out.update(a.name for a in node.names)
        elif (
            isinstance(node, ast.Call)
            and isinstance(node.func, ast.Name)
            and node.func.id in ("getattr", "setattr", "hasattr")
            and len(node.args) >= 2
            and isinstance(node.args[1], ast.Constant)
            and isinstance(node.args[1].value, str)
        ):
            out.add(node.args[1].value)
    return {
        n
        for n in out
        if n.startswith("_") and not n.startswith("__") and not n.startswith("_rstest")
    }


def test_only_pytest_private_reaches_pytest_privates():
    names = _private_names(ast.parse(MODULE.read_text()))
    assert {"_setupstate", "_fixture_defs", "_folded_skips"} <= names  # the scan sees them
    leaks = {}
    for path in WORKER.rglob("*.py"):
        if "_vendor" in path.parts or path == MODULE:
            continue
        hit = _private_names(ast.parse(path.read_text())) & names
        if hit:
            leaks[str(path.relative_to(WORKER))] = sorted(hit)
    assert leaks == {}, "use rstest_worker._internal.pytest_private instead"


def test_private_surface_on_vendored_pytest(tmp_path):
    env = {**os.environ, "PYTHONPATH": str(PYTHON_DIR)}
    proc = subprocess.run(
        [sys.executable, __file__, "--probe", str(tmp_path)],
        env=env,
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert proc.returncode == 0, proc.stdout + proc.stderr
    result = json.loads(proc.stdout.splitlines()[-1])
    assert result["pytest"].startswith(str(WORKER / "_vendor")), result["pytest"]
    assert result["problems"] == [], "\n".join(result["problems"])
    # Every live check ran (a renamed hook would skip one silently).
    assert sorted(result["seen"]) == sorted(_LIVE_CHECKS), result["seen"]


_LIVE_CHECKS = [
    "collect_methods",
    "fixture_manager",
    "load_conftests",
    "fixture_setup",
    "setup_stack",
    "subtest",
    "folded_skips",
    "session_end",
]

_CONFTEST = """
import pytest

@pytest.fixture(scope="session")
def sess():
    return 1

@pytest.fixture
def fin(request, sess):
    request.addfinalizer(lambda: None)
    yield sess
"""

_TESTS = """
import pytest

def test_fixtures(fin):
    assert fin == 1

@pytest.mark.skip(reason="r")
def test_skipped():
    pass

def test_sub(subtests):
    with subtests.test(msg="m"):
        pass
"""


def _probe(project: Path) -> dict:
    """Run a real session on the vendored pytest and call every accessor."""
    import inspect

    sys.path.insert(0, str(WORKER / "_vendor"))  # as rstest_worker/__main__ does
    import _pytest
    import pytest
    from _pytest.assertion import assertstate_key
    from _pytest.fixtures import FixtureManager
    from rstest_worker._internal import pytest_private as pp

    problems: list[str] = []
    seen: set[str] = set()

    def check(cond: bool, what: str) -> None:
        if not cond:
            problems.append(what)

    def params(fn) -> list[str]:
        return list(inspect.signature(fn).parameters)

    # Signatures rstest relies on (fixturecompat reimplements the two lookups).
    main = pp.config_main()
    check(main is not None and "prog" in params(main), "_pytest.config._main(prog=) is gone")
    check(params(pp.teardown_yield_fixture) == ["fixturefunc", "it"], "_teardown_yield_fixture")
    check(list(pp.iter_rewritable_modules(["pkg/__init__.py"])) == ["pkg"], "_iter_rewritable")
    check(params(pp.folded_skips)[:2] == ["startpath", "skipped"], "_folded_skips signature")
    check(
        params(FixtureManager.getfixturedefs) == ["self", "argname", "node"],
        "FixtureManager.getfixturedefs signature",
    )
    check(
        params(getattr(FixtureManager, "_get_all_fixture_defs_for_node", None) or (lambda: 0))
        == ["self", "node"],
        "FixtureManager._get_all_fixture_defs_for_node",
    )

    calls = {"path": 0, "one_node": 0}

    class Probe:
        @pytest.hookimpl(tryfirst=True)
        def pytest_collection(self, session):
            collect_path, collect_one_node = pp.collect_methods(session)
            check(params(collect_path) == ["path", "path_cache"], "Session._collect_path signature")
            check(
                params(collect_one_node) == ["node", "handle_dupes"],
                "Session._collect_one_node signature",
            )

            def path_wrap(path, path_cache):
                calls["path"] += 1
                return collect_path(path, path_cache)

            def one_node_wrap(node, handle_dupes=True):
                calls["one_node"] += 1
                return collect_one_node(node, handle_dupes)

            pp.set_collect_methods(session, path_wrap, one_node_wrap)
            seen.add("collect_methods")

            fm = pp.fixture_manager(session)
            check(fm is not None, "Session._fixturemanager")
            check(isinstance(pp.fixturedefs_by_node(fm), dict), "_arg2node2fixturedefs")
            check(isinstance(pp.fixturedefs_by_nodeid(fm), dict), "_arg2nodeid2fixturedefs")
            check(isinstance(pp.pending_conftests(fm), dict), "_pending_conftests")
            seen.add("fixture_manager")

            config = session.config
            pp.load_conftests(
                config.pluginmanager,
                sub,
                config.getoption("importmode"),
                config.rootpath,
                config.getini("consider_namespace_packages"),
            )
            # The subdir's conftest is not loaded at startup: loading it now
            # holds it for its Directory, which dispatch's preload relies on.
            check(
                sub in (pp.pending_conftests(fm) or {}),
                "_loadconftestmodules did not hold the conftest in _pending_conftests",
            )
            seen.add("load_conftests")

        def pytest_collection_finish(self, session):
            check(calls["path"] > 0, "Session._collect_path not called by perform_collect")
            check(calls["one_node"] > 0, "Session._collect_one_node not called")

        @pytest.hookimpl(wrapper=True)
        def pytest_fixture_setup(self, fixturedef, request):
            if fixturedef.argname != "fin":
                return (yield)
            before = pp.fixture_finalizers(fixturedef)
            n = len(before) if isinstance(before, list) else -1
            active = pp.active_fixture_defs(request)
            check(isinstance(active, dict) and "sess" in active, "FixtureRequest._fixture_defs")
            try:
                return (yield)
            finally:
                after = pp.fixture_finalizers(fixturedef)
                check(
                    isinstance(after, list) and len(after) > n >= 0,
                    "FixtureDef._finalizers does not grow on addfinalizer",
                )
                seen.add("fixture_setup")

        def pytest_runtest_call(self, item):
            if item.name != "test_fixtures":
                return
            state = pp.setupstate(item.session)
            stack = state.stack
            check(isinstance(stack, dict) and item in stack, "SetupState.stack holds the item")
            for fins, exc in stack.values():
                check(isinstance(fins, list) and exc is None, "SetupState.stack value shape")
            check(params(state.teardown_exact) == ["nextitem"], "SetupState.teardown_exact")
            info = pp.fixtureinfo(item)
            check(
                info is not None and "fin" in info.names_closure and "fin" in info.name2fixturedefs,
                "Function._fixtureinfo",
            )
            seen.add("setup_stack")

        def pytest_runtest_logreport(self, report):
            if report.nodeid.endswith("test_sub") and report.when == "call":
                describe = pp.subtest_description(report)
                if describe is not None:  # the subtest's own report
                    check(isinstance(describe(), str), "SubtestReport._sub_test_description")
                    seen.add("subtest")
            if report.skipped and report.when == "setup":
                folded = pp.folded_skips(project, [report])
                check(len(folded) == 1 and len(folded[0]) == 4, "_folded_skips result shape")
                seen.add("folded_skips")

        @pytest.hookimpl(tryfirst=True)
        def pytest_sessionfinish(self, session):
            config = session.config
            check(isinstance(pp.cache_dir(config.cache), Path), "Cache._cachedir")
            tr = config.pluginmanager.get_plugin("terminalreporter")
            writer = pp.terminal_writer(tr)
            pp.set_terminal_writer(tr, writer)
            check(writer is not None and pp.terminal_writer(tr) is writer, "TerminalReporter._tw")
            hook = config.hook.pytest_report_collectionfinish
            kept = hook.get_hookimpls()[0].plugin
            pp.drop_hookimpls(hook, keep=kept)
            check([i.plugin for i in hook.get_hookimpls()] == [kept], "HookCaller._remove_plugin")
            rewritten, marked = pp.rewrite_names(config.stash[assertstate_key].hook)
            check(isinstance(rewritten, set) and isinstance(marked, set), "rewrite hook names")
            seen.add("session_end")

    sub = project / "sub"
    sub.mkdir()
    (sub / "conftest.py").write_text(_CONFTEST)
    (sub / "test_probe.py").write_text(_TESTS)
    code = pytest.main([str(project), "-q", "-p", "no:randomly"], plugins=[Probe()])
    check(code == 0, f"probe session exited {code}")
    return {"pytest": _pytest.__file__, "problems": problems, "seen": sorted(seen)}


if __name__ == "__main__" and sys.argv[1:2] == ["--probe"]:
    import tempfile

    target = Path(sys.argv[2]) if len(sys.argv) > 2 else Path(tempfile.mkdtemp())
    print(json.dumps(_probe(target.resolve())))
