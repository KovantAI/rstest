"""Unit tests for corpus/usage_scan.py (no bq, no gh, no network)."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))

from usage_scan import scan_file, summarize, top100


def test_summarize_drops_mirrors_from_shares_but_not_total():
    rows = [
        {
            "ci": "true",
            "installer": "uv",
            "py": "3.12",
            "os": "Linux",
            "version": "1",
            "country": "US",
            "n": "6",
        },
        {
            "ci": None,
            "installer": "pip",
            "py": "3.14",
            "os": "Darwin",
            "version": "2",
            "country": "DE",
            "n": "2",
        },
        {
            "ci": None,
            "installer": "bandersnatch",
            "py": None,
            "os": None,
            "version": "2",
            "country": "US",
            "n": "2",
        },
    ]
    s = summarize(rows)
    assert (s["total"], s["real"], s["ci"]) == (10, 8, 6)
    assert s["by"]["py"] == [("3.12", 75), ("3.14", 25)]
    assert ("bandersnatch", 20) in s["by"]["installer"]


def test_scan_file_needs_the_python_package_not_the_rust_crate():
    plugins = ["pytest-asyncio", "hypothesis", "pytest-cov"]
    py = '[dependency-groups]\ndev = ["rstest>=0.12.0", "pytest-asyncio>=1", "hypothesis"]\n'
    assert scan_file("pyproject.toml", py, plugins) == (
        True,
        [">=0.12.0"],
        ["pytest-asyncio", "hypothesis"],
    )
    # A bare mention (comment, prose) is not a dependency; nor is a lookalike plugin.
    assert scan_file("pyproject.toml", "# uses rstest\n", plugins) == (False, [], [])
    assert scan_file("pyproject.toml", '["pytest-cov-ext"]\n"rstest"', plugins)[2] == []


def test_scan_file_reads_uv_lock_package_entries():
    assert scan_file("uv.lock", '[[package]]\nname = "rstest"\n', [])[0] is True
    assert scan_file("uv.lock", '[[package]]\nname = "rstest-bdd"\n', [])[0] is False


def test_top100_reads_the_table():
    names = top100()
    assert len(names) == 100 and names[0] == "pytest-asyncio"


def test_cmd_pypi_exits_cleanly_when_dry_run_has_no_byte_count(monkeypatch):
    import argparse

    import pytest
    import usage_scan

    monkeypatch.setattr(usage_scan, "sh", lambda *a: "Query will process unknown amount")
    with pytest.raises(SystemExit, match="can't read bytes"):
        usage_scan.cmd_pypi(argparse.Namespace(days=1, max_gb=1))
