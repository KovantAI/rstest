"""Gate helpers that wait on subprocesses, tested against deliberately slow or
dead children so a slow CI runner cannot flake the sections that use them."""

import subprocess
import sys

import pytest
from gates.plugins_reporters import _wait_for_port


def _child(tmp_path, code):
    port_file = tmp_path / "port"
    return port_file, subprocess.Popen([sys.executable, "-c", code, str(port_file)])


def test_wait_for_port_outlasts_a_slow_starting_stub(tmp_path):
    # macOS CI: the ReportPortal stub's first start in a fresh venv took over
    # the old 10s budget and the gate crashed reading a missing port file.
    port_file, proc = _child(
        tmp_path, "import sys, time; time.sleep(11); open(sys.argv[1], 'w').write('4242')"
    )
    try:
        assert _wait_for_port(port_file, proc) == "4242"
    finally:
        proc.kill()
        proc.wait()


def test_wait_for_port_fails_fast_when_the_stub_dies(tmp_path):
    port_file, proc = _child(tmp_path, "raise SystemExit(3)")
    with pytest.raises(RuntimeError, match=r"exited \(3\)"):
        _wait_for_port(port_file, proc, timeout=30)
