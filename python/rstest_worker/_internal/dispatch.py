"""Orchestrator-driven dispatch plugins layered on StreamPlugin: the pool
worker collects and runs items on command instead of in one collect-then-run
pass. Two models — eager (ItemDispatchPlugin) and lazy (LazyDispatchPlugin)."""

from __future__ import annotations

import os
import time
from typing import TYPE_CHECKING

import pytest

if TYPE_CHECKING:
    # Annotations only: the TypedDict schema costs ~2ms to import.
    from rstest_worker._internal import messages as m
from rstest_worker._internal import depchains, workerenv
from rstest_worker._internal import pytest_private as pp
from rstest_worker._internal.plugincompat import benchmark_pinned
from rstest_worker._internal.retry import flaky_reruns
from rstest_worker._internal.stream import StreamPlugin

# Clock for the collection timings sent to the orchestrator; a module global so
# tests can pin it.
_now = time.perf_counter

# (option dest, CLI spelling) of the options that reorder or cut short a session
# based on the cache: --nf / --ff / --lf (cacheprovider) and stepwise. `-x` /
# `--maxfail` ride along as "--maxfail".
_ORDER_FLAGS = (
    ("newfirst", "--nf"),
    ("failedfirst", "--ff"),
    ("lf", "--lf"),
    ("stepwise", "--sw"),
    ("stepwise_skip", "--sw-skip"),
)


def _maxfail(config) -> int:
    """pytest's resolved -x / --maxfail (argv, ini `addopts` and
    PYTEST_ADDOPTS alike; 0 = no limit). The orchestrator only parses argv,
    so it adopts this to coordinate the stop across every worker."""
    return int(getattr(getattr(config, "option", None), "maxfail", 0) or 0)


def _ignored_by_recursion(session, path: str) -> bool:
    """Whether pytest's directory recursion from the session's initial args
    would skip `path`, a file the orchestrator assigned by explicit path.

    `perform_collect([path])` makes the file an initial path, which bypasses
    `pytest_ignore_collect`: `norecursedirs`, `collect_ignore(_glob)` and
    `--ignore(-glob)` would all be lost, so a `build/` copy of the tests would
    run. Replay the checks `Dir.collect` makes on the way down, from the
    initial arg that contains the file, with the same hook proxies (a
    directory's entries are checked with that directory's conftests) and the
    same exemption for initial paths and their parents. A file outside every
    initial arg, or a session without the needed config, is not ignored.
    """
    config = getattr(session, "config", None)
    invocation = getattr(getattr(config, "invocation_params", None), "dir", None)
    args = getattr(config, "args", None)
    if invocation is None or not args:
        return False
    initial = [(invocation / a.split("::", 1)[0]).absolute() for a in args]
    target = (invocation / path).absolute()
    roots = [r for r in initial if r == target or r in target.parents]
    if not roots:
        return False
    root = max(roots, key=lambda r: len(r.parts))
    chain = [p for p in reversed(target.parents) if root in p.parents] + [target]
    for p in chain:
        # isinitpath: a file only as itself, a directory also as a parent.
        if any(i == p or (p != target and p in i.parents) for i in initial):
            continue
        ihook = session.gethookproxy(p.parent)
        if ihook.pytest_ignore_collect(collection_path=p, config=config):
            return True
    return False


def _preload_conftests(session) -> dict:
    """Import every conftest under the session's initial args before the
    first test, as a full collection would. Returns the conftests whose
    fixtures pytest deferred, by directory, for the caller to register when
    that directory is collected (see `LazyDispatchPlugin`).

    Eager collection walks the whole tree, so every conftest's import-time
    code (`sys.path` edits, env defaults, a settings `reload()`) runs before
    any test. Lazy collection reaches a directory only when a file in it is
    assigned, so that code would run mid-session, after whatever state the
    earlier tests left behind. Walk the tree the way `Dir.collect` does:
    sorted, each directory's conftests loaded before its children are
    checked against `pytest_ignore_collect` with that directory's hooks.

    A conftest that fails or skips at import is left alone: the directory is
    not descended into, and the normal per-file collection imports it again
    and reports the error or skip where a full collection would.
    """
    config = getattr(session, "config", None)
    invocation = getattr(getattr(config, "invocation_params", None), "dir", None)
    args = getattr(config, "args", None)
    if config is None or invocation is None or not args:
        return {}
    pm = config.pluginmanager
    # pytest >= 9.1 holds a conftest's fixtures until its Directory is
    # collected, and drops whatever is still held at `pytest_collection_finish`,
    # which lazy reaches after every batch: a conftest preloaded for a
    # directory a later batch collects would lose its fixtures.
    pending = pp.pending_conftests(pp.fixture_manager(session))
    held_before = set(pending) if pending is not None else set()
    importmode = config.getoption("importmode")
    rootpath = config.rootpath
    namespace = config.getini("consider_namespace_packages")
    initial = [(invocation / a.split("::", 1)[0]).absolute() for a in args]
    stack = [p for p in reversed(initial) if p.is_dir()]
    while stack:
        directory = stack.pop()
        try:
            pp.load_conftests(pm, directory, importmode, rootpath, namespace)
        except (KeyboardInterrupt, SystemExit):
            raise
        except BaseException:  # incl. Skipped: collection reports it
            continue
        ihook = session.gethookproxy(directory)
        try:
            with os.scandir(directory) as it:
                names = sorted(e.name for e in it if e.is_dir())
        except OSError:
            continue
        children = []
        for name in names:
            path = directory / name
            if path not in initial and ihook.pytest_ignore_collect(
                collection_path=path, config=config
            ):
                continue
            children.append(path)
        stack.extend(reversed(children))
    if pending is None:
        return {}
    return {d: pending.pop(d) for d in list(pending) if d not in held_before}


# _DRAINED_NEXTITEM: an item that runs with nothing queued behind it gets the
# Session as its `nextitem`, not pytest's "last item" None. The orchestrator
# may still send a drained worker more work (the serial phase, reruns), and
# None would tear the whole session down, so every later item would set up
# its session fixtures again. The Session keeps session-scoped fixtures alive;
# everything narrower is torn down, since the successor is unknown.
# `_teardown_session` finishes the job when the session ends.


def _teardown_session(item) -> None:
    """Tear down what a drained `item` left set up (_DRAINED_NEXTITEM), as
    its `nextitem=None` teardown would have. A failure is reported as an
    error on `item`, as pytest attributes a session fixture's teardown error
    to the last test. Not a second runtest_teardown: plugins' per-item
    teardown hooks (logging, capture) already ran for this item."""
    from _pytest.runner import CallInfo, get_reraise_exceptions

    call = CallInfo.from_call(
        lambda: pp.setupstate(item.session).teardown_exact(None),
        when="teardown",
        reraise=get_reraise_exceptions(item.config),
    )
    if call.excinfo is not None:
        report = item.ihook.pytest_runtest_makereport(item=item, call=call)
        item.ihook.pytest_runtest_logreport(report=report)


def _session_roots(config) -> m.SessionRootsPayload:
    """pytest's own view of where this session is rooted, for `rstest bisect`:
    the rootdir nodeids are relative to, where the initial args came from, and
    the roots a no-arg run *from the rootdir* would collect (the ini
    `testpaths`, globbed against the rootdir the way pytest does, else the
    rootdir itself), and the config file in effect, so child runs can pin both.
    Empty when the config carries no rootpath."""
    import glob

    rootpath = getattr(config, "rootpath", None)
    if rootpath is None:
        return {}
    root = str(rootpath)
    testpaths = list(config.getini("testpaths"))
    if not getattr(config.option, "pyargs", False):
        testpaths = [
            p
            for t in testpaths
            for p in sorted(glob.iglob(os.path.join(glob.escape(root), t), recursive=True))
        ]
    roots: m.SessionRootsPayload = {
        "rootdir": root,
        "args_source": config.args_source.name.lower(),
        "root_args": testpaths or [root],
    }
    inipath = getattr(config, "inipath", None)
    if inipath is not None:
        roots["inifile"] = str(inipath)
    # The conftest cutoff pytest actually used (a user's --confcutdir, from the
    # command line or addopts, else pytest's default), made absolute against
    # the invocation dir.
    ns = getattr(config, "known_args_namespace", None)
    confcutdir = getattr(ns, "confcutdir", None)
    if confcutdir:
        base = getattr(getattr(config, "invocation_params", None), "dir", None)
        roots["confcutdir"] = str(base / confcutdir) if base is not None else str(confcutdir)
    # Cache-driven reordering/filtering in effect (from the command line, ini
    # `addopts` or PYTEST_ADDOPTS alike): bisect's "victim runs last" needs to
    # know, since some of these can't be switched off from the command line.
    option = getattr(config, "option", None)
    flags = [flag for dest, flag in _ORDER_FLAGS if getattr(option, dest, False)]
    # -x / --maxfail cut a session short at the first unrelated failure.
    maxfail = _maxfail(config)
    if maxfail:
        flags.append("--maxfail")
        roots["maxfail"] = maxfail
    if flags:
        roots["order_flags"] = flags
    return roots


BREAKPOINT_HINT = (
    "breakpoint() / pdb.set_trace() needs a terminal, and parallel workers have "
    "none: rerun with -n 0 (or -s) to get the (Pdb) prompt"
)
# A one-worker pool exists only for --reruns at -n 0/1, so "-n 0" is what the
# user already ran: name what does give a prompt.
RERUN_POOL_BREAKPOINT_HINT = (
    "breakpoint() / pdb.set_trace() needs a terminal, and --reruns runs even "
    "-n 0 in a worker without one: rerun with -s (or --reruns 0) to get the "
    "(Pdb) prompt"
)


def _no_terminal_set_trace(hint: str):
    """`pdb.set_trace` (and so `breakpoint()`) in a pool worker.

    A pool worker's stdin is /dev/null: a real Pdb would read EOF, quit, and
    pytest would turn that into `Exit: Quitting debugger`, ending the worker's
    whole session (the test fails with a bare `bdb.BdbQuit`, and the items the
    worker still held are never run). Fail just this test instead, saying how
    to get the prompt."""

    def set_trace(*args, **kwargs) -> None:
        __tracebackhide__ = True
        pytest.fail(hint)

    return set_trace


def _run_protocol(conn, item, nextitem) -> None:
    """Run one item's protocol. A `pytest.exit()` inside it ends the whole run,
    as under pytest: tell the orchestrator (which stops every worker), then let
    it end this session the usual way (Exit banner, exit status)."""
    try:
        item.config.hook.pytest_runtest_protocol(item=item, nextitem=nextitem)
    except pytest.exit.Exception as exc:
        # pytest's wrap_session: no returncode means INTERRUPTED (2).
        returncode = 2 if exc.returncode is None else int(exc.returncode)
        conn.send("session_exit", {"reason": str(exc.msg), "returncode": returncode})
        raise


def _is_serial(item, bench: bool) -> bool:
    """`@serial`, or a measured pytest-benchmark test: both run alone on one
    worker after the parallel phase."""
    if item.get_closest_marker("serial") is not None:
        return True
    return bench and "benchmark" in getattr(item, "fixturenames", ())


class PoolDebuggerGuard:
    """Mixin for the pool-worker plugins: route `breakpoint()` and
    `pdb.set_trace()` to `_no_terminal_set_trace` (passthrough runs, where the
    worker owns the terminal, never load these plugins)."""

    @pytest.hookimpl(specname="pytest_configure", trylast=True)
    def pytest_configure_debugger_guard(self, config):
        import pdb

        # trylast: after pytest's debugging plugin swapped in its own
        # set_trace. Config cleanups run last-in-first-out, so ours restores
        # pytest's before pytest restores the original.
        saved = pdb.set_trace
        workers = getattr(config, "workerinput", {}).get("workercount")
        hint = RERUN_POOL_BREAKPOINT_HINT if workers == 1 else BREAKPOINT_HINT
        pdb.set_trace = _no_terminal_set_trace(hint)

        def restore() -> None:
            pdb.set_trace = saved

        config.add_cleanup(restore)


class ItemDispatchPlugin(PoolDebuggerGuard, StreamPlugin):
    """xdist remote.py model: collect everything, run items on command.

    The orchestrator feeds item indices; we keep a pending deque and only run
    an item when its successor is known (`nextitem` drives teardown scoping;
    the wrong nextitem changes fixture finalization order). `no_more_items`
    drains the queue; a drained item gets the Session (_DRAINED_NEXTITEM).
    """

    MIN_PENDING = 2

    @pytest.hookimpl(tryfirst=True)
    def pytest_collection(self, session):
        # Times the whole-suite collection each full-pool worker repeats: what
        # lazy collection saves, which the auto-lazy check weighs.
        self._collect_start = _now()

    def pytest_collection_finish(self, session):
        import hashlib

        ids = [item.nodeid for item in session.items]
        digest = hashlib.sha256("\n".join(ids).encode()).hexdigest()
        payload: m.CollectionDonePayload = {"count": len(ids), "hash": digest}
        start = getattr(self, "_collect_start", None)
        if start is not None:
            payload["collect_seconds"] = round(_now() - start, 4)
        if self._deselected:
            payload["deselected"] = self._deselected
        # Full id list rides the wire from ONE worker only (orchestrator needs
        # it once, for duration-cache ordering); the rest verify by hash - at
        # pandas scale that's 8x15MB saved on the startup path.
        if workerenv.get().send_ids:
            payload["ids"] = ids
            # Only --collect-only discovery reads these, and its lone worker is
            # the only one without a pool identity (gwN). The pool's designate
            # skips them: item.location alone costs ~10ms per 1000 items, on
            # the path every worker waits on before its first test.
            if workerenv.get().worker_id is None:
                # Source location per item (rootdir-relative file + 0-based
                # line), aligned to `ids`, for discovery / editor mapping.
                # item.location is (relpath, lineno, domain); lineno may be None.
                payload["locations"] = [
                    [item.location[0] or "", item.location[1]] for item in session.items
                ]
                # Every marker name on each item (own + inherited from
                # class/module), aligned to `ids`. Names only; serial/flaky/
                # groups below stay separate for scheduling.
                payload["marks"] = [
                    sorted({m.name for m in item.iter_markers()}) for item in session.items
                ]
            # No `cache` attribute at all with `-p no:cacheprovider`.
            cache = getattr(session.config, "cache", None)
            if cache is not None:
                payload["cache_dir"] = str(pp.cache_dir(cache))
            payload.update(_session_roots(session.config))
            bench = benchmark_pinned(session.config)
            payload["serial"] = [
                i for i, item in enumerate(session.items) if _is_serial(item, bench)
            ]
            flaky = {}
            groups = {}
            for i, item in enumerate(session.items):
                if item.get_closest_marker("flaky") is not None:
                    # A mark whose budget is 0 (condition=False) is still sent:
                    # it overrides a global --reruns for that test.
                    flaky[str(i)] = flaky_reruns(item)
                gmark = item.get_closest_marker("xdist_group")
                if gmark is not None:
                    name = gmark.args[0] if gmark.args else gmark.kwargs.get("name", "default")
                    groups[str(i)] = str(name)
            if flaky:
                payload["flaky"] = flaky
            if groups:
                payload["groups"] = groups
            linked = depchains.chains(session.items, session.config)
            if linked:
                payload["chains"] = linked
        self._conn.send("collection_done", payload)

    def pytest_runtestloop(self, session):  # noqa: C901 - one event loop
        from collections import deque

        # Replicate the guard from pytest's own runtestloop (which this hook
        # replaces): collection errors abort the run unless
        # --continue-on-collection-errors (else 7k jsonschema tests ran past it).
        if session.testsfailed and not session.config.option.continue_on_collection_errors:
            raise session.Interrupted(
                f"{session.testsfailed} error"
                f"{'s' if session.testsfailed != 1 else ''} during collection"
            )
        if session.config.option.collectonly:
            return True
        pending = deque()
        draining = False
        stopped = False  # run-wide stop (stop_run): start nothing more
        last = None  # the last item run; its teardown may await a successor

        def handle(msg) -> bool:
            """Apply one command; True when the session should end."""
            nonlocal draining, stopped
            kind = None if msg is None else msg["kind"]
            if kind in (None, "end_session", "shutdown"):
                # None: the orchestrator vanished; finish the session cleanly.
                return True
            if kind == "run_items":
                indices = msg["payload"]["indices"]
                if stopped:
                    self._conn.send("stopped", {"unrun": list(indices)})
                else:
                    pending.extend(indices)
                    # New work ends the drain (as in the lazy loop): hold the
                    # last item for its successor again. The orchestrator
                    # re-sends no_more_items at its next exhaustion.
                    draining = False
            elif kind == "node_down":
                # Crash cleanup on behalf of a dead sibling.
                self.run_foreign_node_down(session.config, msg["payload"])
            elif kind == "no_more_items":
                draining = True
            elif kind == "stop_run":
                # -x/--maxfail tripped elsewhere: queued items (the held
                # lookahead included) never start; report them unrun.
                stopped = True
                if pending:
                    self._conn.send("stopped", {"unrun": list(pending)})
                    pending.clear()
            return False

        def finish() -> bool:
            # The last item ran with the session (drained) or a successor
            # that never ran (stop_run) as its nextitem: tear down what it
            # left set up.
            if last is not None:
                _teardown_session(last)
            return True

        while True:
            while len(pending) >= (1 if draining else self.MIN_PENDING):
                # A run-wide stop may be waiting: check before every start.
                msg = self._conn.poll_one()
                while msg is not None:
                    if handle(msg):
                        return finish()
                    msg = self._conn.poll_one()
                if len(pending) < (1 if draining else self.MIN_PENDING):
                    break
                index = pending.popleft()
                item = session.items[index]
                # Drained (nothing queued behind it): see _DRAINED_NEXTITEM.
                nextitem = session.items[pending[0]] if pending else session
                last = item
                # Crash attribution: if this process dies mid-protocol, the
                # orchestrator knows exactly which item took it down
                # (research: xdist infers head-of-pending and misattributes).
                # `timeout` sizes the orchestrator's hang watchdog per test.
                self._conn.send(
                    "item_start", {"index": index, "timeout": self._effective_timeout(item)}
                )
                _run_protocol(self._conn, item, nextitem)
                self._conn.send("item_done", {"index": index})
                if session.shouldfail or session.shouldstop:
                    # Session-local -x/--maxfail tripped: stop here, report
                    # what never ran, end the session (orchestrator does
                    # the run-global coordination).
                    self._conn.send("stopped", {"unrun": list(pending)})
                    return True
            # Even after draining, keep listening: a failed item from any
            # worker may be rerun HERE (--reruns). Only end_session (every
            # outcome final) or shutdown closes the session.
            if handle(self._conn.recv_one()):
                return finish()


def _share_directory_nodes(session) -> None:
    """Make repeated `perform_collect` calls on `session` reuse one node per
    directory (`Dir` / `Package`, keyed by nodeid) instead of building a fresh
    tree each time.

    pytest keys package scope, conftest autouse fixtures and `SetupState` on
    node IDENTITY, so with a fresh tree per file the second file under a
    package tears the old `Package` down and sets it up again (package
    fixtures and `setup_module` in `__init__.py` rerun), and a conftest's
    autouse fixtures (bound to the first tree's directory node) silently stop
    applying. Directory listings are still collected fresh (they depend on
    the current initial paths); only the directory nodes in them are swapped
    for the first-seen instance, so modules hang off the shared chain.
    """
    shared: dict[str, pytest.Directory] = {}

    def canonical(cols):
        return [
            shared.setdefault(c.nodeid, c) if isinstance(c, pytest.Directory) else c for c in cols
        ]

    collect_path, collect_one_node = pp.collect_methods(session)

    def _collect_path(path, path_cache):
        return canonical(collect_path(path, path_cache))

    def _collect_one_node(node, handle_dupes=True):
        # pytest re-collects a file arg's directory for every arg (so a file
        # given twice runs twice): quadratic in files per directory for a
        # batch. A lazy batch never repeats a file, so the cached listing
        # is always right.
        if isinstance(node, pytest.Directory):
            handle_dupes = True
        rep, duplicate = collect_one_node(node, handle_dupes)
        if rep.passed:
            rep.result = canonical(rep.result)
        return rep, duplicate

    pp.set_collect_methods(session, _collect_path, _collect_one_node)


class LazyDispatchPlugin(PoolDebuggerGuard, StreamPlugin):
    """D5 lazy collection: no initial collection pass at all.

    The orchestrator assigns FILES, each collected on demand via repeated
    `Session.perform_collect` calls on one persistent Session, so session-scope
    fixtures survive across files and module fixtures tear down at file
    boundaries. Item identity on the wire is the NODEID (no shared index space).
    """

    _prune_per_test = False  # collects file by file

    @pytest.hookimpl(tryfirst=True)
    def pytest_collection(self, session):
        # Replace the initial full collection: work arrives as files.
        session.testscollected = 0
        session.items = []
        _share_directory_nodes(session)
        self._held_conftests = _preload_conftests(session)
        payload = {}
        # No `cache` attribute at all with `-p no:cacheprovider`.
        cache = getattr(session.config, "cache", None)
        if cache is not None:
            payload["cache_dir"] = str(pp.cache_dir(cache))
        rootpath = getattr(session.config, "rootpath", None)
        if rootpath is not None:
            payload["rootdir"] = str(rootpath)
        maxfail = _maxfail(session.config)
        if maxfail:
            payload["maxfail"] = maxfail
        self._conn.send("lazy_ready", payload)
        return True

    @pytest.hookimpl(wrapper=True)
    def pytest_make_collect_report(self, collector):
        """Register a preloaded conftest's fixtures on its Directory, as
        pytest's FixtureManager does for a conftest it imports itself."""
        report = yield
        held = getattr(self, "_held_conftests", None)
        if held and isinstance(collector, pytest.Directory):
            plugin = held.pop(collector.path, None)
            if plugin is not None:
                session = collector.session
                node = session if collector.path == session.config.rootpath else collector
                pp.fixture_manager(session).parsefactories(holder=plugin, node=node)
        return report

    @pytest.hookimpl(wrapper=True)
    def pytest_report_collectionfinish(self, config):
        """Run each report hook once per worker, as full collection does.

        Every batch's `perform_collect` fires it again, for lines nobody sees
        (worker stdout is /dev/null), and it need not be cheap: tach's resolves
        every test path in its cache. An implementation registered later (a
        subdirectory conftest's) still gets its one call.
        """
        lines = yield
        pp.drop_hookimpls(config.hook.pytest_report_collectionfinish, keep=self)
        return lines

    def _collect_by_path(self, session, paths):
        """Collect `paths` in ONE `perform_collect`, grouping items by the
        path that produced them. Each call collects every directory on the
        way afresh, so a call per file is quadratic in files per directory.
        """
        by_path = {p: [] for p in paths}
        if not paths:
            return by_path
        skips_before = self._collect_skips
        try:
            items = session.perform_collect(list(paths), genitems=True)
        except pytest.UsageError as e:
            if len(paths) > 1:
                # One bad path (e.g. deleted since the walk) must not take
                # its batch down: retry per file to find it.
                for p in paths:
                    by_path.update(self._collect_by_path(session, [p]))
            elif self._collect_skips == skips_before:
                self._conn.send("collect_error", {"path": paths[0], "longrepr": str(e)})
            # Else a directory on the way was skipped (an ancestor conftest's
            # `importorskip`), which pytest reports as a skipped collector, not
            # an error; its collect_skip already went out, the file is empty.
            return by_path
        base = session.config.invocation_params.dir
        index = {(base / p).absolute(): p for p in paths}
        # Items arrive in arg order: one whose path matches no arg (a plugin
        # item off a non-file node) belongs with the file before it.
        cur = paths[0]
        for it in items:
            cur = index.get(it.path, cur)
            by_path[cur].append(it)
        return by_path

    def _collect_files(self, session, paths, items_by_id):
        # Eager recursion would never reach an ignored file: report it empty.
        deselected_before = self._deselected
        wanted = [p for p in paths if not _ignored_by_recursion(session, p)]
        by_path = {p: [] for p in paths}
        by_path.update(self._collect_by_path(session, wanted))
        total = 0
        bench = benchmark_pinned(session.config)
        for path in paths:
            items = by_path[path]
            total += len(items)
            ids = [it.nodeid for it in items]
            serial = [it.nodeid for it in items if _is_serial(it, bench)]
            payload: m.FileCollectedPayload = {"path": path, "ids": ids}
            if serial:
                payload["serial"] = serial
            flaky = {}
            for it in items:
                if it.get_closest_marker("flaky") is not None:
                    flaky[it.nodeid] = flaky_reruns(it)
            if flaky:
                payload["flaky"] = flaky
            # One perform_collect for the batch: its deselections ride on the
            # first file (the orchestrator only sums them).
            if self._deselected > deselected_before:
                payload["deselected"] = self._deselected - deselected_before
                deselected_before = self._deselected
            for it in items:
                items_by_id[it.nodeid] = it
            # Items are NOT queued here: the orchestrator owns dispatch, chunking
            # ids back via run_ids (normally to this worker, where they're cached;
            # to another worker when stealing for balance).
            self._conn.send("file_collected", payload)
        # perform_collect REPLACED session.items with this batch alone. Plugins
        # read it mid-session as "this session's tests": pytest-django's
        # django_db_setup picks the test databases from it, and a DB-free batch
        # collected just before the first DB test ran left it creating none
        # ("no such table" for every DB test on that worker). Keep it the whole
        # set this worker has collected, as a full collection would show it.
        session.items = list(items_by_id.values())
        return total

    def pytest_runtestloop(self, session):  # noqa: C901 - one event loop
        from collections import deque

        if session.config.option.collectonly:
            return True
        pending = deque()  # collected items ready to run
        files = deque()  # assigned files not yet collected
        items_by_id = {}  # nodeid -> item, for reruns by id
        total = 0
        draining = False
        stopped = False  # run-wide stop (stop_run): start nothing more
        last = None  # the last item run; its teardown may await a successor

        def queue_ids(ids) -> None:
            nonlocal total
            # Ids not collected here (steal / crash redistribution / serial
            # phase): collect their whole FILES, all in one go, since a chunk
            # usually spans few files and per-id collection would re-parse
            # the module for every id.
            missing = list(dict.fromkeys(n.split("::", 1)[0] for n in ids if n not in items_by_id))
            n_before = len(items_by_id)
            for fresh in self._collect_by_path(session, missing).values():
                for f in fresh:
                    items_by_id.setdefault(f.nodeid, f)
            total += len(items_by_id) - n_before
            for nid in ids:
                it = items_by_id.get(nid)
                if it is not None:
                    pending.append(it)
                else:
                    # The id no longer exists in the file (e.g. a
                    # different parametrize evaluation). Report the gap
                    # rather than running silently short.
                    self._conn.send(
                        "collect_error",
                        {
                            "path": nid,
                            "longrepr": "lazy dispatch: nodeid not found on re-collection",
                        },
                    )

        def handle(msg) -> bool:
            """Apply one command; True when the session should end."""
            nonlocal draining, stopped
            kind = None if msg is None else msg["kind"]
            if kind in (None, "end_session", "shutdown"):
                return True
            if kind == "run_files":
                if not stopped:
                    files.extend(msg["payload"]["paths"])
                    draining = False
            elif kind == "run_ids":
                if stopped:
                    self._conn.send("stopped_ids", {"unrun": list(msg["payload"]["ids"])})
                else:
                    queue_ids(msg["payload"]["ids"])
                    draining = False
            elif kind == "no_more_items":
                draining = True
            elif kind == "stop_run":
                # -x/--maxfail tripped elsewhere (or a collection error
                # aborted the run): nothing more is collected or started.
                stopped = True
                files.clear()
                if pending:
                    self._conn.send("stopped_ids", {"unrun": [it.nodeid for it in pending]})
                    pending.clear()
            return False

        def finish() -> bool:
            # See ItemDispatchPlugin: tear down what the last item left set up.
            if last is not None:
                _teardown_session(last)
            session.testscollected = total
            return True

        while True:
            if files or len(pending) >= 2 or (draining and pending):
                # A run-wide stop may be waiting: check before every
                # collection and every start.
                msg = self._conn.poll_one()
                while msg is not None:
                    if handle(msg):
                        return finish()
                    msg = self._conn.poll_one()
            # Collect a queued file ASAP: until collected, its ids are
            # invisible to the orchestrator's dispatch queue.
            if files:
                # A collect error in the file surfaces via collectreport
                # (collect_error on the wire); the orchestrator owns the
                # abort decision.
                batch = list(files)
                files.clear()
                total += self._collect_files(session, batch, items_by_id)
                continue
            # The last pending item runs only when its successor is known
            # (nextitem drives fixture teardown scoping) or on drain.
            if len(pending) >= 2 or (draining and pending):
                item = pending.popleft()
                # Drained (nothing queued behind it): see _DRAINED_NEXTITEM.
                nextitem = pending[0] if pending else session
                last = item
                self._conn.send(
                    "item_start_id", {"id": item.nodeid, "timeout": self._effective_timeout(item)}
                )
                _run_protocol(self._conn, item, nextitem)
                self._conn.send("item_done_id", {"id": item.nodeid})
                if session.shouldfail or session.shouldstop:
                    self._conn.send(
                        "stopped_ids",
                        {"unrun": [it.nodeid for it in pending]},
                    )
                    session.testscollected = total
                    return True
                continue
            if handle(self._conn.recv_one()):
                return finish()
