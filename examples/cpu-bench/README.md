# Example: CPU-bound worker scaling

A small, self-contained suite that is **purely CPU-bound**: no sleeps, no
network, no files, and the same result on every run. It answers one question
with measured numbers: how does wall time scale with `-n` when every test is
real compute, under rstest and under pytest-xdist at the same worker count?

The wait-bound counterpart (cold vs warm duration cache) is
[`examples/ci-bench`](../ci-bench).

## The suite

- `tests/test_compute_*.py`: 64 pure-Python tests (a prime sieve, an n-body
  integration, a longest-common-subsequence table), each about 0.25 s, about
  15 s serial. Pure Python on purpose: no BLAS thread pools blur the curve.
  Every test does the same work, so no single long test caps the scaling.
- `tests/test_blas.py`, marked `blas` and excluded by default: 32 numpy matmul
  and solve tests (three 3000x3000 float64 matrices each, about 216 MB). Used
  only for the memory model and the worker x thread grid. Needs numpy.

## Run it

From this directory, in a venv with `pytest`, `pytest-xdist` and the rstest
wheel (plus `psutil` and `numpy` for `--memory` / `--grid`):

```bash
python measure.py --workers 1,2,4,8,10,14 --repeat 5      # worker sweep
python measure.py --memory -m blas --workers 1,2,4,8,14   # memory per -n
python measure.py --grid --workers 1,2,4,10,14 --threads 1,2,4,unset
```

`RSTEST=/path/to/rstest` and `PYTHON=/path/to/venv/python` point at a specific
build and interpreter. Every mode does one untimed warm-up, then reports the
median of `--repeat` runs with the min-max spread, diffs every run's per-test
outcomes against the serial pytest baseline, and writes `results.json`.

The [CPU bench workflow](../../.github/workflows/example-bench.yml) runs the
sweep weekly on a GitHub `ubuntu-latest` runner (`-n 1,2,4`) and posts the
table to the job summary. Shared runners are noisy: treat those numbers as a
reproducibility check, not a headline.

## Measured result

Apple M4 Max (10 performance + 4 efficiency cores, 14 logical CPUs), 36 GB,
macOS 26.6.1, AC power, CPython 3.13.13, pytest 9.2.0, pytest-xdist 3.8.0.
Median of 5 runs after 1 untimed warm-up, min-max in parentheses; rstest
warm. Every run: 100% per-test outcome parity with the serial pytest baseline.

All three blocks: rstest 0.18.0, 2026-12-30,
1-minute load 2.83 (sweep), 2.62 (memory) and 2.75 (grid) at the start. That is
above the tool's 2.0 guard, so treat gaps inside a few percent as noise.

### Worker sweep

pytest serial: 15.01 s (14.95-15.12).

| -n | rstest (s) | speedup | efficiency | xdist (s) | speedup | efficiency |
|---|---|---|---|---|---|---|
| 1 | 15.16 (15.13-15.24) | 0.99x | 99% | 15.14 (15.13-15.30) | 0.99x | 99% |
| 2 | **7.83** (7.80-7.84) | 1.92x | 96% | 7.95 (7.94-8.04) | 1.89x | 94% |
| 4 | **4.05** (4.02-4.07) | 3.71x | 93% | 4.18 (4.17-4.20) | 3.59x | 90% |
| 8 | **2.19** (2.15-2.20) | 6.85x | 86% | 2.39 (2.37-2.40) | 6.28x | 79% |
| 10 | **1.96** (1.96-1.97) | 7.66x | 77% | 2.17 (2.17-2.18) | 6.92x | 69% |
| 14 | **1.71** (1.69-1.73) | 8.78x | 63% | 1.99 (1.99-2.00) | 7.54x | 54% |

Commands: `python -m pytest -q tests` (serial), `python -m pytest -q -n N tests`
(xdist), `rstest -n N -q tests`.

Reading it:

- Speedup tracks `-n` closely up to 4 and stays high to 8, for both runners.
- Past the 10 performance cores the curve flattens: the 4 extra workers land on
  efficiency cores. On this machine, CPU-bound suites gain **up to the
  performance-core count**, not the logical CPU count.
- Part of the flattening is this suite's size, not the runner: 64 tests of
  about 0.25 s split unevenly past `-n 8` (at `-n 14` the busiest worker still
  runs 5 tests, a 1.25 s floor before any start-up cost). A longer suite of the
  same shape flattens later.
- rstest is ahead of xdist at every `-n` from 2 with no overlap in the
  spreads: 2% at `-n 2`, rising to 14% at `-n 14`. At `-n 1` the spreads
  overlap. On a suite this short that gap is mostly per-run overhead (worker
  start-up and dispatch), so expect it to shrink as a share of wall time on
  longer suites.

### Memory

Peak RSS, median of 3 sampled runs. "Largest process" is exact
(`getrusage`); "whole tree" is the sum over the driver and every worker,
sampled every 100 ms with psutil.

No-op suite (the cost of a worker before any test code):

| | per worker | driver / controller |
|---|---|---|
| rstest | 39 MiB | ~12 MiB (Rust orchestrator) |
| pytest-xdist | 38 MiB | ~38 MiB (a full Python process) |

`blas` suite (about 216 MB of arrays per test), in MiB:

| -n | rstest largest process | rstest whole tree | xdist whole tree |
|---|---|---|---|
| 1 | 416 | 430 | 452 |
| 2 | 417 | 844 | 866 |
| 4 | 416 | 1,671 | 1,695 |
| 8 | 417 | 3,337 | 3,359 |
| 14 | 417 | 5,685 | 4,344 |

The tree peak is driver + N x per-worker peak (8 x 417 = 3,336). With 32 short
tests over 14 workers the workers' peaks can stop coinciding: in this run they
did under xdist (4,344) but not under rstest (5,685). So N x per-worker peak is
the upper bound, reached whenever all workers are busy at once, which is the
normal case for a long suite. Size `-n` against it.

### Worker x BLAS-thread grid

The `blas` tests, rstest, thread cap set in `OMP_NUM_THREADS`,
`OPENBLAS_NUM_THREADS`, `MKL_NUM_THREADS` and `VECLIB_MAXIMUM_THREADS` (numpy
on macOS arm64 uses Accelerate, which reads only the last one). Wall seconds:

| -n | 1 thread | 2 | 4 | unset |
|---|---|---|---|---|
| 1 | 13.10 (13.04-13.23) | 7.49 (7.36-7.54) | 7.56 (7.42-7.64) | 7.45 (7.38-7.79) |
| 2 | 7.25 (7.22-7.30) | 6.38 (6.14-6.49) | 6.44 (6.32-6.50) | 6.44 (6.42-6.67) |
| 4 | 5.75 (5.73-5.82) | 5.20 (5.19-5.23) | 5.21 (5.17-5.30) | 5.23 (5.14-5.29) |
| 10 | 5.26 (4.99-5.27) | 5.20 (5.16-5.24) | 4.98 (4.95-5.10) | 5.09 (5.05-5.14) |
| 14 | 5.69 (5.43-5.74) | 5.32 (5.26-5.37) | 5.29 (5.27-5.32) | 5.32 (5.18-5.38) |

No test changed outcome in any cell (these tests compare with a tolerance, so
this does not rule out a tight `==` flipping; see
[Numeric determinism](../../docs/guides/parallel-safety.md#numeric-determinism-ml-numerics-suites)).

Reading it (Accelerate, this machine):

- **Below the core count, library threads help.** At `-n 1` a one-thread cap
  takes 13.1 s against 7.5 s unset; at `-n 4`, 5.8 s against 5.2 s.
- **At or past the core count, the cap barely matters, or one thread is
  slower.** At `-n 10` the columns sit within about 6% of each other. At
  `-n 14` one thread was the slowest cell (5.7 s against 5.3 s unset). No
  oversubscription penalty showed up for leaving it unset.
- **So one thread per worker is not a free default.** It costs time at low
  `-n` and bought nothing at high `-n` here.
- This is Accelerate, whose threads the OS schedules onto shared matrix units.
  OpenBLAS (numpy's Linux wheels) and MKL run their own spinning thread pools
  and can behave differently: the CI workflow runs the same grid on Linux for
  that data point. Measure your own stack with `--grid` before pinning.
- Past about 4 workers this suite barely scales (13.1 s at `-n 1`, 5.0 s best): the
  matrix units and memory bandwidth are shared, so more processes don't add
  throughput. BLAS-heavy suites gain less from `-n` than pure-Python ones.
