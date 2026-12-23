"""What an `--incremental` run's tests read that coverage can't see.

The config fingerprint folds every git-tracked non-Python file, so editing
any of them (a changelog, a CI workflow) re-runs the whole suite. Docs and
repo metadata are rarely test inputs, but some suites do read them (doc
examples tested from `docs/**/*.md`). An audit hook records, for the
orchestrator to decide which of those files may leave the fingerprint:

- every file under the rootdir opened in this process, at any time;
- every directory listed by path while a test runs (setup to teardown), so
  a file added under a directory a test globs is not missed;
- every process spawned or forked: during a test's call phase it is that
  test's, anywhere else (fixture setup or teardown, collection) it may serve
  every test, so it counts for the whole run.

Installed at worker start when `RSTEST_TRACK_INPUTS` is set, before pytest
and the project are imported. Audit hooks can't be removed, so the hook is a
cheap set lookup for every other event. What a C extension reads without
Python's `open` (`fopen` in a parser) is invisible.
"""

from __future__ import annotations

import os
import sys
from typing import TYPE_CHECKING

from rstest_worker._internal import workerenv

if TYPE_CHECKING:
    from rstest_worker._internal.messages import InputsInfo

_OPEN = "open"
_LIST = frozenset({"os.listdir", "os.scandir"})
_SPAWN = frozenset(
    {
        "subprocess.Popen",
        "os.system",
        "os.posix_spawn",
        "os.exec",
        "os.spawn",
        "os.fork",
        "os.forkpty",
        "os.startfile",
        "pty.spawn",
    }
)
_WATCH = _LIST | _SPAWN | {_OPEN}
_CODE = (".py", ".pyc", ".pyo", ".so", ".pyd")

ENV = "RSTEST_TRACK_INPUTS"


class InputTracker:
    def __init__(self) -> None:
        self.reads: set[str] = set()
        self.dirs: set[str] = set()
        # Spawned outside a test's call phase (this run's, not one test's).
        self.spawned_outside = False
        self.spawned_by: set[str] = set()
        self.current: str | None = None
        self.in_call = False

    def hook(self, event: str, args: tuple) -> None:
        if event not in _WATCH:
            return
        if event == _OPEN:
            path = args[0]
            if isinstance(path, (str, bytes)) and not os.fsdecode(path).endswith(_CODE):
                self.reads.add(os.fsdecode(path))
        elif event in _LIST:
            # A listing by file descriptor (`shutil.rmtree`, `os.fwalk`) has
            # no path to name; deleting a test's temp tree is the usual one.
            path = args[0]
            if self.current is not None and isinstance(path, (str, bytes)):
                self.dirs.add(os.fsdecode(path))
        elif self.in_call and self.current is not None:
            self.spawned_by.add(self.current)
        else:
            self.spawned_outside = True

    def start(self, nodeid: str) -> None:
        self.current = nodeid

    def stop(self) -> None:
        self.current = None
        self.in_call = False

    def pop(self, nodeid: str, root: str) -> InputsInfo | None:
        """What was seen since the last pop, for `nodeid`'s teardown report:
        files and directories under `root` (absolute, symlinks resolved, so
        the orchestrator can place them against its own project root), and
        how anything was spawned."""
        out: InputsInfo = {}
        reads = _under(self.reads, root, os.path.isfile)
        dirs = _under(self.dirs, root, os.path.isdir)
        self.reads.clear()
        self.dirs.clear()
        if reads:
            out["reads"] = reads
        if dirs:
            out["dirs"] = dirs
        if self.spawned_outside:
            out["spawn"] = "outside"
            self.spawned_outside = False
        elif nodeid in self.spawned_by:
            out["spawn"] = "call"
        self.spawned_by.discard(nodeid)
        return out or None


def _under(paths: set[str], root: str, kind) -> list[str]:
    base = os.path.realpath(root)
    out = set()
    for p in paths:
        real = os.path.realpath(p)
        if (real == base or real.startswith(base + os.sep)) and kind(real):
            out.add(real)
    return sorted(out)


TRACKER: InputTracker | None = None


def install() -> None:
    """Install the hook once, when the orchestrator asked for it."""
    global TRACKER
    if TRACKER is None and workerenv.get().track_inputs:
        TRACKER = InputTracker()
        sys.addaudithook(TRACKER.hook)
