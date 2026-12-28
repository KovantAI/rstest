"""e2e gate sections: plugins, containers, databases, browsers and Home Assistant."""

import os
import shutil
import subprocess

from _harness import (
    WINDOWS,
    check,
    venv_bin,
)

from gates.plugins import _plugin_gate

_DOCKER_CONFTEST = """
import os
from pytest_docker_tools import container

web = container(image="nginx:alpine", scope="session", ports={"80/tcp": None})


def record(kind, ident):
    with open(os.environ["DOCKER_GATE_LOG"], "a") as f:
        f.write(f"{os.environ['PYTEST_XDIST_WORKER']} {kind} {ident}\\n")
"""

_DOCKER_TESTS = """
import time
import urllib.request

import pytest
from conftest import record

HOLDS = [0.2, 0.5, 1.0, 2.5]


@pytest.mark.parametrize("hold", HOLDS)
def test_tools(web, hold):
    time.sleep(hold)
    web.reload()  # through this worker's own client; NotFound if removed early
    assert web.status == "running"
    port = web.ports["80/tcp"][0]
    assert urllib.request.urlopen(f"http://127.0.0.1:{port}").status == 200
    record("tools", web.id)


@pytest.mark.parametrize("hold", HOLDS)
def test_compose(docker_services, hold):
    time.sleep(hold)
    port = docker_services.port_for("web", 80)
    assert urllib.request.urlopen(f"http://127.0.0.1:{port}").status == 200
    record("compose", docker_services._docker_compose._compose_project_name)
"""


def _docker_running():
    if WINDOWS or shutil.which("docker") is None:
        return False
    r = subprocess.run(["docker", "info"], capture_output=True)
    return r.returncode == 0


def gate_shared_fixtures_docker(g, args, binary):
    print("== shared-fixtures @docker (pytest-docker, pytest-docker-tools) ==")
    # `shared-fixtures = ["@docker"]` sets one stack up for the whole run: one
    # docker-tools container and one compose project seen by both workers, and
    # none left after. Before: docker-tools values did not pickle (the Docker
    # client), and its addfinalizer teardown ran when the owner's session
    # ended, under the other worker.
    if not _services_enabled():
        print("  skip: set RSTEST_GATE_SERVICES=1 to run (needs a Docker daemon)")
        return
    # Asked for (the plugin-services CI job): no daemon is a failure, not a
    # skip, so the gate cannot go green without running.
    running = _docker_running()
    check("docker: daemon available (Linux containers)", running)
    if not running:
        return
    gd = _plugin_gate(binary, args, "-docker", ["pytest-docker", "pytest-docker-tools"])
    gd.write("dk/pyproject.toml", '[tool.rstest]\nshared-fixtures = ["@docker"]\n')
    gd.write(
        "dk/tests/docker-compose.yml",
        'services:\n  web:\n    image: nginx:alpine\n    ports: ["80"]\n',
    )
    gd.write("dk/tests/conftest.py", _DOCKER_CONFTEST)
    gd.write("dk/tests/test_stack.py", _DOCKER_TESTS)
    log = gd.tmp / "dk" / "log"

    def run():
        log.unlink(missing_ok=True)
        r = gd.run(
            "tests",
            "-n",
            "2",
            cwd=gd.tmp / "dk",
            env_extra={"DOCKER_GATE_LOG": str(log)},
            timeout=300,
        )
        rows = [line.split() for line in log.read_text().splitlines()] if log.exists() else []
        seen = {kind: {v for _, k, v in rows if k == kind} for kind in ("tools", "compose")}
        workers = {kind: {w for w, k, _ in rows if k == kind} for kind in ("tools", "compose")}
        return r, seen, workers

    r, seen, workers = run()
    check(
        "docker: 8 passed at -n 2 with @docker",
        "8 passed" in r.stdout,
        r.stdout[-600:] + r.stderr[-600:],
    )
    for kind in ("tools", "compose"):
        check(
            f"docker: one {kind} stack shared by both workers",
            len(seen[kind]) == 1 and len(workers[kind]) == 2,
            f"{seen[kind]} on {workers[kind]}",
        )
    left = subprocess.run(
        ["docker", "ps", "-aq", "--no-trunc", "--filter", "ancestor=nginx:alpine"],
        capture_output=True,
        text=True,
    ).stdout.split()
    check("docker: shared container removed after the run", not (seen["tools"] & set(left)), left)

    # Control: without the set each worker starts its own.
    gd.write("dk/pyproject.toml", "[tool.rstest]\n")
    r, seen, workers = run()
    check(
        "docker: without @docker, one stack per worker",
        "8 passed" in r.stdout and len(seen["tools"]) == 2 and len(seen["compose"]) == 2,
        f"{seen} {r.stdout[-300:]}",
    )


_TC_CONFTEST = """
import os
import time
import urllib.request

import pytest
from testcontainers.core.container import DockerContainer


@pytest.fixture(scope="session")
def web():
    with DockerContainer("nginx:alpine").with_exposed_ports(80) as c:
        url = f"http://{c.get_container_host_ip()}:{c.get_exposed_port(80)}"
        deadline = time.monotonic() + 30
        while True:
            try:
                urllib.request.urlopen(url)
                break
            except OSError:
                if time.monotonic() > deadline:
                    raise
                time.sleep(0.2)
        yield c


@pytest.fixture(scope="session")
def client(web):
    # Built on top of the shared container: per worker, never pickled.
    return lambda: urllib.request.urlopen(
        f"http://{web.get_container_host_ip()}:{web.get_exposed_port(80)}"
    )


def record(ident):
    with open(os.environ["TC_GATE_LOG"], "a") as f:
        f.write(f"{os.environ['PYTEST_XDIST_WORKER']} {ident}\\n")
"""

_TC_TESTS = """
import time

import pytest
from conftest import record


@pytest.mark.parametrize("hold", [0.2, 0.5, 1.0, 2.5])
def test_web(web, client, hold):
    time.sleep(hold)
    web.reload()  # through this worker's own client; NotFound if removed early
    assert web.status == "running"
    assert client().status == 200
    record(web.get_container_id())
"""


def gate_shared_fixtures_testcontainers(g, args, binary):
    print("== shared-fixtures @testcontainers (testcontainers-python) ==")
    # `shared-fixtures = ["@testcontainers"]` starts one container for the run:
    # both workers see the same container id, reach it through their own
    # Docker client, and it is gone after. Before: no set matched testcontainers
    # fixtures, so each worker started its own.
    if not _services_enabled():
        print("  skip: set RSTEST_GATE_SERVICES=1 to run (needs a Docker daemon)")
        return
    running = _docker_running()
    check("testcontainers: daemon available (Linux containers)", running)
    if not running:
        return
    gt = _plugin_gate(binary, args, "-testcontainers", ["testcontainers"])
    gt.write("tc/pyproject.toml", '[tool.rstest]\nshared-fixtures = ["@testcontainers"]\n')
    gt.write("tc/tests/conftest.py", _TC_CONFTEST)
    gt.write("tc/tests/test_web.py", _TC_TESTS)
    log = gt.tmp / "tc" / "log"

    def run():
        log.unlink(missing_ok=True)
        r = gt.run(
            "tests",
            "-n",
            "2",
            cwd=gt.tmp / "tc",
            env_extra={"TC_GATE_LOG": str(log)},
            timeout=300,
        )
        rows = [line.split() for line in log.read_text().splitlines()] if log.exists() else []
        return r, {c for _, c in rows}, {w for w, _ in rows}

    r, seen, workers = run()
    check(
        "testcontainers: 4 passed at -n 2 with @testcontainers",
        "4 passed" in r.stdout,
        r.stdout[-600:] + r.stderr[-600:],
    )
    check(
        "testcontainers: one container shared by both workers",
        len(seen) == 1 and len(workers) == 2,
        f"{seen} on {workers}",
    )
    left = subprocess.run(
        ["docker", "ps", "-aq", "--no-trunc"], capture_output=True, text=True
    ).stdout.split()
    check("testcontainers: shared container removed after the run", not (seen & set(left)), left)

    # Control: without the set each worker starts its own.
    gt.write("tc/pyproject.toml", "[tool.rstest]\n")
    r, seen, workers = run()
    check(
        "testcontainers: without @testcontainers, one container per worker",
        "4 passed" in r.stdout and len(seen) == 2,
        f"{seen} {r.stdout[-300:]}",
    )


# --- Service-backed gates -------------------------------------------------
# These need an external resource (a postgres install, a playwright browser, the
# Home Assistant test stack) that the default offline gate run and most dev
# machines don't have. They are opt-in via RSTEST_GATE_SERVICES=1 (the CI
# `plugin-services` job sets it and provisions the resources) and self-skip
# otherwise, so a plain `python e2e/gate.py` never downloads a 95 MB browser or
# depends on postgres being installed.


def _services_enabled():
    return os.environ.get("RSTEST_GATE_SERVICES") == "1"


def gate_pytest_postgresql(g, args, binary):
    print("== pytest-postgresql (per-worker DB instance) ==")
    if not _services_enabled():
        print("  skip: set RSTEST_GATE_SERVICES=1 to run (needs a postgres install)")
        return
    if not (shutil.which("initdb") and shutil.which("pg_ctl")):
        print("  skip: postgres binaries (initdb/pg_ctl) not on PATH")
        return
    # pytest-postgresql's postgresql_proc spawns its own server on a free port
    # per process, so each worker gets an isolated instance — no shared master.
    gp = _plugin_gate(binary, args, "-postgresql", ["pytest-postgresql", "psycopg[binary]"])
    gp.write(
        "pg/test_pg.py",
        "def test_one(postgresql):\n"
        "    cur = postgresql.cursor()\n"
        "    cur.execute('SELECT 1')\n"
        "    assert cur.fetchone()[0] == 1\n"
        "def test_two(postgresql):\n"
        "    cur = postgresql.cursor()\n"
        "    cur.execute('CREATE TABLE t (id int); INSERT INTO t VALUES (7)')\n"
        "    cur.execute('SELECT id FROM t')\n"
        "    assert cur.fetchone()[0] == 7\n",
    )
    r = gp.run("pg", "-n", "2", timeout=180)
    check(
        "postgresql: per-worker instance works under the pool",
        "2 passed" in r.stdout,
        r.stdout[-400:],
    )


_DJ_SETTINGS = """\
import os
SECRET_KEY = "x"
INSTALLED_APPS = ["app"]
USE_TZ = True
if os.environ.get("PG_PORT"):
    DATABASES = {"default": {"ENGINE": "django.db.backends.postgresql", "NAME": "app",
        "HOST": "127.0.0.1", "PORT": os.environ["PG_PORT"], "USER": "postgres"}}
else:
    DATABASES = {"default": {"ENGINE": "django.db.backends.sqlite3",
        "NAME": os.path.abspath("real.sqlite3"),
        "TEST": {"NAME": os.path.abspath("test.sqlite3")}}}
"""

# Each run of this migration appends a line: the count of `migrate` runs. With
# MIGRATE_KILL set it then kills its worker, 0001 already applied.
_DJ_COUNT = """\
import os
from django.db import migrations
def count(apps, schema_editor):
    with open(os.environ["MIGRATE_LOG"], "a") as f:
        f.write("x\\n")
    if os.environ.get("MIGRATE_KILL"):
        os.kill(os.getpid(), 9)
class Migration(migrations.Migration):
    dependencies = [("app", "0001_initial")]
    operations = [migrations.RunPython(count)]
"""

_DJ_TEST = """\
import os, pytest
from django.db import connection
from app.models import Item
@pytest.mark.parametrize("i", range(8))
@pytest.mark.django_db
def test_item(i):
    name = connection.settings_dict["NAME"]
    # <template>_gwN (Postgres) or <template>_gwN.sqlite3
    assert "_" + os.environ["PYTEST_XDIST_WORKER"] in name, name
    Item.objects.create(name=str(i))
    assert Item.objects.count() == 1
"""


def _django_project(gd, sub):
    gd.write(f"{sub}/settings.py", _DJ_SETTINGS)
    gd.write(f"{sub}/app/__init__.py", "")
    gd.write(f"{sub}/app/migrations/__init__.py", "")
    gd.write(
        f"{sub}/app/models.py",
        "from django.db import models\n"
        "class Item(models.Model):\n"
        "    name = models.CharField(max_length=10)\n",
    )
    gd.write(
        f"{sub}/app/migrations/0001_initial.py",
        "from django.db import migrations, models\n"
        "class Migration(migrations.Migration):\n"
        "    initial = True\n"
        "    operations = [migrations.CreateModel('Item', [\n"
        "        ('id', models.AutoField(primary_key=True)),\n"
        "        ('name', models.CharField(max_length=10))])]\n",
    )
    gd.write(f"{sub}/app/migrations/0002_count.py", _DJ_COUNT)
    gd.write(f"{sub}/test_db.py", _DJ_TEST)
    gd.write(
        f"{sub}/pyproject.toml",
        '[tool.pytest.ini_options]\nDJANGO_SETTINGS_MODULE = "settings"\npythonpath = ["."]\n'
        '[tool.rstest]\nshared-fixtures = ["django_db_setup"]\n',
    )


def _django_clone_checks(gd, sub, label, databases, env=None):
    """`databases()`: the names of the test databases that exist now."""
    root = gd.tmp / sub
    log = root / "migrate.log"
    env = {"MIGRATE_LOG": str(log), **(env or {})}

    def run(**extra):
        log.unlink(missing_ok=True)
        r = gd.run("-n", "4", "test_db.py", cwd=str(root), env_extra={**env, **extra}, timeout=180)
        runs = len(log.read_text().splitlines()) if log.exists() else 0
        return r, runs

    r, runs = run()
    check(
        f"django-db-clone {label}: -n 4 passes on per-worker clones",
        "8 passed" in r.stdout,
        r.stdout[-600:],
    )
    check(
        f"django-db-clone {label}: migrate ran once, not once per worker", runs == 1, f"{runs} runs"
    )
    r, runs = run()
    check(
        f"django-db-clone {label}: an unchanged rerun reuses the template",
        "8 passed" in r.stdout and runs == 0,
        f"{runs} runs\n{r.stdout[-400:]}",
    )
    count = root / "app" / "migrations" / "0002_count.py"
    count.write_text(count.read_text() + "# edited\n")
    r, runs = run()
    check(
        f"django-db-clone {label}: an edited migration rebuilds once",
        "8 passed" in r.stdout and runs == 1,
        f"{runs} runs\n{r.stdout[-400:]}",
    )
    # Every worker that builds the template is killed mid-migrate. The edit
    # gives it a new hash, so the rerun looks for the template the crash was
    # building and finds the half-migrated `_building` database in its way.
    count.write_text(count.read_text() + "# edited again\n")
    before = databases()
    r, runs = run(MIGRATE_KILL="1")
    left = databases() - before
    check(
        f"django-db-clone {label}: a worker killed mid-migrate leaves no template",
        r.returncode != 0
        and runs >= 1
        and bool(left)
        and all("_building" in name for name in left),
        f"exit {r.returncode}, {runs} runs, left {sorted(left)}\n{r.stdout[-400:]}",
    )
    r, runs = run()
    left = {name for name in databases() if "_building" in name}
    check(
        f"django-db-clone {label}: the run after the kill migrates once and passes",
        "8 passed" in r.stdout and runs == 1 and not left,
        f"{runs} runs, left {sorted(left)}\n{r.stdout[-400:]}",
    )


def gate_django_db_clone(g, args, binary):
    # `shared-fixtures = ["django_db_setup"]`: one worker migrates a template
    # DB, every worker clones it; the template is reused while the migration
    # files are unchanged. Before: listing it was refused, and pytest-django
    # ran `migrate` once per worker.
    print("== django_db_setup in shared-fixtures (migrate once, clone per worker) ==")
    gd = _plugin_gate(binary, args, "-django", ["django", "pytest-django", "psycopg[binary]"])
    _django_project(gd, "sqlite")
    # `test_tpl<hash>.sqlite3`, `..._building` and a killed writer's `-journal`.
    _django_clone_checks(
        gd, "sqlite", "sqlite", lambda: {p.name for p in (gd.tmp / "sqlite").glob("test_tpl*")}
    )
    if not _services_enabled():
        print("  skip postgres: set RSTEST_GATE_SERVICES=1 to run (needs a postgres install)")
        return
    if not (shutil.which("initdb") and shutil.which("pg_ctl")):
        check("django-db-clone postgres: initdb/pg_ctl on PATH", False)
        return
    import socket

    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = str(sock.getsockname()[1])
    data = gd.tmp / "pgdata"
    subprocess.run(
        ["initdb", "-D", str(data), "-U", "postgres", "-A", "trust"],
        check=True,
        capture_output=True,
    )
    subprocess.run(
        [
            "pg_ctl",
            "-D",
            str(data),
            "-o",
            f"-p {port} -k {gd.tmp}",
            "-l",
            str(gd.tmp / "pg.log"),
            "-w",
            "start",
        ],
        check=True,
        capture_output=True,
    )

    def pg_databases():
        sql = "SELECT datname FROM pg_database WHERE starts_with(datname, 'test_app_tpl')"
        psql = ["psql", "-h", "127.0.0.1", "-p", port, "-U", "postgres", "-Atc", sql]
        return set(subprocess.run(psql, check=True, capture_output=True, text=True).stdout.split())

    try:
        _django_project(gd, "pg")
        _django_clone_checks(gd, "pg", "postgres", pg_databases, {"PG_PORT": port})
    finally:
        subprocess.run(["pg_ctl", "-D", str(data), "-m", "fast", "stop"], capture_output=True)


def gate_pytest_playwright(g, args, binary):
    print("== pytest-playwright (per-worker browser context) ==")
    if not _services_enabled():
        print("  skip: set RSTEST_GATE_SERVICES=1 to run (needs a playwright browser)")
        return
    gp = _plugin_gate(binary, args, "-playwright", ["pytest-playwright"])
    # Provision the chromium build into the venv (idempotent; cached after the
    # first download). Skip the gate if provisioning fails (offline runner).
    try:
        subprocess.run(
            [str(venv_bin(gp.venv, "playwright")), "install", "chromium"],
            check=True,
            capture_output=True,
            timeout=300,
        )
    except Exception as exc:  # any provisioning failure -> skip
        print(f"  skip: could not install chromium ({exc})")
        return
    gp.write(
        "pw/test_pw.py",
        "def test_a(page):\n"
        "    page.set_content('<h1>hello</h1>')\n"
        "    assert page.text_content('h1') == 'hello'\n"
        "def test_b(page):\n"
        "    page.set_content(\"<div id='x'>42</div>\")\n"
        "    assert page.text_content('#x') == '42'\n",
    )
    r = gp.run("pw", "-n", "2", timeout=180)
    check(
        "playwright: per-worker browser context under the pool",
        "2 passed" in r.stdout,
        r.stdout[-400:],
    )


def gate_pytest_homeassistant(g, args, binary):
    print("== pytest-homeassistant-custom-component (per-worker hass fixture) ==")
    if not _services_enabled():
        print("  skip: set RSTEST_GATE_SERVICES=1 to run (heavy Home Assistant deps)")
        return
    gh = _plugin_gate(binary, args, "-homeassistant", ["pytest-homeassistant-custom-component"])
    gh.write("ha/pytest.ini", "[pytest]\nasyncio_mode = auto\n")
    gh.write(
        "ha/test_ha.py",
        "async def test_hass_a(hass, enable_custom_integrations):\n"
        "    assert hass is not None\n"
        "    assert hass.states is not None\n"
        "async def test_hass_b(hass, enable_custom_integrations):\n"
        "    hass.states.async_set('sensor.x', '42')\n"
        "    assert hass.states.get('sensor.x').state == '42'\n",
    )
    r = gh.run(".", "-n", "2", cwd=gh.tmp / "ha", timeout=300)
    check(
        "homeassistant: per-worker hass fixture under the pool",
        "2 passed" in r.stdout,
        r.stdout[-400:],
    )
