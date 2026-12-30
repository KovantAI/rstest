# Parallel safety

Most test suites were written under a serial runner and contain hidden
assumptions: a fixed port, a shared temp file, a rate-limit window, an
order dependency. Under any parallel runner (rstest or pytest-xdist)
those assumptions surface as confusing failures. rstest ships rails for
every class of them.

## The serial escape hatch

```python
import pytest


@pytest.mark.serial
def test_rebinds_the_global_port(): ...
```

`@pytest.mark.serial` tests are excluded from the parallel phase entirely.
They run **exclusively**: on a single designated worker, only after every
other worker's session has fully finished, fixtures torn down, ports and
databases released. The marker is registered automatically (no
`--strict-markers` complaints).

Use it for: tests binding fixed ports, tests asserting on global process
state, tests measuring wall-clock timing tightly.

A test that *changes* global process state (and breaks the tests after it)
needs something else: serial still runs it in a shared worker, just later.
[`@pytest.mark.isolated`](../reference/markers.md#pytestmarkisolated) runs it
in a forked child instead, so its changes die with it and it stays in the
parallel run.

Serial tests run in the **designated worker's own session**, not a fresh one:
they reuse the session-scoped fixtures that worker already built during its
parallel phase (one instance, on that worker, not a merge of all workers'
fixtures). Narrower scopes (package, module, class) start fresh for the
serial phase and are then shared as under pytest: serial tests of one module
set its module fixtures up once. So a serial test depending on a session
fixture gets a normally-constructed one; just don't expect it to see state
another worker's copy of that fixture accumulated.

## File affinity

```console
$ rstest --dist loadfile
```

`loadfile` keeps each file's tests on one worker, in file order: the
standard remedy for suites where tests within a file depend on each other.
`--dist loadscope` (class/module affinity) and `--dist loadgroup`
(`@pytest.mark.xdist_group` affinity across files) are finer-grained
variants for expensive shared fixtures. All are xdist-compatible.
The default (`--dist load`) distributes at test granularity, which
balances better and splits slow files across workers. On a large suite with
a warm cache, rstest may pick [lazy collection](../concepts/lazy-collection.md)
automatically (under `--dist load` or `loadfile` only, for a whole-suite run;
see the [full rules](../concepts/lazy-collection.md#auto-default)); files then run
on one worker, in file order, except one well over an even per-worker share,
which idle workers split (`--dist loadfile` prevents that). Pass
`--collect full` to keep test-granular dispatch.

## Choosing the worker count

`-n auto` is the safe default. It never exceeds your logical cores, and caps
further by the selected work (test files on a cold cache, tests once timings
are cached), cached runtime and the workers' recorded peak memory, so it will not oversubscribe. Two
reasons to override it with an explicit `-n`, in opposite directions:

- **Wait-bound suites want *more* workers than cores.** When tests mostly
  wait (IO, network, sleeps, timeouts) a worker holds no core while it waits,
  so running `-n` above the core count overlaps more waits and cuts wall time.
  `auto` will not do this for you. The [wait-bound playbook](wait-bound.md)
  covers how to find the sweet spot.
- **Load-sensitive suites want fewer.** Tests asserting on timing or shared
  machine state (see [below](#time-sensitive-tests-at-high-concurrency)) can
  need `-n` capped to stay green under a busy machine.

An explicit `-n <k>` is exact: the `auto` caps do not apply.

### Memory per worker { #memory-per-worker }

Each worker is a full OS process, so memory grows with `-n`. Measured
([cpu-bench](https://github.com/KovantAI/rstest/tree/main/examples/cpu-bench#memory),
[scikit-learn](../reference/benchmarks.md#memory-and-blas-threads)):

```text
peak ≈ orchestrator + N × (worker baseline + your suite's working set)
```

- **Worker baseline:** 39 MiB (interpreter, pytest, rstest's worker), about
  the same as a pytest-xdist worker (38 MiB).
- **Orchestrator:** about 12 MiB for rstest (Rust). xdist's controller is a
  Python process: about 38 MiB.
- **Working set:** your serial run's peak RSS minus the baseline. A suite that
  holds about 400 MiB per worker (the cpu-bench `blas` tests) peaks at 3.3 GiB
  at `-n 8`: 8 × its single-worker peak.

That total is the upper bound, reached when every worker is at its peak at
once (normal for a long suite; a short one comes in under it). `-n auto` caps
itself this way once a run has recorded the workers' peak memory (not on
Windows). Size an explicit `-n` as
available RAM ÷ your serial peak RSS, and leave headroom for processes your
tests start themselves (scikit-learn's joblib pools add about 500 MiB on its
own suite). `--doctor` does not measure memory; use `/usr/bin/time -v`,
`psutil`, or your CI's memory graph.

## Session-scoped fixtures duplicate

A session-scoped fixture runs **once per worker**, not once per run: N
workers means N databases, N servers, N expensive setups. This is identical
to xdist semantics. Two consequences:

- The fixture must be safe to duplicate: unique ports (bind port 0),
  per-worker database names, per-worker directories.
- For pytest-django users this already works: rstest announces itself
  exactly like an xdist worker (`gw0`, `gw1`, ...), so the test database
  per worker is suffixed automatically. To run `migrate` once instead of
  once per worker, see
  [Migrate a Django test database once](#migrate-a-django-test-database-once).

To run one instead for the whole run (one docker-compose stack, one broker),
name it in [`shared-fixtures`](#share-one-session-fixture-across-workers).

`rstest --doctor` flags a session fixture that ran more than once with this
exact caveat, but only on rows of its FIXTURE HOTSPOTS table (fixtures with at
least 0.5s of total setup time, top 8). A cheap session fixture that runs per
worker gets no warning, so audit those by hand.

### Share one session fixture across workers

List session fixtures in `pyproject.toml` to set each up once per run:

```toml
[tool.rstest]
shared-fixtures = ["docker_services", "broker"]
```

The first worker that needs the fixture sets it up, while the others wait
for it. They then all get the same value. The worker that set it up tears it
down once no other worker is still using it. That is at the end of its own
session if it finishes last, otherwise when it exits at the end of the run.
Names work for fixtures from conftests and from plugins (pytest-docker's
`docker_services`), so the fixture code does not change, and plain pytest
ignores the setting.

For Docker stacks, list `@docker` instead of names:

```toml
[tool.rstest]
shared-fixtures = ["@docker"]
```

`@docker` shares pytest-docker's `docker_services` and every session-scoped
pytest-docker-tools fixture: `image`, `build` and `fetch`, plus any
`container`, `network` or `volume` made with `scope="session"`. Its other
fixtures (a `container` is function-scoped by default) stay as they are. A
pytest-docker-tools value carries its Docker client, which does not pickle;
each worker gets the value with its own `docker_client` in its place.

For [testcontainers](https://testcontainers-python.readthedocs.io/), list
`@testcontainers`:

```toml
[tool.rstest]
shared-fixtures = ["@testcontainers"]
```

`@testcontainers` shares every session fixture whose own code uses
testcontainers: a `PostgresContainer`, a `DockerContainer`, your subclass of
one, or a helper such as `wait_for_logs`. The container's Docker client is
swapped for each worker's own, like `@docker`'s. The owner's Ryuk reaper stays
connected until the last worker lets the container go. A fixture that only
takes a container fixture as an argument is not in the set: it runs per worker
on top of the shared container, which is where a client belongs:

```python
@pytest.fixture(scope="session")
def pg():
    with PostgresContainer("postgres:16") as container:
        yield container  # shared: one container per run


@pytest.fixture(scope="session")
def engine(pg):
    return create_engine(pg.get_connection_url())  # per worker
```

A set member that can't be shared stays per worker, with a warning, instead of
failing: one whose value does not pickle (a client built in the same
fixture), or one that returns `None` (it sets an env var or a setting, which
only its own worker would see). To share it, split it as above.

You can combine `@docker` and `@testcontainers` with fixture names. Any other
`@` name is warned about and ignored.

- **The value must pickle.** Each worker gets its own copy of the value, not
  a live object: URLs, ports, credentials and paths work, an open client
  connection does not. Share the stack, then build each client in a narrower
  fixture on top of it. A value that does not pickle fails the tests that use
  it with `shared fixture 'x' returned a value pickle cannot serialize`, and
  the fixture is torn down.
- **Session scope, sync, not parametrized.** Anything else fails the tests
  that use it, naming the reason.
- **Only the value is shared, not side effects.** A fixture that works by
  changing its own process (setting env vars, patching settings) changes only
  the worker that set it up. pytest-django's `django_db_setup` is the one
  exception rstest handles itself, by cloning (see
  [Migrate a Django test database once](#migrate-a-django-test-database-once)).
  Your own override of `django_db_setup` in a conftest is refused: shared,
  every other worker would keep the real database `NAME` and run its tests
  against the real database. celery's `celery_session_app` and
  `celery_session_worker` are refused too: the worker thread runs only in the
  process that started it, so tasks sent from any other worker would never
  run. To share a broker, list your own session fixture that starts it and
  returns its URL.
- **Setup errors are shared too.** If setup fails or skips, every worker's
  tests that need it fail or skip the same way, without retrying setup.
- **`request.addfinalizer` counts as teardown.** Callbacks the fixture
  registers this way run with its shared teardown, after every worker is done
  with the value, not when the worker that set it up ends its session. If
  setup fails, the ones registered so far run right away.
- **Below `-n 2`** there is one session and the fixture runs as usual.
- **An `@pytest.mark.isolated` test** that is the first to need a shared
  fixture sets up its own copy in its forked child, as for any session
  fixture.
- **A crashed worker.** If it was using the value, teardown no longer waits
  for it. If it set the value up, the other workers keep using the value,
  but its teardown never runs, so the stack outlives the run.

### Migrate a Django test database once

pytest-django runs `migrate` in every worker, each into its own
`test_<name>_gwN`. On a fresh CI database that is N full migration runs at
once on one server. List `django_db_setup` in `shared-fixtures` to run it once:

```toml
[tool.rstest]
shared-fixtures = ["django_db_setup"]
```

One worker migrates a template database, `<test name>_tpl<hash>`. Every
worker then gets its own copy, made with Django's `clone_test_db`: Postgres
`CREATE DATABASE ... TEMPLATE`, a file copy for SQLite. Each worker's
connection points at its copy, `<template>_gwN`, which is dropped when the
worker's session ends.

- **The template is kept between runs.** Its hash covers the migration
  files, the Django version and the alias's `ENGINE` and `TEST` settings. The
  next run with the same hash skips `migrate` and only clones; an edited or
  new migration builds a new template and drops the old one. A data
  migration's `RunPython` code that lives outside the migration files is not
  hashed: pass `--create-db` after changing it. `--create-db` and
  `--nomigrations` rebuild the template every run.
- **`--reuse-db` makes no difference.** The template is the cache; the
  per-worker copies are always dropped.
- **Postgres and file-backed SQLite only.** Any other engine (MySQL, Oracle),
  an in-memory SQLite test database, a `TEST: {"MIRROR": ...}` alias or two
  aliases on one database fall back to pytest-django's own per-worker setup,
  with a warning naming the reason. The corpus suites only test in-memory
  SQLite, so they don't cover this path
  ([what pytest-django's evidence covers](../reference/corpus-plugins.md#what-pytest-djangos-evidence-covers)).
- **A crash mid-migrate leaves no template.** It is built under
  `<template>_building` and renamed only once `migrate` succeeds.

### Teardown timing and `--setup-show` / `--setup-plan`

Each worker finalizes its own session-scoped fixtures, but not as soon as
it runs out of tests. Idle workers stay connected until the **whole parallel
phase** is resolved (every test has a final outcome, including any
`--reruns` retries, which may land on any worker). rstest then sends every
worker the end-of-session signal together, and each runs its session
teardown. So a session fixture (a DB connection pool, a server) stays alive
on an idle worker until the slowest worker finishes. Ordering within a worker
is pytest's usual reverse-of-setup; there is no ordering across workers.
If the run has `@pytest.mark.serial` tests, the other workers tear down
first, and the designated worker keeps its session open to run the serial
phase afterwards. A [shared fixture](#share-one-session-fixture-across-workers) is the
exception: it is torn down once, after the last worker using it lets it go.
Otherwise rstest has no hook that runs once after *all* workers
finish: [`pytest_testnodedown`](../concepts/xdist-hooks.md) fires once per
worker, inside that worker. So make every resource per-worker (keyed on
`node.workerinput` or the worker id) and let each worker clean up its own,
in a session fixture's teardown or in `pytest_testnodedown`.

`--setup-show` and `--setup-plan` are **not** passthrough-IO flags, so at
`-n ≥ 2` they run in the parallel pool, where they don't work: `--setup-show`
prints no setup/teardown trace at all, and `--setup-plan` reports every test
as an error while still exiting `0`. Run them at `-n 0`, where they behave
exactly as under pytest:

```console
$ rstest -n 0 --setup-plan        # one worker, one readable plan
```

## Worker identity

Tests and fixtures can read the worker they run on:

```python
import os

worker = os.environ.get("RSTEST_WORKER_ID")  # "gw0", ... ; unset at -n 0 or -n 1
```

Exception: `-n 0/1` with `--reruns` runs a one-worker pool, so there the
variable is set to `gw0`. The xdist-compatible `worker_id` fixture does not
have this wrinkle: it returns `gw0`, `gw1`, ... at `-n ≥ 2` and `"master"`
below `-n 2` (with or without `--reruns`), so prefer it inside fixtures:

```python
import pytest


@pytest.fixture(scope="session")
def worker_suffix(worker_id):
    return worker_id  # "gw0", "gw1", ... or "master" below -n 2
```

Plugins that check xdist's `workerinput` get the same answer: the
attribute is provided for compatibility.

### A worked non-Django example

pytest-django gets per-worker databases for free. Elsewhere, create one per
worker and point the app at it. The order matters: most apps build their engine
from `DATABASE_URL` when they are imported, so the top-level `conftest.py` has
to set it **before** it imports the app. With SQLAlchemy and Postgres:

```python
# conftest.py
import os

import pytest
from sqlalchemy import create_engine, make_url, text

# "gw0", "gw1", ... in a parallel run (rstest or pytest-xdist); unset otherwise.
worker = os.environ.get("PYTEST_XDIST_WORKER", "master")
base = make_url(os.environ.get("DATABASE_URL", "postgresql+psycopg://ci:ci@localhost:5432/app"))
name = f"{base.database}_{worker}"  # app_gw0, app_gw1, ...

# CREATE DATABASE can't run in a transaction, hence AUTOCOMMIT.
admin = create_engine(base.set(database="postgres"), isolation_level="AUTOCOMMIT")
with admin.connect() as conn:
    exists = conn.scalar(text("SELECT 1 FROM pg_database WHERE datname = :name"), {"name": name})
    if not exists:
        conn.execute(text(f'CREATE DATABASE "{name}"'))
admin.dispose()

os.environ["DATABASE_URL"] = base.set(database=name).render_as_string(hide_password=False)

# Only now import the app: its engine picks up the worker's database.
from myapp.db import Base, engine  # noqa: E402


@pytest.fixture(scope="session", autouse=True)
def schema():
    Base.metadata.create_all(engine)
    yield
    Base.metadata.drop_all(engine)
```

Replace `myapp.db` with the module that holds your engine, and `create_all`
with your migrations if you use them. If your app reads its URL from another
setting, set that one instead. Each worker gets its own `app_gw0`, `app_gw1`,
... database (`app_master` below `-n 2`), so nothing collides. The databases are
kept and reused by the next run. Under pytest-xdist, whose controller imports
the conftest first, the names come out as `app_master_gw0` instead.

Two server limits to check, for Django too:

- **The role needs `CREATEDB`**: each worker creates its own database
  (`ALTER ROLE ci CREATEDB;`).
- **`max_connections`** (100 by default) is shared by all workers. Keep
  workers × the app's connection pool size below it.

If you prefer a plugin, rstest's own battery runs pytest-postgresql in this
shape, where each worker spins up its own server on an OS-assigned free port.

Testcontainers follows the same rule, one container per worker (for one
container per run, see [`@testcontainers`](#share-one-session-fixture-across-workers)):

```python
import pytest
from testcontainers.postgres import PostgresContainer


@pytest.fixture(scope="session")
def pg_url():
    # Session scope runs this once per worker, so each worker gets its own
    # container on its own random host port. Nothing needs the worker id here
    # because the container assigns the port; reach for RSTEST_WORKER_ID only
    # when you name a shared external resource that would otherwise collide.
    with PostgresContainer("postgres:16") as container:
        yield container.get_connection_url()
```

The rule generalizes: any fixed name or port a serial suite hard-coded (a
database, a schema, a bound port, a temp directory) must become per-worker
under parallelism. Bind port `0` to let the OS assign one, or key the name on
`RSTEST_WORKER_ID`.

### Plugins that do it for you

Established pytest plugins cover the common cases, and they work the same
under rstest, pytest and pytest-xdist:

| Shared resource | Plugin | Fixture |
|---|---|---|
| a fixed port | [pytest-asyncio](https://pypi.org/project/pytest-asyncio/) | `unused_tcp_port`, `unused_tcp_port_factory` (several per test) |
| one test database | [pytest-postgresql](https://pypi.org/project/pytest-postgresql/) (template database, per-worker names), [pytest-django](https://pytest-django.readthedocs.io/) (per-worker test database built in) | `postgresql`, `postgresql_proc`; `db` |
| a shared home directory (`~/.config`, `~/.cache`) | [pytest-home](https://pypi.org/project/pytest-home/) | `tmp_home_dir` |
| any other per-worker name (schema, Redis prefix, queue) | built in | `worker_id` (above) |

[`rstest audit`](../reference/cli-commands.md#audit) and
[`rstest migrate-check`](../reference/cli-commands.md#migrate-check) name the
matching fix in a `CAUSE:` line when a parallel-only failure's error text
shows one of these collisions ("Address already in use", "database ...
already exists", a path under `~/.config`).

## Time-sensitive tests at high concurrency

A class of tests passes at `-n 4` and flakes at `-n 16`: anything
asserting on rate-limit windows, token expiries, or elapsed time degrades
when the machine is oversubscribed. This is load, not ordering: `--dist
loadfile` will not fix it.

Containment options, in order of preference:

1. Fix the test (mock the clock; widen the window).
2. Mark it `@pytest.mark.serial`.
3. Cap concurrency for the suite: `rstest -n 4`.
4. As a stopgap, `--reruns 2` (works at any `-n`; at `-n 0/1` it runs a
   one-worker pool):
   failures that pass on retry are reported flaky (visible, counted, but
   not red). Prefer fixing: reruns hide real intermittent bugs as easily
   as test smells.

## Numeric determinism (ML / numerics suites)

Numerics suites assert on exact (or tightly-toleranced) float values, so "same
inputs → same bits, every run" has to survive parallelism. rstest does not make
your numbers nondeterministic, but parallel execution can *expose* four things a
serial run hides. All four are your test's contract to hold: rstest gives you
the tools to hold it.

**The floor: `-n 0` is bit-for-bit pytest.** [Single-worker mode](../concepts/glossary.md#single-worker-mode) is one pytest
session in one worker process, running the same vendored pytest code as a
plain pytest run. If a value matches under `pytest`
it matches under `rstest -n 0`. Any divergence there is a bug. Use it as the
determinism baseline to diff against when a parallel run disagrees.

**1. RNG seeding is per-worker, and yours to set.** Each worker is a separate
process; a seed set in one does not reach another. rstest does **not** seed
`numpy`/`torch`/`random` for you (neither does pytest), but it gives every
worker a stable identity to derive a reproducible seed from
([Worker identity](#worker-identity)), plus one run-level uid all workers agree
on. Seed deterministically in a fixture:

```python
import numpy as np
import pytest


@pytest.fixture(autouse=True)
def seed_numpy(worker_id):
    # Same seed every run; distinct per worker so workers don't draw identical
    # streams. Drop the worker offset if you want every worker identical.
    worker = 0 if worker_id == "master" else int(worker_id.removeprefix("gw"))
    np.random.seed(1234 + worker)
```

A test that depends on a seed set by an *earlier* test in the same process is
order-dependent (see point 4), not seeded: fix it to seed itself.

**2. Thread oversubscription can change the last bits.** Float addition isn't
associative, so a reduction's bit pattern depends on how it's split across
threads. numpy/torch/BLAS spin their **own** thread pools; rstest does **not**
pin them. At `-n auto` you get *workers × library-threads* threads competing for
the cores, and the changed reduction order can shift low bits: a tight
`assert x == expected` passes at `-n 0` and flips at `-n 8`. Pin the math
libraries to one thread per worker and let rstest own the parallelism:

```console
$ OMP_NUM_THREADS=1 MKL_NUM_THREADS=1 OPENBLAS_NUM_THREADS=1 \
    VECLIB_MAXIMUM_THREADS=1 rstest -n auto
```

(Or cap `-n` to leave headroom for the internal threads.) Pin for
determinism, not for speed: on numpy with Accelerate the cap made no
difference on a realistic suite, and on heavy linear algebra it was slower
below the core count ([measured](#blas-threads-and-speed)).
`VECLIB_MAXIMUM_THREADS` is for macOS: Accelerate ignores the other three.

**3. Reset global numeric state per test.** `np.seterr`, `torch.set_default_dtype`,
the global RNG, `np.set_printoptions`: a test that mutates one and a test that
assumes the default pass in serial order and disagree when reordered or split
across workers. Contain state in fixtures (set-and-restore) so each test starts
from a known configuration; this is the general isolation
rule behind [the serial escape hatch](#the-serial-escape-hatch), but for numerics the symptom is a
*wrong number*, not a crash.

**4. Order sensitivity.** Duration-aware scheduling runs tests in timing order,
not file order. A numeric group that only holds when run in sequence (shared
warmup, incremental fixtures) needs its order pinned: keep it on one worker with
`--dist loadfile` / `loadscope`, mark it `@pytest.mark.serial`, or run the whole
suite at `-n 0`. If your results also depend on hash ordering, note rstest does
not set `PYTHONHASHSEED`: pin it yourself (`PYTHONHASHSEED=0`) as you would
under pytest.

If a value differs between `-n 0` and a parallel run, it is one of the four
above: start by diffing against the `-n 0` baseline, then check thread pinning
(2) and per-test state (3) first, as those are the usual culprits for numerics.

### BLAS threads and speed { #blas-threads-and-speed }

numpy, scikit-learn and torch run their own thread pools, so at `-n N` you
get N workers, each with its own pool. Measured on numpy with Accelerate
(macOS;
[cpu-bench grid](https://github.com/KovantAI/rstest/tree/main/examples/cpu-bench#worker-x-blas-thread-grid)):

- On a realistic suite (scikit-learn `linear_model`, small ops) the thread cap
  made no difference from `-n 2` up (at `-n 1`, uncapped was about 7% slower).
- On heavy matmul/solve tests, library threads **help** while `-n` is below
  the core count (one worker: 13.3s capped at one thread, 7.5s uncapped). At the
  core count (`-n 10` and `-n 14`) the cap makes no difference or costs up to 8%.

So one thread per worker is not a free default. Pin it (the command under
point 2 above) when you see oversubscription on your stack (OpenBLAS and MKL
spin their own threads and can behave differently from Accelerate), or when
you need bit-stable reductions. `VECLIB_MAXIMUM_THREADS` is the one
Accelerate reads (numpy's macOS arm64 wheels use it). Measure your own stack
with `examples/cpu-bench/measure.py --grid`.

## Diagnosing a parallel-only failure

```console
$ rstest -n 0 path/to/test.py::test_flaky   # passes? not the test itself
$ rstest --dist loadfile                    # passes? order dependency
$ rstest -n 2                               # passes? load sensitivity
```

Three runs usually classify the failure. Order dependencies want
`loadfile` or a refactor; load sensitivity wants `serial` or a clock mock;
anything failing at `-n 0` too is a plain bug.

`rstest migrate-check` runs equivalent discriminators **for you**, over the
whole suite and scoped to the files that actually fail: serial runs (twice)
and a `--dist loadfile` run, with load sensitivity inferred from wall time
far exceeding CPU time rather than from a separate `-n 2` run. It classifies
each failure into the classes above. For order-dependency and isolation
failures it also bisects for the polluting file, but for at most three such
tests, since each bisection costs several runs; run
[`rstest bisect <nodeid>`](../reference/cli-commands.md#bisect-nodeid) on
each of the others. Reach for
it instead of running the three commands by hand; see
[The migrate-check preflight](migrate-from-pytest.md#the-migrate-check-preflight).
On a suite already running on rstest,
[`rstest audit`](../reference/cli-commands.md#audit) runs the same
discriminators as a fix loop and prints a `conftest.py` block that marks the
serial-fixable tests.

For an order-dependent suite, three more tools go from "it flakes sometimes"
to a fix:

- [`--shuffle`](../reference/cli.md#-shuffleseed) runs the suite in a seeded
  random order to flush order dependence out on demand; the seed is printed,
  and `--shuffle=SEED` replays the shuffled order. Worker assignment still
  depends on timing, so for an exact repro of a failed run use
  [`rstest replay`](../reference/cli-commands.md#replay).
- [`rstest bisect <nodeid>`](../reference/cli-commands.md#bisect-nodeid) finds
  the test that pollutes a victim and prints a minimal repro command. Until
  the polluter is fixed,
  [`@pytest.mark.isolated`](../reference/markers.md#pytestmarkisolated) on it
  contains what it leaks.
- [`rstest audit`](../reference/cli-commands.md#audit) runs the suite in
  parallel against a serial baseline and classifies each parallel-only
  failure. The ones serial fixes (isolation, wall-clock) come out as a
  ready-to-paste `@pytest.mark.serial` list; order-dependent tests are pointed
  at `--dist loadfile`, and intrinsic flakes and inconclusive ones are listed
  separately.

If the failure only shows up on CI, don't try to recreate the schedule by
hand: upload the run's replay journal and re-run that exact schedule locally
with `rstest replay`. See
[Replaying a CI failure locally](replay.md).

If none of this reproduces it and the test fails intermittently even at
`-n 0`, it is real nondeterminism, not an order dependency: retry, track and
ring-fence it with the tools in [Flaky tests](flaky-tests.md).

## Worked examples

[Parity divergences & upstream fixes](../reference/parity-divergences.md)
catalogues every real divergence found running rstest against well-known
public suites (requests, pydantic, typer, rich, httpx, werkzeug, …), each with
its root cause and the concrete upstream change that removes it: a practical
checklist for reaching exact parity under any parallel runner.
