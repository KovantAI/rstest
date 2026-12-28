"""`[tool.rstest] shared-fixtures`: a session fixture set up once per run,
shared by every worker, torn down after the last one lets it go."""

from __future__ import annotations

import os
import subprocess
import sys
import textwrap
from pathlib import Path
from types import SimpleNamespace

import pytest
from rstest_worker._internal import shared

PYTHON = Path(__file__).resolve().parents[1]

CONFTEST = """
import os
import time
import pytest
from testcontainers.fake import FakeContainer

LOG = os.environ["SHARED_LOG"]


def log(msg):
    with open(f"{LOG}.{os.getpid()}", "a") as f:
        f.write(f"{time.monotonic()} {os.environ['WORKER']} {msg}\\n")


def pytest_unconfigure(config):
    log("session over")


def pytest_collection_finish(session):
    open(f"{LOG}-arrived-{os.environ['WORKER']}", "w").close()


def wait_for_others_to_hold_it():
    # Called by a test once it has the value: nobody lets go before every
    # worker has it, or a slow worker finds it torn down and sets up its own.
    open(f"{LOG}-holding-{os.environ['WORKER']}", "w").close()
    wait_for("holding")


def wait_for_others():
    # The other workers arrive while this one sets up: wait until they have
    # collected (their next step is to request this fixture), however slow
    # their interpreter start is.
    wait_for("arrived")
    time.sleep(0.3)


def wait_for(state):
    deadline = time.monotonic() + 30
    for w in os.environ["OTHERS"].split():
        while not os.path.exists(f"{LOG}-{state}-{w}") and time.monotonic() < deadline:
            time.sleep(0.01)


@pytest.fixture(scope="session")
def stack():
    log("setup")
    wait_for_others()
    yield {"url": "http://127.0.0.1:1234", "pid": os.getpid()}
    log("teardown")


# `@testcontainers` members: their code reads a testcontainers name (a stand-in
# package written next to this conftest).
@pytest.fixture(scope="session")
def tc_url():
    log("tc setup")
    wait_for_others()
    yield FakeContainer().url()
    log("tc teardown")


@pytest.fixture(scope="session")
def tc_client():
    log("tc client setup")
    wait_for_others()
    yield FakeContainer().client()
    log("tc client teardown")


@pytest.fixture(scope="session")
def tc_env():
    log("tc env setup")
    wait_for_others()
    os.environ["TC_URL"] = FakeContainer().url()
    yield
    log("tc env teardown")


@pytest.fixture(scope="session")
def containers(request):
    # pytest-docker-tools' shape: no yield, teardown through addfinalizer.
    request.addfinalizer(lambda: log("container removed"))
    time.sleep(0.3)
    return {"pid": os.getpid()}


@pytest.fixture(scope="session")
def half_built(request):
    request.addfinalizer(lambda: log("half removed"))
    raise RuntimeError("container never got ready")


@pytest.fixture(scope="session")
def broken():
    raise RuntimeError("compose up failed")


@pytest.fixture(scope="session")
def no_docker():
    pytest.skip("docker is not running")


@pytest.fixture(scope="session")
def unpicklable():
    yield lambda: None
    log("unpicklable teardown")


@pytest.fixture(scope="session")
def crashy():
    # Whichever worker sets it up first dies there, holding the lock.
    log("setup")
    try:
        open(f"{LOG}-crashed", "x").close()
    except FileExistsError:
        yield os.getpid()
        log("teardown")
    else:
        wait_for_others()
        os._exit(3)


@pytest.fixture(scope="module")
def narrow():
    return 1
"""

TESTS = """
import os
import time

from conftest import log, wait_for_others_to_hold_it


def test_uses_stack(stack):
    log(f"test {stack['pid']}")
    wait_for_others_to_hold_it()
    time.sleep(float(os.environ["HOLD"]))
    log("test done")


def test_containers(containers):
    log(f"test {containers['pid']}")
    wait_for_others_to_hold_it()
    time.sleep(float(os.environ["HOLD"]))
    log("test done")


def test_owner_dies(stack):
    wait_for_others_to_hold_it()
    if stack["pid"] == os.getpid():
        os._exit(3)
    time.sleep(0.3)
    log("survived")


def test_crashy(crashy):
    assert crashy == os.getpid()


def test_half_built(half_built):
    pass


def test_broken(broken):
    pass


def test_no_docker(no_docker):
    pass


def test_unpicklable(unpicklable):
    pass


def test_narrow(narrow):
    pass


def test_tc_url(tc_url):
    log(f"test {tc_url}")
    wait_for_others_to_hold_it()


def test_tc_client(tc_client):
    assert tc_client() == os.getpid()


def test_tc_env(tc_env):
    assert os.environ["TC_URL"]
"""

FAKE_TESTCONTAINERS = """
import os


class FakeContainer:
    def url(self):
        return f"postgresql://test@localhost:{os.getpid()}/test"

    def client(self):
        pid = os.getpid()
        return lambda: pid  # a live client: never pickles
"""

WORKER = """
import os
import sys
import time
from pathlib import Path

from rstest_worker._internal import runner_pytest
from rstest_worker._internal.shared import SharedFixtures

root, worker, *args = sys.argv[1:]
time.sleep(float(os.environ["DELAY"]))
names = {"stack", "containers", "half_built", "broken", "no_docker", "unpicklable", "narrow"}
names |= {"crashy", "@testcontainers"}
plugin = SharedFixtures(names, Path(root), worker)
sys.exit(runner_pytest._pytest_main([*args, "-p", "no:cacheprovider", "-rA"], plugins=[plugin]))
"""


def _run_workers(tmp_path: Path, holds: list[float], select: str, stagger: float = 0.0):
    (tmp_path / "conftest.py").write_text(CONFTEST)
    (tmp_path / "test_suite.py").write_text(TESTS)
    (tmp_path / "testcontainers").mkdir(exist_ok=True)
    (tmp_path / "testcontainers" / "__init__.py").write_text("")
    (tmp_path / "testcontainers" / "fake.py").write_text(FAKE_TESTCONTAINERS)
    script = tmp_path / "worker.py"
    script.write_text(WORKER)
    log = tmp_path / "log"
    procs = []
    for i, hold in enumerate(holds):
        env = {
            **os.environ,
            "PYTHONPATH": os.pathsep.join([str(PYTHON), str(tmp_path)]),
            "SHARED_LOG": str(log),
            "WORKER": f"gw{i}",
            "HOLD": str(hold),
            "DELAY": str(i * stagger),
            "OTHERS": " ".join(f"gw{j}" for j in range(len(holds)) if j != i),
        }
        cmd = [sys.executable, str(script), str(tmp_path / "shared"), f"gw{i}"]
        cmd += [str(tmp_path / "test_suite.py"), "-k", select]
        procs.append(
            subprocess.Popen(cmd, env=env, cwd=tmp_path, stdout=subprocess.PIPE, text=True)
        )
    outs = [p.communicate(timeout=60)[0] for p in procs]
    return outs, _events(tmp_path)


def _events(tmp_path: Path) -> list[tuple[str, str]]:
    events = [
        line.split(" ", 2) for p in tmp_path.glob("log.*") for line in p.read_text().splitlines()
    ]
    events.sort(key=lambda e: float(e[0]))  # as strings, "100.1" < "99.9"
    return [(w, msg) for _, w, msg in events]


def test_events_sort_by_time_when_the_clock_gains_a_digit(tmp_path):
    (tmp_path / "log.1").write_text("99.9 gw0 session over\n100.2 gw0 teardown\n")
    (tmp_path / "log.2").write_text("100.1 gw1 test done\n")
    assert [m for _, m in _events(tmp_path)] == ["session over", "test done", "teardown"]


@pytest.mark.skipif(os.name == "nt", reason="fcntl locks; msvcrt path untested here")
def test_one_setup_one_teardown_after_every_worker(tmp_path):
    # gw0 sets it up and finishes fast; gw1 holds the value longer.
    outs, events = _run_workers(tmp_path, [0.0, 1.0], "test_uses_stack", stagger=0.1)
    assert all("1 passed" in out for out in outs), outs
    assert [w for w, msg in events if msg == "setup"] == ["gw0"], events
    tests = [msg for w, msg in events if msg.startswith("test ") and msg != "test done"]
    assert len(tests) == 2 and len(set(tests)) == 1, events  # one value, both workers
    assert [w for w, msg in events if msg == "teardown"] == ["gw0"]
    assert events[-1] == ("gw0", "teardown"), events
    # The owner's session ends without waiting for gw1: the serial phase
    # needs every other session over while its worker may still use it.
    assert events.index(("gw0", "session over")) < events.index(("gw1", "test done")), events
    homes = list((tmp_path / "shared").glob("stack-*"))
    assert len(homes) == 1 and not (homes[0] / "value").exists()


@pytest.mark.skipif(os.name == "nt", reason="fcntl locks; msvcrt path untested here")
def test_owner_finalizers_wait_for_every_worker(tmp_path):
    # pytest would run the owner's addfinalizer callbacks at its own session
    # end, removing the container while gw1 still uses it.
    outs, events = _run_workers(tmp_path, [0.0, 1.0], "test_containers", stagger=0.1)
    assert all("1 passed" in out for out in outs), outs
    assert [m for _, m in events].count("container removed") == 1, events
    assert events[-1] == ("gw0", "container removed"), events
    assert events.index(("gw1", "test done")) < events.index(("gw0", "container removed"))


@pytest.mark.skipif(os.name == "nt", reason="fcntl locks; msvcrt path untested here")
def test_failed_setup_runs_its_finalizers(tmp_path):
    outs, events = _run_workers(tmp_path, [0.0], "test_half_built")
    assert "1 error" in outs[0]
    assert ("gw0", "half removed") in events


@pytest.mark.skipif(os.name == "nt", reason="fcntl locks; msvcrt path untested here")
def test_setup_error_reaches_every_worker(tmp_path):
    outs, _ = _run_workers(tmp_path, [0.0, 0.0], "test_broken")
    assert all("1 error" in out for out in outs), outs
    joined = "\n".join(outs)
    assert "RuntimeError: compose up failed" in joined
    assert "shared fixture 'broken' failed to set up on gw" in joined


@pytest.mark.skipif(os.name == "nt", reason="fcntl locks; msvcrt path untested here")
def test_setup_skip_skips_every_worker(tmp_path):
    outs, _ = _run_workers(tmp_path, [0.0, 0.0], "test_no_docker")
    assert all("1 skipped" in out for out in outs), outs
    assert all("docker is not running" in out for out in outs), outs


@pytest.mark.skipif(os.name == "nt", reason="fcntl locks; msvcrt path untested here")
def test_unpicklable_value_is_torn_down_and_fails(tmp_path):
    outs, events = _run_workers(tmp_path, [0.0], "test_unpicklable")
    assert "1 error" in outs[0]
    assert "returned a value pickle cannot serialize" in outs[0]
    assert ("gw0", "unpicklable teardown") in events


@pytest.mark.skipif(os.name == "nt", reason="fcntl locks; msvcrt path untested here")
def test_worker_dying_in_setup_leaves_it_to_the_next(tmp_path):
    outs, events = _run_workers(tmp_path, [0.0, 0.0], "test_crashy")
    assert sum("1 passed" in out for out in outs) == 1, outs
    setups = [w for w, msg in events if msg == "setup"]
    assert sorted(setups) == ["gw0", "gw1"], events
    assert [w for w, msg in events if msg == "teardown"] == setups[1:], events


@pytest.mark.skipif(os.name == "nt", reason="fcntl locks; msvcrt path untested here")
def test_owner_dying_after_setup_leaves_the_value_to_its_users(tmp_path):
    outs, events = _run_workers(tmp_path, [0.0, 0.0], "test_owner_dies")
    assert sum("1 passed" in out for out in outs) == 1, outs
    [owner] = [w for w, msg in events if msg == "setup"]
    [survivor] = [w for w, msg in events if msg == "survived"]
    assert survivor != owner
    # Only the owner has the generator: nobody else can tear it down.
    assert "teardown" not in [msg for _, msg in events], events


class _Fixture:
    """A generator fixture shared by workers played by this one process (each
    opens its own lock files, so they exclude each other as processes do)."""

    def __init__(self, home, make=lambda: "value"):
        self.home, self.make, self.log = home, make, []

    def _func(self):
        self.log.append("setup")
        yield self.make()
        self.log.append("teardown")

    def worker(self, name, func=None):
        func = func or self._func
        return shared.shared_fixture(func, "stack", self.home, name, os.getpid())()


def test_owner_leaving_last_tears_down_at_once(tmp_path):
    fixture = _Fixture(tmp_path / "stack")
    owner, user = fixture.worker("gw0"), fixture.worker("gw1")
    assert [next(owner), next(user)] == ["value", "value"]
    assert len(list((fixture.home / "users").iterdir())) == 1
    assert next(user, None) is None
    assert not list((fixture.home / "users").iterdir())
    assert fixture.log == ["setup"]
    assert next(owner, None) is None
    assert fixture.log == ["setup", "teardown"]
    # A worker arriving after that sets up afresh.
    late = fixture.worker("gw2")
    assert next(late) == "value"
    assert next(late, None) is None
    assert fixture.log == ["setup", "teardown"] * 2


def test_owner_leaving_first_tears_down_at_exit(tmp_path, monkeypatch):
    at_exit = []
    monkeypatch.setattr(shared.atexit, "register", lambda *call: at_exit.append(call))
    fixture = _Fixture(tmp_path / "stack")
    owner, user = fixture.worker("gw0"), fixture.worker("gw1")
    next(owner), next(user)
    assert next(owner, None) is None
    assert fixture.log == ["setup"]
    assert next(user, None) is None
    [(retire, *args)] = at_exit
    retire(*args)
    assert fixture.log == ["setup", "teardown"]


def test_finalizer_added_after_setup_still_runs(tmp_path):
    # A fixture may keep `request` and register cleanup while tests run.
    kept, log = [], []

    def func(request):
        kept.append(request)
        return "value"

    wrapped = shared.shared_fixture(func, "stack", tmp_path / "stack", "gw0", os.getpid())
    owner = wrapped(request=SimpleNamespace())
    assert next(owner) == "value"
    kept[0].addfinalizer(lambda: log.append("removed"))
    assert next(owner, None) is None
    assert log == ["removed"]


def test_unpicklable_value_fails_every_worker_after_one_setup(tmp_path):
    fixture = _Fixture(tmp_path / "stack", make=lambda: lambda: None)
    with pytest.raises(pytest.fail.Exception, match="returned a value pickle cannot"):
        next(fixture.worker("gw0"))
    assert fixture.log == ["setup", "teardown"]
    with pytest.raises(pytest.fail.Exception, match=r"set up on gw0: .* pickle cannot"):
        next(fixture.worker("gw1"))
    assert fixture.log == ["setup", "teardown"]


def test_generator_that_never_yields_fails_every_worker(tmp_path):
    def empty():
        return
        yield

    fixture = _Fixture(tmp_path / "stack")
    with pytest.raises(ValueError, match="stack did not yield a value"):
        next(fixture.worker("gw0", empty))
    with pytest.raises(pytest.fail.Exception, match="set up on gw0: ValueError: stack did not"):
        next(fixture.worker("gw1", empty))


def test_setup_xfail_xfails_every_worker(tmp_path):
    fixture = _Fixture(tmp_path / "stack", make=lambda: pytest.xfail("known gap"))
    for worker in ("gw0", "gw1"):
        with pytest.raises(pytest.xfail.Exception, match=r"^known gap$"):
            next(fixture.worker(worker))
    assert fixture.log == ["setup"]


@pytest.mark.skipif(os.name == "nt", reason="fcntl locks; msvcrt path untested here")
def test_testcontainers_set_shares_one_container(tmp_path):
    outs, events = _run_workers(tmp_path, [0.0, 0.0], "test_tc_url")
    assert all("1 passed" in out for out in outs), outs
    assert [m for _, m in events].count("tc setup") == 1, events
    assert [m for _, m in events].count("tc teardown") == 1, events
    urls = {m for _, m in events if m.startswith("test ")}
    assert len(urls) == 1, events  # both workers got the owner's URL


@pytest.mark.skipif(os.name == "nt", reason="fcntl locks; msvcrt path untested here")
@pytest.mark.parametrize(
    ("select", "why"),
    [("test_tc_client", "its value does not pickle"), ("test_tc_env", "it returns None")],
)
def test_a_set_member_that_cannot_be_shared_stays_per_worker(tmp_path, select, why):
    # Listed by name it would fail; named by the set it falls back, with a
    # warning, and every worker sets up and tears down its own.
    outs, events = _run_workers(tmp_path, [0.0, 0.0], select)
    assert all("1 passed" in out for out in outs), outs
    assert sum(f"stays per worker: {why}" in out for out in outs) == 1, outs
    kind = select.removeprefix("test_").replace("_", " ")
    assert sorted(w for w, m in events if m == f"{kind} setup") == ["gw0", "gw1"], events
    assert sorted(w for w, m in events if m == f"{kind} teardown") == ["gw0", "gw1"], events


def test_only_session_fixtures_can_be_shared(tmp_path):
    outs, _ = _run_workers(tmp_path, [0.0], "test_narrow")
    assert "fixture 'narrow' is module-scoped" in outs[0]


@pytest.mark.skipif(os.name == "nt", reason="fcntl locks; msvcrt path untested here")
def test_a_dead_workers_user_file_does_not_hold_up_teardown(tmp_path):
    users = tmp_path / "users"
    users.mkdir()
    (users / "gw3-99999").write_text("")  # left by a worker that crashed
    assert not shared._live_users(users)
    assert not list(users.iterdir())
    fd = shared._open_locked(users / "gw1-1")
    try:
        child = textwrap.dedent(
            f"""
            from pathlib import Path
            from rstest_worker._internal import shared
            raise SystemExit(0 if shared._live_users(Path({str(users)!r})) else 1)
            """
        )
        env = {**os.environ, "PYTHONPATH": str(PYTHON)}
        assert subprocess.run([sys.executable, "-c", child], env=env).returncode == 0
    finally:
        shared._release(fd)


def test_from_env_needs_names_and_basetemp(monkeypatch, tmp_path):
    monkeypatch.delenv(shared.ENV, raising=False)
    monkeypatch.setenv("RSTEST_BASETEMP", str(tmp_path))
    assert shared.SharedFixtures.from_env("gw0") is None
    monkeypatch.setenv(shared.ENV, "stack\n \ndb\n")
    monkeypatch.setenv("RSTEST_RUN_UID", "abc")
    plugin = shared.SharedFixtures.from_env("gw0")
    assert plugin is not None
    assert plugin._names == {"stack", "db"}
    assert plugin._root == tmp_path / "shared-abc"
    monkeypatch.delenv("RSTEST_BASETEMP")
    assert shared.SharedFixtures.from_env("gw0") is None


def test_outcome_maps_skip_and_xfail_only():
    with pytest.raises(pytest.skip.Exception) as skip:
        pytest.skip("x")
    with pytest.raises(pytest.xfail.Exception) as xfail:
        pytest.xfail("x")
    assert shared._outcome(skip.value) == "skip"
    assert shared._outcome(xfail.value) == "xfail"
    assert shared._outcome(RuntimeError()) is None


def test_retire_without_scratch_dir_still_tears_down(tmp_path):
    done = []

    def fixture():
        yield 1
        done.append(True)

    it = fixture()
    next(it)
    assert shared._retire(tmp_path / "gone", fixture, it)
    assert done == [True]


class _Def:
    def __init__(self, func, argname="stack", params=None):
        self.argname, self.func, self.params = argname, func, params
        self.scope, self.baseid = "session", ""


async def _async_fixture():
    return 1


@pytest.mark.parametrize(
    ("fixturedef", "problem"),
    [
        (_Def(lambda: 1, params=[1, 2]), "is parametrized"),
        (_Def(_async_fixture), "is async"),
    ],
)
def test_unshareable_fixtures_fail(tmp_path, fixturedef, problem):
    plugin = shared.SharedFixtures({"stack"}, tmp_path, "gw0")
    with pytest.raises(pytest.fail.Exception, match=problem):
        plugin.pytest_fixture_setup(fixturedef, None)


@pytest.mark.parametrize("name", ["celery_session_app", "celery_session_worker"])
def test_celery_session_fixtures_cannot_be_shared(tmp_path, name):
    # The worker thread consumes only in the process that started it.
    plugin = shared.SharedFixtures({name}, tmp_path, "gw0")
    with pytest.raises(pytest.fail.Exception, match="nobody consumes"):
        plugin.pytest_fixture_setup(_Def(lambda: None, argname=name), None)


def test_django_db_setup_override_cannot_be_shared(tmp_path):
    # Its effect is process-local: create_test_db points only the setting-up
    # worker's connection at the test DB. Shared, every other worker would get
    # its None value and keep the real database NAME, and run against it. A
    # conftest override (this lambda) is refused; pytest-django's own is cloned.
    plugin = shared.SharedFixtures({"django_db_setup"}, tmp_path, "gw0")
    fixturedef = _Def(lambda: None, argname="django_db_setup")
    func = fixturedef.func
    with pytest.raises(pytest.fail.Exception, match="real database"):
        plugin.pytest_fixture_setup(fixturedef, None)
    assert fixturedef.func is func


def test_pytest_django_db_setup_becomes_migrate_once_clone_per_worker(tmp_path):
    def django_db_setup():
        yield

    django_db_setup.__module__ = "pytest_django.fixtures"
    plugin = shared.SharedFixtures({"django_db_setup"}, tmp_path, "gw0")
    fixturedef = _Def(django_db_setup, argname="django_db_setup")
    plugin.pytest_fixture_setup(fixturedef, None)
    assert fixturedef.func.__qualname__.startswith("clone_fixture.")
    plugin.pytest_fixture_setup(fixturedef, None)  # wrapped once
    assert fixturedef.func.__qualname__.startswith("clone_fixture.")


def test_only_listed_fixtures_are_wrapped_and_only_once(tmp_path):
    plugin = shared.SharedFixtures({"stack"}, tmp_path, "gw0")
    other = _Def(lambda: 1, argname="other")
    func = other.func
    plugin.pytest_fixture_setup(other, None)
    assert other.func is func
    listed = _Def(lambda: 1)
    plugin.pytest_fixture_setup(listed, None)
    wrapped = listed.func
    assert wrapped._rstest_shared
    plugin.pytest_fixture_setup(listed, None)
    assert listed.func is wrapped


def _docker_tools_def(argname, scope="session"):
    # pytest-docker-tools 3.1's builder: an exec'd `container` that calls the
    # factory as `_container`, with `__module__` "builtins".
    def factory(request):
        return 1

    factory.__module__ = "pytest_docker_tools.factories.container"
    namespace = {"_container": factory}
    exec("def container(request, docker_client):\n    return _container(request)", namespace)
    namespace["container"].__module__ = "builtins"
    fixturedef = _Def(namespace["container"], argname=argname)
    fixturedef.scope = scope
    return fixturedef


def test_docker_set_wraps_session_docker_fixtures_only(tmp_path):
    plugin = shared.SharedFixtures({"@docker"}, tmp_path, "gw0")
    stack = _Def(lambda: 1, argname="docker_services")
    redis = _docker_tools_def("redis")
    per_test = _docker_tools_def("per_test", scope="function")
    other = _Def(lambda: 1, argname="other")
    funcs = [d.func for d in (per_test, other)]
    for d in (stack, redis, per_test, other):
        plugin.pytest_fixture_setup(d, None)
    assert stack.func._rstest_shared and redis.func._rstest_shared
    # A function-scoped container stays per test, without failing it.
    assert [per_test.func, other.func] == funcs


class _DockerClient:
    def __init__(self):
        self.session = lambda: None  # a live HTTP session: never pickles


class _Container:
    def __init__(self, client):
        self.client, self.name = client, "redis"


def test_docker_client_crosses_as_the_loading_workers_own(monkeypatch):
    # Only `docker.DockerClient` is read: a namespace stands in for the module.
    monkeypatch.setitem(sys.modules, "docker", SimpleNamespace(DockerClient=_DockerClient))
    mine = _DockerClient()
    value = shared._loads(shared._dumps(_Container(_DockerClient())), {"docker_client": mine})
    assert value.name == "redis" and value.client is mine


def _tc_def(source, argname="db", scope="session", extra=None):
    namespace = {"pytest": pytest, **(extra or {})}
    exec(source, namespace)
    fixturedef = _Def(namespace[argname], argname=argname)
    fixturedef.scope = scope
    return fixturedef


def test_testcontainers_set_matches_fixtures_whose_code_reads_testcontainers(tmp_path):
    # Stand-ins carrying testcontainers' module names; nothing is imported.
    DockerContainer = type("DockerContainer", (), {"__module__": "testcontainers.core.container"})

    class MyContainer(DockerContainer):  # a conftest subclass
        pass

    def wait_for_logs():
        pass

    wait_for_logs.__module__ = "testcontainers.core.waiting_utils"
    tc = {
        "DockerContainer": DockerContainer,
        "MyContainer": MyContainer,
        "wait_for_logs": wait_for_logs,
        "pg_mod": type(sys)("testcontainers.postgres"),
        # Only its name looks like testcontainers: not a module.
        "unrelated": SimpleNamespace(__name__="testcontainers.postgres"),
    }
    members = [
        _tc_def("def db():\n    with DockerContainer('x') as c:\n        yield c", extra=tc),
        _tc_def("def db():\n    return MyContainer()", extra=tc),
        _tc_def("def db():\n    return wait_for_logs()", extra=tc),
        _tc_def("def db():\n    return pg_mod.PostgresContainer()", extra=tc),
    ]
    others = [
        _tc_def("def db(pg):\n    return pg.url", extra=tc),  # on top of a member
        _tc_def("def db():\n    return unrelated", extra=tc),
        _tc_def("def db():\n    return DockerContainer()", extra=tc, scope="function"),
    ]
    plugin = shared.SharedFixtures({"@testcontainers"}, tmp_path, "gw0")
    funcs = [d.func for d in others]
    for d in members + others:
        plugin.pytest_fixture_setup(d, None)
    assert all(getattr(d.func, "_rstest_shared", False) for d in members)
    assert [d.func for d in others] == funcs
