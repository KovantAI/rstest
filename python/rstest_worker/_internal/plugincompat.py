"""Neutralization / seeding shims for third-party pytest plugins running
inside a pool worker (which has no xdist master to coordinate them)."""

from __future__ import annotations

import contextlib
import io
import os
import stat
import sys
import zlib
from collections.abc import Callable, Iterator
from typing import Any

from rstest_worker._internal import workerenv

# Every `workerinput` key rstest provisions in a pool worker, so a plugin's
# direct `workerinput["k"]` read cannot KeyError. The first group is seeded by
# `StreamPlugin._build_workerinput`; the rest are owned by other mechanisms.
# Shared by the dead-master-path detector and the seed guard test.
PROVISIONED_KEYS = frozenset(
    {
        "workerid",  # pytest-cov + generic "am I a worker?" sniffers
        "workercount",  # pytest-cov, xdist-compat sniffers
        "testrunuid",  # shared run id, the spelling xdist's `testrun_uid` fixture reads
        "testrun_uid",  # same id (xdist testrun_uid contract)
        "randomly_seed",  # pytest-randomly
        "random_order_seed",  # pytest-random-order
        "mainargv",  # xdist-compat prog-name reconstruction
        "cov_master_host",  # pytest-cov worker mode
        "cov_master_topdir",  # pytest-cov worker mode
        "cov_master_rsync_roots",  # pytest-cov worker mode
        "server_port",  # _seed_pytest_retry
        "mypy_config_stash_serialized",  # _seed_pytest_mypy
        "follower_ident",  # sqlalchemy, via the _XdistNodeShim configure_node emulation
        "sock_port",  # pytest-rerunfailures, unregistered wholesale
        "statusdb_token",  # pytest-rerunfailures, unregistered wholesale
    }
)


def _randomly_seed(run_uid: Any) -> int:
    """One run-level seed for pytest-randomly, derived from the shared run uid
    so every worker agrees (rstest has no master to broadcast one). 32-bit to
    match pytest-randomly's default; the crc32 fallback for a non-hex/empty uid
    is deterministic across processes (unlike salted builtin hash())."""
    try:
        return int(run_uid, 16) & 0xFFFFFFFF
    except (ValueError, TypeError):
        return zlib.crc32(str(run_uid).encode("utf-8")) & 0xFFFFFFFF


def _randomly_workerinput_seed(config: Any, run_uid: Any) -> int:
    """The `workerinput["randomly_seed"]` an xdist master would broadcast for
    pytest-randomly.

    Since pytest-randomly 5.1 a worker takes this key verbatim and ignores its
    own `--randomly-seed`, because the master already resolved it. rstest has
    no master, so an explicit integer seed must be broadcast as is; otherwise
    (`default`, `last`, plugin absent) derive the shared run-level seed."""
    try:
        opt = config.getoption("randomly_seed")
    except Exception:
        opt = None
    if isinstance(opt, int):
        return opt
    return _randomly_seed(run_uid)


def _random_order_seed(config: Any, run_uid: Any) -> str:
    """The `workerinput["random_order_seed"]` an xdist master would broadcast for
    pytest-random-order.

    Its `pytest_configure` reads that key *unconditionally* whenever
    `workerinput` exists (even with reordering disabled — the default), so a pool
    worker KeyErrors at collection unless we seed it (same dead-master-path class
    as pytest-randomly's `randomly_seed` and pytest-retry's `server_port`).

    All workers must agree on the value: rstest full-collect hash-checks that
    every worker collected the identical order, and a per-worker seed would
    reshuffle differently and trip that check. So when the user did not pin a
    seed (the option is still the plugin's per-process `"default:<rand>"`), derive
    one shared value from the run uid — keeping the `"default:"` prefix so the
    plugin's own `is_enabled` stays False and order is untouched unless the user
    actually asked for `--random-order[-bucket|-seed]`. An explicitly pinned seed
    (no `"default:"` prefix) is honored verbatim."""
    try:
        opt = config.getoption("random_order_seed")
    except Exception:
        opt = None
    if isinstance(opt, str) and not opt.startswith("default:"):
        return opt
    return "default:" + str(_randomly_seed(run_uid))


def _neutralize_rerunfailures(config: Any) -> None:
    """Unregister pytest-rerunfailures so it neither crashes nor double-reruns
    inside a pool worker. Idempotent - safe to call from both cmdline_main and
    configure. See StreamPlugin.pytest_cmdline_main for why timing matters."""
    plugin = config.pluginmanager.get_plugin("rerunfailures")
    if plugin is not None:
        config.pluginmanager.unregister(plugin)


# pytest-retry's pytest11 entrypoint is named "pytest-retry" (hyphen); some
# environments also expose the underscore form. Match either.
_RETRY_PLUGIN_NAMES = ("pytest-retry", "pytest_retry")


def _get_pytest_retry(config: Any) -> Any:
    for name in _RETRY_PLUGIN_NAMES:
        plugin = config.pluginmanager.get_plugin(name)
        if plugin is not None:
            return plugin
    return None


def _neutralize_pytest_retry(config: Any) -> None:
    """Unregister pytest-retry inside a pool worker (fallback for when its
    report channel cannot be seeded). Retries are then rstest's job. Best-effort:
    pytest-retry's pytest_configure is call_historic, so unregistering after the
    snapshot has no effect - this only helps when called before its configure."""
    plugin = _get_pytest_retry(config)
    if plugin is not None:
        config.pluginmanager.unregister(plugin)


def _seed_pytest_retry(config: Any) -> None:
    """Give pytest-retry the `workerinput["server_port"]` an xdist master would.

    pytest-retry gates its ReportServer on `has_plugin("xdist") and
    getoption("numprocesses")`; rstest is not xdist and need not have it
    installed, so in a pool worker that condition is false and the plugin falls
    through to its worker branch - `ClientReporter(workerinput["server_port"])` -
    reading a key no master ever set (KeyError, aborting collection). Stand up
    pytest-retry's own ReportServer inside this worker and hand it the port, so
    each worker serves itself (the "every worker plays master" model, like
    `_randomly_seed` for pytest-randomly's key). Retries execute regardless - the
    retry protocol is independent of the reporter - this only keeps the report
    channel from crashing. No-op if pytest-retry is absent, already seeded, or
    its server API drifts (then fall back to neutralizing it)."""
    if _get_pytest_retry(config) is None:
        return
    # If real pytest-xdist is installed, rstest keeps `numprocesses` visible
    # (see StreamPlugin._neutralize_xdist) so pytest-retry takes its own master
    # branch and self-provisions - seeding here would just orphan a second
    # server. Only step in when that branch cannot run.
    if config.pluginmanager.has_plugin("xdist"):
        return
    workerinput = getattr(config, "workerinput", None)
    if not isinstance(workerinput, dict) or "server_port" in workerinput:
        return
    try:
        from pytest_retry.server import ReportServer  # ty: ignore[unresolved-import]

        server = ReportServer()
        workerinput["server_port"] = server.initialize_server()
        # Keep the server alive for the whole session: its __del__ closes the
        # listening socket, so a dropped reference would refuse the client.
        config._rstest_retry_server = server
    except Exception:
        _neutralize_pytest_retry(config)


# pytest-mypy's pytest11 entrypoint is named "mypy"; match the module too in
# case an environment exposes it under the package name.
_MYPY_PLUGIN_NAMES = ("mypy", "pytest_mypy")


def _get_pytest_mypy(config: Any) -> Any:
    for name in _MYPY_PLUGIN_NAMES:
        plugin = config.pluginmanager.get_plugin(name)
        if plugin is not None:
            return plugin
    return None


def _neutralize_pytest_mypy(config: Any) -> None:
    """Unregister pytest-mypy inside a pool worker (fallback for when its
    results-cache path cannot be seeded). Its mypy items are then simply not
    collected under the pool - run mypy checks at `-n 0`. Best-effort no-op if
    the plugin is absent."""
    plugin = _get_pytest_mypy(config)
    if plugin is not None:
        config.pluginmanager.unregister(plugin)


def _seed_pytest_mypy(config: Any) -> None:
    """Give pytest-mypy the `workerinput["mypy_config_stash_serialized"]` an
    xdist master would broadcast.

    pytest-mypy splits into a controller (a node *without* `workerinput`) that
    allocates the mypy results-cache path, and a worker branch that reads that
    path back from `workerinput["mypy_config_stash_serialized"]`. Under rstest
    every process has `workerinput`, so no process is the controller and the
    worker branch reads a key nobody set - `KeyError` aborting `pytest_configure`
    (same dead-master-path class as pytest-randomly's `randomly_seed` and
    pytest-retry's `server_port`).

    mypy itself is run lazily by the first `MypyFileItem` via
    `MypyResults.from_session` (cache-on-miss, `FileLock`-guarded) - that path
    does not need the controller plugin. So each worker plays master for itself:
    hand it its own unique results-cache path and its own items run mypy on this
    worker's subset (correct isolation; the controller only ever *displayed* the
    summary). We reserve the name the way pytest-mypy's own controller does
    (`NamedTemporaryFile(delete=True)` - the plugin recreates the file on first
    write). Idempotent; no-op if pytest-mypy is absent, the key is already set,
    or real xdist is installed (then rstest keeps `numprocesses` visible and
    pytest-mypy provisions its own controller path). Falls back to neutralizing
    the plugin if the reservation fails."""
    if _get_pytest_mypy(config) is None:
        return
    # With real pytest-xdist installed rstest keeps `numprocesses` visible (see
    # StreamPlugin._neutralize_xdist), so pytest-mypy takes its own controller
    # branch and self-provisions - seeding here would just orphan a second path.
    if config.pluginmanager.has_plugin("xdist"):
        return
    workerinput = getattr(config, "workerinput", None)
    if not isinstance(workerinput, dict) or "mypy_config_stash_serialized" in workerinput:
        return
    try:
        import tempfile

        # Reserve a unique per-worker path; delete=True because we only need the
        # name - pytest-mypy opens/writes it itself (cache-on-miss), exactly as
        # its controller's `NamedTemporaryFile(delete=True)` block does.
        with tempfile.NamedTemporaryFile(prefix="rstest-mypy-", delete=True) as tmp_f:
            path = tmp_f.name
        workerinput["mypy_config_stash_serialized"] = path
    except Exception:
        _neutralize_pytest_mypy(config)


def _is_dist_internal(plugin: Any) -> bool:
    """pytest-cov and xdist implement master-side hooks for their own
    master<->worker handshakes, which rstest already emulates directly
    (workerinput cov keys, covtool combine). Calling their impls inside a
    worker hits controller state that only exists on a real master."""
    mod = getattr(plugin, "__name__", None) or type(plugin).__module__
    return str(mod).split(".", 1)[0] in ("xdist", "pytest_cov")


# Once per worker process: a pool worker can run several pytest sessions, and
# each one calls pytest_configure.
_pins_checked = False


def _pytest_pin_conflicts(distinfo: Any, pytest_version: str) -> list[str]:
    """One line per loaded plugin distribution whose `Requires-Dist` on pytest
    excludes the pytest actually running (rstest's vendored core).

    Such a pin only ever constrained pip: `import pytest` inside the plugin gets
    the vendored core regardless, so the user never learns the pin is inert.
    Requirements gated behind an extra (hypothesis's `[pytest]`) are ignored,
    as are unparseable ones. `distinfo` is pluggy's `list_plugin_distinfo()`:
    `(plugin, dist)` pairs, one per registered module, so dists repeat."""
    # `packaging` costs ~5ms to import: skip it when no requirement names pytest.
    if not any(
        "pytest" in raw.lower() for _plugin, dist in distinfo for raw in dist.requires or ()
    ):
        return []
    from packaging.requirements import InvalidRequirement, Requirement
    from packaging.utils import canonicalize_name

    out: list[str] = []
    seen: set[str] = set()
    for _plugin, dist in distinfo:
        name = dist.metadata["Name"] or dist.project_name
        if canonicalize_name(name) in seen:
            continue
        seen.add(canonicalize_name(name))
        for raw in dist.requires or ():
            try:
                req = Requirement(raw)
            except InvalidRequirement:
                continue
            if canonicalize_name(req.name) != "pytest":
                continue
            if req.marker is not None and not req.marker.evaluate({"extra": ""}):
                continue
            if req.specifier.contains(pytest_version, prereleases=True):
                continue
            out.append(
                f"rstest: warning: {name} {dist.version} requires pytest{req.specifier}, "
                f"but rstest runs its vendored pytest {pytest_version}; the pin is not "
                "enforced. If the plugin misbehaves, upgrade it (check with `rstest -n 0`). "
                "See docs/guides/plugin-stack.md#plugin-versions-vs-the-vendored-pytest-9"
            )
    return out


def loaded_dists(config: Any) -> list[str]:
    """`<name> <version>` of every distribution with an entry-point plugin
    loaded in this session, sorted; for report-json's `meta.plugins`. Plugins
    a conftest or `-p` loads by module name have no distribution to name.
    Best-effort: a metadata oddity must never break a run."""
    try:
        return sorted(
            {
                f"{dist.metadata['Name'] or dist.project_name} {dist.version}"
                for _plugin, dist in config.pluginmanager.list_plugin_distinfo()
            }
        )
    except Exception:
        return []


def _warn_pytest_pins(config: Any) -> None:
    """Print `_pytest_pin_conflicts` to stderr once per run: from the standalone
    session, or from gw0 only in the pool. Best-effort: a metadata oddity must
    never break a run."""
    global _pins_checked
    if _pins_checked or workerenv.get().worker_id not in (None, "gw0"):
        return
    _pins_checked = True
    try:
        import pytest

        distinfo = config.pluginmanager.list_plugin_distinfo()
        lines = _pytest_pin_conflicts(distinfo, pytest.__version__)
    except Exception:
        return
    for line in lines:
        print(line, file=sys.stderr, flush=True)


# pytest-benchmark options that ask for measured numbers. A pool run without
# one keeps the plugin's xdist auto-disable (target runs once, suite stays fast).
_BENCHMARK_MEASURING = (
    "benchmark_only",
    "benchmark_json",
    "benchmark_save",
    "benchmark_autosave",
    "benchmark_compare",
    "benchmark_histogram",
    "benchmark_enable",
)


def _benchmark_measuring(config: Any) -> bool:
    opt = config.getoption
    if opt("benchmark_disable", False) and not opt("benchmark_enable", False):
        return False
    if opt("benchmark_skip", False) and not opt("benchmark_only", False):
        return False
    return any(opt(name, None) for name in _BENCHMARK_MEASURING)


def _patch_pytest_benchmark(config: Any) -> None:
    """Let pytest-benchmark measure inside a pool worker when the run asks for
    numbers (`--benchmark-only`, `--benchmark-json`, ...).

    `BenchmarkSession.__init__` reads `PYTEST_XDIST_WORKER` (which
    `_build_workerinput` sets) and disables itself; with `--benchmark-only` it
    then raises `UsageError`. Benchmark tests are pinned to the serial tail
    (`benchmark_pinned`), so they run alone on one worker and the numbers are
    real. Patched on every worker: the designate can move after a crash.
    Idempotent; the wrapper re-checks the options per session."""
    mod = sys.modules.get("pytest_benchmark.session")
    if mod is None:
        return
    cls = mod.BenchmarkSession
    if getattr(cls.__init__, "_rstest_patched", False):
        return
    orig_init = cls.__init__

    def __init__(self: Any, config: Any) -> None:
        if not _benchmark_measuring(config):
            orig_init(self, config)
            return
        saved = os.environ.pop("PYTEST_XDIST_WORKER", None)
        try:
            orig_init(self, config)
        finally:
            if saved is not None:
                os.environ["PYTEST_XDIST_WORKER"] = saved
        orig_saving = self.handle_saving

        def handle_saving() -> None:
            # Only the designate runs benchmarks: the others stay quiet instead
            # of warning "Not saving anything, no benchmarks have been run!".
            if self.benchmarks:
                orig_saving()

        # The table reaches the user via `forward_terminal_summaries`.
        self.handle_saving = handle_saving

    __init__._rstest_patched = True  # ty: ignore[unresolved-attribute]
    cls.__init__ = __init__


def profiling_plugins(config: Any) -> list[Any]:
    """pytest-profiling's registered `Profiling` objects (none without its
    flags). It registers them in its own configure, after ours: call from
    sessionstart or later."""
    mod = sys.modules.get("pytest_profiling")
    if mod is None:
        return []
    return [p for p in config.pluginmanager.get_plugins() if isinstance(p, mod.Profiling)]


def _split_profiling_dir(config: Any) -> None:
    """Give each pool worker its own pytest-profiling directory
    (`<pstats-dir>/<workerid>`): files are named after the test alone, so
    same-named tests on two workers would write one path. The replay session
    merges them (`reportreplay`). The plugin creates the directory with the
    first test's file."""
    workerinput = getattr(config, "workerinput", None)
    if not workerinput or workerinput["workercount"] < 2:
        return
    for plugin in profiling_plugins(config):
        plugin.dir = os.path.join(plugin.dir, workerinput["workerid"])


def stdout_is_null() -> bool:
    """Worker stdout is /dev/null outside passthrough and pytest-output mode."""
    try:
        out = os.fstat(1)
        if not (stat.S_ISCHR(out.st_mode) and os.path.samestat(out, os.stat(os.devnull))):
            return False
    except (OSError, AttributeError):
        return False
    # Windows zeroes st_dev and st_ino for every non-file, so `samestat` can't
    # tell NUL from a pipe (ruled out above) or a console (it has a size).
    try:
        os.get_terminal_size(1)
    except OSError:
        return True
    return False


@contextlib.contextmanager
def captured_stdout(send: Callable[[str], None]) -> Iterator[io.StringIO]:
    """`sys.stdout` into a buffer for the block; what was written, if any, is
    then handed to `send` as one section."""
    buf = io.StringIO()
    try:
        with contextlib.redirect_stdout(buf):
            yield buf
    finally:
        text = buf.getvalue().strip("\n")
        if text.strip():
            send(text)


def forward_terminal_summaries(
    config: Any, send: Callable[[str], None], hook: str = "pytest_terminal_summary"
) -> None:
    """Hand plugins' `hook` output (default `pytest_terminal_summary`) to
    `send` when worker stdout is /dev/null (it would be lost): memray's and
    benchmark's tables, codspeed's sessionfinish table, a conftest's own
    section. Each third-party impl writes through a buffered TerminalWriter,
    with `sys.stdout` on the same buffer, and its text is sent as one section.
    Skipped: pytest's own sections (rstest renders those), rstest's, xdist /
    pytest-cov (controller-only), and the report plugins the replay process
    calls once for the whole run (pytest-azurepipelines' per-worker ##vso
    lines stay dark). Call before the hook fires; idempotent per impl."""
    if not stdout_is_null():
        return
    from _pytest.config import create_terminal_writer

    from rstest_worker._internal import pytest_private as pp
    from rstest_worker._internal.reportreplay import PLUGINS

    skip = {"_pytest", "pytest", "rstest_worker", "xdist", "pytest_cov", *PLUGINS}
    for impl in getattr(config.hook, hook).get_hookimpls():
        orig = impl.function
        if impl.hookwrapper or getattr(impl, "wrapper", False):
            continue
        if getattr(orig, "_rstest_forwarded", False):
            continue
        if str(getattr(orig, "__module__", "")).split(".", 1)[0] in skip:
            continue

        def forwarded(*args: Any, _orig: Any = orig) -> Any:
            tr = config.pluginmanager.get_plugin("terminalreporter")
            with captured_stdout(send) as buf:
                if tr is None:
                    return _orig(*args)
                saved = pp.terminal_writer(tr)
                pp.set_terminal_writer(tr, create_terminal_writer(config, buf))
                try:
                    return _orig(*args)
                finally:
                    pp.set_terminal_writer(tr, saved)

        forwarded._rstest_forwarded = True  # ty: ignore[unresolved-attribute]
        impl.function = forwarded


def benchmark_pinned(config: Any) -> bool:
    """True when tests using pytest-benchmark's `benchmark` fixture must go to
    the serial tail: the session measures (see `_patch_pytest_benchmark`).
    False for pytest-codspeed's `benchmark` fixture (no `_benchmarksession`)."""
    bs = getattr(config, "_benchmarksession", None)
    return bs is not None and not bs.disabled and not bs.skip


def controller_keys(config: Any) -> dict[str, Any]:
    """`workerinput` keys the controller session hands every worker beyond
    what `pytest_configure_node` hooks set.

    pytest-pytestrail has no xdist support: each process that configures it
    creates its own TestRail run (`--tr-project-id`) and closes its run at
    sessionfinish (`--tr-close-on-complete`). The controller creates the one
    run; workers report into it (`_adopt_pytestrail_run`)."""
    tr = getattr(config, "_pytestrail", None)
    run = getattr(getattr(tr, "_config", None), "test_run", None)
    return {"pytestrail_test_run": run} if run is not None else {}


def _adopt_pytestrail_run(config: Any) -> None:
    """Before pytest-pytestrail's own configure: report into the controller's
    run instead of creating one, and leave closing it to the controller (a
    worker that finished first would close the run on its siblings, whose
    results TestRail then refuses). No-op without the controller's key."""
    workerinput = getattr(config, "workerinput", None)
    run = workerinput.get("pytestrail_test_run") if isinstance(workerinput, dict) else None
    if run is None or "pytest_pytestrail" not in sys.modules:
        return
    from pytest_pytestrail._config import Config  # ty: ignore[unresolved-import]

    def work(self: Any) -> None:
        self.test_run = run

    def close(self: Any) -> None:
        pass

    Config.work = work
    Config.close = close
