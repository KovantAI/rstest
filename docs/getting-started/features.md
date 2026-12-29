# Features

Everything pytest does (via a vendored pytest core), plus:

!!! tip "New here? Start with three"
    `rstest` (parallel by default), `rstest --doctor` (why the suite is slow),
    and `rstest --watch` (reruns on save). Evaluating a switch?
    See [`rstest try`](evaluating.md#try-it-first). The tables below cover
    the main features; the [CLI reference](../reference/cli.md) documents
    each flag.

## Day one

| Feature | Flag / API | Notes |
|---|---|---|
| Parallel by default | `-n auto` (default) | logical cores, capped for small suites ([how](run-your-suite.md#controlling-parallelism)); `-n 0` = single-worker mode, one pytest session |
| Flaky handling | `--reruns N`, `@pytest.mark.flaky`, `--only-rerun` | failed-then-passed = flaky (green run, counted, listed); crash-aware. Works at any `-n`: at `-n 0/1`, `--reruns` runs a one-worker pool instead of single-worker mode |
| Quarantine | `--quarantine FILE`, `--auto-quarantine[=N]` (on by default) | listed tests, and tests the run history shows flipping pass/fail 3+ times, fail without reddening the run; capped by `--auto-quarantine-max` so a broken environment stays red ([Flaky tests](../guides/flaky-tests.md)) |
| Monorepo mode | `rstest` at the repo root, `[tool.rstest] projects` | runs every package under its own pytest config, sharing one worker budget, with one merged exit code; the root must have no pytest config of its own ([Monorepos](../guides/monorepo.md)) |
| Suite diagnostics | `--doctor`, `--doctor-json` | wait-bound tests, parallel floor, fixture hotspots, slowest files |
| Watch mode | `--watch` | targeted reruns on save via the import graph |
| Failure reruns cache | `--lf`, `--ff` | merged across workers |
| Global fail-fast | `-x`, `--maxfail=N` | coordinated across all workers |
| Serial escape hatch | `@pytest.mark.serial` | exclusive, after the parallel phase |
| Migration check | `try`, `migrate-check` | `try` runs pytest vs `rstest -n auto` and prints the "should I switch?" verdict; `migrate-check` classifies parallel-only failures |

## Advanced / CI

| Feature | Flag / API | Notes |
|---|---|---|
| Duration-aware scheduling | `--dist load` (default) | duration cache runs slowest tests first; module locality preserved |
| Collection strategy | `--collect full/lazy` (default: auto) | auto picks [lazy](../concepts/lazy-collection.md) for large warm-cache parallel runs: each file is collected once and stays on one worker unless it is well over an even share; `full` everywhere else |
| Affinity modes | `--dist loadfile/loadscope/loadgroup` | file, fixture-scope, or `xdist_group` affinity (xdist-compatible) |
| Broadcast mode | `--dist each` | every worker runs the full suite (xdist `--dist=each`) on the same interpreter, for repeat-run validation; outcomes keyed [`[gwN]`](../concepts/glossary.md#worker-id) |
| Crash recovery | automatic | crashed test reported failed; worker respawns; run completes |
| Flaky report | `rstest flaky` | ranks tests that flip between pass and fail, with trend and the auto-quarantine set; `--json` for dashboards |
| History dashboard | `rstest report` | self-contained HTML across recorded runs: failing and flaky tests per run, test time per run, flaky ranking, slowest tests, drift |
| Test dossier | `rstest explain NODEID` | one test's timing, flakes, outcome strip, the commits between its last pass and first failure, and whether the environment changed |
| What changed since green | `rstest since-green`, automatic on a red run | commits, interpreter, package and environment changes since the last full run that exited 0 ([guide](../guides/since-green.md#what-changed-since-green)) |
| Stress new tests | `--stress-new N` | reruns the tests that are new or edited in the diff N times and fails the run if any of them flakes ([Flaky tests](../guides/flaky-tests.md#keep-new-flakes-out-stress-new)) |
| Duration regression gate | `--durations-regress RATIO` | fails the run when a test got slower than its history median (or last time) beyond its usual noise ([Catching slowdowns](../guides/slowdowns.md)) |
| Live status footer | automatic on a terminal | per-worker current test + elapsed, progress + ETA |
| Output styles | `--output dots/verbose/bar/github/json` (+ `gitlab/buildkite/teamcity/azure/tap`; see [CLI](../reference/cli.md)) | `bar` (the TTY default) = pytest-sugar-style per-test lines, inline failures, progress bar; works under the parallel pool. `github` emits CI annotations; `json` is a live NDJSON event stream. With no `--output` set, single-worker mode prints pytest's own terminal output instead |
| Smart selection | `--changed[=REV]` | run only tests affected by changed files |
| Coverage | `--cov`, `--cov-report`, `--cov-fail-under` | pytest-cov (install it in your project), combined across workers; see [Coverage](../guides/coverage.md) |
| Per-test timeout | `--timeout SECS`, `@pytest.mark.timeout` | interrupts the test in-process with a traceback; no pytest-timeout needed |
| Hang watchdog | `--worker-timeout SECS` | kills + replaces a worker stuck on one test |
| Project config | `[tool.rstest]` in pyproject | committed defaults for `-n`, `--dist`, `--reruns`, `--reruns-only-known-flaky`, `--worker-timeout`, `--collect`, output, monorepo `projects`, `order`, the quarantine settings, `deadline`, the leak gate, `shared-fixtures` and `network-allow` ([keys](../reference/cli.md#configuration-file)) |
| Worker attribution | automatic | `[gwN]` on `-v` lines and failure headers |
| Failures by cause | automatic | failures sharing an exception, message and project frame print as one cause above the summary; one CI annotation per cause; `failure_groups` in `--report-json` |
| Network report | `--doctor`, `[tool.rstest] network-allow` | lists every test that connects outside loopback and the host it reached; pair with pytest-socket to fail them |
| JUnit XML | `--junitxml` | rendered from merged results; flaky tests flagged via property |
| Machine-readable results | `--report-json` | per-test outcome snapshot |
| HTML report | `--html` | self-contained merged report; works in parallel (replaces pytest-html) |

Everything else (fixtures, parametrize, marks, conftest, plugins, ini
config, the rest of the pytest flag surface) behaves as pytest because it
*is* pytest underneath. In parallel, session fixtures run
[once per worker](../guides/parallel-safety.md#session-scoped-fixtures-duplicate),
as under pytest-xdist. See [Compatibility](../concepts/compatibility.md).
