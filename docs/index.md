# rstest

**Runs most pytest suites unchanged, in parallel, and handles the work around
them:** flaky tests, monorepos, and finding out why a suite is slow.
Same fixtures, same plugins, Rust orchestration. The guarantees are in
[the compatibility contract](#the-compatibility-contract) below.

On CPU-bound suites, expect about the same speed as pytest-xdist. rstest pulls
ahead when xdist's controller is the bottleneck, as on pandas' 193,843 tests:
[what to expect from yours](getting-started/evaluating.md#what-it-speeds-up).

Evaluating rstest for your team? Start with
[Evaluating rstest](getting-started/evaluating.md).

!!! note "Not the Rust crate"
    This is the Python test runner on PyPI (`pip install rstest`). It is not
    related to the Rust fixture crate [`rstest`](https://crates.io/crates/rstest)
    on crates.io.

## Try it on your suite

In a project where plain pytest already works, with no config or test changes:

```console
$ pip install rstest
$ rstest try
```

`rstest try` runs your suite once under pytest and once under rstest in
parallel, then reports whether every test had the same outcome and how much
faster rstest was. A typical report:

```text
================= rstest try =================
  ✓ parity:  8337 tests — identical outcomes to pytest
  ⚡ speed:   pytest 1m36s  →  rstest 21.0s   (4.6× at -n auto = -n 8)
  💸 saves   1m15s per run — ≈ 52m30s over your last 30 days (42 commits ≈ CI runs)
================================================
  → drop-in ready: `rstest` is `pytest`, in parallel. Switch with confidence.
```

From then on, run `rstest` where you ran `pytest`. If outcomes differ, `try`
points you at the next step
([how it works](getting-started/evaluating.md#try-it-first)).

## Highlights

- **Your tests, unchanged.** A vendored pytest 9.2.0 core runs your conftest
  hierarchies, fixtures, parametrize, marks, and installed plugins
  (pytest-django, pytest-asyncio, hypothesis, pytest-mock, ...) as pytest
  does. Most pytest flags (`-k`, `-m`, `-x`, `--lf`, plugin flags) forward
  unchanged; a few, such as `--timeout`, `--reruns` and `--html`, are
  rstest's own with the same basic syntax as the plugins they replace.
  In parallel, session fixtures run
  [once per worker](guides/parallel-safety.md#session-scoped-fixtures-duplicate),
  as under pytest-xdist, plus a
  [short list of differences](guides/migrate-from-pytest.md#what-changes);
  `@pytest.mark.serial` and `--dist loadfile` cover tests that can't
  parallelize.
- **Flaky tests, contained.** `--reruns` retries failures, and the run history
  remembers which tests keep flipping between pass and fail. Those are
  [quarantined automatically](guides/flaky-tests.md#let-the-history-decide-auto-quarantine):
  still run and reported, but not failing the run. A test that breaks and
  stays broken drops out and fails the run again. On CI, persist
  `.rstest_cache` so the history survives.
- **Monorepos in one command.** Run `rstest` from a root that has no pytest
  config of its own: every package runs under its own config, concurrently,
  sharing one worker budget, with one merged exit code and `--report-json`
  ([Monorepos](guides/monorepo.md)).
- **`rstest --doctor`.** Tells you *why* the suite is slow: tests that wait
  instead of compute, the [long-pole](concepts/glossary.md#long-pole) tests that cap any parallelism, fixture
  hotspots, slowest files.
- **Scales to very large suites.** pytest-xdist sends every result through one
  Python controller, which becomes the bottleneck on a suite like pandas
  (193,843 tests). rstest's orchestrator is Rust and finishes that suite about
  2.5x sooner at the same worker count ([Benchmarks](reference/benchmarks.md)).
  Duration-aware scheduling starts your slowest tests first (per test, or per
  file when a large suite gets [lazy collection](concepts/lazy-collection.md)).
- **`rstest --watch`.** Reruns on save; changed test files rerun
  alone, source changes rerun only the tests the import graph says are
  affected.
- **Crash-safe.** A segfaulting test costs you one FAILED line: the worker
  is replaced, its remaining tests redistribute, and the run completes.

## Measured

Per-test outcome parity against pytest (identical setup/call/teardown
outcomes, with each suite's real plugins loaded) on four real suites
(201,343 tests total):

--8<-- "docs/reference/benchmarks.md:suite-table"

Methodology and caveats: [Benchmarks](reference/benchmarks.md). Speed
depends on suite *shape* and a warm duration cache:
[what to expect from yours](getting-started/evaluating.md#what-it-speeds-up).

## The compatibility contract

- At `-n 0` (single-worker mode), rstest runs one pytest session:
  **per-test outcomes match pytest exactly**, and pytest renders the output
  itself for `--co`, `-s`, and `--pdb`. The exceptions are the
  [few flags and markers rstest shares with pytest or a plugin](reference/cli.md#shadowed-flags),
  which rstest handles itself at every worker count; see
  [Compatibility](concepts/compatibility.md#the-contract).
- The exit code has one exception, at `-n 0` too:
  [auto-quarantine](guides/flaky-tests.md#let-the-history-decide-auto-quarantine)
  is on by default, so a run whose only failures are tests that keep flipping
  exits 0. Set `auto-quarantine = 0` to fail on every failure.
- In parallel modes, outcomes are preserved for parallel-safe tests. Tests
  with hidden timing, ordering, or shared-state assumptions can flake under
  high concurrency, exactly as under pytest-xdist. The
  [parallel safety](guides/parallel-safety.md) guide covers finding and
  containing them.
- Large suites can switch to
  [lazy collection](concepts/lazy-collection.md) automatically. A test that
  relies on another test file having been imported can then differ, or not run
  at all; `collect = "full"` under `[tool.rstest]` avoids it
  ([details](concepts/compatibility.md#gap-lazy-imports)).

## Go deeper

- [Getting started](getting-started/index.md): pick a starting point by situation
- [Migrating from pytest](guides/migrate-from-pytest.md)
- [CI quickstart](guides/ci-quickstart.md): run rstest in GitHub Actions with a persisted cache
- [Glossary](concepts/glossary.md): worker, single-worker mode, long pole, and the rest
