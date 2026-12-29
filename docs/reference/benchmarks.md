# Benchmarks

Numbers from rstest's compatibility battery: real open-source suites, run
end-to-end under pytest, pytest-xdist, and rstest at the same worker count,
with per-test outcome diffing against the pytest baseline. Every table is
measured under the [methodology](#methodology) below.

## Environment

| | |
|---|---|
| Machine | Apple M4 Max, 10 performance + 4 efficiency cores, 14 logical CPUs |
| OS | macOS 26.6.1 (arm64) |
| Python | CPython 3.13.13 (langgraph: CPython 3.12.12) |
| Runners | rstest 0.14.0 (aiohttp cold: 0.16.0, langgraph: 0.17.0), pytest 9.2.0, pytest-xdist 3.8.0 |
| Date | 2026-12-12 (result files are named `2026-12-11-*`, the day the run queue started); aiohttp cold 2026-12-24 (`2026-12-23-aiohttp-cold.json`); langgraph 2026-12-28 |

Suite versions: pandas 3.0.5 (wheel), aiohttp `12ea5a58`, django-allauth
`d7d5d39a`, rich `46cebbb0`, sympy `d701e594`, scikit-learn 1.9.1 (wheel),
langgraph `97320843`.
Raw results: [`corpus/bench-results/`](https://github.com/KovantAI/rstest/tree/main/corpus/bench-results).

**What each result file records** (`environment` block): date, platform
string, logical CPU count, 1-minute load average at the start, `rstest
--version`, the rstest repo commit, every suite's pinned commit, repeat and
warm-up counts, warm or cold cache, the Python version running the bench, the
xdist `--dist` mode, and, per suite venv, the Python, pytest, pytest-xdist and
rstest worker versions (`suite_runtimes`). Per point it stores the median and
min-max of the timed walls and the parity counts. Recorded load at the start:
2.19 (suite table), 2.35 (aiohttp worksteal), 2.67 (aiohttp cold), 1.02
(sympy and scikit-learn sweep), 2.17 (scikit-learn BLAS grid), 5.82
(langgraph), 1.67 (scikit-learn memory), 2.89 (cpu-bench). rstest commit:
`4730283` (the 0.14.0 release commit) for every file except aiohttp cold
(`7896b971`, 0.16.0) and langgraph (`50706764`, 0.17.0), plus the worker
event-stream change committed next in `1d2f91e`
(`python/rstest_worker/_internal/stream.py`). The Python running
the bench is 3.14.6, except 3.13.13 for the memory run (it needs psutil);
the suites themselves run in their own venvs (CPython 3.13.13, langgraph
3.12.12). The suites are pinned to the same versions, and pytest and
pytest-xdist are the same, as in the 2026-11-18 run (rstest 0.12.0, raw
files in the same folder), so the change between the two is rstest's.

**Not recorded in those files:** the CPU model (taken from the
[`examples/cpu-bench`](https://github.com/KovantAI/rstest/tree/main/examples/cpu-bench)
run, which records it), memory size, power state (AC for these
runs, see below), whether the machine was kept awake by `caffeinate` (it was;
the tooling only detects and re-runs a slept-through run), other load on the
machine beyond the start load above, and the individual timed walls behind
each median.

Every run was on AC. The machine's power log shows it slept only between
runs, never during one.

## Results

<!-- --8<-- [start:suite-table] -->
| Suite | Tests | pytest serial | xdist `-n 8` | rstest `-n 8` | Outcome parity |
|---|---|---|---|---|---|
| pandas | 193,843 | 194s | 114s | **34s** | 3 tests differ ([lazy collection](https://python-rstest.readthedocs.io/en/stable/reference/parity-divergences/#11-lazy-collection-import-side-effects)) |
| aiohttp | 4,469 | 193s | 160s (73s with `--dist worksteal`) | **67s** warm (70s cold) | 100% (0-4 tests differ in other runs, socket-leak flake) |
| django-allauth | 2,050 | 25s | 8.6s | **5.1s** (8.2s at its recommended `-n 4`) | 100% |
| rich | 981 | 3.7s | 2.7s | **2.4s** | 100% |
<!-- --8<-- [end:suite-table] -->

Median of 5 timed runs after one warm-up, same `-n` for both runners. Bold:
faster, with no overlap in the min-max spreads (they are in
[`corpus/bench-results/`](https://github.com/KovantAI/rstest/tree/main/corpus/bench-results)).
Warm means rstest had its duration cache from a prior run; cold means it was
deleted before every run.

pandas' three tests rely on a sibling test module having been imported, which
[lazy collection](../concepts/lazy-collection.md) doesn't do. At `-n 8` they are the
same count in every run since 0.12.0 (one `-n auto` run had a fourth), and xdist, which collects everything, matches
pytest on them; see
[Parity divergences §11](parity-divergences.md#11-lazy-collection-import-side-effects).

aiohttp's parity gap: some of its tests leak sockets, which are
garbage-collected inside whichever test runs next, and that test fails under
the suite's warnings-as-errors config. Any parallel runner moves that point:
rstest measured 100% in the table, worksteal and cold runs here, and
99.91-99.98% (one to four tests) in earlier cold runs; xdist at `-n 8` measured 99.98% (one test) in the
table run and 100% in the worksteal run; see
[Parity divergences §10](parity-divergences.md#10-leaked-resource-warning-attribution).

!!! note "Numbers single-sourced"
    This table is the canonical source for the suite numbers. Other pages
    (the [home page](../index.md)) embed it via snippet, so the figures only
    ever live here.

## CPU-bound suites

What happens when every test is real compute, with nothing to overlap? Three
suites, each swept over `-n` under rstest and pytest-xdist at the same worker
count, against the serial pytest baseline. Measured under the
[methodology](#methodology) on the primary machine (Apple M4 Max, 10
performance + 4 efficiency cores).

<!-- --8<-- [start:cpu-table] -->
| Suite | What it is | pytest serial | `-n 4` | `-n 10` | `-n 14` | rstest vs xdist |
|---|---|---|---|---|---|---|
| [cpu-bench](https://github.com/KovantAI/rstest/tree/main/examples/cpu-bench) | 64 synthetic pure-Python tests | 15.1s | 3.7x | 7.5x | 8.5x | rstest ahead at every `-n` from 2 (2-18%), parity at `-n 1` |
| sympy (`polys`, `solvers`) | 3,061 tests, pure-Python symbolic math | 80.6s | 3.3x | 6.3x | 7.1x | parity at every `-n` |
| scikit-learn (`linear_model`) | 3,941 tests, numpy, 1 BLAS thread | 31.5s | 3.0x | 4.5x | 4.7x | rstest ahead at `-n 1` and `-n 2` (3%), xdist ahead at `-n 8` (9%) and `-n 14` (7%), parity elsewhere |
<!-- --8<-- [end:cpu-table] -->

Speedups are rstest's, vs serial pytest. rstest kept 100% per-test outcome
parity at every point of all three suites, and so did xdist.

**What the data says:**

- **CPU-bound suites gain up to the performance-core count, then flatten.**
  Efficiency is 83-92% at `-n 4` on the two pure-Python suites and falls past
  `-n 10`: the last four workers land on efficiency cores. sympy went from
  12.9s at `-n 10` to 11.4s at `-n 14` under rstest: 40% more workers for
  12% less wall. On a machine with uniform cores, expect the bend at the
  physical core count.
- **Against xdist it is parity or a small lead either way**, once the suite
  is long enough for per-run overhead to vanish. On sympy the spreads
  overlap at every `-n`. On scikit-learn rstest is ahead at `-n 1` and `-n 2`
  (3%) and xdist at `-n 8` and `-n 14` (up to 9%), with no spread overlap.
  Against the 2026-11-18 run (rstest 0.12.0, same pytest and xdist), sympy's
  walls are unchanged within the spreads (rstest at `-n 8`: 15.5s to 15.4s),
  and scikit-learn's rstest wall at `-n 8` went from 8.4s to 7.5s (xdist:
  7.1s to 6.8s). The synthetic suite shows rstest ahead at every `-n` from 2,
  by up to 18% at `-n 14`, because it is short (15 s serial, 1.8 s at
  `-n 14`), where start-up and dispatch cost is a visible share of the wall.
- **numpy-heavy suites scale less.** scikit-learn stops at about 4.7x: each
  worker pays the same imports and collection before it runs a test, and
  that fixed cost doesn't parallelize.

### Worker sweeps

Wall seconds, median of 5 (min-max). **Bold**: faster, with no overlap in the
spreads; otherwise the runners are at parity.

**sympy** (`sympy/polys sympy/solvers`, commit `d701e594`), pytest serial
80.6 (78.7-82.2):

| -n | rstest | speedup | xdist | speedup |
|---|---|---|---|---|
| 1 | 83.4 (81.6-85.7) | 0.97x | 84.6 (82.1-97.8) | 0.95x |
| 2 | 45.3 (44.2-45.8) | 1.78x | 44.8 (44.5-49.7) | 1.80x |
| 4 | 24.3 (23.9-26.6) | 3.32x | 24.2 (24.0-24.5) | 3.33x |
| 8 | 15.4 (14.6-15.7) | 5.22x | 14.6 (13.6-19.2) | 5.53x |
| 10 | 12.9 (11.7-15.0) | 6.26x | 12.1 (11.8-13.2) | 6.65x |
| 14 | 11.4 (10.8-11.6) | 7.06x | 11.5 (11.3-12.8) | 6.99x |

xdist had one slow run at `-n 1` (97.8s) and one at `-n 8` (19.2s); the
medians are unaffected.

**scikit-learn** (`--pyargs sklearn.linear_model`, scikit-learn 1.9.1, numpy
2.5.3, `OMP_NUM_THREADS` and friends set to 1), pytest serial 31.5 (31.4-31.5):

| -n | rstest | speedup | xdist | speedup |
|---|---|---|---|---|
| 1 | **31.4** (31.4-31.5) | 1.00x | 32.3 (32.2-32.6) | 0.97x |
| 2 | **17.6** (17.2-17.7) | 1.78x | 18.1 (18.1-18.5) | 1.73x |
| 4 | 10.6 (10.0-10.7) | 2.97x | 10.5 (10.5-10.9) | 2.98x |
| 8 | 7.5 (7.5-7.5) | 4.18x | **6.8** (6.7-6.9) | 4.63x |
| 10 | 7.0 (6.6-7.4) | 4.52x | 6.5 (6.5-6.6) | 4.82x |
| 14 | 6.7 (6.6-6.7) | 4.73x | **6.2** (5.6-6.3) | 5.07x |

At `-n 1` rstest matches the serial baseline on scikit-learn and sits 3%
above it on sympy, with the spreads overlapping; a single worker costs about
what one pytest process does.

The synthetic sweep, memory and BLAS-thread tables are in
[`examples/cpu-bench`](https://github.com/KovantAI/rstest/tree/main/examples/cpu-bench#measured-result).

Reproduce:

```bash
python3 corpus/run.py --prepare-only --only sympy,scikit-learn
python3 corpus/bench.py --only sympy,scikit-learn --sweep sympy,scikit-learn \
  --sweep-workers 1,2,4,8,10,14 --xdist --repeat 5
```

Commands the bench runs (`-p recorder` and `--report-json` capture per-test
outcomes for the parity diff): `python -m pytest -p recorder -q <target>`
(serial), `python -m pytest -p recorder -q -n N <target>` (xdist, default
`--dist load`; `bench.py --xdist-dist worksteal` appends `--dist worksteal`),
`rstest --report-json <file> --worker-timeout 120 -n N <target>`.

### Memory and BLAS threads

scikit-learn `linear_model`, peak memory of the whole process tree (median of 3):

| -n | rstest | xdist |
|---|---|---|
| 1 | 814 MiB | 921 MiB |
| 4 | 1,681 MiB | 1,822 MiB |
| 8 | 2,699 MiB | 2,779 MiB |
| 14 | 3,824 MiB | 3,887 MiB |

Both grow linearly with `-n` (rstest ≈ 702 MiB + N x 230 MiB, R² 0.990;
xdist ≈ 831 MiB + N x 225 MiB, R² 0.988). The xdist column is from the
2026-12-11 run under rstest 0.13.0
([`2026-12-11-scikit-learn-memory.json`](https://github.com/KovantAI/rstest/tree/main/corpus/bench-results)),
which used the same pytest and pytest-xdist; the 0.14.0 run measured rstest
only. Every point is within 2% of the 2026-11-18 run (rstest 0.12.0). The
intercept is large because some scikit-learn tests start their own joblib
worker pools. Setting the BLAS thread cap to 1, 2, 4 or leaving it unset made
no measurable difference at any `-n` (1, 2, 4, 10 and 14) on this suite:
every row's cells overlap (`-n 1`: 31.4-32.1s, `-n 14`: 6.2-7.0s). No test
changed outcome in any cell. The memory model and thread guidance are in
Parallel safety: [memory per worker](../guides/parallel-safety.md#memory-per-worker)
and [BLAS threads and speed](../guides/parallel-safety.md#blas-threads-and-speed).

## Monorepo

langchain-ai/langgraph: discovery finds all 8 Python `libs/*` packages. Each
has its own pytest config, so a single pytest cannot run from the root at
all, and the only native workflow is one pytest invocation per package. The
measured subset is the five packages that need no live services:
`libs/checkpoint`, `libs/checkpoint-sqlite`, `libs/cli`, `libs/prebuilt` and
`libs/sdk-py`. The two postgres-backed checkpoint stores need a running
database under any runner, and `libs/langgraph` itself is left out because
its live-service tests hang the plain-pytest baseline in a service-less
environment (see `corpus/suites.toml`). Reproduce with:

```bash
python3 corpus/run.py --prepare-only --only langgraph
python3 corpus/bench.py --only langgraph --sweep '' --repeat 5
```

| | tests | wall | outcome parity |
|---|---|---|---|
| pytest, 5 serial invocations | 838 | 189.2s (181.2-194.3) | (baseline) |
| rstest at the root, `-n auto` | 838 | **19.8s** (17.7-25.7), 9.6x | 100% |

Median of 5 timed runs after one warm-up, min-max in parentheses, rstest warm
(the [methodology](#methodology) below). The pytest wall is the sum of the
five invocations, what a developer waits through running them one after
another. The packages' venv runs CPython 3.12.12. Raw result:
[`2026-12-28-langgraph.json`](https://github.com/KovantAI/rstest/tree/main/corpus/bench-results).

The machine was busier than for the other tables (start load 5.82), and one of
the five rstest runs was a slow outlier (25.7s; the other four took
17.7-19.8s). The `libs/cli` tests call the `docker` CLI, so a Docker daemon
that is installed but not responding slows both runners down.

`libs/sdk-py` contributes no tests to either side: its 10 test modules fail
to import in the prepared venv (`starlette` is not installed by its test
dependency group), and both runners report the same 10 collection errors.
The 838 tests are `libs/cli` (330), `libs/prebuilt` (228), `libs/checkpoint`
(172) and `libs/checkpoint-sqlite` (108). `libs/checkpoint` alone takes
about 127s serially and has 13 tests that fail under plain pytest; rstest
reports the same outcomes.

**Policy:** none. `checkpoint-sqlite` pulls in pytest-retry, which expects
an xdist controller; rstest gives each worker its own report server, so the
package runs unmodified at the full worker count (see
[xdist hooks](../concepts/xdist-hooks.md#numprocesses-visibility)).

## Fork pool on Linux

[`--fork-pool=app`](cli.md#-fork-pool) against plain worker spawns, on a
GitHub `ubuntu-latest` runner (AMD EPYC 9V45, 4 logical CPUs, `-n auto`),
rstest 0.16.0 at `f23dd60e`. Each repeat runs `plain`, `app` and `plain2`
back to back; the ratio is `app / plain` per repeat, median of 10 after one
warm-up, with a distribution-free interval (2nd to 9th sorted ratio, 97.9%).
`plain2 / plain` is the noise control: it tied on every suite, so the
verdicts stand.

| Suite | Plain (median) | `app` / plain | Interval | Verdict |
|---|--:|--:|---|---|
| jsonschema | 5.1s | 0.912 | 0.852-0.924 | faster, 8.8% |
| django-allauth | 18.9s | 0.946 | 0.899-0.997 | faster, 5.5% |
| typer | 5.5s | 0.987 | 0.934-0.999 | faster, 1.3% |
| attrs | 4.1s | 0.989 | 0.896-1.018 | tie |
| anyio | 27.9s | 0.968 | 0.941-1.033 | tie |
| trio | 5.1s | 1.066 | 0.919-1.155 | tie |
| langchain | 40.1s | 1.004 | 0.576-1.754 | tie (runner too noisy to tell) |

Parity was 100% on every `app` run except one typer and one anyio test,
which also differed in the `plain2` control: flakes, not the fork. The
`app` gain is smaller than on the M4 Max (typer +13.4%, trio +11.4% against
`--fork-pool=core`,
[`2026-11-12-warm-template-ab-final.json`](https://github.com/KovantAI/rstest/tree/main/corpus/bench-results)):
with 4 workers there are fewer per-worker imports to save. Raw:
[`2026-12-23-fork-pool-ab-linux.json`](https://github.com/KovantAI/rstest/tree/main/corpus/bench-results).

## Reading the numbers

- **aiohttp is the headline** and deserves its asterisk: one file,
  `tests/test_proxy_functional.py`, holds 34 of the 4,469 tests but about
  153s of the 193s serial run (nine ~11s tests and one ~55s test). The
  bench runs xdist with its default `--dist load` (`python -m pytest -p
  recorder -q -n 8`, and aiohttp's config sets no `--dist`). That scheduler
  hands out consecutive chunks of the collection in collection order, with no duration history, and never moves a test once
  it is queued on a worker. The file's tests are adjacent in collection
  order, so most of them land in one worker's queue and run back to back
  there: in a verification run, 28 of the 34, including all ten slow ones
  (so nearly all of the file's ~153s), ran on one worker, which sets the 160s floor. With a warm duration cache,
  rstest dispatches every test with a cached duration of 1s or more first,
  longest first and one at a time, so those tests spread across workers
  (67s, close to the single ~55s test). Without the cache the first run is
  collection-ordered but sent in
  [small chunks](../concepts/scheduling.md#dispatch-order), which already
  spreads that file: 70.0s (60.0-70.0) at `-n 8`. Before rstest 0.15 a cold run
  took 150s.
- **Against xdist `--dist worksteal`, the aiohttp gap mostly closes.**
  Worksteal lets an idle worker take queued tests from a busy one, so the
  slow file spreads out without any duration history. Measured the same day,
  same method, at `-n 8` (median of 5, min-max): xdist `--dist load` 160.0s
  (160.0-160.0), xdist `--dist worksteal` 72.9s (62.0-73.0), rstest warm
  67.0s (67.0-67.0). rstest's median is 6s (8%) ahead, not 2.4x, and one
  worksteal run (62.0s) beat it, so the spreads overlap. If a suite like this
  already runs xdist with worksteal, expect at most a small win from
  switching, not the headline one. Parity in those runs: 100% for xdist
  worksteal, 99.98% for xdist load (one socket-leak test), 100% for rstest in
  both
  ([`2026-12-11-aiohttp-worksteal.json`, `2026-12-11-pandas-aiohttp-allauth-rich.json`](https://github.com/KovantAI/rstest/tree/main/corpus/bench-results)).
  Reproduce: `python3 corpus/bench.py --only aiohttp --sweep aiohttp
  --sweep-workers 8 --xdist --xdist-dist worksteal --repeat 5`.
- **pandas is controller-bound under xdist.** With 193,843 tests, xdist's
  controller (one Python process that receives every test report) is the
  busiest process in the run. A CPU-sampled run (3 runs per runner at
  `-n 8` after one untimed warm-up, psutil every 0.5s, recorded in
  [`2026-12-11-pandas-cpu.json`](https://github.com/KovantAI/rstest/tree/main/corpus/bench-results))
  shows it directly. Under xdist the 8 workers ran at 94-96% of a core and
  all exited 55-56s into the run. The controller then ran alone at 100% of
  one core until 111-112s, working through the reports the workers had
  already sent: it used 86-87 CPU-seconds in total. Under rstest the workers
  used 218-220 CPU-seconds (xdist's: 338-340), were on a core for 80-81% of
  the wall, and the run ended at 34s; the Rust driver used 12 CPU-seconds.
- **pandas under rstest.** At `-n 8` it runs in 34s, against 60s on rstest
  0.11.0 (2026-11-10) with the same pandas 3.0.5, pytest and pytest-xdist;
  at `-n auto` (14 workers) it runs in 28.3s (27.5-29.1). The corpus runs
  pandas as `--pyargs pandas`, and since 0.12.0 lazy collection covers
  `--pyargs` targets and the automatic choice weighs the time full
  collection costs, so each worker no longer collects all 193,843 tests (see
  [Lazy collection](../concepts/lazy-collection.md#auto-default)); on 0.11.0
  the workers used 366-368 CPU-seconds. rstest's lead over xdist is about
  3.4x. (The 194s serial baseline is real, not estimated.[^pandas])
- **django-allauth at matched `-n`**: 5.1s against 8.6s. Its corpus policy
  is `-n 4` for wall-clock rate-limit tests that can flake at high worker
  counts; that run is 8.2s.
- **Small suites don't change much.** rich saves about a second. As a
  rule of thumb: under ~10 seconds of serial runtime, expect no
  meaningful wall-time win (worker startup amortizes poorly, and `-n
  auto` deliberately caps itself low on small suites); the value there
  is `--watch`, `--changed`, and `--doctor`, not raw speed. The win grows
  with suite size and is largest for wait-heavy suites.
- **Parity is the real claim.** 100% means every test's
  setup/call/teardown outcome matched the pytest baseline exactly on the
  measured run; where some differ, the table gives the count. Each suite ran with its real plugins active. A few tests are
  intermittently flaky *under plain pytest itself* (not rstest): those
  cases and their ~99.x% run-to-run rates are catalogued in
  [Parity divergences](parity-divergences.md).

## Methodology

Every table on this page is measured the same way:

1. **Repeats.** One untimed warm-up run (fills OS file caches and
   `__pycache__`), then 5 timed runs on the primary machine (3 in the weekly
   CI bench). Tables show the **median** with the **min-max spread** in
   parentheses.
2. **Matched worker counts.** rstest and pytest-xdist are compared at the same
   `-n` in every row. A suite's recommended policy (django-allauth's `-n 4`,
   for its timing-sensitive tests) is its own labeled row, never the comparison.
3. **Cache state is stated.** rstest numbers are warm (a duration cache from
   the warm-up run) unless a row says cold (`.rstest_cache` removed before every
   run).
4. **Parity gate.** Each point's per-test outcomes (from its last timed run)
   are diffed against the serial pytest baseline's last run. Below 99.5% parity
   the bench fails instead of reporting a speed number; known divergences are
   in [Parity divergences](parity-divergences.md).
5. **Ties are ties.** A result is bold only when its spread does not overlap the
   comparison's. Otherwise the row says parity.
6. **Sleep detection.** The tooling compares each run's wall-clock and
   monotonic spans and re-runs any run the machine slept through.
7. **Slow outliers.** A run slower than the median plus
   `max(3 x 1.4826 x MAD, 5%)` is an outlier. In the weekly CI bench, the
   gated points drop and re-measure theirs (at most twice the repeat count);
   other points keep every run and mark the outlier. Raw walls are in the
   result files.
8. **Recorded:** see [Environment](#environment) for what the result files
   hold and what they don't.

The tooling: [`examples/cpu-bench/measure.py`](https://github.com/KovantAI/rstest/tree/main/examples/cpu-bench)
for the synthetic suite, `corpus/bench.py` for the public suites. Both write
raw JSON next to themselves, so the tables can be re-rendered.

## What's *not* claimed

- No cross-machine generality: one machine, comparative conditions.
- No cold-start microbenchmarks against other runners. The one fixed cost
  measured on its own: on a one-test project, a
  [watch-mode](../guides/watch-mode.md#per-cycle-cost) rerun takes 145 ms at
  `-n 0` and 91 ms at `-n 2` from the detected save to the result (median of
  10), on top of the 300 ms save debounce
  ([`2026-12-11-watch-cycle.json`](https://github.com/KovantAI/rstest/tree/main/corpus/bench-results)).
  Suite runtime is dominated by tests, not runners.
- Parallel speedups depend on suite shape: wait-bound suites gain most;
  CPU-bound suites gain up to the performance-core count
  ([measured](#cpu-bound-suites)); suites gated by one long test gain nothing
  beyond that test (run `--doctor`; it names the floor).
  Already fast under xdist? See [what's still worth
  it](../guides/migrate-from-xdist.md#already-fast-cpu-bound).

**Parity for django-allauth and rich.** On the measured run, outcomes
matched pytest exactly. Both suites contain tests that are intermittently
flaky *under plain pytest* (rich has a lexer-guess test that flakes ~1 in 5
sequential pytest runs; django-allauth has wall-clock rate-limit windows),
so on some runs the pytest baseline and rstest can disagree (~99.8-99.9%).
Per-case detail: [Parity divergences](parity-divergences.md).

[^pandas]: Measured, not estimated. pandas' default suite on Apple
    Silicon is dominated by sub-millisecond asserts, and the collected
    count includes its thousands of environment-dependent skips. The
    baseline command is in the corpus runner (`corpus/run.py`).
