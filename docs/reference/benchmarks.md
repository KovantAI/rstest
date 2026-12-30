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
| Runners | rstest 0.18.0, pytest 9.2.0, pytest-xdist 3.8.0 |
| Date | 2026-12-30 (result files are named `2026-12-30-*`) |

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
min-max of the timed walls, the walls themselves and the parity counts.
Recorded load at the start: 2.93 (suite table), 2.31 (aiohttp worksteal), 2.71
(aiohttp cold), 2.05 (sympy and scikit-learn sweep), 2.71 (scikit-learn BLAS
grid), 2.98 (langgraph), 2.80 (scikit-learn memory), 2.83 (cpu-bench), at most
4.63 (the rest of the corpus). The Python running the bench is 3.13.13; the
suites run in their own venvs (CPython 3.13.13, langgraph 3.12.12). The files
say `rstest 0.17.0` because the runs came before the version bump to 0.18.0.

**Not recorded in those files:** the CPU model (taken from the
[`examples/cpu-bench`](https://github.com/KovantAI/rstest/tree/main/examples/cpu-bench)
run, which records it), memory size, power state, whether the machine was kept
awake by `caffeinate` (it was), and other load on the machine beyond the start
load above. The machine's power log shows no sleep during the runs.

## Results

<!-- --8<-- [start:suite-table] -->
| Suite | Tests | pytest serial | xdist `-n 8` | rstest `-n 8` | Outcome parity |
|---|---|---|---|---|---|
| pandas | 193,843 | 194s | 111s | **44s** | 100% |
| aiohttp | 4,469 | 193s | 160s (73s with `--dist worksteal`) | **55s** warm (70s cold) | 100% (0-4 tests differ in other runs, socket-leak flake) |
| django-allauth | 2,050 | 25s | 8.8s | **4.9s** (8.2s at its recommended `-n 4`) | 100% |
| rich | 981 | 3.7s | 2.7s | **2.4s** | 100% |
<!-- --8<-- [end:suite-table] -->

Median of 5 timed runs after one warm-up, same `-n` for both runners. Bold:
faster, with no overlap in the min-max spreads (they are in
[`corpus/bench-results/`](https://github.com/KovantAI/rstest/tree/main/corpus/bench-results)).
Warm means rstest had its duration cache from a prior run; cold means it was
deleted before every run.

pandas runs under full collection here. [Lazy collection](../concepts/lazy-collection.md)
is faster on it (about 35s at `-n 8`, two runs) but loses two tests that exist
only once a sibling test module is imported. rstest's automatic choice notices
that after one lazy run and goes back to full collection; see
[Parity divergences §11](parity-divergences.md#11-lazy-collection-import-side-effects).

aiohttp's parity gap: some of its tests leak sockets, which are
garbage-collected inside whichever test runs next, and that test fails under
the suite's warnings-as-errors config. Any parallel runner moves that point.
Both runners measured 100% in every run here, and 99.91-99.98% (one to four
tests) in earlier ones; see
[Parity divergences §10](parity-divergences.md#10-leaked-resource-warning-attribution).

!!! note "Numbers single-sourced"
    This table is the canonical source for the suite numbers. Other pages
    (the [home page](../index.md)) embed it via snippet, so the figures only
    ever live here.

## The rest of the corpus

The other suites of the [parity corpus](https://github.com/KovantAI/rstest/tree/main/corpus),
wins and losses alike, same [methodology](#methodology), longest first. "Policy"
is rstest at the worker count the corpus sets for the suite, `-n auto` unless
it needs a cap. Bold: faster at `-n 8`, with no overlap in the spreads.
Parity is rstest's lowest across its two columns.

| Suite | Tests | pytest serial | rstest, policy | rstest `-n 8` | xdist `-n 8` | Parity |
|---|---|---|---|---|---|---|
| sqlalchemy | 28,642 | 474.4s | 68.8s | **69.9s** | 146.1s | 99.98% |
| pretix | 6,129 | 309.4s | 40.8s | 51.5s | 50.8s | 100% |
| urllib3 | 2,299 | 132.6s | 47.9s | 32.0s | **29.2s** | 99.64% |
| requests | 635 | 72.8s | 12.0s | **15.1s** | 20.8s | 100% |
| anyio | 3,814 | 59.4s | 14.9s | **8.0s** | 10.1s | 100% |
| langchain | 3,612 | 41.8s | 6.3s | not run | not run | 100% |
| fastapi | 3,179 | 23.9s | 6.3s | **5.6s** | 15.9s | 100% |
| packaging | 61,570 | 18.2s | 5.5s | **5.6s** | 14.2s | 100% |
| pydantic | 12,733 | 13.3s | 14.7s | not run | not run | 99.98% |
| more-itertools | 725 | 6.3s | 3.7s | **3.7s** | 4.6s | 100% |
| typer | 1,374 | 6.0s | 2.4s | 2.2s | 2.2s | 99.93% |
| werkzeug | 992 | 5.5s | 2.3s | **1.5s** | 1.9s | 100% |
| trio | 896 | 4.8s | 1.5s | **1.5s** | 1.9s | 100% |
| jsonschema | 8,337 | 3.8s | 1.5s | **1.3s** | 2.1s | 100% |
| attrs | 1,391 | 3.6s | 1.6s | 1.7s | 2.0s | 100% |
| httpx | 1,418 | 3.2s | 3.3s | not run | not run | 100% |
| arrow | 1,902 | 3.0s | 1.5s | **1.5s** | 2.2s | 100% |
| starlette | 959 | 2.8s | 0.9s | **1.1s** | 1.4s | 100% |
| click | 1,697 | 2.1s | 1.3s | **1.3s** | 2.0s | 100% |
| tenacity | 161 | 2.1s | 0.8s | **0.8s** | 1.3s | 100% |
| python-dateutil | 2,096 | 1.5s | 0.7s | **0.6s** | 1.0s | 100% |
| freezegun | 149 | 0.7s | 0.6s | **0.5s** | 0.6s | 100% |
| jinja2 | 911 | 0.7s | 0.5s | **0.4s** | 0.7s | 100% |
| flask | 491 | 0.6s | 0.5s | **0.4s** | 0.7s | 100% |
| structlog | 920 | 0.6s | 0.5s | **0.4s** | 0.7s | 100% |
| marshmallow | 1,178 | 0.5s | 0.4s | **0.4s** | 0.7s | 100% |
| itsdangerous | 297 | 0.3s | 0.3s | **0.3s** | 0.5s | 100% |
| markupsafe | 80 | 0.2s | 0.2s | **0.2s** | 0.4s | 100% |
| pluggy | 139 | 0.1s | 0.2s | **0.2s** | 0.4s | 100% |

- **pydantic and httpx run at `-n 0`** (memory addresses in test IDs, a fixed
  port), so there is nothing to win; pydantic is about 10% slower than pytest.
  langchain is a monorepo here and has no xdist series.
- **urllib3 is noisy.** Serial pytest alone took 99.7-140.1s across its five
  runs, and xdist misses the same number of tests at `-n 8`.
- **sqlalchemy** has a wide spread at `-n auto` (19.6-70.7s): one run used lazy
  collection, which is far faster on it but loses 7 tests, so rstest went back
  to full collection. Its parity gap is
  [Parity divergences §9](parity-divergences.md#9-order-dependent-serial-baseline).

## CPU-bound suites

What happens when every test is real compute, with nothing to overlap? Three
suites, each swept over `-n` under rstest and pytest-xdist at the same worker
count, against the serial pytest baseline. Measured under the
[methodology](#methodology) on the primary machine (Apple M4 Max, 10
performance + 4 efficiency cores).

<!-- --8<-- [start:cpu-table] -->
| Suite | What it is | pytest serial | `-n 4` | `-n 10` | `-n 14` | rstest vs xdist |
|---|---|---|---|---|---|---|
| [cpu-bench](https://github.com/KovantAI/rstest/tree/main/examples/cpu-bench) | 64 synthetic pure-Python tests | 15.0s | 3.7x | 7.7x | 8.8x | rstest ahead at every `-n` from 2 (2-14%), parity at `-n 1` |
| sympy (`polys`, `solvers`) | 3,061 tests, pure-Python symbolic math | 80.6s | 2.9x | 5.4x | 6.2x | xdist ahead at `-n 4` (8%), parity elsewhere |
| scikit-learn (`linear_model`) | 3,941 tests, numpy, 1 BLAS thread | 31.4s | 2.9x | 6.0x | 5.9x | rstest ahead at `-n 1` (4%), `-n 2` (1%) and `-n 14` (14%), parity elsewhere |
<!-- --8<-- [end:cpu-table] -->

Speedups are rstest's, vs serial pytest. rstest kept 100% per-test outcome
parity at every point of all three suites, and so did xdist.

**What the data says:**

- **CPU-bound suites gain up to the performance-core count, then flatten.**
  Efficiency at `-n 4` is 93% on cpu-bench and 73% on sympy, and falls past
  `-n 10`: the last four workers land on efficiency cores. sympy went from
  14.9s at `-n 10` to 13.0s at `-n 14` under rstest: 40% more workers for
  13% less wall. On a machine with uniform cores, expect the bend at the
  physical core count.
- **Against xdist it is parity or a modest lead either way.** On sympy xdist
  is 8% ahead at `-n 4` and the spreads overlap everywhere else. On
  scikit-learn rstest is ahead at `-n 1`, `-n 2` and `-n 14`; at `-n 8` and
  `-n 10` its median is lower too, but one slow run in five makes the spreads
  overlap. The synthetic suite shows rstest ahead at every `-n` from 2, by up
  to 14% at `-n 14`, because it is short (15 s serial, 1.7 s at `-n 14`), where
  start-up and dispatch cost is a visible share of the wall.
- **numpy-heavy suites scale less.** scikit-learn stops at about 6x: each
  worker pays the same imports and collection before it runs a test, and
  that fixed cost doesn't parallelize.

### Worker sweeps

Wall seconds, median of 5 (min-max). **Bold**: faster, with no overlap in the
spreads; otherwise the runners are at parity.

**sympy** (`sympy/polys sympy/solvers`, commit `d701e594`), pytest serial
80.6 (80.3-81.4):

| -n | rstest | speedup | xdist | speedup |
|---|---|---|---|---|
| 1 | 83.3 (82.4-84.5) | 0.97x | 83.8 (82.7-84.3) | 0.96x |
| 2 | 47.0 (45.8-51.2) | 1.72x | 46.1 (45.6-49.7) | 1.75x |
| 4 | 27.7 (27.0-29.0) | 2.91x | **25.4** (25.1-26.0) | 3.17x |
| 8 | 15.2 (14.6-15.9) | 5.30x | 15.4 (14.9-15.7) | 5.24x |
| 10 | 14.9 (13.2-16.1) | 5.42x | 13.2 (12.9-14.5) | 6.09x |
| 14 | 13.0 (12.0-13.1) | 6.21x | 12.8 (12.3-13.1) | 6.31x |

**scikit-learn** (`--pyargs sklearn.linear_model`, scikit-learn 1.9.1, numpy
2.5.3, `OMP_NUM_THREADS` and friends set to 1), pytest serial 31.4 (31.3-31.6):

| -n | rstest | speedup | xdist | speedup |
|---|---|---|---|---|
| 1 | **31.4** (31.4-31.5) | 1.00x | 32.6 (32.4-32.7) | 0.96x |
| 2 | **17.6** (17.2-17.7) | 1.78x | 17.8 (17.8-18.5) | 1.76x |
| 4 | 10.7 (10.2-10.9) | 2.94x | 10.9 (10.5-10.9) | 2.89x |
| 8 | 5.8 (5.8-7.6) | 5.41x | 6.7 (6.5-7.2) | 4.66x |
| 10 | 5.2 (5.2-7.0) | 6.02x | 6.5 (6.0-6.5) | 4.82x |
| 14 | **5.3** (5.2-5.6) | 5.89x | 6.2 (5.6-6.2) | 5.08x |

rstest had one slow run each at `-n 8` (7.6s) and `-n 10` (7.0s); the medians
are unaffected. At `-n 1` rstest matches the serial baseline on scikit-learn
and sits 3% above it on sympy.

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
| 1 | 815 MiB | 918 MiB |
| 4 | 1,677 MiB | 2,089 MiB |
| 8 | 2,585 MiB | 2,825 MiB |
| 14 | 3,575 MiB | 3,894 MiB |

Both grow about linearly with `-n` (rstest ≈ 748 MiB + N x 210 MiB, R² 0.984;
xdist ≈ 954 MiB + N x 219 MiB, R² 0.965). The
intercept is large because some scikit-learn tests start their own joblib
worker pools. Setting the BLAS thread cap to 1, 2, 4 or leaving it unset made no
practical difference at any `-n` (1, 2, 4, 10 and 14) on this suite:
the medians in a row are within 5% of each other (`-n 1`: 31.3-31.6s, `-n 14`:
5.3-5.4s). No test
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
| pytest, 5 serial invocations | 838 | 180.7s (172.9-190.6) | (baseline) |
| rstest at the root, `-n auto` | 838 | **18.8s** (17.1-19.1), 9.6x | 100% |

Median of 5 timed runs after one warm-up, min-max in parentheses, rstest warm
(the [methodology](#methodology) below). The pytest wall is the sum of the
five invocations, what a developer waits through running them one after
another. The packages' venv runs CPython 3.12.12. Raw result:
[`2026-12-30-langgraph.json`](https://github.com/KovantAI/rstest/tree/main/corpus/bench-results).

The `libs/cli` tests call the `docker` CLI, so a Docker daemon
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

## Incremental runs

How much of a suite [`--incremental`](cli.md#-incremental) re-runs after an edit to one
function. Each figure is the mean over 8 to 10 edited functions per kind of
edit, at `-n 4` with `--cov=.`, as a share of the suite.

| Suite | Tests | Function body: needed | Function body: re-ran | Comment | Test function | Rename, move or delete |
|---|--:|--:|--:|--:|--:|--:|
| attrs | 1,391 | 12% | 24% | 0% | 0.1% | 52-72% |
| click | 1,697 | 9% | 19% | 0% | 10% | 78-100% |
| itsdangerous | 297 | 46% | 51% | 0% | 4% | 100% |
| jinja2 | 911 | 8% | 18% | 0% | 0.1% | 89-100% |
| markupsafe | 80 | 8% | 8% | 0% | 6% | 100% |
| packaging | 61,570 | 6% | 8% | 0% | 0% | 40-43% |

"Needed" is the share of tests that ran the edited function. The last three
columns are what re-ran. No needed test was skipped in any suite.

- **It pays off on body, comment and test edits.** Renaming, moving or deleting
  a function changes the module itself, so every test that imports it re-runs,
  often most of the suite.
- **Some tests re-run every time** and are left out of the percentages: 26 in
  click, 14 in jinja2, 8 in attrs, at most 1 in the others. jinja2's use a
  template that one of its tests touches on every run.

Raw:
[`2026-12-30-incremental-hits.json`, and `2026-12-30-incremental-hits-jinja2-fixed.json` for jinja2](https://github.com/KovantAI/rstest/tree/main/corpus/bench-results).
Reproduce: `python3 corpus/incremental_hits.py --only click,attrs --probes 10
--stratify --follow-up`.

## Fork pool on Linux

[`--fork-pool=app`](cli.md#-fork-pool) against plain worker spawns, on a
GitHub `ubuntu-latest` runner (AMD EPYC 7763, 4 logical CPUs, `-n auto`),
rstest 0.18.0. Each repeat runs `plain`, `app` and `plain2`
back to back; the ratio is `app / plain` per repeat, median of 10 after one
warm-up, with a distribution-free interval (2nd to 9th sorted ratio, 97.9%).
`plain2 / plain` is the noise control: it tied on every suite, so the
verdicts stand.

| Suite | Plain (median) | `app` / plain | Interval | Verdict |
|---|--:|--:|---|---|
| jsonschema | 8.0s | 0.931 | 0.907-0.984 | faster, 6.9% |
| django-allauth | 31.3s | 0.949 | 0.944-0.962 | faster, 5.1% |
| attrs | 5.5s | 0.951 | 0.910-0.976 | faster, 4.9% |
| typer | 8.4s | 0.973 | 0.935-0.991 | faster, 2.7% |
| trio | 7.0s | 0.993 | 0.927-1.107 | tie |
| anyio | 38.6s | 1.005 | 0.978-1.035 | tie |
| langchain | 52.0s | 1.012 | 0.559-1.772 | tie (runner too noisy to tell) |

Parity was 100% on every run. The same comparison on the M4 Max (`-n auto`)
is faster on six suites, from 2.7% (langchain) to 11.6% (attrs), and 8.6%
slower on trio. Raw:
[`2026-12-30-linux-fork-pool-ab.json`, `2026-12-30-fork-pool-ab.json`](https://github.com/KovantAI/rstest/tree/main/corpus/bench-results).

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
  (55s, the length of the single ~55s test). Without the cache the first run is
  collection-ordered but sent in
  [small chunks](../concepts/scheduling.md#dispatch-order), which already
  spreads that file: 70.0s (60.0-70.9) at `-n 8`.
- **Against xdist `--dist worksteal`, the aiohttp gap narrows.**
  Worksteal lets an idle worker take queued tests from a busy one, so the
  slow file spreads out without any duration history. Measured the same day,
  same method, at `-n 8` (median of 5, min-max): xdist `--dist load` 160.0s
  (160.0-160.0), xdist `--dist worksteal` 73.0s (62.0-73.0), rstest warm
  55.4s (55.3-56.0). rstest is 24% ahead, not 2.9x, and worksteal's best run
  came within 11% of it. Parity was 100% for all three
  ([`2026-12-30-aiohttp-worksteal.json`, `2026-12-30-pandas-aiohttp-allauth-rich.json`](https://github.com/KovantAI/rstest/tree/main/corpus/bench-results)).
  Reproduce: `python3 corpus/bench.py --only aiohttp --sweep aiohttp
  --sweep-workers 8 --xdist --xdist-dist worksteal --repeat 5`.
- **pandas is controller-bound under xdist.** With 193,843 tests, xdist's
  controller (one Python process that receives every test report) is the
  busiest process in the run. A CPU-sampled run (3 runs per runner at
  `-n 8` after one untimed warm-up, psutil every 0.5s, recorded in
  [`2026-12-30-pandas-cpu.json`](https://github.com/KovantAI/rstest/tree/main/corpus/bench-results))
  shows it directly. Under xdist the controller was at 90% or more of a core
  in 74-77% of the samples and used 86-87 CPU-seconds in total, in runs of
  110-114s. Under rstest the Rust driver used 8 CPU-seconds, the workers were
  on a core for 81-83% of the wall, and the runs took 43-45s. The workers used
  280-292 CPU-seconds (xdist's: 336-337).
- **pandas under rstest.** At `-n 8` it runs in 43.6s (43.4-43.8), 2.5x faster
  than xdist. At `-n auto` it runs in 41.6s (29.3-42.5): one of those five runs
  used lazy collection (29.3s) and the other four full collection (40-43s).
  Lazy is faster because no worker collects all 193,843 tests, but it loses two
  of them, so rstest leaves it after one try (see
  [Lazy collection](../concepts/lazy-collection.md#the-compatibility-trade)).
  `--collect lazy` forces it if you accept that. (The 194s serial baseline is
  real, not estimated.[^pandas])
- **django-allauth at matched `-n`**: 4.9s against 8.8s. Its corpus policy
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
  [watch-mode](../guides/watch-mode.md#per-cycle-cost) rerun takes 150 ms at
  `-n 0` and 100 ms at `-n 2` from the detected save to the result (median of
  10), on top of the 300 ms save debounce
  ([`2026-12-30-watch-cycle.json`](https://github.com/KovantAI/rstest/tree/main/corpus/bench-results)).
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
