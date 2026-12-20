"""pytest-dependency chains: which collected tests a `depends` entry links."""

from __future__ import annotations

import sys
import types

import pytest
from rstest_worker._internal import depchains

pytest_plugins = ["pytester"]


@pytest.fixture
def loaded(monkeypatch):
    """`chains` acts only when pytest-dependency is imported; the names are
    resolved from the marks, so a stand-in module is enough."""
    monkeypatch.setitem(sys.modules, "pytest_dependency", types.ModuleType("pytest_dependency"))


class _Config:
    def __init__(self, automark: bool) -> None:
        self.automark = automark

    def getini(self, name: str) -> bool:
        assert name == "automark_dependency"
        return self.automark


def _chains(pytester, files: dict[str, str], automark: bool = False) -> dict[str, str]:
    pytester.makeini("[pytest]\nmarkers = dependency\n")
    for name, src in files.items():
        pytester.makepyfile(**{name: src})
    items = pytester.getitems(pytester.path)
    linked = depchains.chains(items, _Config(automark))
    return {items[int(i)].nodeid: items[root].nodeid for i, root in linked.items()}


def test_inert_without_the_plugin(pytester, monkeypatch):
    monkeypatch.delitem(sys.modules, "pytest_dependency", raising=False)
    src = """
import pytest
@pytest.mark.dependency()
def test_a(): pass
@pytest.mark.dependency(depends=["test_a"])
def test_b(): pass
"""
    assert _chains(pytester, {"test_m": src}) == {}


def test_module_scope_links_only_the_named_tests(pytester, loaded):
    src = """
import pytest
@pytest.mark.dependency()
def test_a(): pass
def test_free(): pass
@pytest.mark.dependency()
def test_c(): pass
@pytest.mark.dependency(depends=["test_a"])
def test_b(): pass
"""
    assert _chains(pytester, {"test_m": src}) == {
        "test_m.py::test_a": "test_m.py::test_a",
        "test_m.py::test_b": "test_m.py::test_a",
    }


def test_session_scope_links_across_files(pytester, loaded):
    a = """
import pytest
@pytest.mark.dependency()
def test_base(): pass
"""
    b = """
import pytest
@pytest.mark.dependency(depends=["test_a.py::test_base"], scope="session")
def test_cross(): pass
"""
    assert _chains(pytester, {"test_a": a, "test_b": b}) == {
        "test_a.py::test_base": "test_a.py::test_base",
        "test_b.py::test_cross": "test_a.py::test_base",
    }


def test_class_scope_and_custom_names(pytester, loaded):
    src = """
import pytest
class TestK:
    @pytest.mark.dependency(name="first")
    def test_one(self): pass
    @pytest.mark.dependency(depends=["first"], scope="class")
    def test_two(self): pass
@pytest.mark.dependency(depends=["TestK::test_one"])
def test_by_default_name(): pass
"""
    # `name=` replaces the default name, so "TestK::test_one" matches nothing.
    assert _chains(pytester, {"test_k": src}) == {
        "test_k.py::TestK::test_one": "test_k.py::TestK::test_one",
        "test_k.py::TestK::test_two": "test_k.py::TestK::test_one",
    }


def test_module_names_do_not_cross_files(pytester, loaded):
    a = """
import pytest
@pytest.mark.dependency()
def test_base(): pass
"""
    b = """
import pytest
@pytest.mark.dependency(depends=["test_base"])
def test_child(): pass
"""
    # Module scope looks only in the dependent's own module: plain pytest
    # skips test_child too, so there is nothing to keep together.
    assert _chains(pytester, {"test_a": a, "test_b": b}) == {}


def test_automark_registers_unmarked_tests(pytester, loaded):
    src = """
import pytest
def test_a(): pass
@pytest.mark.dependency(depends=["test_a"])
def test_b(): pass
"""
    assert _chains(pytester, {"test_m": src}) == {}
    assert _chains(pytester, {"test_m": src}, automark=True) == {
        "test_m.py::test_a": "test_m.py::test_a",
        "test_m.py::test_b": "test_m.py::test_a",
    }


def test_chains_merge_transitively(pytester, loaded):
    src = """
import pytest
@pytest.mark.dependency()
def test_a(): pass
@pytest.mark.dependency()
def test_b(): pass
@pytest.mark.dependency(depends=["test_b"])
def test_c(): pass
@pytest.mark.dependency(depends=["test_a", "test_c"])
def test_d(): pass
"""
    linked = _chains(pytester, {"test_m": src})
    assert set(linked.values()) == {"test_m.py::test_a"}
    assert len(linked) == 4
