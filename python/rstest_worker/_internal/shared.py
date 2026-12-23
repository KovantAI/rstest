"""`[tool.rstest] shared-fixtures`: one session fixture for the whole run.

A session fixture normally runs once per worker. A fixture named in
`shared-fixtures` runs once per run instead: the first worker to need it sets
it up and publishes its value (pickled) in the run's scratch directory; every
other worker loads that value. The worker that set it up tears it down, after
every worker using the value has let it go. No controller process is needed:
the workers coordinate through file locks, which the OS releases when a
process dies, so a crashed worker never holds the others up.

Per fixture, in `<scratch>/shared-<run uid>/<name>-<hash of its baseid>/`:

- `lock`: the mutex around setup, publishing, joining and teardown.
- `value`: the published `(ok, value_or_error, owner)` tuple.
- `users/<worker>-<pid>`: one file per worker using the value, locked for as
  long as it uses it. The owner tears down when none is locked: at its own
  session end if it is the last, else when its process exits (the
  orchestrator shuts workers down only once every session has ended).

An `@pytest.mark.isolated` test runs in a forked child; a shared fixture it is
the first to need is set up there as a plain session fixture, like any other
session fixture first used by an isolated test.

`@docker` in the list names a set: pytest-docker's `docker_services` and every
session-scoped pytest-docker-tools fixture (`image`, `build`, `fetch`, and
`container`/`network`/`volume` made with `scope="session"`). Their values hold
a `DockerClient`, which does not pickle: it goes over as a reference, and each
worker loads it as its own `docker_client`.

`@testcontainers` names every session fixture whose code uses testcontainers
(a name it reads is a testcontainers module, function or class, or a subclass
of one). A container crosses like a pytest-docker-tools value: its Docker
client is the loading worker's own. The owner's Ryuk reaper stays connected
until the owner retires the fixture, so it removes the container only after
every worker has let go.

A set member that can't be shared stays per worker instead of failing, with a
warning: its value does not pickle (a database or Redis client), or it is None
(its work is a side effect in the worker that ran it, such as an env var).

`django_db_setup` (pytest-django's own) is not pickled across: one worker
migrates a template database and each worker clones it (`django_db`).
"""

from __future__ import annotations

import atexit
import contextlib
import hashlib
import inspect
import io
import os
import pickle
import sys
import time
import warnings
from pathlib import Path
from typing import Any

import pytest

from rstest_worker._internal import workerenv

ENV = "RSTEST_SHARED_FIXTURES"
_POLL = 0.1
DOCKER = "@docker"
TESTCONTAINERS = "@testcontainers"

# Known fixtures whose work is a side effect in the process that runs them, so
# the shared value carries nothing the other workers need.
_PROCESS_LOCAL = {
    # pytest-django's own is replaced by migrate-once, clone-per-worker
    # (`django_db`); this is for a conftest override.
    "django_db_setup": (
        "can't be shared: it is your own override of pytest-django's, and it "
        "points only the worker that runs it at the test database, so every "
        "other worker would keep the real database NAME and run its tests "
        "against the real database. Remove it from shared-fixtures, or drop the "
        "override to get pytest-django's, which rstest migrates once and clones "
        "per worker"
    ),
    **dict.fromkeys(
        ("celery_session_app", "celery_session_worker"),
        (
            "can't be shared: celery's test app and its worker thread live in the "
            "worker that sets them up, so every other worker would send tasks nobody "
            "consumes. Leave them per worker; to share a broker, list a session "
            "fixture that starts it and returns its URL"
        ),
    ),
}


def _docker_fixture(fixturedef: Any) -> bool:
    """Whether `@docker` names this fixture: pytest-docker's stack, or one made
    by a pytest-docker-tools factory. A factory's generated function calls the
    factory as `_<its name>` (its `__module__` reads `builtins`: the template
    assigns the builtin `callable`'s)."""
    if fixturedef.argname == "docker_services":
        return True
    func = fixturedef.func
    factory = getattr(func, "__globals__", {}).get(f"_{getattr(func, '__name__', '')}", func)
    return getattr(factory, "__module__", "").startswith("pytest_docker_tools.factories.")


def _from_testcontainers(obj: Any) -> bool:
    if inspect.ismodule(obj):
        mods = [obj.__name__]
    elif inspect.isclass(obj):
        mods = [getattr(c, "__module__", "") for c in obj.__mro__]
    else:
        mods = [getattr(obj, "__module__", None)]
    return any(
        isinstance(m, str) and (m == "testcontainers" or m.startswith("testcontainers."))
        for m in mods
    )


def _testcontainers_fixture(fixturedef: Any) -> bool:
    """Whether `@testcontainers` names this fixture: its own code reads a
    testcontainers name. A fixture that only takes a container fixture as an
    argument is not one; it runs per worker on top of the shared container."""
    func = fixturedef.func
    code = getattr(func, "__code__", None)
    if code is None:
        return False
    names = getattr(func, "__globals__", {})
    return any(_from_testcontainers(names.get(n)) for n in code.co_names)


def _dumps(value: Any) -> bytes:
    """`pickle.dumps`, with any `DockerClient` (a live HTTP session) sent as a
    reference for the loading worker to fill with its own."""
    docker = sys.modules.get("docker")
    buf = io.BytesIO()
    pickler = pickle.Pickler(buf)
    if docker is not None:
        client = docker.DockerClient
        pickler.persistent_id = lambda obj: "docker_client" if isinstance(obj, client) else None  # ty: ignore[invalid-assignment]
    pickler.dump(value)
    return buf.getvalue()


def _loads(blob: bytes, kwargs: dict[str, Any]) -> Any:
    def local(pid: str) -> Any:
        if pid != "docker_client":
            raise pickle.UnpicklingError(f"unknown shared reference {pid!r}")
        if "docker_client" not in kwargs:  # the plugins loaded docker in the owner
            kwargs["docker_client"] = sys.modules["docker"].from_env()
        return kwargs["docker_client"]

    unpickler = pickle.Unpickler(io.BytesIO(blob))
    unpickler.persistent_load = local  # ty: ignore[invalid-assignment]
    return unpickler.load()


class _Request:
    """The owner's `request`, keeping `addfinalizer` callbacks for the shared
    teardown: pytest would run them at the owner's session end, while other
    workers may still use the value (pytest-docker-tools removes its
    containers this way)."""

    def __init__(self, request: Any, finalizers: list[Any]) -> None:
        self._request = request
        self._kept = finalizers

    def addfinalizer(self, finalizer: Any) -> None:
        self._kept.append(finalizer)

    def __getattr__(self, name: str) -> Any:
        return getattr(self._request, name)


def _lock(fd: int, block: bool = True) -> bool:
    """Take an exclusive lock on `fd`'s file; False if `block` is off and
    another process holds it. The OS drops it when the holder dies."""
    if os.name == "nt":
        import msvcrt

        while True:
            try:
                msvcrt.locking(fd, msvcrt.LK_NBLCK, 1)
                return True
            except OSError:
                if not block:
                    return False
                time.sleep(_POLL)
    import fcntl

    try:
        fcntl.flock(fd, fcntl.LOCK_EX | (0 if block else fcntl.LOCK_NB))
    except BlockingIOError:
        return False
    return True


def _release(fd: int) -> None:
    if os.name == "nt":
        import msvcrt

        with contextlib.suppress(OSError):
            msvcrt.locking(fd, msvcrt.LK_UNLCK, 1)
    os.close(fd)


def _open_locked(path: Path) -> int:
    fd = os.open(path, os.O_RDWR | os.O_CREAT, 0o600)
    _lock(fd)
    return fd


@contextlib.contextmanager
def _mutex(path: Path):
    fd = _open_locked(path)
    try:
        yield
    finally:
        _release(fd)


def _live_users(users: Path) -> bool:
    """Whether any worker still holds its user file; stale ones (their
    worker died) are removed."""
    live = False
    for path in users.iterdir() if users.is_dir() else ():
        try:
            fd = os.open(path, os.O_RDWR)
        except FileNotFoundError:
            continue
        if _lock(fd, block=False):
            _release(fd)
            with contextlib.suppress(OSError):
                path.unlink()
        else:
            os.close(fd)
            live = True
    return live


def _publish(path: Path, blob: bytes) -> None:
    tmp = path.with_suffix(".tmp")
    tmp.write_bytes(blob)
    os.replace(tmp, path)


def _outcome(exc: BaseException) -> str | None:
    """The outcome, `skip` or `xfail`, when setup raised one, for the other workers
    to raise too (pytest's outcome classes do not pickle: their `__module__`
    is `builtins`); None for anything else."""
    if isinstance(exc, pytest.skip.Exception):
        return "skip"
    if isinstance(exc, pytest.xfail.Exception):
        return "xfail"
    return None


def _teardown(func: Any, it: Any, finalizers: tuple[Any, ...] = ()) -> None:
    """The generator's teardown, then `finalizers` last-in first-out, as pytest
    runs them; every one runs even if an earlier one raises."""
    with contextlib.ExitStack() as stack:
        for finalizer in finalizers:
            stack.callback(finalizer)
        if it is not None:
            from rstest_worker._internal.pytest_private import teardown_yield_fixture

            stack.callback(teardown_yield_fixture, func, it)


def _retire(home: Path, func: Any, it: Any, finalizers: tuple[Any, ...] = ()) -> bool:
    """Tear the fixture down unless a worker still uses it; False if one
    does. Under the mutex, so a late worker either joins before this or sets
    up afresh after it."""
    if not home.is_dir():  # the run's scratch directory is already gone
        _teardown(func, it, finalizers)
        return True
    with _mutex(home / "lock"):
        if _live_users(home / "users"):
            return False
        (home / "value").unlink(missing_ok=True)
        _teardown(func, it, finalizers)
        return True


def _retire_when_free(home: Path, func: Any, it: Any, finalizers: tuple[Any, ...]) -> None:
    """At worker exit: by then the orchestrator has ended every session, so
    the users are letting go (a dead one's lock is already released)."""
    while not _retire(home, func, it, finalizers):
        time.sleep(_POLL)


def shared_fixture(
    func: Any, name: str, home: Path, worker: str, pid: int, in_set: bool = False
) -> Any:
    """`func` (a session fixture's function) wrapped to run once per run.
    `in_set`: named by a set, so a value that can't be shared leaves it per
    worker instead of failing it."""
    is_gen = inspect.isgeneratorfunction(func)

    def plain(kwargs: dict[str, Any]) -> Any:
        if is_gen:
            yield from func(**kwargs)
        else:
            yield func(**kwargs)

    def shared(**kwargs: Any) -> Any:
        if os.getpid() != pid:
            # A forked isolated test's child: a plain session fixture there.
            yield from plain(kwargs)
            return
        # pickle.loads below reads only what this run's workers wrote: the
        # directory is private (0700) under the run's unguessable uid.
        home.parent.mkdir(mode=0o700, exist_ok=True)
        home.mkdir(mode=0o700, exist_ok=True)
        lock, value_file, users = home / "lock", home / "value", home / "users"
        it = None
        user_fd = None
        local = None  # why the owner keeps this set member per worker
        finalizers: list[Any] = []
        with _mutex(lock):
            if value_file.exists():
                ok, value, owner = _loads(value_file.read_bytes(), kwargs)
                if ok:
                    users.mkdir(exist_ok=True)
                    user_path = users / f"{worker}-{os.getpid()}"
                    user_fd = _open_locked(user_path)
            else:
                owner = worker
                if "request" in kwargs:
                    kwargs = {**kwargs, "request": _Request(kwargs["request"], finalizers)}
                try:
                    if is_gen:
                        it = func(**kwargs)
                        try:
                            value = next(it)
                        except StopIteration:
                            raise ValueError(f"{name} did not yield a value") from None
                    else:
                        value = func(**kwargs)
                except BaseException as exc:
                    error = (_outcome(exc), f"{type(exc).__name__}: {exc}")
                    _publish(value_file, pickle.dumps((False, error, worker)))
                    # What setup made before failing (a created container).
                    with contextlib.suppress(Exception):
                        _teardown(func, None, tuple(finalizers))
                    raise
                if in_set and value is None:
                    local = (
                        "it returns None, so its work is a side effect in the "
                        "worker that runs it (an env var, a setting); return the "
                        "container or its URL to share it"
                    )
                try:
                    blob = _dumps((True, value, worker))
                except Exception as exc:
                    if in_set:
                        local = (
                            f"its value does not pickle ({exc}); return the "
                            "container or its URL, and build the client in a "
                            "fixture on top of it"
                        )
                    else:
                        msg = (
                            f"shared fixture {name!r} returned a value pickle cannot "
                            f"serialize, so it cannot be shared across workers: {exc}"
                        )
                        _publish(value_file, pickle.dumps((False, (None, msg), worker)))
                        _teardown(func, it, tuple(finalizers))
                        pytest.fail(msg, pytrace=False)
                if local is not None:
                    # Every worker, this one included, keeps its own.
                    _publish(value_file, pickle.dumps((False, ("local", local), worker)))
                else:
                    _publish(value_file, blob)
                    ok = True
        if local is not None:
            warnings.warn(
                pytest.PytestWarning(
                    f"[tool.rstest] shared-fixtures: {name!r} stays per worker: {local}"
                ),
                stacklevel=1,
            )
            try:
                yield value
            finally:
                _teardown(func, it, tuple(finalizers))
            return
        if not ok:
            outcome, text = value
            if outcome == "local":
                yield from plain(kwargs)
                return
            if outcome == "skip":
                pytest.skip(text.split(": ", 1)[-1])
            if outcome == "xfail":
                pytest.xfail(text.split(": ", 1)[-1])
            pytest.fail(
                f"shared fixture {name!r} failed to set up on {owner}: {text}", pytrace=False
            )
        if user_fd is not None:
            try:
                yield value
            finally:
                _release(user_fd)
                with contextlib.suppress(OSError):
                    user_path.unlink()
            return
        try:
            yield value
        finally:
            # Owner: tear down now if nobody else uses it. Otherwise at exit:
            # waiting here would keep this session from ending, and the serial
            # phase waits for every other session to end first, while its
            # worker may be one of the users.
            if not _retire(home, func, it, tuple(finalizers)):
                atexit.register(_retire_when_free, home, func, it, tuple(finalizers))

    shared._rstest_shared = True  # ty: ignore[unresolved-attribute]
    return shared


class SharedFixtures:
    """Wraps each `shared-fixtures` fixture's function on its first setup in
    this worker (lazy collection files conftest fixtures late)."""

    def __init__(self, names: set[str], root: Path, worker: str) -> None:
        self._names = names
        self._docker = DOCKER in names
        self._testcontainers = TESTCONTAINERS in names
        self._root = root
        self._worker = worker
        self._pid = os.getpid()

    @classmethod
    def from_env(cls, worker: str) -> SharedFixtures | None:
        env = workerenv.get()
        names = {n for n in (env.shared_fixtures or "").splitlines() if n.strip()}
        basetemp = env.basetemp
        if not names or not basetemp:
            return None
        uid = env.run_uid
        return cls(names, Path(basetemp) / f"shared-{uid}", worker)

    @pytest.hookimpl(tryfirst=True)
    def pytest_fixture_setup(self, fixturedef, request):
        name = fixturedef.argname
        if getattr(fixturedef.func, "_rstest_shared", False):
            return None
        # A set member that can't be shared stays per worker, silently: the
        # set names it by kind, not because this suite asked for it.
        in_set = (
            (
                (self._docker and _docker_fixture(fixturedef))
                or (self._testcontainers and _testcontainers_fixture(fixturedef))
            )
            and fixturedef.scope == "session"
            and fixturedef.params is None
            and not inspect.iscoroutinefunction(fixturedef.func)
            and not inspect.isasyncgenfunction(fixturedef.func)
        )
        if name not in self._names and not in_set:
            return None
        digest = hashlib.sha1(fixturedef.baseid.encode()).hexdigest()[:10]
        home = self._root / f"{name}-{digest}"
        if name == "django_db_setup" and fixturedef.func.__module__ == "pytest_django.fixtures":
            from rstest_worker._internal.django_db import clone_fixture

            fixturedef.func = clone_fixture(fixturedef.func, home, self._worker, self._pid)
            return None
        problem = None
        if name in _PROCESS_LOCAL:
            problem = _PROCESS_LOCAL[name]
        elif fixturedef.scope != "session":
            problem = f"is {fixturedef.scope}-scoped; only session fixtures can be shared"
        elif fixturedef.params is not None:
            problem = "is parametrized; a shared fixture has one value per run"
        elif inspect.iscoroutinefunction(fixturedef.func) or inspect.isasyncgenfunction(
            fixturedef.func
        ):
            problem = "is async; shared fixtures must be sync"
        if problem:
            pytest.fail(f"[tool.rstest] shared-fixtures: fixture {name!r} {problem}", pytrace=False)
        fixturedef.func = shared_fixture(
            fixturedef.func, name, home, self._worker, self._pid, in_set=name not in self._names
        )
        return None
