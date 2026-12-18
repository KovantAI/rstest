"""`[tool.rstest] shared-fixtures`: a session fixture set up once per run,
shared by every worker, torn down after the last one lets it go."""

from __future__ import annotations

import os
import subprocess
import sys
import textwrap
from pathlib import Path

import pytest
from rstest_worker._internal import shared

PYTHON = Path(__file__).resolve().parents[1]

CONFTEST = """
import os
import time
import pytest

LOG = os.environ["SHARED_LOG"]


def log(msg):
    with open(f"{LOG}.{os.getpid()}", "a") as f:
        f.write(f"{time.monotonic()} {os.environ['WORKER']} {msg}\\n")


def pytest_unconfigure(config):
    log("session over")


@pytest.fixture(scope="session")
def stack():
    log("setup")
    time.sleep(0.3)  # the other worker arrives while this one sets up
    yield {"url": "http://127.0.0.1:1234", "pid": os.getpid()}
    log("teardown")


@pytest.fixture(scope="session")
def broken():
    raise RuntimeError("compose up failed")


@pytest.fixture(scope="session")
def no_docker():
    pytest.skip("docker is not running")


@pytest.fixture(scope="session")
def unpicklable():
    yield lambda: None
    log("unpicklable teardown")


@pytest.fixture(scope="module")
def narrow():
    return 1
"""

TESTS = """
import os
import time

from conftest import log


def test_uses_stack(stack):
    log(f"test {stack['pid']}")
    time.sleep(float(os.environ["HOLD"]))
    log("test done")


def test_broken(broken):
    pass


def test_no_docker(no_docker):
    pass


def test_unpicklable(unpicklable):
    pass


def test_narrow(narrow):
    pass
"""

WORKER = """
import os
import sys
import time
from pathlib import Path

from rstest_worker._internal import runner_pytest
from rstest_worker._internal.shared import SharedFixtures

root, worker, *args = sys.argv[1:]
time.sleep(float(os.environ["DELAY"]))
names = {"stack", "broken", "no_docker", "unpicklable", "narrow"}
plugin = SharedFixtures(names, Path(root), worker)
sys.exit(runner_pytest._pytest_main([*args, "-p", "no:cacheprovider", "-rA"], plugins=[plugin]))
"""


def _run_workers(tmp_path: Path, holds: list[float], select: str, stagger: float = 0.0):
    (tmp_path / "conftest.py").write_text(CONFTEST)
    (tmp_path / "test_suite.py").write_text(TESTS)
    script = tmp_path / "worker.py"
    script.write_text(WORKER)
    log = tmp_path / "log"
    procs = []
    for i, hold in enumerate(holds):
        env = {
            **os.environ,
            "PYTHONPATH": os.pathsep.join([str(PYTHON), str(tmp_path)]),
            "SHARED_LOG": str(log),
            "WORKER": f"gw{i}",
            "HOLD": str(hold),
            "DELAY": str(i * stagger),
        }
        cmd = [sys.executable, str(script), str(tmp_path / "shared"), f"gw{i}"]
        cmd += [str(tmp_path / "test_suite.py"), "-k", select]
        procs.append(
            subprocess.Popen(cmd, env=env, cwd=tmp_path, stdout=subprocess.PIPE, text=True)
        )
    outs = [p.communicate(timeout=60)[0] for p in procs]
    events = sorted(
        line.split(" ", 2) for p in tmp_path.glob("log.*") for line in p.read_text().splitlines()
    )
    return outs, [(w, msg) for _, w, msg in events]


@pytest.mark.skipif(os.name == "nt", reason="fcntl locks; msvcrt path untested here")
def test_one_setup_one_teardown_after_every_worker(tmp_path):
    # gw0 sets it up and finishes fast; gw1 holds the value longer.
    outs, events = _run_workers(tmp_path, [0.0, 1.0], "test_uses_stack", stagger=0.1)
    assert all("1 passed" in out for out in outs), outs
    assert [w for w, msg in events if msg == "setup"] == ["gw0"], events
    tests = [msg for w, msg in events if msg.startswith("test ") and msg != "test done"]
    assert len(tests) == 2 and len(set(tests)) == 1, events  # one value, both workers
    assert [w for w, msg in events if msg == "teardown"] == ["gw0"]
    assert events[-1] == ("gw0", "teardown"), events
    # The owner's session ends without waiting for gw1: the serial phase
    # needs every other session over while its worker may still use it.
    assert events.index(("gw0", "session over")) < events.index(("gw1", "test done")), events
    homes = list((tmp_path / "shared").glob("stack-*"))
    assert len(homes) == 1 and not (homes[0] / "value").exists()


@pytest.mark.skipif(os.name == "nt", reason="fcntl locks; msvcrt path untested here")
def test_setup_error_reaches_every_worker(tmp_path):
    outs, _ = _run_workers(tmp_path, [0.0, 0.0], "test_broken")
    assert all("1 error" in out for out in outs), outs
    joined = "\n".join(outs)
    assert "RuntimeError: compose up failed" in joined
    assert "shared fixture 'broken' failed to set up on gw" in joined


@pytest.mark.skipif(os.name == "nt", reason="fcntl locks; msvcrt path untested here")
def test_setup_skip_skips_every_worker(tmp_path):
    outs, _ = _run_workers(tmp_path, [0.0, 0.0], "test_no_docker")
    assert all("1 skipped" in out for out in outs), outs
    assert all("docker is not running" in out for out in outs), outs


@pytest.mark.skipif(os.name == "nt", reason="fcntl locks; msvcrt path untested here")
def test_unpicklable_value_is_torn_down_and_fails(tmp_path):
    outs, events = _run_workers(tmp_path, [0.0], "test_unpicklable")
    assert "1 error" in outs[0]
    assert "returned a value pickle cannot serialize" in outs[0]
    assert ("gw0", "unpicklable teardown") in events


def test_only_session_fixtures_can_be_shared(tmp_path):
    outs, _ = _run_workers(tmp_path, [0.0], "test_narrow")
    assert "fixture 'narrow' is module-scoped" in outs[0]


@pytest.mark.skipif(os.name == "nt", reason="fcntl locks; msvcrt path untested here")
def test_a_dead_workers_user_file_does_not_hold_up_teardown(tmp_path):
    users = tmp_path / "users"
    users.mkdir()
    (users / "gw3-99999").write_text("")  # left by a worker that crashed
    assert not shared._live_users(users)
    assert not list(users.iterdir())
    fd = shared._open_locked(users / "gw1-1")
    try:
        child = textwrap.dedent(
            f"""
            from pathlib import Path
            from rstest_worker._internal import shared
            raise SystemExit(0 if shared._live_users(Path({str(users)!r})) else 1)
            """
        )
        env = {**os.environ, "PYTHONPATH": str(PYTHON)}
        assert subprocess.run([sys.executable, "-c", child], env=env).returncode == 0
    finally:
        shared._release(fd)
