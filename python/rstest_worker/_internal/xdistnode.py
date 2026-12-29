"""xdist emulation: the worker identity xdist would give (workerinput, env
vars, `worker_id` / `testrun_uid` fixtures), the master-side node hooks each
pool worker plays for itself (`XdistNodeMixin`), shims standing in for
xdist's WorkerController, and the introspection needed to invoke node hooks
(pytest_testnodeready / pytest_testnodedown) with the right arguments."""

from __future__ import annotations

import contextlib
import inspect
import logging
import os
import sys
from collections.abc import Mapping
from typing import Any

import pytest

from rstest_worker._internal import pytest_private as pp
from rstest_worker._internal import workerenv
from rstest_worker._internal.plugincompat import (
    _is_dist_internal,
    _random_order_seed,
    _randomly_workerinput_seed,
)
from rstest_worker._internal.wire import _wire_safe

log = logging.getLogger("rstest.worker")

# Identity fixtures XdistNodeMixin defines that pytest-xdist also defines; ours
# must win the override chain (see pytest_sessionstart_identity_fixtures).
_IDENTITY_FIXTURES = ("worker_id", "testrun_uid")

_Params = Mapping[str, inspect.Parameter]

# Signature introspection is stable per underlying function; cache it so a
# hook fired once per worker teardown doesn't re-parse every invocation.
_NODE_IMPL_PARAMS: dict[Any, _Params | None] = {}


def _node_impl_params(impl: Any) -> _Params | None:
    """Return the impl's parameter mapping, or None when its signature isn't
    introspectable (builtins / C hooks). Cached by the underlying function."""
    key = getattr(impl, "__func__", impl)
    try:
        return _NODE_IMPL_PARAMS[key]
    except (KeyError, TypeError):
        # Unhashable key: fall through and compute without caching.
        pass
    try:
        params: _Params | None = inspect.signature(impl).parameters
    except (ValueError, TypeError):
        params = None
    # Unhashable key: skip the cache write, still return the computed params.
    with contextlib.suppress(TypeError):
        _NODE_IMPL_PARAMS[key] = params
    return params


def _call_node_impl(impl: Any, node: Any, **kwargs: Any) -> Any:
    """Invoke an xdist node hook (pytest_testnodeready / _testnodedown),
    passing only the keyword args the impl declares. Real-world hooks often use
    the one-arg ``(node)`` form, so dropping unaccepted kwargs (e.g. ``error=``)
    avoids TypeError; a ``**kwargs`` param accepts everything.

    ``node`` goes by keyword when introspectable (pluggy names the param
    ``node``, and a ``(**kwargs)`` impl can't take it positionally), but
    positionally for positional-only params and un-introspectable C hooks."""
    params = _node_impl_params(impl)
    if params is None:
        # No introspectable signature (builtin / C hook). We can't tell which
        # kwargs it accepts, and probing by call-then-retry is unsafe: a
        # TypeError from arg-binding and one raised inside the impl body are
        # indistinguishable without traceback introspection, which decorator /
        # C frames make unreliable (a false "already ran" would either double-
        # execute side effects on retry or wrongly propagate a binding error).
        # Pass node ONLY — the universal one-arg xdist node-hook form every
        # such hook accepts. A C hook that genuinely wants error= is
        # vanishingly rare and simply doesn't receive it.
        return impl(node)
    if any(p.kind is inspect.Parameter.VAR_KEYWORD for p in params.values()):
        return impl(node=node, **kwargs)
    accepted = {k: v for k, v in kwargs.items() if k in params}
    node_param = params.get("node")
    if node_param is not None and node_param.kind is inspect.Parameter.POSITIONAL_ONLY:
        return impl(node, **accepted)
    return impl(node=node, **accepted)


class _XdistGatewayShim:
    def __init__(self, gid: str) -> None:
        self.id = gid


class _XdistNodeShim:
    """Stands in for xdist's WorkerController in master-side hooks.

    Implementations touch node.workerinput (filled per worker),
    node.gateway.id, and occasionally node.config.
    """

    def __init__(self, config: Any, worker_id: str) -> None:
        self.config = config
        self.workerinput = config.workerinput
        self.gateway = _XdistGatewayShim(worker_id)


class XdistNodeMixin:
    """`StreamPlugin`'s xdist emulation. A mixin, not a plugin of its own, so
    its hooks stay on the one registered StreamPlugin instance, in the same
    order relative to each other and to third-party plugins. Expects
    `self._conn` from StreamPlugin."""

    _conn: Any

    def _init_xdist_node_state(self) -> None:
        # The shim node standing in for xdist's WorkerController.
        self._xdist_node: Any = None
        self._node_configured: set[int] = set()  # plugin ids already given configure_node

    # Native worker-identity fixtures. pytest-xdist ships `worker_id` /
    # `testrun_uid` fixtures; a suite migrating off xdist that removes it from
    # its config would otherwise lose them (fixture-not-found) even though
    # rstest still populates `workerinput`. We provide them ourselves, with
    # semantics byte-identical to xdist's, so `def test(worker_id)` resolves
    # with or without pytest-xdist installed. When xdist IS installed it also
    # defines these. In a real pool (>= 2 workers) both definitions return the
    # same values, but xdist's report a worker identity whenever `workerinput`
    # exists, which is wrong for the `--reruns` one-worker pool. So ours are
    # moved to the end of the override chain (see
    # `pytest_sessionstart_identity_fixtures`) and win over xdist's.
    @staticmethod
    def _pool_workerinput(config):
        """`config.workerinput` when this worker is one of >= 2 in a pool, else
        None. `--reruns` below `-n 2` runs a one-worker pool that still builds
        workerinput; it is single-worker mode all the same, so the identity
        fixtures must not report a worker identity for it."""
        workerinput = getattr(config, "workerinput", None)
        if workerinput is None or workerinput.get("workercount", 2) < 2:
            return None
        return workerinput

    # Static: pytest deprecates class-or-wider fixtures that are instance
    # methods, and under `-W error` that failed every test using these.
    @pytest.fixture(scope="session")
    @staticmethod
    def worker_id(request):
        """The worker this test runs on: `gw0`, `gw1`, ...; `"master"` below
        `-n 2` (single-worker mode, no worker identity)."""
        workerinput = XdistNodeMixin._pool_workerinput(request.config)
        if workerinput is not None:
            return workerinput["workerid"]
        return "master"

    @pytest.fixture(scope="session")
    @staticmethod
    def testrun_uid(request):
        """A uid shared by every worker in one run (xdist's `testrun_uid`
        contract). Below `-n 2` there is no run-level uid, so a fresh one is
        generated per session, matching xdist's standalone behavior."""
        workerinput = XdistNodeMixin._pool_workerinput(request.config)
        if workerinput is not None:
            return workerinput["testrun_uid"]
        import uuid

        return uuid.uuid4().hex

    @pytest.hookimpl(specname="pytest_sessionstart", trylast=True)
    def pytest_sessionstart_identity_fixtures(self, session):
        """Make our `worker_id` / `testrun_uid` win over pytest-xdist's.

        Both are global plugin fixtures, so the last one registered wins, and
        rstest's plugin is registered (via `pytest.main(plugins=...)`) before
        setuptools plugins such as xdist. trylast: the FixtureManager is built
        by pytest's own sessionstart, which must run first. pytest files plugin
        fixtures under the node they belong to, newest first, and the newest
        wins; moving ours to the front of their node's list makes them the
        newest there, while a conftest or test module override (filed under a
        deeper node) still wins over ours, as before."""
        fm = pp.fixture_manager(session)
        if fm is None:
            return
        for name in _IDENTITY_FIXTURES:
            for defs in pp.fixturedefs_by_node(fm).get(name, {}).values():
                ours = [fd for fd in defs if getattr(fd.func, "__module__", None) == __name__]
                for fd in ours:
                    defs.remove(fd)
                defs[:0] = ours

    @staticmethod
    def _disable_xdist_distribution(config):
        opt = getattr(config, "option", None)
        if opt is None:
            return
        if hasattr(opt, "numprocesses"):
            opt.numprocesses = 0
        if hasattr(opt, "distload"):
            opt.distload = False
        if hasattr(opt, "dist"):
            opt.dist = "no"
        # `--looponfail` from ini `addopts` (rstest refuses it on its own
        # command line): xdist's cmdline_main would take the session over and
        # loop forever.
        if getattr(opt, "looponfail", False):
            opt.looponfail = False

    @staticmethod
    def _neutralize_xdist(config):
        # Neutralize pytest-xdist if ini/addopts pulls it in: its options must
        # PARSE but not engage (rstest owns parallelism). dist="no" keeps xdist
        # inert; numprocesses stays set so plugins that gate parallel-master
        # setup on it (pytest-retry) self-provision instead of KeyErroring.
        opt = config.option
        if hasattr(opt, "dist"):
            opt.dist = "no"
        if hasattr(opt, "numprocesses"):
            env = workerenv.get()
            wc = env.worker_count
            opt.numprocesses = int(wc) if (wc and env.worker_id) else None

    @staticmethod
    def _build_workerinput(config, worker_id):
        # When part of a pool, announce ourselves the way an xdist worker
        # would: plugins key per-worker resources on `config.workerinput`
        # (pytest-django suffixes test DB names with workerid, others detect
        # "am I running in parallel?"). Research track 2: 5 of the top 50
        # plugins sniff this attribute.
        import socket

        # The most-grepped xdist env vars: plugins (and conftests we
        # cannot edit) read these directly. Assigned, not setdefault: a value
        # inherited from the caller's environment would give every worker the
        # same id and collide on per-worker resources.
        os.environ["PYTEST_XDIST_WORKER"] = worker_id
        env = workerenv.get()
        os.environ["PYTEST_XDIST_WORKER_COUNT"] = env.worker_count or "1"
        run_uid = env.run_uid
        os.environ["PYTEST_XDIST_TESTRUNUID"] = run_uid
        config.workerinput = {
            "workerid": worker_id,
            "workercount": int(env.worker_count or "1"),
            # One uid per run, shared by every worker (xdist's
            # testrun_uid contract); the orchestrator provides it. xdist's own
            # worker and `testrun_uid` fixture read the `testrunuid` key;
            # `testrun_uid` is kept for anything already reading that spelling.
            "testrunuid": run_uid,
            "testrun_uid": run_uid,
            # pytest-randomly's master broadcasts one resolved seed; absent,
            # the plugin KeyErrors at -n >= 2. rstest has no master, so we
            # broadcast an explicit --randomly-seed, else derive one run-level
            # seed from the shared uid (all workers agree).
            "randomly_seed": _randomly_workerinput_seed(config, run_uid),
            # pytest-random-order reads this key unconditionally when workerinput
            # exists (even with reordering off, its default); absent, it KeyErrors
            # at collection. Shared value so all workers agree (full-collect hash).
            "random_order_seed": _random_order_seed(config, run_uid),
            "mainargv": sys.argv,
            # pytest-cov's worker mode expects these from the xdist master.
            # Workers are collocated (same host/cwd), so they write suffixed
            # .coverage.* files and the ORCHESTRATOR combines after the run.
            "cov_master_host": socket.gethostname(),
            "cov_master_topdir": os.getcwd(),
            "cov_master_rsync_roots": [],
        }
        # xdist workers expose this channel dict; pytest-cov and others write
        # into it. Nothing reads it here - provided so plugin paths don't crash.
        config.workeroutput = {}

    @staticmethod
    def _set_basetemp(config, worker_id):
        # Disjoint per-worker tmp roots (xdist popen-gwN pattern). A user
        # --basetemp is the shared parent, as under xdist (<basetemp>/gwN):
        # pytest rm_rf's its basetemp at startup, so a shared one would let
        # each worker delete its siblings' live tmp_path dirs.
        basetemp = config.option.basetemp or workerenv.get().basetemp
        if basetemp:
            from pathlib import Path

            # pytest mkdirs option.basetemp with parents=False, so the
            # shared parent must already exist.
            os.makedirs(basetemp, exist_ok=True)
            config.option.basetemp = Path(basetemp) / worker_id

    def _init_xdist_node(self, config, worker_id):
        # xdist MASTER-side hook emulation: real xdist calls
        # pytest_configure_node(node) before each worker, filling
        # node.workerinput. rstest has no master, so each worker plays its own.
        self._xdist_node = _XdistNodeShim(config, worker_id)
        for plugin in config.pluginmanager.get_plugins():
            self._call_configure_node(plugin, lenient=True)

    def _call_configure_node(self, plugin, lenient=False):
        """Direct-call a plugin's pytest_configure_node against our shim.

        Direct (not via config.hook) so it lands in the registration window:
        sqlalchemy reads workerinput["follower_ident"] on the line after it
        registers XDistHooks, which only a synchronous call reaches.

        pytest-retry instead stashes a ReportServer port AFTER registering, so
        its configure_node KeyErrors if called then; `lenient` swallows that and
        leaves it unmarked for the sessionstart sweep to retry once populated.

        A registration-time call may also run before the plugin resolved its own
        options: pytest-randomly registers XdistHooks first and resolves
        --randomly-seed after, so its hook copies the unresolved "default" over
        the seed rstest broadcast, and the plugin then reads that string back as
        its seed. So a lenient call may ADD workerinput keys but not overwrite
        one already set; a clobbered key is restored and the hook is retried at
        sessionstart, when (as under a real xdist master) configure is done.
        """
        if self._xdist_node is None or _is_dist_internal(plugin):
            return
        if workerenv.get().controller_input:
            from rstest_worker._internal.reportreplay import controller_owns

            if controller_owns(plugin):
                return
        impl = getattr(plugin, "pytest_configure_node", None)
        if impl is None or id(plugin) in self._node_configured:
            return
        workerinput = getattr(self._xdist_node, "workerinput", None)
        if not (lenient and isinstance(workerinput, dict)):
            workerinput = None
        before = dict(workerinput) if workerinput is not None else None
        try:
            impl(self._xdist_node)
        except Exception:
            if lenient:
                return  # state not ready yet; retried strictly at sessionstart
            raise
        if workerinput is not None and before is not None:
            clobbered = [k for k, v in before.items() if workerinput.get(k, v) is not v]
            if clobbered:
                workerinput.update({k: before[k] for k in clobbered})
                return  # retried strictly at sessionstart
        self._node_configured.add(id(plugin))

    def _sweep_configure_node(self):
        """Strict retry of any configure_node hooks the registration-time
        (lenient) calls left unconfigured; by now every plugin's own
        pytest_configure has run, so the state they read is populated."""
        if self._xdist_node is None:
            return
        for plugin in self._xdist_node.config.pluginmanager.get_plugins():
            self._call_configure_node(plugin)

    def pytest_plugin_registered(self, plugin, manager):
        # Late registrations (the sqlalchemy mid-configure pattern). Lenient:
        # a hook that reads not-yet-set state (pytest-retry) is retried later.
        self._call_configure_node(plugin, lenient=True)

    def run_foreign_node_down(self, config, payload):
        """pytest_testnodedown for a CRASHED sibling: shim built from the
        dead worker's workerinput snapshot, not ours."""
        winput = payload.get("workerinput") or {}
        shim = _XdistNodeShim.__new__(_XdistNodeShim)
        shim.config = config
        shim.workerinput = winput
        shim.gateway = _XdistGatewayShim(winput.get("workerid", "gw?"))
        for plugin in config.pluginmanager.get_plugins():
            if _is_dist_internal(plugin):
                continue
            impl = getattr(plugin, "pytest_testnodedown", None)
            if impl is not None:
                # Cleanup for a dead sibling must never poison THIS worker's
                # session, so a misbehaving plugin hook is swallowed here — but
                # logged (exc_info) so a real bug leaves a trace instead of
                # vanishing silently.
                try:
                    _call_node_impl(impl, shim, error=payload.get("error"))
                except Exception:
                    log.warning(
                        "dead-sibling pytest_testnodedown hook failed for %r",
                        getattr(plugin, "__class__", type(plugin)).__name__,
                        exc_info=True,
                    )

    def _call_node_hooks(self, config, name, **kwargs):
        if self._xdist_node is None:
            return
        for plugin in config.pluginmanager.get_plugins():
            if _is_dist_internal(plugin):
                continue
            impl = getattr(plugin, name, None)
            if impl is not None:
                # Loud: this is THIS worker's own local node hook, so a genuine
                # bug should fail the session, not vanish (unlike the DEAD
                # sibling's hook that run_foreign_node_down swallows).
                _call_node_impl(impl, self._xdist_node, **kwargs)

    def _xdist_sessionstart(self, session) -> None:
        # Retry any configure_node hooks deferred during configure (state they
        # read, e.g. pytest-retry's stashed server_port, is now populated).
        self._sweep_configure_node()
        self._call_node_hooks(session.config, "pytest_testnodeready")
        if self._xdist_node is not None:
            # Snapshot for crash cleanup: if this process dies, the
            # orchestrator hands the dict to a surviving worker so
            # pytest_testnodedown still fires with OUR idents.
            self._conn.send(
                "node_input",
                {"workerinput": _wire_safe(self._xdist_node.workerinput)},
            )
