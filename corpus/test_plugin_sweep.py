"""Unit tests for corpus/plugin_sweep.py (no venvs, no network)."""

import re
import sys
from pathlib import Path

import tomllib

sys.path.insert(0, str(Path(__file__).parent))

from plugin_sweep import PLUGINS, row_of

TOP100 = Path(__file__).parent.parent / "docs" / "reference" / "top-100-plugins.md"


def test_every_plugin_is_a_top100_row():
    table = set(re.findall(r"^\| \d+ \| ([^ |]+) \|", TOP100.read_text(), re.M))
    assert set(tomllib.loads(PLUGINS.read_text())) <= table


def test_row_of_uses_plugin_checks_own_row():
    assert row_of("pytest-x", {"row": "| \u2013 | pytest-x | ok |"}) == "| \u2013 | pytest-x | ok |"


def test_row_of_error_stays_one_table_row():
    row = row_of("pytest-x", {"error": "install failed: a|b\nmore"})
    assert "\n" not in row
    assert row.count("|") - row.count("\\|") == 7
