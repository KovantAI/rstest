"""`rstest plugin-check`'s probe: the flags a plugin adds and what it paints."""

import sys
from importlib.metadata import EntryPoint

import pytest
from rstest_worker.pluginprobe import inspect_plugin, probe


@pytest.fixture
def inspect(tmp_path, monkeypatch):
    """Write modules, inspect them as `pytest11` entry points."""
    monkeypatch.syspath_prepend(tmp_path)
    before = set(sys.modules)

    def run(**modules):
        for name, src in modules.items():
            (tmp_path / f"{name}.py").write_text(src)
        return inspect_plugin([EntryPoint(name, name, "pytest11") for name in modules])

    yield run
    for name in set(sys.modules) - before:
        if name.startswith("probed_"):
            del sys.modules[name]


def test_flags_from_every_way_to_add_one(inspect):
    flags, terminal = inspect(
        probed_flags=(
            "def pytest_addoption(parser, pluginmanager):\n"
            "    parser.addini('x', 'help')\n"
            "    parser.addoption('--top', '-T')\n"
            "    parser.getgroup('g', 'desc').addoption('--grouped', action='store_true')\n"
            "    parser.getgroup('g')._addoption('--old')\n"
        )
    )
    assert flags == ["--grouped", "--old", "--top", "-T"]
    assert terminal == []


@pytest.mark.parametrize(
    ("source", "painted"),
    [
        ("def pytest_report_teststatus(report):\n    pass\n", ["pytest_report_teststatus"]),
        (
            "class Plugin:\n    def pytest_report_teststatus(self, report):\n        pass\n",
            ["pytest_report_teststatus"],
        ),
        (
            "from _pytest.terminal import TerminalReporter\nclass Fancy(TerminalReporter): pass\n",
            ["Fancy"],
        ),
        # Imported for a type hint, not painted with.
        ("from _pytest.terminal import TerminalReporter\n", []),
        # rstest prints this one's output at every worker count.
        ("def pytest_terminal_summary(terminalreporter):\n    pass\n", []),
    ],
)
def test_terminal_painters(inspect, source, painted):
    assert inspect(probed_paint=source)[1] == painted


def test_a_broken_entry_point_does_not_hide_the_others(inspect):
    flags, _ = inspect(
        probed_broken="raise SystemExit(3)\n",
        probed_ok="def pytest_addoption(parser):\n    parser.addoption('--ok')\n",
    )
    assert flags == ["--ok"]


def test_probe_of_an_unknown_distribution_is_empty(tmp_path):
    assert probe("no-such-dist-xyz", str(tmp_path)) == {}
