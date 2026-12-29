# Plugins

How rstest loads your installed pytest plugins, which ones are tested, and which behave differently under the parallel pool.

## How loading works

rstest workers run a vendored pytest core, and plugins load against it
through the standard `pytest11` entry points: the same mechanism pytest
uses. Class identity holds: rstest depends on the real
[pluggy](https://github.com/pytest-dev/pluggy), and the vendored core's
classes live at their usual `_pytest.*` import paths, so plugins that
`isinstance`-check or import internals find what they expect. No plugin
re-installation, configuration, or porting.

Plugin command-line flags forward like any pytest flag, except the
[few flag names rstest owns](../reference/cli.md#shadowed-flags) (such as
`--timeout` and `--reruns`): on the command line rstest takes those and the
plugin never sees them. Put such a flag after `--` to hand it to the plugin
instead, and note that rstest does not read its own flags from `addopts`
([details](migrate-from-pytest.md#addopts-and-pytest_addopts)). Plugin ini
options are read normally.

Because plugins load into the vendored core, each plugin's own code must
support pytest 9, and a `pytest<9` install pin has no effect at runtime (rstest
warns about such pins); see
[Plugin versions vs the vendored core](../concepts/compatibility.md#plugin-versions-vs-the-vendored-core).

!!! tip "Looking for a specific plugin?"
    See the [top-100 plugin compatibility matrix](../reference/top-100-plugins.md),
    covering how the 100 most-downloaded plugins behave under the pool, each marked
    verified (`V`) or inferred (`i`), and
    [Plugins exercised by the corpus](../reference/corpus-plugins.md), the
    runtime inventory of plugins real suites load and pass under rstest.

## Exercised continuously

These load and pass per-test outcome parity against pytest baselines in
rstest's compatibility battery, on real suites:

- pytest-django ([SQLite only so far](../reference/corpus-plugins.md#what-pytest-djangos-evidence-covers))
- pytest-asyncio
- pytest-aiohttp
- hypothesis
- pytest-mock
- pytest-cov (see [Coverage](coverage.md))

## Special-cased

- **pytest-xdist**: neutralized inside workers (rstest owns parallelism);
  its hookspecs stay importable for plugins that implement them. Of the
  controller-side hooks, `pytest_configure_node`, `pytest_testnodeready`,
  and `pytest_testnodedown` are emulated (called). The rest
  (`pytest_xdist_make_scheduler`, `pytest_xdist_auto_num_workers`,
  `pytest_xdist_newgateway`, `pytest_xdist_setupnodes`,
  `pytest_xdist_node_collection_finished`, `pytest_handlecrashitem`) are
  never called: scheduling and crash handling are the Rust orchestrator's
  job and are not extensible from Python. See [Hook coverage](#hook-coverage).
- **pytest-reportportal**: with `--reportportal` at `-n ≥ 2`, rstest starts
  a [controller session](#live-controller-pytest-reportportal) before the pool
  that owns the launch and the plugin's `pytest_configure_node`.
- **pytest-pytestrail**: with `--pytestrail` at `-n ≥ 2`, the same session
  creates and closes the one TestRail run, and a steps case stays on one
  worker ([details](#pytest-pytestrail)).
- **pytest-rerunfailures**: inside pool workers rstest
  [unregisters the plugin](../concepts/xdist-hooks.md#when-self-provisioning-cant-apply-pytest-rerunfailures)
  and handles reruns itself, crash-aware, honoring `@mark.flaky`. rstest's `--reruns` fire at every worker count, including
  `-n 0/1`. At `-n 0` with no `--reruns` the plugin keeps its own behavior.

## Tested compatibility

The common plugin stack and other ecosystem plugins, tiered with the
same verdicts as the top-100 matrix: **✅ Works** = correct in parallel;
**🟦 Native** = works, but rstest has a built-in that replaces it;
**⚠️ Caveat** = works with a stated limitation; **🔶 `-n 0`** = run
single-worker for this plugin's feature; **➖ N/A** =
parallelism does not apply: the plugin is unaffected by it (assertion,
fixture or format helpers) or, like pytest-xdist, is neutralized because
rstest is the parallel runner.

The **V/i** column matches the top-100 matrix: **V** = runtime-verified (an
e2e gate or a corpus suite loads the plugin under the parallel pool, or the
plugin's own test suite passes the
[plugin sweep](../reference/top-100-plugins.md#plugin-sweep)),
**V\*** = partly verified (the note says which part), **i** = inferred from
the plugin's design with no automated check yet, so confirm an **i** row with
one `-n 0` and one `-n auto` run on your own suite.

For the broader picture (the 100 most-downloaded plugins, each with a
verified/inferred marker), see the
[top-100 compatibility matrix](../reference/top-100-plugins.md).

| Plugin | Tier | V/i | Note |
|---|---|---|---|
| pytest-django | ✅ Works | V\* | per-worker test DB suffixed by `workerid`. [Verified on SQLite only](../reference/corpus-plugins.md#what-pytest-djangos-evidence-covers) |
| pytest-asyncio | ✅ Works | V | per-test event loop; rstest provides the worker context it sniffs |
| hypothesis | ✅ Works | V | property-based per worker. Known gap: the shared `.hypothesis` example DB is untested past `-n 8`; see [known gaps](../concepts/compatibility.md#known-gaps) for the per-worker-DB mitigation |
| pytest-cov | 🟦 Native | V | rstest combines coverage across workers via native `--cov`. Pass `--cov` on the rstest command line: from `addopts` alone a parallel run writes no report. See [Coverage](coverage.md) |
| pytest-mock | ✅ Works | V | per-test `mocker` fixture |
| pytest-timeout | 🟦 Native | V | rstest's own [`--timeout`](../reference/cli.md#-timeout-secs) and `@pytest.mark.timeout` replace it; see [pytest-timeout](#pytest-timeout) before removing it |
| pytest-env | ✅ Works | V | env vars are set by its `pytest_load_initial_conftests` hook, which runs in every worker session |
| pytest-socket | ✅ Works | V | loads under the pool in two corpus suites; `--allow-hosts` blocking gated at `-n 2` (`--disable-socket` not yet exercised) |
| pytest-forked | ⚠️ Caveat | V | Broken on pytest 9.2 up to 1.7.5 (every forked test fails with `EXITED with status 3`, under plain pytest too); needs the release carrying [pytest-forked#112](https://github.com/pytest-dev/pytest-forked/pull/112). Once fixed: `--forked` (after `--`) or `@pytest.mark.forked` runs each test in a forked child inside the worker: module state can't leak between tests, and a crashing child fails only its test (counted failed, as in pytest). Unix only. Use it as a stopgap for an ISOLATION finding, or for a test that segfaults |
| pytest-repeat | ✅ Works | V | `@mark.repeat(N)` expands at collection, so the copies are ordinary items that distribute across workers |
| freezegun | ✅ Works | V | in-process time freezing is per-worker (the freezegun, aiohttp, itsdangerous, langchain and python-dateutil corpus suites load it in parallel). The pytest-freezer and pytest-freezegun wrappers use the same model but are not gated (i). Keep `now()` out of parametrize IDs unless every worker computes the same string (see [unstable parametrize IDs](../concepts/compatibility.md#unstable-parametrize-ids)) |
| pytest-benchmark | ⚠️ Caveat | V | with a measuring flag (`--benchmark-only`, `--benchmark-json`, ...) benchmark tests run alone on one worker after the parallel phase and the table prints in the run's summary; without one it stays auto-disabled. `--benchmark-compare-fail` fails the run at any `-n` |
| pytest-order | ✅ Works | V | the ordered tests run as one chain on one worker, in the plugin's order, under every `--dist` mode (one chain per module or class with `--order-scope`; a `before=`/`after=` mark pulls in the test it names). Order relative to unmarked tests (`last` after everything else) holds only at `-n 0`. Chain members are not rerun. pytest-ordering works the same way |
| pytest-randomly | ✅ Works | V | rstest supplies one shared seed; see [below](#plugins-that-expect-an-xdist-controller) |
| pytest-random-order | ✅ Works | V | rstest supplies one shared seed; global order follows rstest's dispatch. See [below](#plugins-that-expect-an-xdist-controller) |
| pytest-mypy | ✅ Works | V | each worker type-checks its own subset; see [below](#plugins-that-expect-an-xdist-controller) |
| pytest-rerunfailures | 🟦 Native | V | unregistered inside pool workers; rstest owns reruns (`--reruns`, `--only-rerun`, `@mark.flaky(reruns=N)`, see [Special-cased](#special-cased)). The mark's budget, `condition`, `only_rerun`, `rerun_except` and `reruns_delay` are honored ([Flaky tests](flaky-tests.md#detect-reruns)). A `--reruns` in `addopts` works at `-n 0` but does nothing in the pool (rstest warns) |
| pytest-html | ✅ Works | V | its report covers the whole suite at every worker count: under the pool the workers' reports are [replayed into one controller-side session](#report-plugins-under-the-pool). A command-line `--html` is rstest's native report; pytest-html's own takes `--html` from `addopts` or after `--` |
| pytest-sugar | 🔶 `-n 0` | V | terminal rendering is **not painted at `-n ≥ 2`**: rstest owns the terminal. Non-visual behavior is unaffected. Under the pool, use `--output bar` (the default on a live terminal at `-n ≥ 2`), rstest's parallel equivalent; run at `-n 0` for sugar's own rendering |
| pytest-xdist | ➖ N/A | V | neutralized inside workers: rstest is the parallel runner and xdist's options parse but stay inert. Keep it installed while a conftest implements its hooks ([Controller-side hooks](migrate-from-xdist.md#controller-side-hooks)) |

### Plugins that expect an xdist controller

The recurring fault line: plugins that read xdist-**controller**-injected
`workerinput` keys would crash under a pool with no controller to supply
them, so rstest closes these per plugin.

**Derivable keys are synthesized in each worker**, as one run-level value
every worker agrees on:

- **pytest-randomly** gets `randomly_seed`, derived from the run uid. To
  reproduce a run's order, pass `--randomly-seed=<n>` (it wins over the
  synthesized key), or pin the run uid with `RSTEST_RUN_UID=<hex>` (the
  seed is that hex value's low 32 bits).
- **pytest-random-order** reads `workerinput["random_order_seed"]` whenever
  `workerinput` exists, even with reordering off (the default). rstest seeds
  that key with the plugin's own `default:` prefix, so order is untouched
  unless you pass `--random-order[-bucket|-seed]`, and an explicit
  `--random-order-seed=<n>` is honored. Global execution order still follows
  rstest's duration-first dispatch, so use `-n 0` or native `--shuffle` for
  a strict end-to-end shuffle.

**Controller-service keys are handled by each worker acting as its own
controller:**

- **pytest-mypy** is handed a unique per-worker
  `mypy_config_stash_serialized` cache path. mypy runs lazily on the first
  mypy item in each worker, so each worker type-checks its own subset and
  errors surface the same at `-n auto` and `-n 0`. If the path can't be
  provisioned, the plugin is unregistered (run mypy at `-n 0`).
- **pytest-retry** starts its own report server per worker
  ([how](../concepts/xdist-hooks.md#numprocesses-visibility)).
- **pytest-rerunfailures** is unregistered; rstest owns reruns instead
  ([how](../concepts/xdist-hooks.md#when-self-provisioning-cant-apply-pytest-rerunfailures)).

#### Live controller: pytest-reportportal

pytest-reportportal starts one launch on the xdist controller and hands it to
each worker through `pytest_configure_node` (`workerinput["py_test_service"]`).
Without a controller every worker stopped with `KeyError: 'py_test_service'`.
With `--reportportal` at `-n ≥ 2` (on the command line, after `--`, or in
`addopts`), rstest starts a controller session before the pool, as xdist does:

```console
$ rstest -n auto -- --reportportal
```

1. The session runs `pytest_configure` and `pytest_sessionstart` with no
   `workerinput`, so the plugin starts the launch.
2. It runs the plugin's `pytest_configure_node` once per worker and passes
   the keys it sets to that worker before its `pytest_configure`.
3. The workers report their tests into that launch.
4. After the run, the session's `pytest_sessionfinish` finishes the launch.

When report plugins are on as well, the same session replays their reports
([below](#report-plugins-under-the-pool)). pytest-pytestrail gets the same
session ([next](#pytest-pytestrail)). If the controller session fails
before the pool starts (a usage error, say), rstest warns and the workers
start without its keys. A launch that cannot start (ReportPortal
unreachable) fails the workers with the plugin's `KeyError`, as under xdist.

#### pytest-pytestrail

pytest-pytestrail has no xdist support: every process that configures it
creates its own TestRail run (`--tr-project-id`) and closes it at the end
(`--tr-close-on-complete`), and a steps case
(`pytestrail.steps_case(...).step(N)`) is sent by the process that ran its
last step, with only the steps that process ran. Under xdist that means one
run per worker plus an empty one, results spread over them, and runs closed
while other workers still report into them.

With `--pytestrail` (or ini `pytestrail = true`) at `-n ≥ 2`, rstest starts
the same controller session:

- It creates the one run. Every worker reports into it; with
  `--tr-test-run` they all report into that run.
- It closes the run once, after every worker finished.
- All steps of a steps case run on one worker, in step order, so the case
  is sent once with every step.

Don't pass `-q`: the plugin loads the run's case IDs in
`pytest_report_header`, which pytest skips under `-q`, so every test is
deselected. Plain pytest behaves the same way.

Where a plugin is risky, rstest also ships a native equivalent:
[`--shuffle`](../reference/cli.md#-shuffleseed) (≈pytest-randomly),
`--reruns`/`--only-rerun` (≈pytest-rerunfailures), `--timeout` and
`--worker-timeout` (≈pytest-timeout).

## pytest-timeout

rstest has a built-in [`--timeout`](../reference/cli.md#-timeout-secs) and
honors `@pytest.mark.timeout` itself at every worker count, even without
`--timeout`. The plugin's ini `timeout =` still fires in both modes, so with
the plugin installed a marked test gets two SIGALRM timers (rstest's is
installed last, so its `Timeout` error is the one you see), and a
command-line `--timeout` never reaches the plugin. Pick one: uninstall
pytest-timeout, or disable it with `-p no:timeout`.

**Before you uninstall it, move the ini setting.** Without the plugin, an ini
`timeout = N` is dropped (pytest warns `Unknown config option: timeout`) and
`addopts = --timeout N` is a usage error (`unrecognized arguments`), because
rstest does not read its own flags from `addopts`, and `[tool.rstest]` has no
timeout key. The working path is `rstest --timeout N` on the command line (CI
script, Makefile).

**Options with no equivalent.** The plugin's `timeout_method`,
`timeout_func_only` and `session_timeout` are dropped the same way: rstest's
timeout always covers the call phase only and always uses a signal. To bound
the whole run, use [`--deadline`](../reference/cli.md#-deadline-duration) in
place of `session_timeout`.

**Windows.** `--timeout` and `@pytest.mark.timeout` cannot interrupt the test
in-process there; only the per-test
[hang watchdog](../concepts/crash-handling.md#hung-tests-worker-timeout)
applies ([Running on Windows: timeouts](windows.md#timeouts)). The same
watchdog, or an explicit `--worker-timeout`, is the backstop for C-extension
deadlocks on any platform.

## HTML & aggregated reporting under parallelism

You do **not** have to choose between parallel speed and a report. rstest
writes its own merged reports at every worker count, and report plugins that
write from the xdist controller (pytest-html, pytest-json-report, ...) get
their whole-suite file too ([below](#report-plugins-under-the-pool)).

The reason this works: `--junitxml` and `--report-json` are **intercepted by
rstest and rendered from merged results**, not forwarded to per-worker
sessions (which would clobber a shared file). Both are whole-suite documents
at any worker count, `-n 0` through `-n auto`.

### JUnit XML: for CI dashboards (native, parallel)

Most CI report surfaces (GitHub Actions test summaries, GitLab, Jenkins,
Buildkite) consume JUnit XML. `--junitxml` gives you one merged file
straight from the parallel run:

```console
$ rstest -n auto --junitxml results.xml
```

One file, all workers merged, pytest classname conventions. Flaky passes
(green after `--reruns`) carry `<property name="flaky" value="true"/>` so
dashboards track them without parsing anything else. This is the preferred
path when your goal is CI-visible results, not a standalone HTML page.

### HTML: from `--report-json` (parallel run, no rerun)

When you specifically want an HTML artifact for contributors, generate it
from the parallel run's [`--report-json`](../reference/report-json.md)
snapshot, the full merged per-test outcome document:

```console
$ rstest -n auto --report-json results.json      # fast parallel run
$ python render_report.py results.json report.html   # cheap, no tests run
```

The report generator is a few lines over the stable schema. The
`meta.counts` block is the terminal summary line verbatim (never re-derive
it by walking `tests`), and each test carries its phase outcomes,
`duration`, and `longrepr` on failure:

```python
# render_report.py
import html, json, sys

doc = json.load(open(sys.argv[1]))
c = doc["meta"]["counts"]
rows = []
for nodeid, t in sorted(doc["tests"].items()):
    if "failed" in (t.get("setup"), t.get("teardown")):
        outcome = "error"  # counted under meta.counts.errors, as pytest does
    else:
        outcome = t.get("call", t.get("setup", "skipped"))  # skipped tests have no call phase
    detail = html.escape(t.get("longrepr", t.get("skip_reason", "")))[:2000]
    rows.append(
        f"<tr class={outcome!r}><td>{html.escape(nodeid)}</td>"
        f"<td>{outcome}</td><td>{t.get('duration', 0):.4f}s</td>"
        f"<td><pre>{detail}</pre></td></tr>"
    )
open(sys.argv[2], "w").write(
    f"<h1>{c['passed']} passed, {c['failed']} failed, {c['errors']} errors, "
    f"{c['skipped']} skipped "
    f"({doc['meta']['duration_seconds']:.1f}s, {doc['meta']['workers']} workers)</h1>"
    "<table><tr><th>test</th><th>outcome</th><th>time</th><th>detail</th></tr>"
    + "".join(rows)
    + "</table>"
)
```

This keeps the parallel wall-time win: the only extra cost is parsing a
JSON file. Style it however your contributors expect; the schema is
versioned (`meta.schema`) and increment-only, so the script won't silently
break on upgrade.

### Report plugins under the pool

pytest-html, pytest-json-report, pytest-json-ctrf, pytest-reportlog,
pytest-md, pytest-nunit, pytest-csv and pytest-azurepipelines build one file
from the reports an xdist controller receives, and write nothing on a worker.
rstest has no Python controller, so under the pool each worker spools those
reports (test reports, failed collections, recorded warnings). Once the
workers exit, rstest runs one more pytest session with the same arguments:
it collects nothing, feeds the spooled reports to the plugins' hooks, and has
no `workerinput`, so every plugin takes its controller branch and writes the
whole suite:

```console
$ rstest -n auto --json-report --json-report-file=report.json
$ rstest -n auto -- --html=report.html   # pytest-html's own layout
```

The `--` matters for pytest-html only: on the command line `--html` is
rstest's own merged report, so `rstest --html report.html` never reaches the
plugin. An `--html` in `addopts` reaches it too.

What the plugins see matches what xdist's controller hands them:

- A test whose worker crashed shows as failed, with rstest's crash message.
- With `--reruns`, each failed attempt before the last is a `rerun`, as
  pytest-rerunfailures reports it.
- Per-test extras the plugin attaches on the worker (pytest-html's `extras`,
  pytest-json-report's metadata, pytest-csv's columns) ride the report.
- The session runs no tests, so `session.items` is empty; a plugin that
  counts collected items from it (pytest-html's "N tests took") reads 0.
- Under `--shard`, each job writes its shard's file, as with xdist.

pytest-profiling (`--profile`, `--profile-svg`) uses the same session: workers
write the per-test `.prof` files to `prof/gwN/`, and the replay combines them
into one `prof/combined.prof`, svg and table. A file left unreadable by a
killed worker is skipped with a warning.

Under Azure Pipelines (`TF_BUILD` set) the replay also runs with no report
flag, for pytest-azurepipelines' `##vso` lines. The session's own output
(each plugin's "generated ... file" line) follows rstest's summary, on stderr
under `--output json` or `tap`. It loads your conftests like any session, so
a conftest `pytest_sessionstart` / `pytest_sessionfinish` runs once more
there, as it does on xdist's controller. It never changes rstest's exit code.

## Checking an unlisted plugin

The lists above aren't exhaustive: your suite likely runs plugins not named
here. Probe one yourself in a minute:

1. Run a slice of your suite at **`-n 0`** to establish that the plugin works
   at all under rstest's vendored core.
2. Run the same slice at **`-n 2`**. If it now crashes (commonly a
   `KeyError` on a `workerinput` key at `pytest_configure`), the plugin
   depends on an xdist-controller-injected value rstest doesn't set: run it at
   `-n 0` or find a native equivalent.
3. If it runs but results look wrong (ordering, benchmark timings, a report
   file not written), it's likely order- or terminal-sensitive: see the
   caveat tiers above for the pattern.

`rstest try` is a fast first pass: it runs your suite under pytest and
under `rstest -n auto` and flags outcome differences, plugins included. It
also lists any installed plugin or conftest that expects an xdist controller.
To get that list on a normal run, pass
[`--warn-on-dead-master-path`](../reference/cli.md#-warn-on-dead-master-path):
it reads the plugin code, so it catches the crash (step 2) and the silent
no-op (below) before you run anything at `-n 2`.

Maintain a plugin? Run
[`rstest plugin-check`](../reference/cli-commands.md#plugin-check) in its repo:
it runs the plugin's own test suite under pytest and under the pool and prints
the plugin's row for the [top-100 table](../reference/top-100-plugins.md).
Tests that use `pytester` (inline or subprocess) work under the pool.

## Hook coverage

rstest runs a real [pluggy](https://github.com/pytest-dev/pluggy) inside each
worker, so **every conftest/plugin hook runs per-worker** exactly as in pytest.
The exceptions are hooks whose result depends on there being a single
coordinating process, because rstest's coordinator is the Rust orchestrator,
not a Python controller. This table is the precise contract at `-n ≥ 2`:

| Hook | Behavior at `-n ≥ 2` | Why |
|---|---|---|
| `pytest_configure` / `pytest_unconfigure` | Runs per worker | Standard per-session hook |
| `pytest_collection_modifyitems` | Deselection honored; **your order is only a starting point** | Dispatch starts from your order, but cached slow tests (1s or more) go first and tests on different workers run concurrently: use `-n 0` or an affinity [`--dist`](../reference/cli.md) mode to preserve order ([xdist hooks](../concepts/xdist-hooks.md)) |
| `pytest_terminal_summary` | Runs per worker; what a plugin or conftest writes is printed in the run's summary, where pytest puts it (one section per worker, identical sections once) | Worker stdout is not the terminal: each section is sent to the orchestrator. Output printed at `pytest_sessionfinish` (pytest-codspeed's table) comes through the same way |
| Other terminal painting (live per-test output, a repainted summary) | Runs per worker, **output not shown** | rstest owns the terminal; use `-n 0` when you want a plugin's own rendering |
| `pytest_runtest_protocol` (custom replacements) | Runs, but interplay with dispatch only exercised for the plugins listed above | Dispatch owns `nextitem`/phase streaming: report surprises |
| `pytest_configure_node` | Emulated (called) per worker | xdist controller-side hook: [xdist hooks](../concepts/xdist-hooks.md) |
| `pytest_testnodeready` / `pytest_testnodedown` | Emulated; `testnodedown` for a crashed worker runs on a *survivor* | Best-effort, weaker than xdist |
| `pytest_xdist_make_scheduler` | Not emulated (never called) | Scheduling lives in Rust, not extensible from Python |
| `pytest_xdist_auto_num_workers` | Not emulated (never called) | Worker count is rstest's decision |
| `pytest_xdist_newgateway` | Not emulated (never called) | No execnet gateways |
| `pytest_xdist_setupnodes` | Not emulated (never called) | No controller node setup |
| `pytest_xdist_node_collection_finished` | Not emulated (never called) | No controller collection phase |
| `pytest_handlecrashitem` | Not emulated (never called) | Crash handling lives in Rust |
| `pytest_xdist_rsyncstart` / `pytest_xdist_rsyncfinish` | Not emulated (never called) | No rsync to remote gateways |
| `pytest_xdist_getremotemodule` | Not emulated (never called) | No remote execnet workers |

### The silent-no-op class

One failure mode is worth generalizing, because it hits a whole *category* of
plugins. A plugin that
decides "am I the xdist controller?" with `not hasattr(config, "workerinput")` will
**silently do nothing** under the rstest pool: every rstest worker carries a
`workerinput`, so the controller-only branch never fires, and nothing crashes to
tell you.

The report plugins rstest knows are replayed after the run
([above](#report-plugins-under-the-pool)), so their files are whole. Any
other plugin or conftest that does its work only on the controller goes dark
under the pool: rstest has no Python controller, the Rust orchestrator owns
the merge, and workers are isolated sessions.

Rule of thumb: if a plugin's job is to *aggregate across workers from the
controller* and it is not in the replayed list, assume it needs `-n 0` until
proven otherwise. rstest ships native, merged-from-the-orchestrator
equivalents for the common jobs (`--junitxml`, `--report-json`, `--cov`,
native `--html`), which are whole-suite documents at any worker count.

For plugins and conftests, pass
[`--warn-on-dead-master-path`](../reference/cli.md#-warn-on-dead-master-path)
(or run `rstest try`, which turns it on): it reads their code for a
controller-only branch that does real work and names each one.

### Self-audit: catch a silent no-op in your own plugins

The danger of this class is that nothing errors: a home-grown reporter or
aggregator just stops producing its artifact at `-n ≥ 2`. You can flush it
out mechanically: run the **same slice** at `-n 0` and at `-n 2`, each into
its own empty directory, then diff the *files each run produced*. Anything a
plugin writes at `-n 0` but not at `-n 2` (or writes empty) is a silent
no-op.

```bash
#!/usr/bin/env bash
# silent-noop-audit.sh: flag plugin artifacts that vanish under the pool.
# Usage: ./silent-noop-audit.sh tests/some_slice
set -euo pipefail
slice="${1:-tests}"

audit() {                      # $1 = worker count, $2 = output dir
  rm -rf "$2"; mkdir -p "$2"
  # -p no:cacheprovider keeps .pytest_cache out of the diff; rstest still
  # writes .rstest_cache, so find skips it. Add your plugin's output flags
  # here if it needs one (e.g. --html "$2/report.html").
  ( cd "$2" && rstest -n "$1" -p no:cacheprovider "$OLDPWD/$slice" >stdout.log 2>&1 ) || true
  ( cd "$2" && find . -type f ! -empty ! -path './.rstest_cache/*' | sort ) >"$2.files"
}

audit 0 audit-n0
audit 2 audit-n2

echo "== files present at -n 0 but MISSING or EMPTY at -n 2 (silent no-op suspects) =="
comm -23 audit-n0.files audit-n2.files

echo "== plugin lines in -n 0 stdout absent from -n 2 stdout (terminal-owned output) =="
diff <(grep -v '^$' audit-n0/stdout.log) <(grep -v '^$' audit-n2/stdout.log) | grep '^<' || true
```

Read the two lists:

- **A file in the first list**: a plugin wrote it serially and not under the
  pool. That's the silent no-op.
  Move that report to a `-n 0`/`-n 1` pass, or switch to a native
  merged-from-orchestrator artifact (`--html`, `--junitxml`, `--report-json`).
- **Lines in the second list** are usually just terminal-painting plugins
  (rstest owns the terminal), which is expected and not a bug, *unless* a line
  represents a data side effect the plugin only performs on the controller. If
  so, treat it like the first list.

One caveat the diff can't see: a plugin that writes the *same path* at both
worker counts but with **less** in it at `-n 2` (e.g. only one worker's
share). For those, compare sizes or contents of the shared artifact, not
just its presence. When in doubt, the fallback is unchanged:
generate that artifact at `-n 0`.

## Known limits

- Plugins that *render the terminal* (pytest-sugar, pytest-rich and
  similar progress UIs) don't paint at `-n ≥ 2`: rstest owns the
  terminal. Their non-visual behavior is unaffected; use `-n 0` when you
  specifically want their rendering.
- Plugins registering custom `pytest_runtest_protocol` replacements run,
  but interplay with rstest's item dispatch is only exercised for the
  plugins listed above. Report surprises.
