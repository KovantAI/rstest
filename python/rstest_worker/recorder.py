"""pytest plugin: record per-test outcomes to JSON, in rstest's report-json
shape, so `rstest try` can diff a plain-pytest baseline against rstest.

Activate (rstest does this for you): run pytest with
`-p rstest_worker.recorder`; the output path comes from $RSTEST_RECORD.

The emitted `tests` map is keyed by nodeid with per-phase outcomes
(setup/call/teardown) plus call duration - the same fields rstest's
`--report-json` writes - so the two snapshots diff directly.
"""

from __future__ import annotations

import json
import os
import sys
import time
from typing import Any

from rstest_worker._internal.subtests import is_subtest_report

# pytest hook params are left unannotated (as elsewhere in this package: see
# _internal/dispatch.py, _internal/stream.py) so the unit tests can drive the
# hooks with lightweight SimpleNamespace fakes.


class _Recorder:
    def __init__(self) -> None:
        # nodeid -> {phase: outcome, "duration": float, ...}
        self.tests: dict[str, dict[str, Any]] = {}
        self.collect_errors: list[str] = []
        self.t0: float = time.time()

    def pytest_runtest_logreport(self, report) -> None:
        t = self.tests.setdefault(report.nodeid, {})
        if is_subtest_report(report):
            # Same nodeid and phase as the parent: a failure fails the test
            # (rstest's report-json does the same); passes add nothing.
            if report.outcome == "failed":
                t["subtests_failed"] = t.get("subtests_failed", 0) + 1
                t["call"] = "failed"
            return
        if report.when == "call" and t.get("subtests_failed"):
            t["duration"] = round(report.duration, 4)
            return  # keep "failed" from the subtests
        t[report.when] = report.outcome  # "setup" | "call" | "teardown"
        if report.when == "call":
            t["duration"] = round(report.duration, 4)
        if getattr(report, "wasxfail", None) is not None:
            t["wasxfail"] = True

    def pytest_collectreport(self, report) -> None:
        if report.failed:
            self.collect_errors.append(report.nodeid)

    def pytest_sessionfinish(self, session, exitstatus: int) -> None:
        doc = {
            "meta": {
                "runner": "pytest",
                "kind": "recorder",
                "exitstatus": int(exitstatus),
                "wall": round(time.time() - self.t0, 3),
                "pytest": __import__("pytest").__version__,
                "python": sys.version.split()[0],
            },
            "collect_errors": self.collect_errors,
            "tests": self.tests,
        }
        path = os.environ.get("RSTEST_RECORD", "rstest-pytest-record.json")
        tmp = path + ".tmp"
        with open(tmp, "w", encoding="utf-8") as f:
            json.dump(doc, f, sort_keys=True)
        os.replace(tmp, path)  # atomic swap so a reader never sees a partial file


def pytest_configure(config) -> None:
    # Under pytest-xdist (`rstest evaluate`'s xdist leg) the controller gets
    # every worker's reports; recording in the workers too would race on the
    # one output file and could leave a worker's partial view as the result.
    if hasattr(config, "workerinput"):
        return
    config.pluginmanager.register(_Recorder(), "rstest-recorder")
