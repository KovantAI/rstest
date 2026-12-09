# Resource leaks

A test that starts a thread it never joins, or opens a file/socket it never
closes, leaves that resource live for the rest of the session. It rarely fails
the test that caused it: instead it becomes **shared state that flakes a later
test** (a stray thread races, an fd limit is hit, a background loop mutates
global state). rstest measures this per test and names the culprit, so you fix
the leak instead of chasing the symptom.

Two entry points, both riding the worker instrumentation you already pay for
under [`--doctor`](../reference/cli.md#-doctor):

- **See** leaks: `--doctor` prints a `RESOURCE LEAKS` section.
- **Gate** on them: [`--fail-on-leak`](../reference/cli.md#-fail-on-leak)
  fails the build if any test leaks (no `--doctor` needed).

## Detect: `--doctor`

```console
$ rstest -n auto --doctor
```

```text
RESOURCE LEAKS (threads/fds a test created, still open after its teardown):
  +1 thread  tests/test_pool.py::test_executor
  +5 fds  tests/test_io.py::test_reader
  a test opened a thread/fd it never released; leaked state can flake later
  tests (reset it, or close in teardown).
```

The section only appears when something leaked, and rides the same
[doctor JSON / markdown](doctor.md#json-output-for-ci) surfaces as every other
doctor finding (a `leaks` array in `--doctor-json`).

## Gate: `--fail-on-leak`

```console
$ rstest -n auto --fail-on-leak
```

Exits `1` if any test leaks (offenders listed on stderr), `0` otherwise. It
turns on the leak instrumentation by itself, so you can gate without the full
doctor report. Ideal as a CI step that keeps new leaks out.

To gate every run without the flag, set it in `pyproject.toml`:

```toml
[tool.rstest]
fail-on-leak = true
```

Some leaks are known and accepted. To keep those from failing the gate, see
[Expected leaks (xleak)](#expected-leaks-xleak).

## Expected leaks (xleak)

A leak you know about and accept (a third-party library's monitor thread, a
pool a real-network test tier keeps open) can be marked as expected, the way
xfail marks a known failure. An expected leak is **xleaked**: the gate lists
it on stderr and counts it in `N expected leak(s) not gated`, but does not
fail the run. The doctor lists it under XLEAKED instead of RESOURCE LEAKS, and
`--doctor-json` gives it an `"allowed"` field saying why.

Three things make a leak expected.

**An xfailed test.** A test that xfails usually raised before its own cleanup
ran, so its leak is expected without any marker (`xfail: <reason>`). A test
that xpasses ran to its end, so its leak is gated as usual.

**`@pytest.mark.xleak`** on a test, a class, or a module (`pytestmark`):

```python
import pytest

pytestmark = pytest.mark.xleak(reason="limits starts a Timer per request", threads=2)


@pytest.mark.xleak("tqdm monitor thread")
def test_loads_the_dataset(): ...
```

`threads` and `fds` cap what the marker covers: a test that leaks more than
the cap is gated as usual, so an accepted leak can't grow unnoticed. Leave a
cap out to accept any count of that kind.

**`xleak` patterns** in `pyproject.toml`, or `--xleak PATTERN` (repeatable,
added to the config list):

```toml
[tool.rstest]
xleak = ["tests/integration/*", "tests/red_team*"]
```

A pattern is a nodeid glob (`*` matches any run of characters, `?` one). A
fixture leak matches on `baseid::name`, so `tests/red_team*` covers both the
tests under `tests/red_team/` and that directory's fixtures.

### Stale markers

A test marked `xleak` that leaked nothing gets a warning naming it
(`N test(s) marked xleak leaked nothing; remove the marker`), like an XPASS.
To fail the gate on a stale marker instead, set:

```toml
[tool.rstest]
xleak-strict = true
```

Patterns are not checked for staleness. A test whose fds can't be listed
(Windows) is never reported stale.

## What is measured

Per test, in the worker that ran it:

- **Threads**: the live `threading.Thread` objects (`threading.enumerate()`).
  Portable, but sees only Python threads; a native C-extension thread that
  bypasses the `threading` module is invisible.
- **File descriptors**: the open fds, from `/proc/self/fd` on Linux and
  `/dev/fd` on macOS/BSD, each identified by its number plus the device and
  inode it points at (so a reused fd number that now names a different file
  counts as a new fd). On platforms with neither, fd tracking is silently off
  (threads still work).

## How a leak is attributed

rstest tracks **which** threads and fds exist, not how many. The set is
snapshotted **before setup** and again **after teardown**; a test is charged
with what it created in that window (setup, call and teardown) and is still
alive at the end:

- A test that opens something and closes it (in the test or a fixture teardown)
  is clean.
- A test that opens something and never releases it is flagged.
- Another test's cleanup can't hide a leak. If a module fixture's teardown runs
  in the last test of the module and joins the fixture's thread, the last test
  is still charged with the thread *it* started. A thread one test starts and a
  later test happens to end is still charged to the test that started it.

Because the whole protocol (setup, call, teardown) is bracketed, correct
cleanup in a teardown fixture is credited; only what survives it counts.

**Fixtures wider than a test.** Threads and fds created while a class, module,
package or session fixture is being set up belong to that fixture, not to the
test that happened to trigger the setup, and are never charged to a test. A
session-scoped server that is shut down at session end is therefore not a leak,
and neither is the first test that used it. Function fixtures are part of the
test and are charged like the test body.

A class, module or package fixture is checked when its scope ends instead:
what its setup created and is still alive after its teardown is the
fixture's leak, reported under the fixture's name:

```text
  +3 threads  [module fixture] tests::server
```

It is reported once **at least two** of its setups leaked in one worker. A
library that creates a process-lifetime cache on first use (libc's resolver
socket) does so in the first setup only, so it is not mistaken for a leak. The
flip side: a fixture set up once per worker is never reported, whatever it
leaks. Session fixtures are not checked at all: they are set up once and their
resources die with the worker, after the last test.

The worker also **skips its first test** as a warm-up: a library can lazily
spin up a persistent thread or open a cache fd *once*, on first use, which is
not a per-test leak. Measurement starts from the second test each worker runs.

## False positives to know about

- **Lazily started internals.** Some libraries start a shared background
  thread or open a cached fd on first use (loggers, async loops, a resolver
  socket). The warm-up skip absorbs the common case, but one first touched
  inside a later test's body is charged to that test.
- **Threads a wide fixture's resource starts later.** A session fixture that
  hands out a thread pool or a threaded server whose worker threads start only
  when a test uses it: the threads start in the test's window, so a worker
  thread still alive after the test is charged to the test.

Because of these, the report is **advisory under `--doctor`**. Reach for
`--fail-on-leak` once your suite is clean, so the gate flags *new* leaks.

Attribution follows what each test did, so it does not depend on which worker
ran it or in what order: the same leaking test is named whatever the scheduler
did. The one exception is the unchecked warm-up test, which is the first test
each worker runs and so can change between parallel runs. To gate every test
in a fixed order, use `rstest -n 0 --fail-on-leak` or
`rstest --dist loadfile --fail-on-leak`.

## Fixing a leak

- **Close what you open**, ideally in a fixture teardown so it runs even when
  the test fails:

  ```python
  @pytest.fixture
  def reader():
      f = open("data.bin")
      yield f
      f.close()  # or: with open(...) as f: inside the test
  ```

- **Join threads / shut down executors** the test starts:

  ```python
  with ThreadPoolExecutor() as pool:  # __exit__ shuts it down
      ...
  ```

- If a leak is genuinely unavoidable (a C extension or library you don't
  control), mark it
  [`@pytest.mark.xleak`](#expected-leaks-xleak) with a reason, capped at the
  count it leaks today.

## Go deeper

- [Suite diagnostics](doctor.md): the `--doctor` report this rides on.
- [`--fail-on-leak`](../reference/cli.md#-fail-on-leak): the CI gate.
- [Flaky tests](flaky-tests.md): leaked state is a leading cause of
  order-dependent flakiness.
