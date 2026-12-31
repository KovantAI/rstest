# Triage commands: exact behavior and gotchas

Everything here is checked against rstest's CLI. The full reference lives in
the project docs (`docs/reference/cli-commands.md`, `docs/reference/cli.md`,
`docs/guides/flaky-tests.md`); this file is the subset that matters while
triaging.

## Contents
- replay
- bisect
- audit
- explain
- flaky
- since-green
- report
- --shuffle
- Hangs: --timeout, --worker-timeout, --deadline, --stream-json
- Flaky controls: --reruns, --reruns-only-known-flaky, --quarantine, --auto-quarantine, --stress-new
- Manual discriminator runs

---

## replay

```console
$ rstest replay                                  # most recent local run
$ rstest replay <run-uid>                        # a specific journaled run
$ rstest replay --journal ./latest.json          # a downloaded CI journal
$ rstest replay --journal ci.json --python .venv/bin/python
```

- **What gets journaled.** Every parallel run (`-n >= 2`) writes
  `.rstest_cache/replay/<run-uid>.json` (last 10 kept) plus `latest.json`.
  Lazy-collection and `--shard` runs journal too; a shard's journal holds
  that shard's tests, so replay it without `--shard`. For a sharded CI run,
  `rstest replay --ci <run> --leg shard-K` picks the failing shard.
  **Not journaled:** `-n 0`/`-n 1`, `--dist each`.
- **CI side.** Upload `.rstest_cache/replay/latest.json` as an artifact on
  failure (`if: failure()`, `include-hidden-files: true`,
  `if-no-files-found: ignore`). Without `include-hidden-files` the upload
  silently skips `.rstest_cache`. The journal keys on
  nodeid, so it survives the hop to another machine.
- **Session args come from the journal**, not the command line (paths, `-k`,
  `-m`, plugins), and are printed as `rstest: replay: args: ...`. They go to
  pytest as-is, so only replay journals from runs you trust.
- **What's pinned:** worker count, each worker's exact nodeids and order.
  Work-stealing and reruns are off. `--lf`/`--sw` recorded in the args are
  dropped with a warning; `--ff`/`--nf` stay.
- **Determinism is per worker.** Worker-local order is exact, which is what
  state-pollution flakes depend on. Cross-worker interleaving is still timing
  dependent, so a true race between workers reproduces only best-effort.
- **Drift.** If the suite changed since the journal, replay prints a drift
  note, runs what still matches, and reports how many recorded tests no longer
  collect.
- Replay writes no journal and does not touch the duration or flake caches,
  so repeating it while debugging is harmless.
- **Exit:** the replayed run's own code; a missing/unreadable journal exits
  `1` with an `Error:` line.

## bisect

```console
$ rstest bisect "tests/test_report.py::test_totals"
$ rstest bisect "tests/test_report.py::test_totals" -- -o log_level=DEBUG
$ rstest bisect "tests/test_report.py::test_totals" --bisect-json out.json
```

- Runs entirely at `-n 0`: it isolates **ordering**, not concurrency.
- Steps: (1) run the victim alone; if it fails, it's a plain bug and bisect
  stops. (2) Run it after all preceding tests in collection order. (3) If
  that passes, run it after every other test, including the ones that collect
  after it, so a polluter that collects later (but ran first on a CI worker)
  is still found. If that passes too, bisect says the failure "does not
  reproduce from test order" (likely concurrency; use `audit`). (4) ddmin
  over the reproducing set to a 1-minimal set; handles single polluters and
  interacting pairs.
- With a replay journal, `scripts/journal_bisect.py` searches only the tests
  that ran before the victim on its CI worker, in their recorded order: a
  smaller set, closer to what CI did.
- Prints the culprit(s) and a minimal repro command
  (`rstest -n 0 <culprit...> <victim>`), relative to the current directory.
- Bounded to about 80 child runs; at the ceiling it reports the smallest set
  found, which may not be fully minimal.
- Disables pytest-randomly, lifts `-x`/`--maxfail`, uses a private empty
  pytest cache (so `--lf`/`--ff` do nothing), and turns rstest's reruns off.
  To bisect a failure that appears only in one shuffled order, reorder
  explicitly instead.
- **Refused (exit 2):** `--nf` or `--sw` in the options; any test path or
  nodeid after `--`; test paths inside ini `addopts` or `PYTEST_ADDOPTS`
  (clear with `-- -o addopts="<options only>"`).
- **Exit:** `0` culprit found, `1` not order-dependent, `2` nodeid not in the
  suite, a selection after `--`, or an error.

## audit

```console
$ rstest audit
$ rstest audit --audit-repeat 5 --audit-json audit.json
```

- Runs the suite in parallel on at least two workers (N times with
  `--audit-repeat`), diffs against the `-n 0` oracle, and classifies each
  parallel-only failure: ISOLATION / CO-LOCATION, WALL-CLOCK /
  LOAD-SENSITIVE, ORDER DEPENDENCY, CONCURRENT RACE, INTRINSIC FLAKE, or
  pre-existing.
- Emits a paste-ready `conftest.py` block marking the ISOLATION /
  CO-LOCATION, WALL-CLOCK / LOAD-SENSITIVE and CONCURRENT RACE tests
  `@pytest.mark.serial`. If
  `conftest.py` already defines `pytest_collection_modifyitems`, paste only
  the `_RSTEST_SERIAL` set and add the loop to the existing hook; a second
  definition silently replaces the first.
- ORDER DEPENDENCY tests are listed separately with a `--dist loadfile`
  recommendation, because serial would run them apart from the tests they
  depend on. Intrinsic flakes and inconclusive tests are also separate.
- A test flaky in every mode can still pass all serial runs by chance and be
  listed as a serial candidate. Raise `--audit-repeat` when in doubt.
- **Exit:** non-zero on any parallel-only failure (gates CI); pre-existing
  failures don't fail it; `2` for a refused dispatch or an audit error.

`audit` vs `migrate-check`: `migrate-check` is the onboarding preflight
(unstable ids first, verbose classification, bisects polluting files for the
first 3 victims). `audit` is the recurring fix loop for a suite already on
rstest.

## explain

```console
$ rstest explain "tests/test_api.py::test_login"
$ rstest explain "tests/test_api.py::test_login" --json
```

- Reads only `.rstest_cache/` (plus `git log` for suspect commits), runs
  nothing, needs no interpreter.
- Shows last duration, flake/fail counts with last-event age, last-green
  outcome, the coverage footprint (needs a prior `--cov-context=test` run),
  and the run history: the last 50 outcomes as a strip (`✓` passed, `~`
  passed on rerun, `✗` failed, `-` skipped), call-time median and p95, the
  commit it last passed at, the commit its current failing streak began at,
  the commits in between (`history.suspect_commits`, from `git log`; `null`
  when this clone lacks them, so `git fetch` and retry), and whether the
  environment changed across the break (`history.env_changed`: a changed
  environment means a dependency bump only when `last_pass_commit` and
  `first_fail_commit` are the same commit and neither ends in `-dirty`; an
  empty `suspect_commits` also covers uncommitted edits and an older
  checkout), and its flip count
  with whether the next run auto-quarantines it
  (`history.auto_quarantined_next_run`).
- Unknown nodeid: human mode exits `1` with substring suggestions; `--json`
  exits `0` with `"found": false`.
- On a fresh CI runner the caches are empty unless `.rstest_cache` is
  persisted; run `explain` where the history lives.

## flaky

```console
$ rstest flaky                # top 20 tests by flips, as a table
$ rstest flaky --top 0 --json # every flipping test, for a dashboard
```

- Suite-wide view of `.rstest_cache/history.msgpack`; runs nothing, needs no
  interpreter, exits `0`.
- Lists tests with at least one flip (a pass only on rerun, or a failure
  right after a pass on the same clean commit in the same environment), ranked by flips. Columns: flips, trend, the last 20
  outcomes, flaky and failed counts, age of the last flip, and
  `[auto-quarantined]` for tests the next run will quarantine.
- Trend: `failing` = last 3 results all failed (it broke, stop treating it
  as flaky); `worse` / `better` = the newer half of the history has 2+ more /
  fewer flips than the older half; else `steady`.
- Use it to answer "which tests are flaky?" or to review the auto-quarantine
  set; then `explain` one test, and `bisect` it before calling it flaky.

## report

```console
$ rstest report                    # .rstest_cache/report.html
$ rstest report --out history.html
```

- One self-contained HTML page over the run history, nothing run: failing
  and flaky tests per run, test time per run, the flaky ranking, slowest
  tests, duration drift, every run. Hand it to the user when they want the
  trend rather than one test (`explain`) or a list (`flaky`).

## since-green

```console
$ rstest since-green          # what changed since the last green run
$ rstest since-green --json
```

- Every full run that exits 0 on a clean git tree (not `-k`, a sub-path, a nodeid, `--lf`,
  `--changed`, `--shard`, ...) records its commit, interpreter version, installed
  third-party packages and a few env vars (`PYTEST_ADDOPTS`, `PYTHONPATH`,
  `PYTHONHASHSEED`, `PYTHONWARNINGS`, `PYTHONUTF8`, `TZ`, `LANG`, `LC_ALL`) in
  `.rstest_cache/green_env.json`. A run with failing tests prints the diff on
  stderr when anything changed. Sharded CI: with `--cache-push` /
  `--cache-pull`, a run counts as green once every shard of the commit was
  green, and the pull brings that snapshot in.
- "nothing: same commit, interpreter, packages and environment" means the
  cause is in the tests or what they call: go to `explain`, `flaky`, `bisect`.
- Packages changed and no commits: a dependency bump. Pin it or fix the
  incompatibility. Not the same as the `--since-green` flag (test selection).

## --shuffle

```console
$ rstest --shuffle                   # random seed, printed
$ rstest --shuffle=1234 -n 2 --dist loadfile   # reproduce a failing order
```

- The seed must be attached with `=`: `--shuffle 42` is a bare `--shuffle`
  plus a test path `42`.
- Needs the parallel pool with full collection: `-n 0`/`-n 1`,
  `--collect lazy` and `--dist each` are refused. Auto collection never picks
  lazy under `--shuffle`, so the default is fine.
- In `load` mode the shuffle replaces duration ordering; affinity modes
  shuffle group order and keep in-group order.

## Hangs: --timeout, --worker-timeout, --deadline, --stream-json

- **Without any of these, a hung run tells you nothing.** Dots only print
  when a test finishes. At CI's job time limit, rstest writes its report and
  replay journal only if the cancel signal reaches it with a few seconds to
  spare; killed outright, it writes nothing and there is nothing to replay.
- `--timeout SECS` fails a test whose **call** phase runs longer than SECS,
  interrupted in-process so the traceback points at the stuck line.
  `@pytest.mark.timeout(N)` overrides per test. It also arms a watchdog at
  3 × timeout + 10 s that kills the worker for code that never returns to
  Python **and for hangs in fixture setup or teardown**, which the in-process
  timer does not cover.
- **`--timeout` is command line (or marker) only.** It is not a
  `[tool.rstest]` key: `timeout = N` there is warned about as unknown and
  ignored. `addopts` is not read for rstest's own flags either.
- `--worker-timeout SECS` (off by default; also `[tool.rstest] worker-timeout`)
  kills a worker stuck on one test in any phase; the test is reported failed,
  and a replacement worker joins. It replaces the per-test watchdog limits, so
  set it above the longest `@pytest.mark.timeout`. No traceback, but the
  failure names the test.
- `--deadline DURATION` (`90s`, `25m`, `1h`; also `[tool.rstest] deadline`)
  bounds the whole run, hangs outside a test included. When it passes, rstest
  names each test still running, reports it failed, writes the summary, replay
  journal, `--junitxml` and `--report-json`, and exits 2. Set it a few minutes
  under the CI job's limit. Not with `--watch`.
- `--stream-json FILE` writes each test phase report as it happens, flushed
  line by line, so it survives the job being killed. Upload it with
  `if: always()`. A test with a `setup` report and no `teardown` report hung
  in its call or teardown. A test that hangs in fixture **setup** writes no
  record at all. The stream still shows which worker went quiet (its last
  event stops early); the `--worker-timeout` failure line or the
  `faulthandler_timeout` dump below names the test itself. pytest's `faulthandler_timeout = N` (ini) also
  dumps every thread's stack while the test is still stuck.
- Once a run with `--timeout` finishes, its journal includes the test that
  hung, so `replay` works as usual. `replay` does not accept `--timeout`; set
  `[tool.rstest] worker-timeout` so replays are bounded too.
- Put a CI step timeout (`timeout-minutes`) well under the job limit as the
  last resort.
- A fixed-port fixture that deadlocks across workers is the classic CI-only
  hang: fix with an ephemeral port or a per-worker name from `worker_id`.

## Flaky controls

- `--reruns N`: retries a failure up to N times; fail-then-pass is `flaky`
  (green run, counted, listed, flagged in JUnit and report-json).
  `@pytest.mark.flaky(reruns=3)` (or positional `flaky(3)`) sets a per-test
  budget, honored at every `-n`, `-n 0` included; `condition=False` turns it
  off. `--only-rerun REGEX` (repeatable) limits retries to failures whose
  error text matches.
- The marker also takes `only_rerun` and `rerun_except` (a regex, an exception
  class, or a list), matched against `Type: message`, and `reruns_delay`
  (seconds before a rerun). A global `--only-rerun` applies on top.
- `--stress-new N`: after the run, reruns the tests that passed and are new or
  edited in the diff N more times, each round a fresh process in shuffled
  order; exits 1 if any ever fails and prints that round's traceback. The first
  failing round's journal is kept for `rstest replay <run-id>`. Edited
  fixtures, helpers and `conftest.py` stress nothing. The diff base is the
  `--changed=REV` one, else the PR base in CI (needs `fetch-depth: 0`), else
  `HEAD`. Costs about N times startup plus those tests' time.
- `-x` / `--maxfail` count a test only once its reruns are used up, and don't
  count a quarantined test. The exception: once more auto-quarantined tests have
  failed than `--auto-quarantine-max` allows, those failures count.
- The marker works without a global `--reruns`: a marked test that recovers
  on retry counts as `flaky` and the run exits 0.
- History: every run (except `--dist each` and `replay`) merges into
  `.rstest_cache/flakes.json` (`flaky`, `failed`, `last_epoch`). Entries age
  out after 90 days without events (`RSTEST_FLAKE_RETENTION_DAYS`, `0` keeps
  forever). Local edit loops count as `failed`, so read `flaky` as the flake
  signal.
- `--reruns-only-known-flaky`: reruns only tests with `flaky > 0` history
  (or an explicit `@pytest.mark.flaky`). A hard-failure-only record doesn't
  qualify. It never learns new flakes; pair it with a learning run.
- `--quarantine FILE`: one nodeid or `*` glob per line, `#` comments on
  their own line or trailing after whitespace (`test_a  # JIRA-1`; a `#`
  glued to the nodeid, as in `test_b[#1]`, stays part of it). End an entry
  with `until=YYYY-MM-DD` to expire it after that day (UTC); an expired test
  is not auto-quarantined either. Full parallel runs warn about entries that
  match no test. Also a
  `[tool.rstest] quarantine = "path"` key, resolved against the
  pyproject's dir; the flag wins. A matching **failure** becomes
  `quarantined` (traceback still printed, JUnit has no `<failure>`); a run
  whose only failures are quarantined exits `0`; failures outside the list
  still exit `1`.
- `--auto-quarantine[=N]`: on by default, N=3. Quarantines tests whose
  `.rstest_cache/history.msgpack` series has N+ flips (a failure right after
  a pass on the same commit with no uncommitted edits and the same env, or a `flaky` pass); the
  set is printed on stderr at run start.
  Steadily failing tests flip once and are never caught. `=0` turns it off.
  Attach N with `=` (`--auto-quarantine 5` is a usage error, exit `2`).
  `--auto-quarantine-max PCT` (default 5): if more auto-quarantined tests
  fail than PCT% of the run's tests (at least one), none of them is
  quarantined and the run warns about a broken environment. `[tool.rstest]`
  keys: `auto-quarantine`, `auto-quarantine-max`. The set releases itself as
  flips age out of the last `RSTEST_HISTORY_RUNS` runs (default 50).

## Manual discriminator runs

When a quick classification is enough, or `audit` is too slow for the suite:

```console
$ rstest -n 0 "path/to/test.py::test_x"   # passes? the test itself is fine
$ rstest --dist loadfile                  # passes? order dependency
$ rstest -n 2                             # passes? load sensitivity
```

Order dependencies want `loadfile` or a refactor; load sensitivity wants
`serial` or a clock mock; failing at `-n 0` too is a plain bug.
