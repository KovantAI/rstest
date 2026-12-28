import pytest
from rstest_worker._internal import workerenv


@pytest.fixture(autouse=True)
def _worker_env_from_environ(monkeypatch):
    # A worker pins its WorkerEnv in `_serve`. Tests set RSTEST_* with
    # monkeypatch and expect the code under test to see it, so each test reads
    # os.environ afresh (also when rstest itself runs this suite), and a test
    # that calls `_serve` does not leak its pinned env into the next.
    monkeypatch.setattr(workerenv, "_current", None)
    # When rstest runs this suite, a test's nested `pytest.main` with a
    # StreamPlugin would resolve to this worker's own tmp root, and pytest
    # wipes its basetemp at startup: the running test's tmp_path goes with it.
    monkeypatch.delenv("RSTEST_BASETEMP", raising=False)
