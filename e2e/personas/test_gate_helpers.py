"""Gate helpers that wait on subprocesses, tested against deliberately slow or
dead children so a slow CI runner cannot flake the sections that use them."""

import json
import os
import subprocess
import sys
import urllib.request
from concurrent.futures import ThreadPoolExecutor

import pytest
from _harness import E2E
from gates.plugins_reporters import _RP_STUB, _TR_STUB, _wait_for_port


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


# Splits every log write in two with a pause between: what Windows, where
# appends are not atomic, does to unlocked writers now and then.
_SLOW_APPEND = """
import builtins, time
_open = open

class _Halves:
    def __init__(self, path):
        self.f = _open(path, "ab", buffering=0)
    def __enter__(self):
        return self
    def __exit__(self, *exc):
        self.f.close()
    def write(self, text):
        data = text.encode()
        self.f.write(data[:9])
        time.sleep(0.02)
        self.f.write(data[9:])

builtins.open = lambda path, mode="r", *a, **k: (
    _Halves(path) if mode == "a" else _open(path, mode, *a, **k)
)
"""


@pytest.mark.parametrize("stub", [_RP_STUB, _TR_STUB], ids=["reportportal", "testrail"])
def test_api_stub_log_survives_concurrent_requests(tmp_path, stub):
    # Windows CI: the ReportPortal gate crashed on a log line that was not JSON.
    script, port_file, log = (tmp_path / n for n in ("stub.py", "port", "log"))
    script.write_text(_SLOW_APPEND + stub)
    proc = subprocess.Popen([sys.executable, str(script), str(port_file), str(log)])
    try:
        port = _wait_for_port(port_file, proc)

        def get(i):
            with urllib.request.urlopen(f"http://127.0.0.1:{port}/{i}", timeout=30) as r:
                r.read()

        with ThreadPoolExecutor(8) as pool:
            list(pool.map(get, range(16)))
    finally:
        proc.kill()
        proc.wait()
    assert len([json.loads(line) for line in log.read_text().splitlines()]) == 16


_CHECKS = """
from _harness import check

def gate_two_bad():
    check("first bad", False, "detail one")
    check("in between", True)
    check("second bad", False)

def gate_good():
    check("good", True)

def gate_open_bug():
    check("still broken", False, known_bug=True)

def gate_fixed_bug():
    check("now fixed", True, known_bug=True)

def gate_env():
    import os
    check("no session markers", not {"PYTEST_CURRENT_TEST", "PYTEST_VERSION"} & set(os.environ))
"""


def test_a_failed_check_fails_its_gate_after_the_rest_ran(tmp_path):
    (tmp_path / "broken.py").write_text(_CHECKS)
    r = subprocess.run(
        [
            *(sys.executable, "-m", "pytest", "-c", str(E2E / "pytest.ini")),
            # confcutdir: else pytest lists every parent of tmp_path, minutes in
            # a temp dir with 400k entries.
            *("-p", "conftest", "-p", "no:cacheprovider", f"--confcutdir={tmp_path}"),
            str(tmp_path / "broken.py"),
        ],
        env=dict(os.environ, PYTHONPATH=str(E2E)),
        capture_output=True,
        text=True,
    )
    assert r.returncode == 1, r.stdout + r.stderr
    assert "2 failed, 3 passed" in r.stdout
    assert "2 failed: first bad, second bad" in r.stdout
    assert "FAIL  first bad  detail one" in r.stdout
    assert "XPASS now fixed" in r.stdout
    assert "checks: 3 ok, 3 failed, 1 xfail (known bugs)" in r.stdout
