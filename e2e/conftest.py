"""pytest wiring for the e2e gate: options, shards, and the soft check()."""

from pathlib import Path

import _harness
import pytest
from _harness import E2E, REPO, WINDOWS, Gate, make_venv


def pytest_addoption(parser):
    default_binary = REPO / "target" / "release" / ("rstest.exe" if WINDOWS else "rstest")
    parser.addoption("--binary", default=str(default_binary), help="rstest binary under test")
    parser.addoption(
        "--venv", default=str(REPO / ".gate-venv"), help="worker venv (created if missing)"
    )


@pytest.hookimpl(tryfirst=True)  # before `-m` deselects
def pytest_collection_modifyitems(items):
    """Mark every item with its CI shard; CI runs each shard (`-m a`) as its
    own job. Balanced by the section times CI prints (main, 2026-12-23,
    seconds, ubuntu / windows / py3.10): the plugins modules together are
    252 / 464 / 524, the other gates 221 / 507 / 275, personas 193 / 215 / 219.
    A new module needs no mapping: it lands in `a`, or in `b` if named plugins*."""
    for item in items:
        if item.path.is_relative_to(E2E / "personas"):
            shard = "personas"
        else:
            shard = "b" if item.path.stem.startswith("plugins") else "a"
        item.add_marker(shard)


@pytest.hookimpl(wrapper=True)
def pytest_pyfunc_call():
    """check() records a failure and carries on, so one run reports every
    broken check of a gate; fail the gate here, once its body is done."""
    before = len(_harness.FAIL)
    with pytest.MonkeyPatch.context() as mp:
        # The rstest under test must not see this session's own markers.
        mp.delenv("PYTEST_CURRENT_TEST", raising=False)
        mp.delenv("PYTEST_VERSION", raising=False)
        result = yield
    if failed := _harness.FAIL[before:]:
        pytest.fail(f"{len(failed)} failed: {', '.join(failed)}", pytrace=False)
    return result


def pytest_terminal_summary(terminalreporter):
    if _harness.PASS or _harness.FAIL or _harness.XFAIL:
        terminalreporter.write_line(
            f"checks: {_harness.PASS} ok, {len(_harness.FAIL)} failed, "
            f"{len(_harness.XFAIL)} xfail (known bugs)"
        )
    for name in _harness.XFAIL:
        terminalreporter.write_line(f"  xfail {name}")


@pytest.fixture(scope="session")
def binary(pytestconfig):
    path = Path(pytestconfig.getoption("--binary")).resolve()
    if not path.exists():
        pytest.exit(f"binary missing: {path} (cargo build --release first)", returncode=4)
    return path


@pytest.fixture(scope="session")
def venv(pytestconfig):
    path = Path(pytestconfig.getoption("--venv")).resolve()
    make_venv(path)
    return path


@pytest.fixture
def g(binary, venv, tmp_path_factory):
    """A Gate with its own scratch dir, so a gate cannot lean on another's files."""
    # Not tmp_path: its gate-named dirs make long paths, which Windows limits.
    return Gate(binary, venv, tmp=tmp_path_factory.mktemp("g"))


@pytest.fixture(scope="session")
def args(pytestconfig):
    """The options; plugin gates name their own venvs after `args.venv`."""
    return pytestconfig.option
