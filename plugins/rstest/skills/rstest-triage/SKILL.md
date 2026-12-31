---
name: rstest-triage
description: >-
  Triage test failures on a suite that already runs on rstest: CI
  went red but tests pass locally, a test fails only in parallel or only after
  another test (polluter, order dependence), a flake keeps coming back, a run
  hangs or a worker crashes, CI broke with nothing in the diff to explain it,
  or the team needs a flaky-test policy (reruns, quarantine, auto-quarantine,
  flakes.json). Drives rstest replay, bisect, audit, explain, flaky and
  since-green. Use whenever the user has an rstest failure to explain or fix,
  mentions a replay journal or latest.json, or asks why a test was
  quarantined, why a failing test didn't fail the run, or why it only fails on
  CI or in parallel, even without naming a command. Not for first-time
  migration from pytest or speed tuning (use migrate-to-rstest), or a test
  that also fails on its own under plain pytest.
---

# Triage rstest failures

rstest owns dispatch (which worker runs which test, in what order), so unlike
pytest-xdist it can record a schedule, pin it back, and reason about ordering.
That makes most "only fails sometimes" problems reproducible. The job here is
to pick the right tool for what the user actually has, get to a reproduction,
name the cause, and recommend a fix that removes the problem rather than one
that only hides it.

Exact flags, exit codes and gotchas for every command are in
`references/commands.md`. Read it before running a command you haven't used
in this session: several have sharp edges (argument placement, `=` for seeds,
options that are refused) that cost a round trip if you guess.

## Step 1: classify before reaching for tools

Ask, or find out, one thing first: **does the test fail on its own at `-n 0`?**

```console
$ rstest -n 0 "tests/test_x.py::test_y"
```

- **Fails alone** → a plain bug or an environment gap. No rstest tool will
  explain it better than the traceback. Debug it as an ordinary test failure.
- **Passes alone** → the failure depends on context: what ran before it, what
  ran next to it, or machine load. Continue.

This matters because every tool below assumes the test is correct in isolation.
Running `bisect` on a test that fails alone just reports "not order-dependent"
after spending runs to find out.

## Step 2: pick the tool by what the user has

If the rstest MCP server is connected (tools named `run`, `explain`, `flaky`,
`bisect`, `replay` from server `rstest`), call those instead of the matching
commands below: they return the JSON results directly, so there is no terminal
output to parse. `run` returns only the failures, with `failure_groups` and
`collect_error_reprs` when present; pass `doctor: true` for the `--doctor`
analysis. The commands with no tool (`audit`, `--shuffle`, `since-green`,
`--timeout`) still run in the shell.

| The user has... | Start with | Why |
|---|---|---|
| A red CI run that passes locally | `rstest replay --journal <latest.json>` | Pins the exact per-worker assignment and order CI used; recreating it by hand is guesswork |
| One victim test that fails after others | `rstest bisect <nodeid>` | Delta-debugs the predecessor set at `-n 0` down to the minimal polluter(s), prints a repro command |
| "Which of our tests aren't parallel-safe?" | `rstest audit` (add `--audit-repeat 5` for races) | Sweeps the suite in parallel (at least two workers) against a serial oracle, classifies each parallel-only failure, emits a paste-ready `serial` block |
| A suspicion of order dependence, no victim yet | `rstest --shuffle` | A seeded random order flushes it out; the printed seed reproduces it |
| "Is this test flaky, and how often?" | `rstest explain <nodeid>` | Reads the caches (duration, flake/fail counts, recent outcome strip, the commit it broke at, coverage) without running anything |
| A test flakes on timeouts, 429s or connection errors | `rstest --doctor` (NETWORK ACCESS), then pytest-socket (`-- --allow-hosts=127.0.0.1,...`) | Names every test that calls a real service and the host it reached; pytest-socket then fails new ones |
| "Dozens of tests failed at once" | the run's "failures by cause" block (or `failure_groups` in `--report-json`) | Groups failures by exception, message and the project line they went through: one broken helper, fixture or service shows as one cause |
| "CI went red but nothing in our diff explains it" | `rstest since-green` (a red run also prints it on stderr) | Lists the commits, interpreter, package and environment changes since the last full run that exited 0: a transitive dependency bump names itself |
| "Which of our tests are flaky? Is it getting worse?" | `rstest flaky` | Ranks every test that flipped between pass and fail from the run history, with trend and which ones the next run auto-quarantines |
| A hang (run never finishes, or a worker stalls) | `--timeout SECS` on the command line, plus `--deadline` and `--stream-json` | Fails the stuck test in-process with a traceback at the stuck line and arms a backstop; `--deadline` ends the run with its report and journal before CI kills the job, and the stream names the test even if the job is killed. See "Hangs" in `references/commands.md` |
| A crashed worker | the run's own report | rstest names the test that was running, the worker's exit code or signal, and its last stderr lines |

The usual chain for a CI-only failure is **replay → find the polluter → fix**:
replay reproduces the failure locally, the failing test becomes the victim, a
bisect names the polluter, and the fix goes into the polluter or the victim's
setup. Which bisect to use depends on where the polluter sits (next
paragraph).

**Which bisect.** `rstest bisect` first runs every test that collects
*before* the victim, then, if that passes, every other test including the ones
that collect *after* it, so it also finds a polluter the CI scheduler happened
to run first. When you have a journal, the bundled script is often quicker and
closer to CI: it searches only the tests that ran before the victim on its
worker, in their recorded order:

```console
$ python <skill-dir>/scripts/journal_bisect.py latest.json "tests/test_report.py::test_totals"
worker gw1: 6 test(s) ran before tests/test_report.py::test_totals
minimal polluter set (2 runs):
  tests/test_zz_debug.py::test_enable_debug
reproduce:
  .venv/bin/rstest -n 0 -q -p no:randomly tests/test_zz_debug.py::test_enable_debug tests/test_report.py::test_totals
```

The repro line starts with the rstest it found: the project's `.venv` first,
then `PATH` (or `--rstest PATH`).

It runs `rstest -n 0` on shrinking subsets of that worker's predecessors, in
their recorded order, and prints the minimal set plus a repro command (`--list`
prints the full ordered command without running anything). When neither
`rstest bisect` nor the worker's own order reproduces it, the cause is
concurrency or load
(two workers sharing a port, file or database, or a timing assertion). Then go
to `audit` or the discriminator runs in `references/commands.md`.

## Step 3: fix, then stopgap only if needed

Prefer the fix that removes the cause. Offer the stopgap when the user can't
change the test now, and say which one it is.

| Cause | Fix | Stopgap |
|---|---|---|
| Polluter leaks state (module global, env var, un-undone monkeypatch, `warnings` filter, registry) | Make the polluter restore state, or give the victim an autouse fixture that resets it | `--dist loadfile` if the pair shares a file |
| Shared resource between workers (fixed port, fixed path, one DB name) | Ephemeral port (`bind 0`), `tmp_path`, per-worker names from `worker_id` | `@pytest.mark.serial`, or `xdist_group` + `--dist loadgroup` |
| Timing assertion missed under load | Mock the clock, assert behavior instead of elapsed time | `-n` lower, or `@pytest.mark.serial` |
| Genuine nondeterminism (race, unseeded random) | Make it deterministic | `--reruns 2`, then quarantine if it persists |

Two judgment calls that come up often:

- **Don't quarantine an order dependency.** It has a deterministic fix, and
  quarantine only hides it while the polluter keeps breaking other tests.
  Quarantine is for real nondeterminism the team has decided to tolerate while
  it's tracked.
- **`@pytest.mark.serial` is a stopgap, not a fix.** It runs the test alone
  after the parallel phase, which caps parallelism. `audit`'s paste-ready block
  is convenient; still name the real fix next to it.

## Step 4: flaky-test policy (when the user asks for one)

The four controls form a lifecycle, and mixing them up is the common mistake:

1. `--reruns N` rescues a flake within one run and records it in
   `.rstest_cache/flakes.json`.
2. `--reruns-only-known-flaky` spends the rerun budget only on tests that
   history already marks flaky, so a mass failure (one broken import failing
   50 tests) fails fast instead of retrying 50 times. It **spends** history but
   never **builds** it, so pair it with a separate learning run (plain
   `--reruns`, nightly or pre-merge) and persist `.rstest_cache` in CI.
3. `--quarantine quarantine.txt` (or `[tool.rstest] quarantine =
   "quarantine.txt"`) demotes failures of listed tests to a non-fatal
   `quarantined` outcome. The file is committed, so each entry should carry a
   comment linking its tracking issue (a whole-line `#` comment, or a
   trailing one after whitespace: `test_a  # JIRA-1`) and a deadline
   (`test_a until=2027-03-31  # JIRA-1`: its failures count again after that
   day). New failures outside
   the list still fail the run.
4. `--auto-quarantine` is **on by default**: every run quarantines the tests
   whose run history (`.rstest_cache/history.msgpack`) flipped between pass
   and fail 3+ times (a failure right after a pass on the same clean commit
   and environment, or a pass only on rerun), and prints that set on stderr. A test that broke and stays broken
   flips once and still fails. `--auto-quarantine-max` (default 5%) is a
   safety cap: when more auto-quarantined tests fail than that share of the
   run, none of them is quarantined, since the environment is the likelier
   cause. `--auto-quarantine=0` (or `auto-quarantine = 0` in
   `[tool.rstest]`) turns it off.

When a user asks why a failing test didn't fail the run, look for the
`--auto-quarantine:` line on stderr and run `rstest explain <nodeid>` for the
outcome strip that put it there. The auto set can't tell real nondeterminism
from an order dependency, so check for a polluter (`bisect`) before treating
an auto-quarantined test as plain flaky.

Recommend persisting `.rstest_cache` across CI runs (or `--cache-pull
--cache-push`, which carries the run history between shards and runners)
whenever flake history matters; without it, `explain`, `--reruns-only-known-flaky` and
`--auto-quarantine` have nothing to read on CI.

To retry only transient errors, filter by error: `--only-rerun REGEX` applies
to every rerun in the run, and `@pytest.mark.flaky(reruns=N, only_rerun=...)`
to one test. The marker sets a per-test budget on its own, with or without a
global `--reruns`; it also takes `rerun_except=`, `reruns_delay=` and
`condition=`.

To stop new flakes at the door, add `--stress-new 20` to the PR job: it reruns
the tests that are new or edited in the diff 20 more times, in shuffled order,
and fails the run if any of them ever fails. An edited fixture, helper or
`conftest.py` stresses nothing. In CI it needs the PR base commit in the clone
(`fetch-depth: 0`).

## Report back

Tell the user, in order: how you classified it (Step 1), the command that
reproduced it and its output, the named cause (polluter nodeid, shared
resource, timing), the recommended fix as a diff, and the stopgap if one
applies. Ask before editing tests, conftest or CI config; in a non-interactive
run, apply the upstream fix and say so.
