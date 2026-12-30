"""WorkerEnv against the Rust side and the docs.

The orchestrator sets the worker's `RSTEST_*` variables in
crates/rstest-cli/src/scheduling/worker/env.rs; the worker parses them in
`workerenv.WorkerEnv.from_environ`. Every one the Rust side sets must be parsed,
every one parsed must be set, and all of them are named in
docs/reference/environment.md (RSTEST_ORCHESTRATOR_VERSION was missing there).
"""

import os
import re
import sys
from collections.abc import Iterator, Mapping
from pathlib import Path

import pytest
from rstest_worker import __main__ as worker_main
from rstest_worker._internal import workerenv

ROOT = Path(__file__).parents[2]
ENV_RS = ROOT / "crates/rstest-cli/src/scheduling/worker/env.rs"
DOCS = ROOT / "docs/reference/environment.md"


def _rust_set() -> set[str]:
    """`INTERNAL_ENV`, every `.env("RSTEST_..."` call, and the version const."""
    src = ENV_RS.read_text(encoding="utf-8")
    block = re.search(r"const INTERNAL_ENV: &\[&str\] = &\[(.*?)\];", src, re.S)
    assert block, "INTERNAL_ENV not found in env.rs"
    names = set(re.findall(r'"(RSTEST_[A-Z_]+)"', block.group(1)))
    names |= set(re.findall(r'\.env\(\s*"(RSTEST_[A-Z_]+)"', src))
    names |= set(re.findall(r'_ENV: &str = "(RSTEST_[A-Z_]+)"', src))
    return names


class _Recorder(Mapping[str, str]):
    def __init__(self) -> None:
        self.keys_read: list[str] = []

    def __getitem__(self, key: str) -> str:
        raise KeyError(key)

    def get(self, key, default=None):
        self.keys_read.append(key)
        return default

    def __iter__(self) -> Iterator[str]:
        return iter(())

    def __len__(self) -> int:
        return 0


def _python_parsed() -> list[str]:
    rec = _Recorder()
    workerenv.WorkerEnv.from_environ(rec)
    return rec.keys_read


def test_python_parses_exactly_what_rust_sets():
    parsed = _python_parsed()
    # One field per variable.
    assert len(parsed) == len(set(parsed)) == len(workerenv.WorkerEnv.__dataclass_fields__)
    rust = _rust_set()
    assert sorted(rust - set(parsed)) == [], "set by Rust, not parsed by WorkerEnv"
    assert sorted(set(parsed) - rust) == [], "parsed by WorkerEnv, never set by Rust"


def test_every_worker_var_is_documented():
    page = DOCS.read_text(encoding="utf-8")
    names = _rust_set() | set(_python_parsed())
    missing = sorted(v for v in names if f"`{v}`" not in page)
    assert missing == [], f"missing from {DOCS.relative_to(ROOT)}"


def test_serve_pins_the_env_a_fork_child_set(monkeypatch):
    # A fork-pool child sets its identity after the fork, then serves: the
    # pinned WorkerEnv must carry that identity, and later env changes (a test
    # in the session) must not move it.
    monkeypatch.setattr(worker_main.os, "fork", lambda: 0)
    monkeypatch.setattr(worker_main.os, "close", lambda fd: None)
    monkeypatch.setattr(worker_main.os, "dup2", lambda fd, to: None)
    monkeypatch.setattr(worker_main.protocol, "Connection", lambda c, e: None)
    monkeypatch.setenv("RSTEST_WORKER_ID", "")
    monkeypatch.setenv("RSTEST_SEND_IDS", "")
    # _serve exports the xdist identity; setenv restores these after.
    for var in ("WORKER", "WORKER_COUNT", "TESTRUNUID"):
        monkeypatch.setenv(f"PYTEST_XDIST_{var}", "inherited")
    monkeypatch.delenv("RSTEST_WARM_MANIFEST", raising=False)
    monkeypatch.delenv("RSTEST_WARM_RECORD", raising=False)
    pinned = []

    class _NoCommands:
        def commands(self):
            return iter(())

    real_serve = worker_main._serve

    def serve(conn):
        real_serve(_NoCommands())
        os.environ["RSTEST_WORKER_ID"] = "changed"
        pinned.append(workerenv.get())

    monkeypatch.setattr(worker_main, "_serve", serve)
    monkeypatch.setattr(worker_main, "_exit", lambda: sys.exit("_exit"))
    with pytest.raises(SystemExit):
        worker_main._fork_pool(["1", "9", "8", "10", "20", "30"])
    assert [(e.worker_id, e.send_ids) for e in pinned] == [("gw0", True)]


@pytest.mark.parametrize("worker_id", ["gw1", None])
def test_serve_exports_the_xdist_identity_before_any_session(monkeypatch, worker_id):
    # A conftest that picks its database from PYTEST_XDIST_WORKER at import saw
    # it unset, so every worker shared one database. pytest imports conftests
    # before pytest_configure, so it must be set before the first command, and
    # win over a value inherited from the caller. Outside a pool: left alone.
    xdist = ("PYTEST_XDIST_WORKER", "PYTEST_XDIST_WORKER_COUNT", "PYTEST_XDIST_TESTRUNUID")
    for var in xdist:
        monkeypatch.setenv(var, "inherited")
    if worker_id is None:
        monkeypatch.delenv("RSTEST_WORKER_ID", raising=False)
    else:
        monkeypatch.setenv("RSTEST_WORKER_ID", worker_id)
    monkeypatch.setenv("RSTEST_WORKER_COUNT", "4")
    monkeypatch.setenv("RSTEST_RUN_UID", "uid-1")
    monkeypatch.delenv("RSTEST_WARM_RECORD", raising=False)
    seen = []

    class _Conn:
        def commands(self):
            seen.append([os.environ[v] for v in xdist])
            return iter(())

    worker_main._serve(_Conn())
    assert seen == [["gw1", "4", "uid-1"] if worker_id else ["inherited"] * 3]
