from __future__ import annotations

import contextlib
import os
import sys

# The vendored pytest core (see ../VENDOR.md) must shadow any pytest
# installed in the target venv. Research spike 4: sys.path-prepend gives a
# complete, class-identity-preserving shadow; partial namespaces don't fall
# back, so _vendor carries the WHOLE core. This must happen before anything
# imports `pytest`.
# Idempotent: multiprocessing-spawn/anyio to_process children re-execute
# this file after inheriting the worker's sys.path (which already has
# _vendor first); inserting again would make child sys.path != parent's.
_vendor = os.path.join(os.path.dirname(os.path.abspath(__file__)), "_vendor")
if _vendor not in sys.path:
    sys.path.insert(0, _vendor)

# The orchestrator (the `rstest` command) and this worker exchange messages
# whose shape changes between releases. A `rstest` on PATH newer or older than
# the one installed in the project's environment would otherwise run this
# worker silently and can hang or misreport, so refuse up front. Unset when
# something other than the orchestrator starts the worker.
from rstest_worker._internal import workerenv
from rstest_worker._version import __version__ as _worker_version

_orchestrator_version = workerenv.get().orchestrator_version
if _orchestrator_version and _orchestrator_version != _worker_version:
    sys.stderr.write(
        f"rstest: version mismatch: the rstest command is {_orchestrator_version}, "
        f"but the rstest installed in {sys.executable}'s environment is "
        f"{_worker_version}. Install the same version in both "
        f"(e.g. `pip install rstest=={_orchestrator_version}` in that environment, "
        f"or run that environment's own rstest).\n"
    )
    sys.exit(4)

# Absolute (not relative) imports: multiprocessing-spawn and anyio
# to_process re-execute the parent's __main__ file via runpy without
# package context, where relative imports raise ImportError.
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    # Annotations only: the TypedDict schema costs ~2ms to import.
    from rstest_worker._internal import messages as m
if __name__ == "__main__":
    # --incremental's input tracking sees what the project reads at import
    # too, so it starts before pytest and the project load (not in the
    # multiprocessing children that re-run this file as __mp_main__).
    from rstest_worker._internal import inputs

    inputs.install()
from rstest_worker._internal import protocol, runner_pytest


def main() -> None:
    # Fork-prewarm pool (Unix only). The orchestrator spawns ONE zygote that
    # imports the vendored pytest core exactly once (already done at module load
    # above), then forks N warm children instead of paying that import N times
    # across freshly spawned interpreters. See _fork_pool.
    if len(sys.argv) > 1 and sys.argv[1] == "--fork-pool":
        _fork_pool(sys.argv[2:])
        return
    # `--watch --fork-pool=app`: a template that outlives one run and forks a
    # pool per watch cycle. See _template_server.
    if len(sys.argv) > 1 and sys.argv[1] == "--template-server":
        _template_server(sys.argv[2:])
        return
    # After a pool run: one controller-side session for report plugins.
    if len(sys.argv) > 1 and sys.argv[1] == "--replay-reports":
        from rstest_worker._internal import reportreplay

        sys.exit(reportreplay.main(sys.argv[2:]))
    # Around a pool run: the live controller (pytest-reportportal), which
    # also replays the spool when there is one.
    if len(sys.argv) > 1 and sys.argv[1] == "--controller":
        from rstest_worker._internal import reportreplay

        sys.exit(reportreplay.controller_main(sys.argv[2:]))
    cmd_arg, evt_arg = int(sys.argv[1]), int(sys.argv[2])
    if os.name == "nt":
        # The orchestrator passes HANDLE values on Windows; convert to
        # CRT file descriptors so os.read/os.write work uniformly.
        import msvcrt

        cmd_fd = msvcrt.open_osfhandle(cmd_arg, os.O_RDONLY)
        evt_fd = msvcrt.open_osfhandle(evt_arg, os.O_APPEND)
    else:
        cmd_fd, evt_fd = cmd_arg, evt_arg
    conn = protocol.Connection(cmd_fd, evt_fd)
    try:
        _serve(conn)
    except BrokenPipeError:
        # Orchestrator left first (e.g. it refused mismatched collections
        # and exited); nothing useful to say to a closed pipe.
        os._exit(0)


def _fork_pool(argv: list[str]) -> None:
    """Zygote entry: `--fork-pool <count> <report_fd> <release_fd> <cmd0> <evt0> ...`.

    The vendored pytest core is imported once (module load, above); each child
    inherits it copy-on-write, so the per-worker import cost the plain spawn path
    pays N times is paid once here. Unix only: relies on os.fork.

    Per-worker identity (`gwN`, RSTEST_SEND_IDS) is applied in each child by
    index rather than via distinct child environments, since all children share
    the one zygote environment the orchestrator set. Run-wide vars (RUN_UID,
    WORKER_COUNT, BASETEMP, DOCTOR, ...) are identical across workers and ride
    the inherited environment untouched.

    After reporting, the zygote stays alive until the orchestrator closes the
    release pipe. Until then it is every child's parent, so a child that dies
    early stays a zombie and its pid can't be recycled while the orchestrator
    records each child's identity (pid + start time).
    """
    count = int(argv[0])
    report_fd = int(argv[1])
    release_fd = int(argv[2])
    fds = [int(a) for a in argv[3:]]
    # cmd/evt/stderr fds are interleaved per worker: [cmd0, evt0, err0, ...].
    triples = [(fds[3 * i], fds[3 * i + 1], fds[3 * i + 2]) for i in range(count)]
    all_fds = set(fds) | {report_fd, release_fd}

    # `--fork-pool=app`: import the app's modules once, here, before forking.
    env = workerenv.get()
    manifest = env.warm_manifest
    if manifest:
        from rstest_worker._internal import warm

        cov = warm.start_coverage()
        clean = warm.prewarm(manifest, env.warm_result)
        warm.stop_coverage(cov, save=clean)
        if not clean:
            # A guard fired: this process carries a side effect no child may
            # share. Start over as a plain core zygote (same pid, same
            # inherited pipe fds), and the next run skips the denied module.
            os.environ.pop("RSTEST_WARM_MANIFEST")
            sys.stderr.flush()
            os.execv(sys.executable, [sys.executable, "-m", "rstest_worker", "--fork-pool", *argv])

    pids = []
    for idx, (cmd_fd, evt_fd, err_fd) in enumerate(triples):
        pid = os.fork()
        if pid == 0:
            # Child: keep only this worker's own pipes; a sibling's evt-write
            # fd left open here would keep the orchestrator's read end from ever
            # seeing EOF when that sibling dies, breaking crash detection.
            for fd in all_fds - {cmd_fd, evt_fd, err_fd}:
                with contextlib.suppress(OSError):
                    os.close(fd)
            # Its own stderr pipe, so the orchestrator prints a startup error
            # every worker hits once (and keeps a tail for a crash report).
            sys.stderr.flush()
            os.dup2(err_fd, 2)
            os.close(err_fd)
            if manifest:
                warm.reseed_after_fork()
            os.environ["RSTEST_WORKER_ID"] = f"gw{idx}"
            # Exactly worker 0 ships the full id list (matches build_worker_command).
            os.environ["RSTEST_SEND_IDS"] = "1" if idx == 0 else "0"
            conn = protocol.Connection(cmd_fd, evt_fd)
            try:
                _serve(conn)
            except BrokenPipeError:
                os._exit(0)
            # Clean shutdown: exit the way a spawned worker does.
            _exit()
        pids.append(pid)

    # Parent: report the child pids to the orchestrator (which tracks them for
    # kill/watchdog), wait for its release, then exit. The children are then
    # reparented to init/launchd, which reaps them on exit, so the orchestrator
    # never needs to waitpid them.
    report = os.fdopen(report_fd, "w")
    report.write("\n".join(str(p) for p in pids) + "\n")
    report.flush()
    report.close()
    # Close inherited worker fds before exiting so no evt-write end lingers.
    for fd in set(fds):
        with contextlib.suppress(OSError):
            os.close(fd)
    # Block until the orchestrator closes the release pipe's write end (EOF),
    # which it does once it has recorded every child. Also EOF if it died.
    with contextlib.suppress(OSError):
        while os.read(release_fd, 1):
            pass
    os._exit(0)


def _template_server(argv: list[str]) -> None:
    """Template server entry: `--template-server <socket_path>`.

    Imports the warm manifest once (`RSTEST_WARM_MANIFEST`), then serves fork
    requests from the orchestrator for the whole watch session, so a cycle
    pays no app import. Each forked worker connects back to the orchestrator's
    socket (see template.serve). A guard that fires during the imports restarts
    this process cold, as the per-run zygote does."""
    env = workerenv.get()
    manifest = env.warm_manifest
    if manifest:
        from rstest_worker._internal import warm

        cov = warm.start_coverage()
        clean = warm.prewarm(manifest, env.warm_result)
        warm.stop_coverage(cov, save=clean)
        if not clean:
            os.environ.pop("RSTEST_WARM_MANIFEST")
            sys.stderr.flush()
            os.execv(
                sys.executable, [sys.executable, "-m", "rstest_worker", "--template-server", *argv]
            )
    from rstest_worker._internal import template

    template.serve(argv[0], _template_worker, warm_used=bool(manifest))


def _template_worker(conn) -> None:
    """A worker forked by the template server: serve, then exit the way a
    spawned worker does."""
    try:
        _serve(conn)
    except BrokenPipeError:
        os._exit(0)
    _exit()


def _exit() -> None:
    """Exit after the parts of a normal interpreter exit that code can rely
    on, in CPython's order: non-daemon threads joined (and `concurrent.futures`
    pools shut down), `atexit` handlers run, stdio flushed. Skips the module
    teardown and final GC, which on a large session (10,000 tests) take
    0.2-0.5s that the orchestrator waits out before it returns. What is lost
    is what only that teardown does: a module global's `__del__`, or the
    buffer of a file nobody closed."""
    import atexit
    import threading

    threading._shutdown()  # ty: ignore[unresolved-attribute]
    atexit._run_exitfuncs()
    for stream in (sys.stdout, sys.stderr):
        with contextlib.suppress(Exception):
            stream.flush()
    os._exit(0)


def _peak_rss() -> int | None:
    """This process's peak resident set size in bytes, None where it can't be
    read (no `resource` module on Windows). ru_maxrss is KiB on Linux, bytes
    on macOS."""
    try:
        import resource
    except ImportError:
        return None
    peak = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
    return int(peak if sys.platform == "darwin" else peak * 1024)


def _done(conn, exitstatus: int) -> None:
    payload: m.DonePayload = {"exitstatus": exitstatus}
    peak = _peak_rss()
    if peak is not None:
        payload["peak_rss"] = peak
    if workerenv.get().warm_record:
        from rstest_worker._internal import warm

        if warm.recorded is not None:
            payload["imported"] = warm.recorded
            payload["rewrite"] = warm.rewrite_marked
            payload["env"] = warm.env_changed
            payload["sys_path"] = list(sys.path)
            payload["coverage"] = warm.coverage_active()
    conn.send("done", payload)


def _serve(conn) -> None:
    # The env is final here: a forked child set its identity just before.
    env = workerenv.load()
    if env.worker_id:
        # Before any session: pytest imports conftests ahead of
        # pytest_configure, and one may pick its database from these.
        workerenv.export_xdist_identity(env.worker_id, env)
    if env.warm_record:
        from rstest_worker._internal import warm

        warm.env_at_start = dict(os.environ)
    for cmd in conn.commands():
        kind = cmd["kind"]
        if kind == "shutdown":
            break
        if kind == "run_tests":
            _done(conn, runner_pytest.run(cmd["payload"]["args"], conn))
        elif kind == "run_items_session":
            _done(conn, runner_pytest.run_session(cmd["payload"]["args"], conn))
        elif kind == "run_lazy_session":
            _done(conn, runner_pytest.run_lazy_session(cmd["payload"]["args"], conn))


# Guarded like multiprocessing requires: child runtimes (multiprocessing
# spawn, anyio to_process) re-import this file as __mp_main__ and must
# not start a second worker loop.
if __name__ == "__main__":  # pragma: no cover
    main()
    _exit()
