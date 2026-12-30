"""Checks behind persona steps that judge timing-sensitive logs, tested on
recorded runs so a slow-starting worker cannot flake them."""

import sys

import pytest
from steps.migration import reversed_dispatch_ok
from steps.onboarding import parity_problems, recorded_parity


def _rows(*pairs):
    return [{"i": i, "w": w} for w, i in pairs]


def test_reversed_dispatch_tolerates_a_late_starting_worker():
    # macOS CI: gw0 took item 19 but started late, so gw1 logged 17 and 16
    # before gw0 logged 19.
    gw1 = [17, 16, 15, 14, 12, 9, 7, 5, 4, 3, 1, 0]
    gw0 = [19, 18, 13, 11, 10, 8, 6, 2]
    rows = _rows(*[("gw1", i) for i in gw1[:2]], *[("gw0", i) for i in gw0])
    rows += _rows(*[("gw1", i) for i in gw1[2:]])
    ok, _ = reversed_dispatch_ok(rows, 20, 19)
    assert ok


def test_reversed_dispatch_rejects_an_unreversed_run():
    rows = _rows(*[("gw0", i) for i in range(0, 20, 2)], *[("gw1", i) for i in range(1, 20, 2)])
    ok, _ = reversed_dispatch_ok(rows, 20, 19)
    assert not ok


def test_reversed_dispatch_rejects_19_arriving_after_another_item():
    rows = _rows(("gw0", 18), ("gw0", 19), *[("gw1", i) for i in range(17, -1, -1)])
    ok, _ = reversed_dispatch_ok(rows, 20, 19)
    assert not ok


def test_write_file_rewrite_never_reuses_a_stale_pyc(tmp_path):
    # CI flake: `return 5` -> `return 6` (same size) landed in the same second
    # as the first write, so CPython's mtime+size .pyc check ran the old body.
    import os
    import py_compile
    import subprocess
    import sys
    import time

    from _harness import write_file

    src = write_file(tmp_path / "mod.py", "def f():\n    return 5\n")
    # Old mtime a few seconds ahead: a plain rewrite lands before it, never after.
    t = int(time.time()) + 5
    os.utime(src, (t, t))
    py_compile.compile(str(src), invalidation_mode=py_compile.PycInvalidationMode.TIMESTAMP)

    write_file(src, "def f():\n    return 6\n")
    assert int(src.stat().st_mtime) > t
    out = subprocess.run(
        [sys.executable, "-c", "import mod; print(mod.f())"],
        cwd=tmp_path,
        capture_output=True,
        text=True,
        check=True,
    ).stdout
    assert out.strip() == "6"


@pytest.mark.skipif(sys.platform == "win32", reason="pty and killpg are POSIX-only")
def test_run_pty_tolerates_eperm_from_killpg_on_an_exited_group(monkeypatch):
    # macOS CI: the child closed the pty and exited, but was not reaped yet,
    # so poll() said "running" and killpg on the zombie-only group raised EPERM.
    import os
    import signal

    from steps import ci

    real = os.killpg

    def killpg(pid, sig):
        real(pid, signal.SIGKILL)
        raise PermissionError(1, "Operation not permitted")

    monkeypatch.setattr(ci.os, "killpg", killpg)
    rc, _ = ci._run_pty(
        ["sh", "-c", "exec <&- >&- 2>&-; sleep 30"], ".", dict(os.environ), timeout=5
    )
    assert rc == -signal.SIGKILL


def test_parity_figures_accept_recorded_runs_and_reject_stale_ones():
    # CI: a benchmark table names many suites, and one suite has several
    # recorded runs, so "every % in the paragraph is one score" broke the docs.
    timed = {
        "spectrum": [{"suite": "foo", "parity": 99.98, "parity_mismatch": 5}],
        "sweeps": [{"suite": "foo", "points": [{"parity": 99.98, "parity_mismatch": 6}]}],
    }
    parity = [{"suite": "foo", "score": 99.89, "mismatch_count": 31}]
    runs = recorded_parity("foo", parity, timed)
    assert runs == {(99.89, 31), (99.98, 5), (99.98, 6)}

    table = "| Suite | Parity |\n|---|---|\n| foo | {}% |\n| bar | 99.64% |"
    assert parity_problems("foo", table.format("99.98"), runs) == []
    assert parity_problems("foo", table.format("99.96"), runs) == ["99.96%"]
    assert parity_problems("foo", "| bar | 99.64% |", runs) is None
    assert parity_problems("foo", "Foo: 31 (99.89%), then 5 and 6 (99.98%).", runs) == []
    assert parity_problems("foo", "Foo: 31 (99.98%).", runs) == ["31 (99.98%)"]
    assert parity_problems("foo", "Foo is 99.98%: 9 IMV tests skip.", runs) == ["9 IMV"]
