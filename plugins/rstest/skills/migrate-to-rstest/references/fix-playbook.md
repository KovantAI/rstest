# Fix playbook: one entry per `migrate-check` finding

For each finding rstest reports, this is the root cause, the **upstream fix**
(removes the problem), and the **rstest stopgap** (caps parallelism but
unblocks). Always prefer the upstream fix; offer the stopgap when the user can't
touch the test now. The deeper background for each class is in the project's
`docs/reference/parity-divergences.md`.

## Table of contents
- Unstable parametrize ids (address / uuid / time)
- NOT PARALLEL-SPECIFIC
- INTRINSIC FLAKE
- ORDER DEPENDENCY
- CONCURRENT RACE
- WALL-CLOCK / LOAD-SENSITIVE
- ISOLATION / CO-LOCATION
- Fixed network port / OS resource

---

## Unstable parametrize ids (address / uuid / time)

**Symptom.** migrate-check: "UNSTABLE NODEIDS … per-process => WILL bail" (for
`address`/`uuid`) or "may bail (timing)" (for `time`).

**Cause.** A `@pytest.mark.parametrize` whose generated **id** isn't stable
across collections. Full-collect dispatch is index-based (every worker must
agree on the ordered id list), so an id embedding a memory address (`0x…`, the
`repr()` fallback for an object), a `uuid4()`, or a timestamp differs per worker
and the workers can't agree → rstest refuses to dispatch and exits. It does
not fall back to `-n 0` on its own; the user has to fix the ids or pass `-n 0`.
Every cold-cache run uses full collection, so this shows up on the first run.

**Upstream fix.** Give the parametrize explicit, stable `ids=`. The *values*
under test are fine; only the auto-generated id string is unstable.

```python
# before: id falls back to repr() -> embeds 0x… address
@pytest.mark.parametrize("case", CASES)
# after: stable label per case
@pytest.mark.parametrize("case", CASES, ids=[c.name for c in CASES])
```

For ids derived from `datetime.now()` / uuids, either freeze the clock for the
parametrize source or pass `ids=` with fixed labels. `time`-class ids are
usually stable *enough* within one run (all workers collect near-simultaneously)
so they often don't actually bail; fix them anyway to remove the fragility.

**Stopgap.** `-n 0` (the suite stays serial). Don't rely on `--collect lazy`
to dodge it: lazy does no cross-worker comparison, but every cold-cache run
(and every suite below the auto-lazy threshold) uses full collection and
refuses again.

---

## NOT PARALLEL-SPECIFIC

**Cause.** The test fails at `-n 0` too: it's a pre-existing bug or environment
gap, not a parallelism problem. migrate-check summarizes these and sets them
aside.

**Action.** Out of scope for the migration. Tell the user the count and point
them at `rstest -n 0` (≡ pytest) to reproduce. Don't "fix" these as part of
adopting rstest; they were already failing.

---

## INTRINSIC FLAKE

**Cause.** Two serial repeats disagree: the test is nondeterministic under *any*
runner (a real race, an unseeded random, a wall-clock dependency). Not caused by
parallelism; parallelism just made you run it more.

**Upstream fix.** Make it deterministic: seed the RNG, mock the clock, remove the
real race. `--reruns N` will hide it (green on retry) but that masks real
intermittent bugs, so prefer fixing.

**Stopgap.** `--reruns 2` (visible, counted, not red).

---

## ORDER DEPENDENCY

**Cause.** Passes serial and under `--dist loadfile`, fails only under `--dist
load`. That is usually an **in-file** coupling: the test relies on another test of its
own file having run before it on the same worker, and `load` splits the file.
migrate-check **bisects the cause**: `SAME-FILE co-location (inspect <file>)`, or
`POLLUTED BY: <file>` when it is in another file.

**Upstream fix.** Decouple: find what the named polluter leaves behind (module
global, env var, monkeypatch not undone, shared file) and make this test set up
its own state / the polluter clean up after itself (autouse fixture).

**Stopgap.** Run the suite with `--dist loadfile` (keeps each file's tests on one
worker, preserving in-file order); set it in `[tool.rstest]`.

---

## CONCURRENT RACE

**Cause.** Passes serial and under `--dist loadfile`, fails under `--dist load`,
and is the **only test in its file**. `loadfile` can't change a lone test's
order, so it passed there only because the race went its way: the test
contends with a test in another file for a shared resource (a fixed file path,
a port, a database) while both run at once.

**Upstream fix.** Give each worker its own copy of the resource: `tmp_path`
instead of a fixed path, a port from the OS (bind to port 0), a database or
schema named after `worker_id`.

**Stopgap.** `@pytest.mark.serial` (audit puts it in the paste-ready block).
`--dist loadfile` does not help.

---

## WALL-CLOCK / LOAD-SENSITIVE

**Cause.** Passes serial, fails parallel, and is **wait-bound** (wall time ≫ cpu
time): the test asserts on real elapsed time / a timeout window, and that
deadline is missed when the machine is oversubscribed. Fails under any parallel
runner at high worker counts.

**Upstream fix.** Don't assert on real time. Mock the clock (`freezegun`, a fake
`time.monotonic`), assert behavior instead of duration, or relax a too-tight
upper bound (a `< 3s` assertion breaks under load).

**Stopgap.** `-n 4` (leave CPU headroom so the deadline holds), or
`@pytest.mark.serial` for the worst offenders.

---

## ISOLATION / CO-LOCATION

**Cause.** Passes serial, fails under both `load` and `loadfile`, and is *not*
wait-bound. That is a **same-process state leak**: a sibling test (often in the same
file; migrate-check tells you "SAME-FILE co-location" or names the polluting
file) mutates global state this test reads, and parallel co-location runs them
in an order that surfaces it. The classic case: leftover `warnings` filters,
a registry, `sys.modules`/`sys.path`, env vars, logging config.

**Upstream fix.** Reset the leaked state per test. If the report named the
polluter, look at what it mutates and add an autouse fixture (in the victim, or
better, make the *polluter* restore state):

```python
@pytest.fixture(autouse=True)
def _isolate_warnings():
    import warnings

    with warnings.catch_warnings():
        warnings.resetwarnings()
        yield
```

If migrate-check says "not reproducible serially, likely a concurrent-resource
race", it's not state pollution; treat it as a real concurrency bug or a fixed
resource (below).

**Stopgap.** `@pytest.mark.serial` (the marker is auto-registered): the test
runs alone after the parallel phase.
When the report named a polluter, `@pytest.mark.isolated` on the *polluter*
is the better stopgap (Unix): it runs in a forked process, so what it leaks
dies with it and both tests stay in the parallel run.

---

## Fixed network port / OS resource

**Cause.** A session-scoped fixture binds a **fixed port** (or opens a fixed
socket/file). Session scope is per-worker, so every worker binds the same port →
clash/hang. Usually shows up as a hang or a bind error in the longrepr. A hang
only becomes a failure with a hang backstop: pass `--worker-timeout SECS` (off
by default), or `--timeout SECS`, which also arms it.

**Upstream fix.** Bind an **ephemeral** port (`port=0`, then read back the
assigned port), the standard xdist-safe pattern; pytest-asyncio's
`unused_tcp_port` fixture does it. Then the fixture duplicates safely per
worker. The other two classic collisions: one shared test database ->
pytest-postgresql or pytest-django (both give each worker its own), or a
`worker_id` suffix on the name; a shared `~/.config` / `HOME` -> pytest-home's
`tmp_home_dir`. When every worker running pytest-django's `migrate` is the
slow part, `shared-fixtures = ["django_db_setup"]` migrates once and clones
per worker (Postgres, file SQLite). `audit` and `migrate-check` print a `CAUSE:` line naming the
fix when the error text shows the collision.

**Stopgap.** `@pytest.mark.serial` if the resource is truly single-instance, or
`--dist loadgroup` + `@pytest.mark.xdist_group("name")` to keep all tests using
that resource on one worker.
