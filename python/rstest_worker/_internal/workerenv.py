"""The `RSTEST_*` variables the orchestrator sets for a worker, parsed once.

The Rust side (`crates/rstest-cli/src/scheduling/worker/env.rs`) sets them on
the worker's command; `python/tests/test_workerenv.py` keeps the two lists and
docs/reference/environment.md in step.

`__main__._serve` calls `load()` once the process's environment is final: a
fork-pool or template child sets its identity (and a template child its
per-cycle env) after the fork, just before serving. Before that (the zygote,
the template server, the controller and replay sessions) and in unit tests,
`get()` parses `os.environ` on each call, so a monkeypatched variable is seen.

Variables still read live elsewhere, on purpose: `RSTEST_DEBUGPY_LISTENING`
(set by the worker itself once debugpy listens), and the ones read outside a
worker process (`RSTEST_RECORD` by the `rstest try` recorder plugin,
`RSTEST_CACHE` and `RSTEST_ROOTDIR` by covtool).
"""

from __future__ import annotations

import os
from collections.abc import Mapping
from dataclasses import dataclass


@dataclass(frozen=True, slots=True)
class WorkerEnv:
    # Values are kept as the consumer compared them before: `== "1"` flags are
    # bools, presence/truthiness checks keep the raw `str | None`.
    orchestrator_version: str | None
    run_uid: str
    worker_id: str | None
    worker_count: str | None
    basetemp: str | None
    send_ids: bool
    doctor: bool
    timeout: str | None
    leakcheck: bool
    stream_output: bool
    track_inputs: bool
    dead_master_scan: bool
    debugpy_port: str | None
    junitxml: str | None
    reruns: bool
    quarantine: str
    auto_quarantine: str
    auto_quarantine_max: str | None
    network: str | None
    network_allow: str
    shared_fixtures: str | None
    replay_spool: str | None
    controller_input: str | None
    warm_record: bool
    warm_manifest: str | None
    warm_result: str | None
    warm_cov: str | None

    @classmethod
    def from_environ(cls, env: Mapping[str, str] | None = None) -> WorkerEnv:
        # Looked up at call time: warm.prewarm swaps `os.environ` for a
        # recording wrapper while the template imports.
        g = (os.environ if env is None else env).get
        return cls(
            orchestrator_version=g("RSTEST_ORCHESTRATOR_VERSION"),
            run_uid=g("RSTEST_RUN_UID", ""),
            worker_id=g("RSTEST_WORKER_ID"),
            worker_count=g("RSTEST_WORKER_COUNT"),
            basetemp=g("RSTEST_BASETEMP"),
            send_ids=g("RSTEST_SEND_IDS") == "1",
            doctor=g("RSTEST_DOCTOR") == "1",
            timeout=g("RSTEST_TIMEOUT"),
            leakcheck=g("RSTEST_LEAKCHECK") == "1",
            stream_output=g("RSTEST_STREAM_OUTPUT") == "1",
            track_inputs=bool(g("RSTEST_TRACK_INPUTS")),
            dead_master_scan=bool(g("RSTEST_DEAD_MASTER_SCAN")),
            debugpy_port=g("RSTEST_DEBUGPY_PORT"),
            junitxml=g("RSTEST_JUNITXML"),
            reruns=g("RSTEST_RERUNS") == "1",
            quarantine=g("RSTEST_QUARANTINE", ""),
            auto_quarantine=g("RSTEST_AUTO_QUARANTINE", ""),
            auto_quarantine_max=g("RSTEST_AUTO_QUARANTINE_MAX"),
            network=g("RSTEST_NETWORK"),
            network_allow=g("RSTEST_NETWORK_ALLOW", ""),
            shared_fixtures=g("RSTEST_SHARED_FIXTURES"),
            replay_spool=g("RSTEST_REPLAY_SPOOL"),
            controller_input=g("RSTEST_CONTROLLER_INPUT"),
            warm_record=bool(g("RSTEST_WARM_RECORD")),
            warm_manifest=g("RSTEST_WARM_MANIFEST"),
            warm_result=g("RSTEST_WARM_RESULT"),
            warm_cov=g("RSTEST_WARM_COV"),
        )


_current: WorkerEnv | None = None


def load() -> WorkerEnv:
    """Parse and keep this worker's env; every later `get()` returns it."""
    global _current
    _current = WorkerEnv.from_environ()
    return _current


def get() -> WorkerEnv:
    return _current if _current is not None else WorkerEnv.from_environ()


def export_xdist_identity(worker_id: str, env: WorkerEnv) -> None:
    """Set the env vars an xdist worker has; plugins and conftests we cannot
    edit read them directly. Assigned, not setdefault: a value inherited from
    the caller's environment would give every worker the same id and collide on
    per-worker resources."""
    os.environ["PYTEST_XDIST_WORKER"] = worker_id
    os.environ["PYTEST_XDIST_WORKER_COUNT"] = env.worker_count or "1"
    os.environ["PYTEST_XDIST_TESTRUNUID"] = env.run_uid
