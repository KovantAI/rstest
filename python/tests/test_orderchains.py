"""pytest-order / pytest-ordering chains: which collected tests an ordering
mark keeps on one worker, in the plugin's sorted order."""

from __future__ import annotations

import sys
import types

from rstest_worker._internal import depchains

pytest_plugins = ["pytester"]


class _Grab:
    def pytest_collection_finish(self, session) -> None:
        self.items = list(session.items)


def _chains(pytester, files: dict[str, str], *args: str) -> dict[str, str]:
    """Collect for real (pytest-order sorts at modifyitems), then map each
    linked nodeid to its chain root's nodeid."""
    pytester.makeini("[pytest]\nmarkers =\n    run\n    dependency\n")
    for name, src in files.items():
        pytester.makepyfile(**{name: src})
    grab = _Grab()  # session.items after modifyitems (genitems is pre-sort)
    pytester.inline_run("--collect-only", *args, plugins=[grab])
    items = grab.items
    linked = depchains.chains(items, items[0].config)
    return {items[int(i)].nodeid: items[root].nodeid for i, root in linked.items()}


_A = """
import pytest
@pytest.mark.order(2)
def test_two(): pass
def test_free(): pass
@pytest.mark.order(1)
def test_one(): pass
"""
_B = """
import pytest
@pytest.mark.order("last")
def test_end(): pass
@pytest.mark.order(0)
def test_zero(): pass
"""


def test_inert_without_the_plugins(pytester, monkeypatch):
    monkeypatch.delitem(sys.modules, "pytest_order", raising=False)
    monkeypatch.delitem(sys.modules, "pytest_ordering", raising=False)
    monkeypatch.delitem(sys.modules, "pytest_dependency", raising=False)
    assert _chains(pytester, {"test_order_a": _A}, "-p", "no:pytest_order") == {}


def test_session_scope_links_every_indexed_test_across_files(pytester):
    root = "test_order_b.py::test_zero"  # order(0) sorts first
    assert _chains(pytester, {"test_order_a": _A, "test_order_b": _B}) == {
        root: root,
        "test_order_a.py::test_one": root,
        "test_order_a.py::test_two": root,
        "test_order_b.py::test_end": root,
    }


def test_module_scope_keeps_one_chain_per_module(pytester):
    got = _chains(pytester, {"test_order_a": _A, "test_order_b": _B}, "--order-scope=module")
    assert got == {
        "test_order_a.py::test_one": "test_order_a.py::test_one",
        "test_order_a.py::test_two": "test_order_a.py::test_one",
        "test_order_b.py::test_zero": "test_order_b.py::test_zero",
        "test_order_b.py::test_end": "test_order_b.py::test_zero",
    }


def test_relative_marks_link_the_named_unmarked_test(pytester):
    a = """
def test_setup(): pass
"""
    b = """
import pytest
def test_free(): pass
@pytest.mark.order(after="test_order_a.py::test_setup")
def test_uses_setup(): pass
"""
    assert _chains(pytester, {"test_order_a": a, "test_order_b": b}) == {
        "test_order_a.py::test_setup": "test_order_a.py::test_setup",
        "test_order_b.py::test_uses_setup": "test_order_a.py::test_setup",
    }


def test_internals_change_falls_back_to_every_order_mark(pytester, monkeypatch):
    import pytest_order.sorter

    def broken(*_a, **_k):
        raise AttributeError("renamed")

    monkeypatch.setattr(pytest_order.sorter, "Sorter", broken)
    got = _chains(pytester, {"test_order_a": _A, "test_order_b": _B}, "-p", "no:pytest_order")
    assert set(got) == {
        "test_order_a.py::test_two",
        "test_order_a.py::test_one",
        "test_order_b.py::test_end",
        "test_order_b.py::test_zero",
    }
    assert len(set(got.values())) == 1


def test_pytest_ordering_links_run_order_marks(pytester, monkeypatch):
    # The plugin turns `first` etc. into run(order=...) at modifyitems; the
    # stand-in module is enough for the marks written as run(order=...).
    monkeypatch.setitem(sys.modules, "pytest_ordering", types.ModuleType("pytest_ordering"))
    monkeypatch.delitem(sys.modules, "pytest_order", raising=False)
    src = """
import pytest
@pytest.mark.run(order=1)
def test_one(): pass
def test_free(): pass
@pytest.mark.run()
def test_no_order(): pass
@pytest.mark.run(order=-1)
def test_last(): pass
"""
    assert _chains(pytester, {"test_order_m": src}, "-p", "no:pytest_order") == {
        "test_order_m.py::test_one": "test_order_m.py::test_one",
        "test_order_m.py::test_last": "test_order_m.py::test_one",
    }


def test_order_and_dependency_chains_merge(pytester, monkeypatch):
    monkeypatch.setitem(sys.modules, "pytest_dependency", types.ModuleType("pytest_dependency"))
    src = """
import pytest
@pytest.mark.dependency()
def test_a(): pass
@pytest.mark.dependency(depends=["test_a"])
def test_b(): pass
@pytest.mark.order(1)
def test_c(): pass
@pytest.mark.order(2)
@pytest.mark.dependency()
def test_d(): pass
@pytest.mark.dependency(depends=["test_d"])
def test_e(): pass
"""
    got = _chains(pytester, {"test_order_m": src})
    # test_e depends on test_d (pytest-dependency), which is ordered after
    # test_c (pytest-order): one chain, rooted at test_c (sorted first).
    assert got == {
        "test_order_m.py::test_c": "test_order_m.py::test_c",
        "test_order_m.py::test_d": "test_order_m.py::test_c",
        "test_order_m.py::test_a": "test_order_m.py::test_a",
        "test_order_m.py::test_b": "test_order_m.py::test_a",
        "test_order_m.py::test_e": "test_order_m.py::test_c",
    }


def test_pytestrail_steps_of_one_case_form_one_chain(monkeypatch):
    """pytest-pytestrail reports a steps case once its last step's report
    arrives, from the reports it holds in memory: every step must run in the
    one process, in the step order its modifyitems sorted."""
    for name in ("pytest_order", "pytest_ordering", "pytest_dependency"):
        monkeypatch.delitem(sys.modules, name, raising=False)

    def item(case_id=None, step=None):
        it = types.SimpleNamespace()
        if case_id is not None:
            it.pytestrail_case = types.SimpleNamespace(case_id=case_id, step=step)
        return it

    items = [item(7, 1), item(1), item(7, 2), item(), item(8, 1), item(7, 3), item(8, 2)]
    monkeypatch.delitem(sys.modules, "pytest_pytestrail", raising=False)
    assert depchains.chains(items, None) == {}
    monkeypatch.setitem(sys.modules, "pytest_pytestrail", types.ModuleType("pytest_pytestrail"))
    assert depchains.chains(items, None) == {"0": 0, "2": 0, "5": 0, "4": 4, "6": 4}
