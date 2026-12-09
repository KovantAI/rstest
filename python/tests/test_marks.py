"""closest_marker: the same answer as get_closest_marker, without the walk on a miss.
drop_unless_marked: per-test plugins leave a session that has no test they act on."""

from __future__ import annotations

import uuid
from types import SimpleNamespace

import pytest
from rstest_worker._internal import runner_pytest
from rstest_worker._internal.marks import closest_marker
from rstest_worker._internal.stream import StreamPlugin

MARKED_SRC = """
import pytest

pytestmark = pytest.mark.module_mark

@pytest.mark.class_mark
class TestC:
    @pytest.mark.func_mark
    @pytest.mark.parametrize("x", [pytest.param(1, marks=pytest.mark.param_mark)])
    def test_a(self, x):
        pass

@pytest.fixture
def added(request):
    request.node.add_marker(pytest.mark.setup_mark)

def test_b(added):
    pass
"""

NAMES = ("module_mark", "class_mark", "func_mark", "param_mark", "setup_mark", "absent")


def test_matches_get_closest_marker_on_real_items(tmp_path):
    name = f"test_marks_{uuid.uuid4().hex[:8]}.py"
    (tmp_path / name).write_text(MARKED_SRC)
    seen: dict[str, dict[str, bool]] = {}

    class Probe:
        @pytest.hookimpl(trylast=True)
        def pytest_runtest_call(self, item):
            for n in NAMES:
                assert closest_marker(item, n) is item.get_closest_marker(n), n
            seen[item.name] = {n: closest_marker(item, n) is not None for n in NAMES}

    status = runner_pytest._pytest_main(
        [str(tmp_path / name), "-q", "-p", "no:cacheprovider", "-p", "no:randomly"],
        plugins=[Probe()],
    )
    assert int(status) == 0
    assert seen["test_a[1]"] == {
        "module_mark": True,
        "class_mark": True,
        "func_mark": True,
        "param_mark": True,
        "setup_mark": False,
        "absent": False,
    }
    assert seen["test_b"]["setup_mark"] is True, "a marker added during setup"
    assert seen["test_b"]["absent"] is False


def test_unmarked_timeout_lookup_skips_the_marker_walk(monkeypatch):
    monkeypatch.delenv("RSTEST_TIMEOUT", raising=False)
    monkeypatch.delenv("RSTEST_DOCTOR", raising=False)

    def walk(name):
        raise AssertionError(f"walked the node chain for {name!r}")

    item = SimpleNamespace(nodeid="t.py::t", keywords={"t", "t.py"}, get_closest_marker=walk)
    assert StreamPlugin(SimpleNamespace(send=lambda *a: None))._effective_timeout(item) is None


def _registered_during_tests(tmp_path, source, plugin):
    """Whether `plugin` is still registered when each test runs."""
    name = f"test_prune_{uuid.uuid4().hex[:8]}.py"
    (tmp_path / name).write_text(source)
    seen = []

    class Probe:
        # logstart, not runtest_call: an isolated test's call runs in a fork.
        def pytest_configure(self, config):
            self.config = config

        def pytest_runtest_logstart(self, nodeid, location):
            seen.append(self.config.pluginmanager.is_registered(plugin))

    runner_pytest._pytest_main(
        [str(tmp_path / name), "-q", "-p", "no:cacheprovider", "-p", "no:randomly"],
        plugins=[plugin, Probe()],
    )
    return seen


UNMARKED_SRC = "def test_a():\n    pass\n"
FLAKY_MARKED_SRC = "import pytest\n@pytest.mark.flaky(reruns=1)\ndef test_a():\n    pass\n"
ISOLATED_MARKED_SRC = "import pytest\n@pytest.mark.isolated\ndef test_a():\n    pass\n"


def _plugins():
    from rstest_worker._internal.isolate import IsolatedTests
    from rstest_worker._internal.retry import FlakyReruns, PoolMarkReruns

    return [
        (lambda: FlakyReruns(), FLAKY_MARKED_SRC),
        (lambda: PoolMarkReruns(prune=True), FLAKY_MARKED_SRC),
        (lambda: IsolatedTests(prune=True), ISOLATED_MARKED_SRC),
    ]


@pytest.mark.parametrize("index", range(3), ids=["flaky", "pool-mark", "isolated"])
def test_mark_plugins_leave_a_session_without_their_mark(tmp_path, index):
    make, marked = _plugins()[index]
    assert _registered_during_tests(tmp_path, UNMARKED_SRC, make()) == [False]
    assert _registered_during_tests(tmp_path, marked, make()) == [True]


def test_lazy_sessions_keep_the_mark_plugins(tmp_path):
    # A lazy session collects file by file: a later file may carry the mark.
    from rstest_worker._internal.isolate import IsolatedTests
    from rstest_worker._internal.retry import PoolMarkReruns

    for plugin in (PoolMarkReruns(), IsolatedTests()):
        assert _registered_during_tests(tmp_path, UNMARKED_SRC, plugin) == [True]
