# CLI subcommands

These commands don't run your suite as a normal test run. Each is given as
the first argument (`rstest try`); a path literally named after one is
disambiguated with `rstest ./try` or `rstest -- try` (when such a path exists,
a bare `rstest try` still runs the subcommand and warns). rstest's own options
and value-less pytest switches may also come before it (`rstest -q try`,
`rstest --python 3.12 migrate-check`). A subcommand name after a test path
or a pytest option's value (`rstest -k foo try`) is a usage error that says
to put the subcommand first, unless a file or directory of that name exists. `try`,
`migrate-check`, `audit`, `bisect` and `replay` (and `xdist-removal-check`
with `--xdist-trial`) do run pytest sessions, but as their
own analysis, not as a normal test run; so do `evaluate` and `plugin-check`. The flags that only apply to a
subcommand are documented with it; everything else is on
[CLI flags](cli.md).

```text
rstest <COMMAND> [OPTIONS]
```

After a subcommand, rstest accepts only that subcommand's own flags plus a
small shared set: `--python`, `--cache-remote`, `--cache-compact-threshold`
and the subcommands' JSON and tuning flags (`--migrate-check-json`,
`--migrate-allow`, `--xdist-removal-json`, `--xdist-trial`, `--audit-json`,
`--audit-repeat`, `--bisect-json`, `--plugin-check-json`). Any other run flag there, such as `-n` or
`--cache-push`, is a usage error (exit `2`): `rstest try --doctor` prints
`unexpected argument '--doctor' found`. `rstest <COMMAND> --help` lists
what each one accepts.

- **Adoption and parallel safety:** [`try`](#try), [`evaluate`](#evaluate), [`plugin-check`](#plugin-check), [`migrate-check`](#migrate-check), [`xdist-removal-check`](#xdist-removal-check), [`audit`](#audit), [`bisect <nodeid>`](#bisect-nodeid), [`replay`](#replay)
- **CI and the shared cache:** [`shard-verify`](#shard-verify), [`cache-compact`](#cache-compact)
- **Inspection and integrity:** [`explain`](#explain), [`flaky`](#flaky), [`report`](#report), [`since-green`](#since-green), [`verify-vendor`](#verify-vendor)
- **Agent skills:** [`install-skills`](#install-skills), [`mcp`](#mcp)

## Adoption and parallel safety

### `try`

The zero-config "should I switch?" proof. Runs your suite once under plain
`pytest` and once under `rstest -n auto`, then prints the only two things that
matter: whether the outcomes are **identical** (your real pytest against
`rstest -n auto`, so a difference is a parallel-safety issue or a parity gap) and how much **faster** rstest is, with a
rough CI-time saving. No config needed; flags such as `--python` are optional.

```console
$ rstest try
================= rstest try =================
  ✓ parity:  8337 tests — identical outcomes to pytest
  ⚡ speed:   pytest 1m36s  →  rstest 21.0s   (4.6× at -n auto = -n 8)
  💸 saves   1m15s per run — ≈ 52m30s over your last 30 days (42 commits ≈ CI runs)
================================================
  → drop-in ready: `rstest` is `pytest`, in parallel. Switch with confidence.
```

The speed line names the worker count `-n auto` resolved to for this suite
(`-n 1` when it ran single-worker). The `saves` line appears only when rstest
saved at least one second. In a git checkout it also projects the saving over
the last 30 days, counting each commit in that window as one CI run.

The rstest run has
[`--warn-on-dead-master-path`](cli.md#-warn-on-dead-master-path) on. When an
installed plugin or a conftest expects an xdist controller, the summary lists
it under `⚠ plugins that expect an xdist controller:` with what to do.

The pytest side runs with your own `addopts`. If they hold pytest-xdist's
`-n 4`, that run is a parallel xdist run, not a serial one, and the speed line
compares rstest with xdist.

Both runs cover the whole suite: `-x`/`--maxfail` from your args or `addopts`
is lifted on each side, since pytest would stop at the first failure while
rstest's other workers run on. The rstest run also has reruns off
(`[tool.rstest] reruns` included), so a failure pytest reports can't pass on a
retry and read as parity.

Parity needs something to compare. If either run hit a collection error, or
ran no tests at all (an empty directory, everything deselected), `try` gives
no verdict:

```console
================= rstest try =================
  ✗ could not compare: pytest hit 1 collection error (tests/test_bad.py)
================================================
```

Exit 0 when outcomes are identical, 1 when they differ (it then points you at
`migrate-check` to classify the differences, usually an unstable parametrize
id or a parallel-only failure), 2 when there was nothing to compare
(collection errors or no tests), it couldn't run pytest, rstest refused
to dispatch, or rstest hit an error (no usable interpreter, a failed spawn;
an `Error:` line on stderr says which). A pre-existing red pytest run is reported as such, not blamed on
rstest.

`try`, [`evaluate`](#evaluate) and [`plugin-check`](#plugin-check) need **pytest
installed on its own**. They run the baseline as `python -m pytest` with the same interpreter rstest uses (the
project's `.venv`, or whatever [`--python`](cli.md#-python-path-or-version)
selects), so pytest must be importable there. A `pytest` on `PATH` from pipx
or another environment doesn't count. If that baseline can't run (pytest
missing, or the suite doesn't collect), `try` exits 2; check with
`python -m pytest -q` in the same environment. rstest itself vendors its core,
so `migrate-check` and normal runs have no such requirement.

The baseline uses the pytest version installed in that environment. If it is
older than the vendored pytest 9.2.0 (for example a `pytest<9` pin), a
difference `try` reports may come from the pytest version rather than from
rstest; see [Upgrading to pytest 9](../guides/upgrade-to-pytest9.md).

### `evaluate`

The full adoption benchmark on your own suite, for a decision you share with
others. Where `try` compares serial pytest with one rstest run, `evaluate`
runs four legs and prints one markdown table:

1. pytest, serial: the baseline.
2. pytest-xdist `-n auto`, when `pytest-xdist` is importable in the project
   interpreter (otherwise the row reads `not installed`).
3. rstest `-n auto`, **cold**: a private, empty cache, as on a first run or in
   CI without a persisted `.rstest_cache`.
4. rstest `-n auto`, **warm**: the same cache again, now holding the cold
   run's durations, as on every run after the first.

```console
$ rstest evaluate > evaluate.md
rstest evaluate: 1/4 pytest (serial)…
rstest evaluate: 2/4 pytest-xdist (-n auto)…
rstest evaluate: 3/4 rstest (-n auto, cold)…
rstest evaluate: 4/4 rstest (-n auto, warm)…
$ cat evaluate.md
## rstest evaluate

| run | wall | vs pytest | parity vs pytest |
|---|---:|---:|---|
| pytest (serial) | 1m36s | 1.0× | baseline: 8337 tests |
| pytest-xdist -n auto | 26.4s | 3.6× | identical |
| rstest -n auto = -n 8, cold (no cache) | 24.8s | 3.9× | identical |
| rstest -n auto = -n 8, warm | 21.0s | 4.6× | identical |

rstest 0.18.0, Python 3.12.4, pytest 9.2.0, linux x86_64, 8 CPUs.
...
```

Progress goes to stderr and the report to stdout, so redirecting stdout
keeps only the report, ready to paste into a pull request or an issue.
Below the table: the versions and machine, the saving per run (warm against
pytest and, when it is slower, against pytest-xdist; in a git checkout also
over the last 30 days of commits), plugins that expect an xdist controller,
and a note when the pytest baseline was already red.

Each row's worker count is what `-n auto` resolved to for that run. Without
durations a small suite can resolve to `-n 1` cold and to more workers warm.

Parity is per test against the serial pytest run, as in `try`, with the same
rules: `-x`/`--maxfail` lifted, rstest reruns off. Arguments after
`evaluate` (`rstest evaluate -k slow tests/`) go to every leg. The project's
own `.rstest_cache` is neither read nor written. It costs all four runs.

Exit `0` when both rstest legs match pytest, `1` when either differs (then
run `migrate-check`), `2` when pytest couldn't run or had nothing to compare,
or an rstest leg produced no comparable run (the row says why). The xdist row
is reported but never sets the exit code.

### `plugin-check`

For plugin authors: run inside your plugin's repo to get its row in the
[top-100 compatibility table](top-100-plugins.md), from your plugin's own
test suite. It runs the suite up to three ways:

1. pytest, serial: the baseline.
2. rstest in a real pool of at least 2 workers.
3. rstest `-n 0`, only when the pool run differs from pytest.

```console
$ rstest plugin-check
rstest plugin-check: 1/3 pytest…
rstest plugin-check: 2/3 rstest -n 14…
rstest plugin-check: 3/3 rstest -n 0 skipped (pool identical to pytest)
| # | Plugin | ~Downloads | Verdict | V | Note |
|---|---|---|---|---|---|
| – | pytest-toyplug | – | ✅ Works | V | Own suite: 8 tests identical to pytest at -n 14 (rstest 0.15.0, Python 3.14.6, pytest 9.2.0). |
```

The verdict:

| Pool vs pytest | `-n 0` vs pytest | Verdict |
|---|---|---|
| identical | not run | ✅ Works |
| identical, but the plugin has code that runs only on an xdist controller, or paints the terminal | not run | ⚠️ Caveat |
| differs | identical | 🔶 `-n 0` |
| differs | differs | ❓ Differs serially |

The controller check is the
[`--warn-on-dead-master-path`](cli.md#-warn-on-dead-master-path) scan; only
a warning that names your plugin counts. ❓ Differs serially means a pytest
version difference or an rstest bug, so please file an issue. 🟦 Native and
➖ N/A are judgment calls `plugin-check` never makes.

A plugin paints the terminal when its package has a `TerminalReporter`
subclass (pytest-sugar, pytest-instafail) or a `pytest_report_teststatus`
hook. rstest draws the progress and results itself at `-n ≥ 2`, so that output
shows only at `-n 0`. `pytest_terminal_summary` doesn't count: rstest prints
what it writes at every worker count.

When the plugin adds a command-line flag that
[rstest also owns](cli.md#shadowed-flags), such as `--timeout`, the note names
it: rstest takes the flag before pytest sees it, so your users pass the
plugin's after `--`. That alone doesn't change the verdict.

The plugin is the distribution installed from this directory (so a
setup.py-only repo, or a checkout under another directory name, is still
found), else the one named by `[project].name` in `./pyproject.toml`, else
the directory name. Install the plugin in the interpreter rstest uses
(`pip install -e .`) so workers load its `pytest11` entry point; without one
rstest says so, and workers see the plugin only through your conftest or
pytester. With `PYTEST_DISABLE_PLUGIN_AUTOLOAD` set, neither pytest nor the
workers auto-load that entry point, so the plugin is tested only where the
suite loads it itself (`-p`, `pytest_plugins`); rstest prints a note. It
prints one too when the workers did not load the entry point for another
reason, such as `-p no:<name>` in `addopts`. Tests that use `pytester` work in both modes: `runpytest()` runs a
nested session inside the worker (with rstest's vendored pytest),
`runpytest_subprocess()` runs the interpreter's own pytest, and both inherit
`PYTEST_XDIST_WORKER`, as under xdist.

Parity uses the same rules as `try`: `-x`/`--maxfail` lifted, rstest reruns
off. Each leg gets an empty pytest cache directory, so a plugin that
remembers what passed last time (pytest-pylint) starts equal in all of them.
Arguments after `plugin-check` go to every leg. A pytest baseline that
was already red is still compared, with a note. Progress and notes go to
stderr and the table to stdout.

Exit `0` for ✅ Works, `1` for any other verdict, `2` with no verdict (a run
that didn't collect cleanly or ran no tests).

#### `--plugin-check-json <path>`

Write the result as a versioned JSON document (schema `1`):
`{meta, plugin: {name, version, entry_points[]}, verdict, legs[], dead_master[], row}`.
`verdict` is `works`, `caveat`, `n0` or `differs-serially`; each leg is
`{label, n, tests, wall, differ}` (`differ` absent for the baseline). With no
verdict the file is removed, so a CI gate never reads a stale result.
Field reference: [Plugin-check JSON](output-schemas.md#plugin-check).
Only read by the `plugin-check` subcommand; on its own it is ignored.

### `migrate-check`

Parallel-readiness preflight, not a test run. It works in two stages and
stops as early as it can.

**1. Collection stability.** It collects the suite **twice** and diffs the id
sets; ids present in only one collection are run-to-run unstable. It reports
each offending parametrize site, classified by why its id is unstable:

- **address / uuid**: a per-process value (a `repr()`-fallback id embedding
  `0x…`, or a uuid) that differs in every worker. Reported as **WILL bail**, a
  hard blocker.
- **time**: a timestamp or date in the id. A coarse one usually matches
  within a run but fails intermittently; a sub-second one differs every time.
  Reported as **may bail**.
- **UNSTABLE ORDER**: the same ids in a different order between the two
  collections (a `parametrize` over a `set`). Reported as **WILL bail**; in
  the JSON it is an `unstable_ids` entry with the `order` kind.

Why each class blocks the pool and how to fix it:
[Unstable parametrize ids](../concepts/compatibility.md#unstable-parametrize-ids).

If a WILL-bail id or order is found, it stops here: nothing runs in parallel
until collection is stable.

**2. Parallel classification.** Otherwise it **runs the suite in parallel**
and classifies every test that fails only under parallelism. The parallel
pass uses one worker per test file, up to your logical cores and never fewer
than two. It does not use `-n auto`: auto's duration-cache cap would put a
small suite, or any suite after one run, on a single worker, where nothing
runs concurrently. The discriminator reruns (`-n 0` twice and `--dist
loadfile`) are **scoped to the files containing failures**, so cost scales
with the number of failing files, not the suite size; a clean suite runs no
discriminators at all. When anything failed, one more `-n 0` run covers the
whole selection, as plain pytest runs it: a test that fails there was already
failing (for example polluted by a test in another file) and counts as NOT
PARALLEL-SPECIFIC, even though it passes with its own files alone. One
exception: with only one or two failing files the
`--dist loadfile` run covers the whole selection, because each worker is
handed two files to start with, so one or two files would run one after the
other on a single worker and a cross-file race would never show. A selection
of fewer than three files can't run two files at once under loadfile at all;
the check then prints a note that an ORDER DEPENDENCY verdict may also be two
tests of the same file racing. Each failure lands in one class:

| Class | Meaning | Fix it names |
|---|---|---|
| **NOT PARALLEL-SPECIFIC** | also fails at `-n 0` | a pre-existing bug or env gap; summarized, not a migration concern |
| **INTRINSIC FLAKE** | serial repeats disagree | flaky under any runner; fix the flake (`--reruns` only hides it) |
| **INCONCLUSIVE** | missing from a follow-up run (for example an unstable parametrize id), so there is no evidence either way; not counted as a pass | make the nodeid stable across collections |
| **ORDER DEPENDENCY** | passes serial and under `--dist loadfile`, fails under `load` | run with `--dist loadfile`, or fix the in-file coupling |
| **CONCURRENT RACE** | as ORDER DEPENDENCY, but the only test in its file: `loadfile` can't change a lone test's order, so it passed there only because the race went its way. It contends with another file's test for a shared resource (file, port, database) | give each worker its own resource (`tmp_path`, `worker_id`); stopgap `@pytest.mark.serial` |
| **WALL-CLOCK / LOAD-SENSITIVE** | passes serial, fails parallel, and is wait-bound (wall ≫ cpu): a real-time deadline that misses under oversubscription | mock the clock / drop the tight upper bound; stopgap `-n 4` or `@pytest.mark.serial` |
| **ISOLATION / CO-LOCATION** | passes serial, fails under both `load` and `loadfile`, and is *not* wait-bound: a leaked-global-state defect | reset the leaked state per test; stopgap `@pytest.mark.serial` |

For ORDER-DEPENDENCY and ISOLATION findings it then **bisects the polluter**
(capped at 3 victims): it binary-searches for the file whose tests, run
serially before the victim, reproduce the failure, and reports `POLLUTED BY:
<file>` (cross-file), `SAME-FILE co-location (inspect <file>)`, or (when no
serial ordering reproduces) that the failure is likely a concurrent-resource
race rather than state pollution. The bisect runs pin pytest's rootdir and
config file, so it finds the polluter from a subdirectory too, and lift
`-x`/`--maxfail`, so an unrelated failing test can't end a run before the
victim. When a finding's error text names a shared
resource (a fixed port, one shared database, one shared home directory), a
`CAUSE:` line under it names the resource and the per-worker fix, as in
[`audit`](#audit).

Each finding prints the upstream fix and the rstest stopgap. Exits `1` if
any WILL-bail id or parallelism-specific failure is found, and `2` when it
couldn't judge: the parallel pass produced no outcomes (`parallel` is
`{"ran": false}` in the JSON; the report then shows the run's own error, such
as workers that collected different ids), the selection matched no tests, or
rstest hit an error (an `Error:` line on
stderr). `0` means ready. Usable as a CI gate (see `--migrate-check-json` and `--migrate-allow` below for the
machine-readable form and the known-issue allow-list).

#### `--migrate-check-json <path>`

Write the migrate-check findings as a single versioned JSON document (schema
`1`): the machine-readable surface for CI gating and trending. Only read by
the `migrate-check` subcommand (`rstest migrate-check --migrate-check-json
out.json`), which still prints its human report; on a normal run the flag
does nothing. The
document carries the unstable-id sites and the classified parallel findings,
each with its verdict, fix, allow-list status, and bisected polluter:
`{meta, ready, tests_collected, will_bail_count, unstable_ids[], parallel{…}}`.
Field reference: [Migrate-check JSON](output-schemas.md#migrate-check).

#### `--migrate-allow <SUBSTRING>`

Accept a known finding so it does not fail the exit code (repeatable). Any
finding whose nodeid or unstable-id site **contains** SUBSTRING is still
reported (marked `(allowed)` in the human output and `"allowed": true` in the
JSON) but excluded from the exit-code gate. This lets CI gate on **new**
parallel-unsafe tests while tolerating a triaged backlog: allow-list today's
findings, and the build only goes red when a fresh one appears. An empty
SUBSTRING (`--migrate-allow "$UNSET_VAR"`) is ignored rather than matching
every finding.

### `xdist-removal-check`

Readiness check for the last migration step: uninstalling pytest-xdist.
rstest never needs the package, but removing it breaks or changes things that
worked while it was installed. This command finds them before you uninstall,
without running your suite. It reads:

- the pytest config file (`addopts`, `required_plugins`, and xdist's ini keys)
  and `PYTEST_ADDOPTS`;
- every `.py` file under the rootdir (skipping virtualenvs, caches and hidden
  directories);
- the source of every installed pytest plugin (its `pytest11` entry point).

Each finding prints where it is, what happens once pytest-xdist is gone, and
the fix:

| Finding | Blocks? | What happens without pytest-xdist | Fix it names |
|---|---|---|---|
| `-n` / `--numprocesses` in `addopts` | yes | usage error (exit 4); rstest never read it anyway | `rstest -n N` or `[tool.rstest] numprocesses` |
| `--dist` in `addopts` | yes | usage error (exit 4); rstest never read it, so `loadgroup` / `loadscope` / `loadfile` grouping is already lost | `[tool.rstest] dist = "..."` |
| xdist-only flags in `addopts` (`--tx`, `--rsyncdir`, `-d`, `--maxprocesses`, `--looponfail`, `-p xdist`, ...) | yes | usage error (exit 4) | drop the flag (`--looponfail`: use `--watch`) |
| `pytest-xdist` in `required_plugins` | yes | pytest refuses to start | remove it |
| unguarded `import xdist` / `from xdist... import` | yes | `ImportError` | the native `worker_id` / `testrun_uid` fixtures, `config.workerinput`, or `PYTEST_XDIST_WORKER` |
| an xdist hook (`pytest_configure_node`, `pytest_testnode*`, `pytest_xdist_*`) in a conftest or plugin module, not marked `optionalhook=True` | yes (no for a hook class the file never registers) | `PluginValidationError: unknown hook` | `@pytest.hookimpl(optionalhook=True)` |
| `hasplugin("xdist")` in your code | no | the branch flips | gate on `config.workerinput` or `PYTEST_XDIST_WORKER` |
| `pytest.importorskip("xdist")`, or a skip in the `except ImportError` branch of `import xdist`, in your code | no | the tests skip silently (a module-level call skips the whole file); `--xdist-trial` can't show it, since `-p no:xdist` leaves xdist importable | drop it if the tests don't need xdist itself |
| unguarded module-level `import xdist` in an installed plugin | yes in the entry-point module and its packages' `__init__.py`, no elsewhere | `ImportError` at startup (entry module) or when that module is imported | upgrade or drop the plugin, or keep pytest-xdist |
| `hasplugin("xdist")` in an installed plugin | no | the plugin takes its non-xdist path | check that plugin's behavior |
| `rsyncdirs` / `rsyncignore` / `looponfailroots` | no | a `PytestConfigWarning` (an error under `--strict-config`) | remove the key |

An import inside a `try:` block, an `if TYPE_CHECKING:` block, or an
`if config.pluginmanager.hasplugin("xdist"):` block is treated as guarded
and not reported. The `if` counts only when its body can't run without the
guard: `and` chains count, while `or`, `not` and comparisons (other than
`getplugin("xdist") is not None`) don't. An xdist
hook under such a gate, or in a class the same file registers only under
one, isn't reported either. Hook names the project declares itself (through
`pytest_addhooks` and `@pytest.hookspec`) don't need pytest-xdist, and
neither do hook-named functions in test modules, which pytest never
registers as plugins, so neither is reported. Exits `1` on any blocking
finding that isn't allow-listed with
[`--migrate-allow`](#-migrate-allow-substring), which here matches against the finding's location (`pytest.ini addopts`,
`tests/conftest.py:12`, a plugin's distribution name), and `0` when ready. An
error inside the check (no usable interpreter, an unwritable
`--xdist-removal-json` path) exits `2`, as for the other verdict commands (see
[Exit codes](exit-codes.md#gating-flags-and-their-exit-codes)).

```console
$ rstest xdist-removal-check
$ rstest xdist-removal-check --xdist-trial tests/
```

Session args (paths, `-k`, `-m`, `-p`) are forwarded to the trial runs only.
The static scan always covers the whole project.

#### `--fix`

Rewrite the pytest config file in place to fix the config findings, then
report what is left. Review the edit with `git diff`. With `--xdist-trial`,
the trial runs against the fixed config.

| Finding | Edit |
|---|---|
| `-n V` / `--numprocesses V` in `addopts` | dropped; `[tool.rstest] numprocesses = V` (`logical` becomes `"auto"`) |
| `--dist V` in `addopts`, V one of `loadfile`, `loadscope`, `loadgroup`, `each` | dropped; `[tool.rstest] dist = "V"` |
| `--dist load` / `--dist worksteal` | dropped (rstest's default) |
| `--dist no` | dropped; `[tool.rstest] numprocesses = 0` when the same `addopts` has no `-n` |
| `-p xdist` and the other xdist-only flags | dropped |
| `pytest-xdist` in `required_plugins` | removed (the key too, once empty) |
| `rsyncdirs` / `rsyncignore` / `looponfailroots` | key removed |

The rest of the file stays as it was: comments, quoting, other keys, line
endings and permissions. `[tool.rstest]` keys go to the `pyproject.toml`
rstest reads them from. With no `pyproject.toml` anywhere up the tree,
`--fix` creates one in the rootdir holding only `[tool.rstest]`, which
doesn't move pytest's rootdir or config file. Next to a `setup.py`, pip then
builds the project through PEP 517, and the report says so.

Left as reported, with the reason:

- a `-n` or `--dist` whose `[tool.rstest]` key is already set to another
  value: your value stays, and so does the flag;
- a `-n` or `--dist` when the only `pyproject.toml` is above the rootdir (a
  monorepo root): a new one would shadow it, so the report prints the key to
  add there by hand;
- `PYTEST_ADDOPTS`, which lives in CI files and shells;
- every source and plugin finding, and every finding on the
  [`--migrate-allow`](#-migrate-allow-substring) list.

After writing, the config is scanned again. If a fixed finding is still
there, or pytest would now pick a different config file, the original files
are restored and the command exits `2`. A second `--fix` changes nothing.
`rstest migrate-check --fix` is an error: its findings are code changes.

#### `--xdist-trial`

Also run the suite with pytest-xdist hidden from the plugin manager
(`-p no:xdist`), which drops its options and hook specs as uninstalling it
would. The `xdist` module stays importable, so `import xdist` sites are
caught only by the static scan. When pytest-xdist is installed it first runs the suite with it
loaded, then names every test that passes with it and fails (or is no longer
collected) without it. Those tests are re-run on their own with xdist hidden,
up to twice: one that passes in a re-run is listed as flaky (it failed for
another reason, such as an order or a parallel race) and doesn't block; one
that fails every time is a regression. If the session with xdist hidden never
starts (a usage error, a plugin validation error), it prints pytest's error. A
regression or a session that doesn't start fails the gate. Costs one or two
full runs, plus the re-runs; without this flag the command runs nothing.

#### `--xdist-removal-json <path>`

Write the findings as a versioned JSON document (schema `1`) for CI gating:
`{meta, ready, xdist_version, findings[], trial}`, each finding carrying its
`kind`, `location`, `text`, `why`, `fix`, `blocking`, `allowed` and `fixed`
(rewritten by [`--fix`](#-fix); a fixed finding no longer counts against
`ready`). Only read by `xdist-removal-check`. Missing parent directories are created. A run that
errors (exit `2`) deletes a report left at this path by an earlier run, so a
stale `"ready": true` is never read as current. Field reference:
[Xdist-removal-check](output-schemas.md#xdist-removal-check).

### `audit`

Auto parallel-safety audit: the one-command answer to "which of my tests
aren't parallel-safe, and how do I fix them?" It **runs the suite in parallel**
(one worker per test file, up to your logical cores and never fewer than two,
as `migrate-check` does; repeat with [`--audit-repeat`](#-audit-repeat-n), since a parallel flake is
probabilistic), then diffs against the `-n 0` oracle and classifies every test
that fails **only** under parallelism, reusing `migrate-check`'s discriminators
(`-n 0` at least twice + `--dist loadfile`, repeated with `--audit-repeat` and scoped to the failing files, plus one `-n 0` run of the whole selection) and verdicts
(ISOLATION / WALL-CLOCK / CONCURRENT RACE / ORDER-DEPENDENCY / INTRINSIC FLAKE / pre-existing).

Where `migrate-check` is the onboarding preflight (unstable ids first, verbose
per-verdict classification), `audit` is the focused fix-loop: it prints the
serial-fixable failures and a **ready-to-paste `conftest.py` block** that marks
exactly those nodeids `@pytest.mark.serial` (they then run last, alone, after
the parallel phase). One paste, no per-test edits:

```python
import pytest

_RSTEST_SERIAL = {
    "tests/test_a.py::test_x",
    "tests/test_b.py::test_z",
}


def pytest_collection_modifyitems(items):
    for item in items:
        if item.nodeid in _RSTEST_SERIAL:
            item.add_marker(pytest.mark.serial)
```

If your `conftest.py` already defines `pytest_collection_modifyitems`, paste
only `_RSTEST_SERIAL` and add the loop to your existing hook. A second
definition of the same name replaces the first, so your original hook would
silently stop running.

Only ISOLATION, WALL-CLOCK and CONCURRENT RACE failures go in the block. Serial
is a **stopgap** for those; the report also names the real fix (reset leaked
state, mock the clock, give each worker its own resource). When a failure's error text names a shared resource, a `CAUSE:` line
under the test names it and the fix: a fixed port (bind port 0, e.g.
pytest-asyncio's `unused_tcp_port`), one shared database (pytest-postgresql,
pytest-django, or a `worker_id` suffix) or one shared home directory
(pytest-home's `tmp_home_dir`); see
[Plugins that do it for you](../guides/parallel-safety.md#plugins-that-do-it-for-you).
`--audit-json` carries that fix in the test's `fix` field. ORDER-DEPENDENCY failures are listed separately with a `--dist loadfile`
recommendation instead: they depend on tests that run before them in the same
file, and the serial phase would run them apart from those tests, so marking
them serial wouldn't make them pass. Intrinsic flakes (serial repeats disagree)
and pre-existing `-n 0` failures are also reported separately; serial won't fix
those. A test that fails in the parallel pass but is missing from a
follow-up run (for example an unstable parametrize id) is reported as
**inconclusive** rather than guessed at. Exits `1` on any parallel-only
failure (serial-fixable, order-dependent, intrinsic or inconclusive), so it
gates CI; pre-existing failures don't fail the audit. A selection that matches
no tests (for example a `-m` with no matching tests) exits `0` with a "no tests
were selected" note; exit `2` is kept for a run rstest refused to dispatch or
an error inside the audit (an `Error:` line on stderr). [`--audit-json`](#-audit-json-path) writes the findings, the serial set,
and the conftest block for tooling.

The audit's runs use a private copy of `.rstest_cache`, so your durations,
flake history and `replay/latest.json` stay those of your last real run.
`bisect`, `migrate-check` and `xdist-removal-check --xdist-trial` do the same.

#### `--audit-json <path>`

Write the `audit` findings as a versioned JSON document (schema `1`):
`{meta, ran, parallel_safe, tests, serial_candidates[], serial_conftest,
order_dependent[], intrinsic_flakes[], inconclusive[], preexisting_failures}`. `serial_candidates[]`
carries each `{nodeid, verdict, fix}`; `serial_conftest` is the paste-able block
as a string. The file is written as `{meta, ran: false, parallel_safe: false}`
before the audit starts and replaced with the full result at the end, so an
audit that stops early (the parallel pass produced no run, exit `2`, or a child
session failed) leaves `ran: false` rather than a stale result from an earlier
run. `-x`/`--maxfail` from your args or `addopts` is lifted for every run the
audit makes, so the whole suite is checked.
Field reference: [Audit JSON](output-schemas.md#audit).
Only read by the `audit` subcommand (`rstest audit --audit-json out.json`); on
its own it is ignored and no file is written.

#### `--audit-repeat <N>`

How many times `audit` reruns the parallel pass (default `1`; `0` is treated
as `1`). A parallel-only
failure is probabilistic (a race may not fire every run), so a test that fails
in **any** repeat is treated as a candidate. Raise it (e.g. `--audit-repeat 5`)
to shake out intermittent races. The discriminators repeat the same number of
times (the `-n 0` oracle at least twice, `--dist loadfile` at least once), so
an intermittent failure gets as many chances to show up in them as it had in
the parallel pass. That makes a misclassification less likely but does not rule
it out: a test that is flaky in every mode can still pass all serial runs by
chance and be listed as a serial candidate.

### `bisect <nodeid>`

Order-dependency bisect: the automated answer to "this test only fails when
run after some other test; *which* one?" Given a failing test's nodeid, it
finds the **polluter**: the earlier test(s) whose leaked state makes the target
fail.

It works entirely at `-n 0` (serial), so it isolates **ordering**, not
concurrency (for parallel-only failures use
[`audit`](#audit)). The steps:

1. **Isolation check.** Runs the victim alone. If it fails by itself, that's a
   plain bug, not an order dependency; reported and done.
2. **Reproduce.** Runs the victim after *all* preceding tests (collection
   order). If it passes there, it runs the victim after *every* other test,
   including the ones that collect after it: on CI a polluter can run first
   on another worker's schedule. If it still passes, the failure doesn't come
   from ordering (likely parallel-only, so try [`audit`](#audit)).
3. **Delta-debug.** [`ddmin`](https://www.st.cs.uni-saarland.de/dd/) over the
   set that reproduced: repeatedly run the victim preceded by a subset of it,
   shrinking toward the **1-minimal** set that still reproduces.
   Handles a single polluter *and* interacting pairs.

It prints the culprit(s) and a **minimal reproducing command**
(`rstest -n 0 <culprit…> <victim>`) you can paste to confirm and debug. It
runs from where you ran bisect: nodeids are shell-quoted and written relative to
the current directory, and your `--python` and pytest options are carried
over as given.

You can run bisect from any directory. The rootdir comes from pytest itself
(so `--rootdir`, `-c`, and every config file pytest honors apply), and the
predecessor set is the whole suite as a run from the rootdir would collect it
(its `testpaths`), not only the subdirectory you're in. The nodeid you pass
may be rootdir-relative or relative to the current directory; when both
readings name a test, the one relative to the current directory wins, as it
would for pytest. Every child run
uses the same interpreter, rootdir and config file as the collection, so a
nested config (say `pkg/pytest.ini`) can't re-root a run that only touches
`pkg/`. When the printed command would re-root the same way (a nested config,
or a nearer `setup.py` in a project with no config file), it carries those
pins too: `--rootdir` plus the loaded config, or `-c /dev/null` and
`--confcutdir` when there is none.

Order is the whole point, so bisect disables pytest-randomly (`-p no:randomly`)
in the collection, every child run and the printed command. The candidate
set is the suite's plain collection order: the preceding tests first, then
the whole suite with the victim moved last. To bisect a failure that only
appears in one shuffled order, reorder explicitly instead.

Its runs also use a private pytest cache, new and empty for each run, so `--ff`
and `--lf` (often set in `addopts`) have nothing to reorder by and your own
`.pytest_cache` is left alone (with the cacheprovider disabled the pin is
simply inert); the printed command brings a fresh cache of its
own when those flags are active. `-x` and `--maxfail` (from `addopts` or after
`--`) are lifted in the child runs and in the printed command, so an earlier
failure, the culprit's own included, can't stop a run before the victim.
`--nf` and `--sw` can't be switched off from the command line, so bisect
refuses them (exit `2`) and says how to drop them for the bisect. rstest's own
`[tool.rstest] reruns` config is off in the child runs too: a passing rerun
would hide the failure, and a rerun run goes through the pool, which orders
tests by duration. The printed command also passes `--auto-quarantine=0`: an
order-dependent victim is exactly what auto-quarantine demotes, which would
turn the reproduced failure into a green run. A `--confcutdir` of your own is
kept as pytest applied it.

Bounded to ~80 child runs; if it hits that ceiling it stops and reports the
smallest reproducing set found (may not be fully minimal). Large suites are
fine: the selection reaches each child run through a file, not the command
line.

Pass pytest options after `--`; they apply to the collection and to every
child run:

```console
$ rstest bisect tests/test_report.py::test_totals
$ rstest bisect tests/test_report.py::test_totals -- -p no:randomly -o log_level=DEBUG
```

Only options go there. A test path or nodeid after `--` is rejected (exit `2`),
since it would be added to every child's selection. pytest decides what counts
as one, so option values are never mistaken for paths. The same goes for test
paths in the ini `addopts` or `PYTEST_ADDOPTS`: bisect says so and exits `2`.
Clear them for the bisect with `-- -o addopts="<options only>"` (or unset the
variable).

Exit code: `0` = order-dependent culprit found, `1` = not order-dependent
(fails alone, or doesn't reproduce from order), `2` = the nodeid isn't in the
suite, a test selection was passed after `--`, or rstest hit an error (an
`Error:` line on stderr; `--bisect-json` records it in `error`). If the victim doesn't run in
a child session (deselected by an option, a collection error), bisect stops
with an error instead of reading that as a pass. `--bisect-json` writes the
result.

#### `--bisect-json <path>`

Write the `bisect` result as a versioned JSON document (schema `1`):
`{meta, nodeid, rootdir, cwd, order_dependent, culprits[], reproduce_command}`.
Nodeids are relative to `rootdir`; `reproduce_command` runs from `cwd` and is
null when the test isn't order-dependent. A run that ends without a verdict
(exit `2`, or an error) still writes the document, with an `error` message,
no culprits, and no `rootdir` or `cwd`, so a stale result from an earlier run is never left behind.
Used with the `bisect` subcommand. Field reference:
[Bisect JSON](output-schemas.md#bisect).

### `replay`

Re-run a recorded parallel schedule, so a parallel-only failure reproduces on
demand. rstest owns dispatch (which worker runs which test, in what order), so
unlike pytest/xdist it can record that schedule and pin it back. Every parallel
run (`-n >= 2`, except `--dist each`) journals
its exact per-worker assignment and order to
`.rstest_cache/replay/`: one file per run (`<run-uid>.json`, last 10 kept) plus a
stable `latest.json`. A failing [`--stress-new`](cli.md#-stress-new-n) round is
kept too, by its run uid and as `stress.json`. A `--shard K/N` run journals its
own shard's tests. Journaling is on by default and costs almost nothing (it is
the assignment rstest already tracks); disable it with
`RSTEST_NO_REPLAY_JOURNAL=1` (`0`, `false` or empty leave it on). Replay itself
writes no journal and leaves the duration and flake-history caches untouched:
it is a diagnostic re-run, so repeating it while debugging doesn't pile
failures onto one test or skew the scheduling baseline.

```console
$ rstest replay                     # replay the most recent local run
$ rstest replay <run-uid>           # replay a specific journaled run
$ rstest replay --journal ci.json   # replay a downloaded CI journal
$ rstest replay --ci <run-id|url>   # fetch a failed GitHub Actions run's journal and replay it
```

#### `--journal <FILE>`

Replay the journal at `FILE` (typically a downloaded CI artifact) instead of
one from the local `.rstest_cache/replay/`. Takes precedence over a
`<run-uid>` argument.

The primary flow is CI to local. The failing CI run journals without foresight,
CI uploads `.rstest_cache/replay/latest.json` as an artifact, and a developer
replays it locally:

```yaml
# CI: keep the schedule of a failed run
- run: rstest -n auto
- uses: actions/upload-artifact@v7
  if: failure()
  with:
    name: rstest-replay-${{ github.job }}-${{ strategy.job-index }}
    path: |
      .rstest_cache/replay/latest.json
      .rstest_cache/replay/stress.json   # a failing --stress-new round
    include-hidden-files: true
    if-no-files-found: ignore
```

```console
$ rstest replay --journal ./rstest-replay-tests-0/latest.json
```

#### `--ci <RUN>`

Fetch the journal of a failed GitHub Actions run with the `gh` CLI and replay
it. `RUN` is the run id (run from inside the repo's checkout, `gh` picks the
repo) or the run's URL, such as
`https://github.com/OWNER/REPO/actions/runs/123` (a `/job/...` tail is fine).
rstest looks for the run's `rstest-replay-*` artifact, which the bundled
action uploads when tests fail (its `upload-replay` input), downloads it under
`.rstest_cache/replay/ci/<run-id>/` and replays it. If a `--stress-new` round
failed, it replays the first failing round and prints the command for the main
run's journal. Needs `gh` on `PATH`,
logged in. Not with `<run-uid>` or `--journal`.

#### `--leg <NAME>`

With `--ci`, pick the journal when a matrix uploaded several, one per failing
leg: any part of the artifact name, such as `py3.12`. Without it, a run with
several journals lists them and exits. Shards upload one each: `--leg shard-1`
picks shard 1, not shard 10, because a name that ends with the text wins.

For the full CI-to-local walkthrough (download, portability rules, what to
read in the output), see
[Replaying a CI-only failure locally](../guides/replay.md).

The journal keys on nodeid, not on the machine-local collection index, so it
survives the machine hop. Replay collects the suite fresh, re-resolves each
recorded nodeid to this run's index, forces `-n` to the recorded worker count,
and pins each worker to exactly its recorded nodeids in the recorded order, with
work-stealing and reruns off, `@pytest.mark.flaky` budgets and
`[tool.rstest] reruns` included (the recorded shuffle is already baked into the
pinned order). `@pytest.mark.serial` tests are held until every other worker
has finished, as in the recording's serial phase. Recorded cache-selection
flags (`--lf`, `--sw` and their variants) are dropped with a warning, since
they would filter by the local pytest cache; reorder-only `--ff`/`--nf` stay. A worker that crashes
mid-replay is respawned and runs only the rest of its list. A `--reruns` retry
in the recording is journaled once, as its first attempt. Absolute test paths
under the recording's working directory are stored relative to it. Replay
writes no new journal.

Determinism is per-worker: worker-local order and assignment are reproduced
exactly, which is what state-ordering flakes depend on. The exact cross-worker
interleaving stays timing-dependent, so a genuinely time-dependent race is
best-effort. If the suite changed since the journal was written, replay prints a
drift note, runs the tests that still match, and reports how many recorded tests
no longer collect. Session args (paths, `-k`, `-m`, plugins) come from the
journal, not from the `replay` invocation, and are printed (`rstest: replay:
args: ...`) before the run starts. They go to pytest as they are, so replay
only journals from runs you trust (see
[Security: replay journals](security.md#replay-journals)). To pick the
interpreter, pass `--python`
(`rstest replay --journal ci.json --python .venv/bin/python`).

Exit code: the replayed run's own code (`0` all passed, `1` a test failed,
and so on). A missing or unreadable journal exits `1` with an `Error:` line
before any test runs.

## CI and the shared cache

### `shard-verify`

Prove a `--shard` matrix covered the whole suite. Sharding partitions the suite
independently in each job with no coordination, so a divergent duration cache or
a differently-collected suite can silently drop or double-run tests and still
exit 0. `shard-verify` reconciles the per-shard reports after the fact.

Each shard run writes a report while `--shard` is active:

```console
$ rstest -n 4 --shard "$K/$N" --report-json "shard.$K.json"
```

(An explicit `-n` rather than `auto`: `--shard` needs at least two workers,
and `auto` can resolve to one on a small or warm-cached suite, which makes
the shard run exit 1.)

That report carries a `meta.shard` stamp: `k`, `n`, and the sha256
`collection_hash` and size of the full collected suite. In a final job that has
gathered all the shard reports, reconcile them:

```console
$ rstest shard-verify shard.*.json
ok shard-verify: 4 shards cover all 4200 collected tests (no drops, no overlap)
```

It exits `0` only when the shards agree on one collection (same
`collection_hash`, `n`, and size), the shard set is exactly `1..=N` once each,
and the union of what they ran equals the collection with no test on two shards.
Under [`--budget`](cli.md#-budget-duration) a shard's tests are what it ran plus
what its budget left out (`meta.shard.budget_skipped`), and the line says how
many were left out:

```console
$ rstest shard-verify shard.*.json
ok shard-verify: 4 shards cover all 4200 collected tests (no drops, no overlap); 3100 left out by --budget
```

It exits `1` on any drop, overlap, missing or duplicate shard, or a divergent
collection, printing a line that names the problem. It reads only the JSON
files, needs no interpreter, and runs no tests.

`--collect lazy` shards are checked by test file, from `meta.shard_files`: same
file list on every shard, each file on exactly one, all of them collected
without an error, and every collected test reported. A mix of lazy and full
shards fails. See [Lazy shards](../guides/sharding.md#lazy-shards).
See [Verify no test was dropped](../guides/sharding.md#verify-no-test-was-dropped).

### `cache-compact`

Maintenance: fold remote segments (durations, fixture scope costs, flakes, coverage, run history and
green snapshots) into a fresh `base.json` and prune them, then exit without
running tests. Keeps the segment count (and pull size) down;
optional: pull/push work without it. Run occasionally (nightly, or on merge to
main). Needs `--cache-remote`. It is **run-less**: it exits before the run, so
`--cache-pull`/`--cache-push` aren't accepted after it: like any run flag
there, they are a usage error (`unexpected argument`, exit `2`), so they are
never silently skipped.

With no retention flags it folds **all** segments. To keep a recent window loose
(so the newest history stays merge-on-read while the tail is compacted):

- `--keep-last N`: retain the newest N segments; fold only older ones. Env:
  `RSTEST_CACHE_KEEP_LAST`.
- `--max-age DURATION`: retain segments younger than DURATION (a bare number is
  seconds, or a `s`/`m`/`h`/`d`/`w` suffix, e.g. `30d`); fold older ones. Env:
  `RSTEST_CACHE_MAX_AGE`.

Both flags belong to the subcommand and must come **after** it:
`rstest cache-compact --cache-remote s3://ci-cache/rstest --keep-last 200`.
rstest reserves both names in every position, so anywhere else they are a
usage error (`unexpected argument '--keep-last' found`, exit `2`): before the
subcommand (`rstest --keep-last 200 cache-compact ...`) and on a normal run
(`rstest --keep-last 200 tests/`) alike. On a normal run, the inline
[`--cache-compact-threshold`](cli.md#-cache-compact-threshold-n) compaction
reads the retention window from the env vars instead.

A segment retained by **either** rule stays loose. A bad flag/env value is a hard
error, never a silent fold-all.

## Inspection and integrity

### `explain`

Print one test's dossier from the caches without running anything. rstest
accretes rich per-test data across runs (the duration cache, the flake/fail log,
the last-green outcome set, the coverage index, the per-test run history), but every other surface renders
it suite-wide. `explain` answers "tell me everything about this test" by merging
those caches for a single nodeid.

```console
$ rstest explain "tests/test_api.py::test_login"
test: tests/test_api.py::test_login

  duration   1.8241s (last recorded)
  outcome    passed last incremental run
  flakes     flaked 3x, failed 1x (last 2d ago)
  history    ✓✓~✓✓✗✗ (7 runs, oldest first)
             call median 1.7930s, p95 2.1004s
             last passed at 3f9c2a1b7e
             failing since 8d04e6c2aa
             2 commit(s) in between:
               8d04e6c bump httpx to 0.28 (Ada)
               51be0a2 move session refresh into middleware (Bo)
             flipped 1x (auto-quarantine at 3)
             environment changed too (interpreter, lockfile or installed packages)
  coverage   covers 2 file(s), 47 line(s):
               src/api/auth.py
               src/api/session.py
  fixtures   tests::api_client  session: setup 0.8124s, teardown 0.0310s per setup (7 runs)
             tests::login_user  function: setup 0.0412s, teardown 0.0003s per setup (7 runs)
             tmp_path  function: setup 0.0006s, teardown 0.0001s per setup (7 runs)
```

Add `--json` for a schema-stamped object on stdout (`{meta, nodeid, found,
duration_seconds, last_outcome, source_line, flakes, coverage, history,
waits, fixtures}`), suitable for an
editor or CI step. Absent fields are `null`: a never-flaked test has no `flakes`,
a cold coverage index yields `null` coverage. `source_line` is **1-based**, as
an editor counts, while report-json's `lineno` is 0-based as pytest reports it:
the same test reads `15` here and `14` there. Field reference:
[Explain JSON](output-schemas.md#explain).

It reads only cache files (plus `git log` for suspect commits), needs no
interpreter, and runs no tests. The data
comes from `.rstest_cache/`: `durations.json` (last recorded call time),
`flakes.json` (flake/fail counts and last-event age), `incremental_outcomes.json`
(last-green outcome and source line), and `coverage_index.json` (the coverage
footprint, populated by a prior `--cov-context=test` run), and `history.msgpack`
(the last runs of the test: `✓` passed, `~` flaky, `✗` failed or errored, `-`
skipped or xfail; call-time median and p95 over passing runs; the commit of the
last pass and, when the test is failing now, the commit its failing streak
started at, skips ignored; a commit reads `<sha>-dirty` when that run had
uncommitted changes; and each run's fixture times), and `fixture_uses.json`
(the fixtures the test declares, autouse included: each is shown with its
median setup and teardown per setup over the recorded runs that set it up, by
any test). Fields whose cache is
cold are shown as unavailable rather than omitted. In human mode an unknown
nodeid exits `1` and prints substring suggestions; with `--json` it exits `0`
with `"found": false` so tooling can probe nodeids cheaply.

It also counts the test's **flips** (a pass only on rerun, or a failure right
after a pass on the same clean commit in the same environment) and says whether the next run will
[auto-quarantine](cli.md#-auto-quarantinen) it, at the `[tool.rstest]
auto-quarantine` threshold (`flipped 4x: auto-quarantined on the next run`).
`--json` carries `history.flips`, `history.auto_quarantine_at` and
`history.auto_quarantined_next_run`. The run can still skip the auto set if
too many of its tests fail at once
([`--auto-quarantine-max`](cli.md#-auto-quarantine-max-pct)).

When the test is failing now, `explain` lists the commits between the last
pass and the first failure (`git log <last>..<first>`, any `-dirty` suffix
dropped, newest first, up to 10; `--json` has all of them under
`history.suspect_commits`). That range often names the commit that broke the
test without running [`bisect`](#bisect-nodeid). It also says whether the
environment fingerprint (interpreter, lockfiles, installed packages) changed
between those two runs (`history.env_changed`): a red test whose last pass
and first failure are the same clean commit (no `-dirty` on either), with a
changed environment, points at a dependency bump, not a code change. An empty
`suspect_commits` alone is not enough: it is also empty when either run had
uncommitted edits, or when the failing commit is older than the passing one
(an earlier checkout). When git can't resolve the commits (not a checkout, a shallow clone,
or a CI commit this clone hasn't fetched), it says so and `suspect_commits` is
`null`.

It also shows the test's side of an
[absorbed wait](../guides/doctor.md#absorbed-waits), when there is one: a
test that leaves work running for a later test on its worker (`leaves ~9.98s
for a later test on its worker (3 of 3 runs); absorbed by ...`), or a test
that ran right after such a test and was slower by its wait (`absorbed ~1.50s
left by tests/test_api.py::test_timeout (2 run(s)), not its own time`).
`--json` carries both under `waits` (`null` when neither applies). Like the
doctor, it reads the replay journals in `.rstest_cache/replay/`, so it only
knows about parallel runs.

### `flaky`

Rank the suite's flaky tests from the per-test run history, without running
anything. `explain` answers "what about this test?"; `flaky` answers "which
tests keep doing this, and is it getting worse?".

```console
$ rstest flaky
3 flaky test(s) of 412 in the history (auto-quarantine at 3+ flips)

  flips  trend    recent runs           flaky  failed  last flip  test
      5  steady   ✓✗✓✗✓✗✓✗✓✗                0       5  2h ago     tests/test_ws.py::test_reconnect  [auto-quarantined]
      2  worse    ✓✓✓✓✓✓✓✗✓✗                0       2  3h ago     tests/test_poll.py::test_eventually
      1  failing  ✓✓✓✓✗✗✗✗✗✗                0       6  1d ago     tests/test_api.py::test_login

1 shown test(s) will be auto-quarantined on the next run; `rstest explain <nodeid>` shows one test's history
```

A test is listed when it has at least one **flip** in its recorded history: a
run that passed only on rerun, or a failure right after a passing run on the same clean commit and in the same environment (the same rule as [`--auto-quarantine`](cli.md#-auto-quarantinen)). Tests are
ranked by flips, then by the newest flip. The columns:

- `flips`: flips across the recorded runs.
- `trend`: `failing` when the last 3 pass/fail results all failed (it broke
  and isn't flapping now); otherwise `worse` or `better` when the newer half
  of the history has at least 2 more or fewer flips than the older half,
  else `steady`.
- `recent runs`: the last 20 outcomes, oldest first, with `explain`'s glyphs
  (`✓` passed, `~` passed on rerun, `✗` failed or errored, `-` skipped).
- `flaky` / `failed`: runs that passed only on rerun / failed, across the
  recorded history.
- `last flip`: how long ago the newest flip ran.
- `[auto-quarantined]`: the next run quarantines this test at the
  `[tool.rstest] auto-quarantine` threshold (default 3).

`--top N` shows the N most-flipping tests (default 20; `0` shows all).
`--json` writes the same ranking as a schema-stamped object on stdout
(`{meta, auto_quarantine, tests_in_history, flaky_tests, tests}`, each test
carrying its full outcome series and `last_flip_epoch`) for dashboards; it
honors `--top`, so pass `--top 0` for every test. Field reference:
[Flaky JSON](output-schemas.md#flaky).

It reads only `.rstest_cache/history.msgpack` (the last `RSTEST_HISTORY_RUNS`
runs of each test, aged by `RSTEST_FLAKE_RETENTION_DAYS`), needs no
interpreter, runs no tests, and exits `0`. To see a history that CI builds on
sharded or ephemeral runners, pull it first: any run with `--cache-pull`
merges the pushed runs into the local file
([`--cache-remote`](cli.md#-cache-remote-urldir-cache-pull-cache-push)).

### `report`

Write a self-contained HTML dashboard of the per-test run history, without
running anything. [`--html`](cli.md#-html-path) shows one run; this shows the
trend across the recorded runs:

- tiles: tests tracked, flaky tests, tests the next run
  [auto-quarantines](cli.md#-auto-quarantinen), and the last green run;
- **Wall time**, **Parallel efficiency** and **Long pole per run**, the
  [doctor's](../guides/doctor.md) run metrics over time: efficiency is busy
  time over workers x wall (one-worker runs left out; the tooltip adds the
  worker imbalance), the long pole the slowest single test (setup and call).
  Runs recorded before rstest 0.16 show as gaps, counted under the chart;
- **Failing and flaky tests per run** and **Test call time per run**, one
  column per run, oldest first, with a tooltip on hover or keyboard focus;
- the flaky ranking (the same as [`rstest flaky`](#flaky), top 20);
- the slowest tests by median call time, with p95 (tests with 3 or more
  passing runs);
- duration drift (the [doctor's rule](../guides/doctor.md#duration-drift));
- the slowest fixtures by median time per run (setup and teardown of every
  setup), with their median setup and teardown per setup (fixtures set up in
  3 or more runs);
- fixture drift: the doctor's rule on each fixture's time per setup;
- every recorded run as a table (the charts' values without hovering).

```console
$ rstest report
rstest: report: wrote .rstest_cache/report.html
$ rstest report --out ci/history.html
```

It writes to `.rstest_cache/report.html` unless `--out PATH` says otherwise,
and opens from disk: no server, no external assets, readable with
JavaScript off (dates then read "3h ago"). It reads only
`.rstest_cache/history.msgpack` (plus `green_env.json` for the last green
run), needs no interpreter, and exits `0`. With no local history, in a checkout
of a github.com repo (or a GitHub Actions job) and with `gh` on `PATH`, it
reads the repo's `rstest-seg-*` artifacts instead, as
[`--fleet gh:OWNER/REPO`](#many-suites-at-once-fleet) does (for a GitLab
project, `glab` and [`gl:GROUP/PROJECT`](#a-gitlab-group-as-the-source)), and names on
stderr which suite it drew (the one with the newest run); otherwise it says
there is no history yet and writes nothing. On CI, run it after `--cache-pull` (or on a restored
`.rstest_cache`) and upload the file as an artifact to see every shard's and
runner's runs. Each test keeps only its newest `RSTEST_HISTORY_RUNS` runs, so
runs older than a test's oldest kept entry would undercount; the page leaves
them out and says how many.

#### `report --timeline`

With `--timeline`, print when each worker of one parallel run was busy, from that run's
[replay journal](../guides/replay.md), instead of writing the dashboard. It
shows what the [doctor's](../guides/doctor.md) efficiency number hides: a slow
start, a long tail where one worker runs a long test while the rest sit idle,
or a worker that got far less work.

```console
$ rstest report --timeline
run 2a9b1b4f6b734ef3a1a80c1488222ddf: 2 workers, 2.8s pool wall time, one column = 0.04s
gw0 |..+###############################################################|
gw1 |..+#############################################                  |

gw0  95% busy     2 tests  ready 0.1s  idle tail 0.0s
gw1  68% busy     8 tests  ready 0.1s  idle tail 0.8s
longest test: 2.5s on gw0: tests/test_a.py::test_long
```

Each column is a slice of the run: `#` the worker spent at least half of it
inside tests, `+` some of it, `.` it was still starting (before its first
event), blank it was idle. Below the rows: each worker's share of the run
spent in tests, its test count, when it was ready and how long it sat idle
after its last test, then the longest test.

```console
$ rstest report --timeline                      # the latest parallel run
$ rstest report --timeline 2a9b1b4f…            # one run by uid
$ rstest report --timeline --journal ci.json    # a downloaded CI journal
$ rstest report --timeline --json               # the same data as JSON
```

`RUN_ID` and `--journal FILE` pick the journal as
[`replay`](#replay) does, so the `latest.json` CI already uploads for replay
draws too. `--json` writes `{schema, run_uid, workers, pool_seconds,
untracked, workers_detail}` with each test's start and stop in seconds since
the pool spawned. Field reference: [Timeline JSON](output-schemas.md#timeline).

Only runs that write a journal have a timeline: `-n 2` or more, not
`--dist each` or a replay. A shard's timeline names the shard and draws that
shard only (`shard` in the JSON). A journal from before rstest 0.16 has
none; the command says so and exits `0`. The journal times only a test's
first attempt, so a rerun or a test moved to another worker after a crash
shows as idle; the last line counts them.

#### What runs cost: `--cost`

`rstest report --cost` prints what the recorded runs cost instead of writing
the page: per runner size, the wall, the billed core-minutes and how busy the
workers were, with the smallest `-n` that would keep the wall about the same.

```console
$ rstest report --cost
Cost per runner size (median of the newest 20 whole-suite runs):

  16 cores, -n 16: 20 run(s), wall 3m02s, 48.5 core-minutes per run, workers busy 58%
    6 of 16 workers idle 40% or more of the run; -n 10 keeps wall within 10% (est. 3m20s, long pole 2m58s)

  32 cores, -n 32: 8 run(s), wall 1m51s, 59.2 core-minutes per run, workers busy 44%
    20 of 32 workers idle 40% or more of the run; -n 12 keeps wall within 10% (est. 2m02s, long pole 1m48s)

CPU measured on 0 of 28 runs; 3 subset run(s) left out.
```

Runs are grouped by the runner's core count and `-n`, so two runner sizes
(or two `-n` values on one) get separate rows. Each row is the median over
the group's newest 20 whole-suite runs; a run with fewer than 90% of the
group's largest test count (`--changed`, `--lf`, `-k`) is left out and
counted.

- `core-minutes per run`: cores x wall, what a per-core CI runner bills.
- `workers busy`: the summed test time (setup, call and teardown) over
  workers x wall.
- `idle 40% or more`: workers that ran tests for 60% of the wall or less.
- `-n K keeps wall within 10%`: the smallest `-n` whose estimated wall
  stays within 10% of today's. The estimate keeps today's overhead
  (startup, collection, imbalance) and adds the larger of an even share of
  the busy time and the long pole, the slowest single test, which no `-n`
  shortens. It is a starting point: measure the suggested `-n` before
  keeping it.
- `-n N on C cores: K cores unused`: the pool is smaller than the runner.

Each run records this from rstest 0.16.0 on; older runs are counted as
predating cost data. CPU time is only measured under
[`--doctor`](cli.md#-doctor) and a live stream, so the CPU count is usually 0.
`--json` writes the same numbers as a schema-stamped object on stdout
(`{meta, runs_without_cost, subset_runs, groups}`). Field reference:
[Cost JSON](output-schemas.md#cost). As with the page, run it after
`--cache-pull` on CI to see every runner's runs.

#### Many suites at once: `--fleet`

`rstest report --fleet SPEC...` reads many suites' shared caches into one
report, for a platform team that wants to know which suite to fix first.
Each SPEC is `[name=]REMOTE`: any [`--cache-remote`](cli.md#-cache-remote-urldir-cache-pull-cache-push)
value (a directory, `file://`, `s3://`, `gs://`, `http(s)://`) or a local
`.rstest_cache` directory, or `gh:OWNER` / `gh:OWNER/REPO` (see
[A GitHub org as the source](#a-github-org-as-the-source)), or `gl:GROUP` /
`gl:GROUP/PROJECT` (see
[A GitLab group as the source](#a-gitlab-group-as-the-source)). The name
defaults to the remote's last path segment; two suites with the same name
are refused, so name them
(`--fleet core=s3://a/rstest/py3.13 cli=s3://b/rstest/py3.13`).

```console
$ rstest report --fleet s3://ci-cache/rstest/libs-core s3://ci-cache/rstest/libs-cli old=./old-cache
3 suite(s), slowest median wall first:
  libs-core  20 runs, last 3h ago, wall 4m12s, 3 flaky; newest wall 4m58s ▲18%, efficiency 61% ▼9pt, long pole 2m01s ▲2%
  libs-cli   12 runs, last 1d ago, wall 52.0s, 0 flaky; newest wall 51.0s ▼2%, efficiency 83% =pt, long pole 4.1s =%
  old        unreachable: no such directory
  (newest: the newest run against the median of the 10 before it)

Flakiest tests across the fleet:
    4 flips  worse    libs-core: tests/test_db.py::test_pool_reuse
    2 flips  steady   libs-core: tests/test_api.py::test_retry

Fixture hotspots (median seconds per run, setup and teardown):
  libs-core
       38.2s  session   tests/conftest.py::postgres
  libs-cli
        2.1s  module    tests/conftest.py::tmp_repo
```

- Suites: run count, newest run, median wall over the runs that recorded
  it, and flaky test count. A suite whose runs all predate rstest 0.16 has
  no wall; it shows `test time`, the median of summed test call seconds per
  run, instead.
- `newest`: the newest run's wall, parallel efficiency (multi-worker runs)
  and long pole, each against the median of the 10 runs before it (`▲` up,
  `▼` down, `=` within half a unit). `--sort regress` orders the suites by
  that wall change, largest rise first, instead of by median wall.
- Flakiest tests: the top 20 across every suite by flips, each prefixed with
  its suite, ranked as in [`flaky`](#flaky).
- Fixture hotspots: each suite's 5 costliest fixtures per run, as in the
  dashboard's slowest fixtures. Fixture ids are relative to their own
  project, so they are listed per suite and never joined across suites.

Each remote is pulled into memory with the caller's credentials, as for
`--cache-pull`; nothing is written locally or to the remote. A remote that
can't be read (missing directory, auth error, a history written by a newer
rstest) gets one `unreachable` row and the rest still report; the command
exits `1` only when no remote could be read. `--json` writes the same data
(`{meta, suites, flaky, fixtures}`) to stdout; field reference:
[Fleet JSON](output-schemas.md#fleet). `--out FILE` writes it as a
self-contained HTML page instead. See
[Fleet view](../guides/ci-shared-cache.md#fleet-view) for one prefix per
suite.

##### A GitHub org as the source

`gh:OWNER` reads every unarchived repo of a GitHub org (or user);
`gh:OWNER/REPO` reads one repo. Plain `--fleet`, with no SPEC, means
`gh:OWNER` for this job's owner (`GITHUB_REPOSITORY_OWNER`) or, outside
Actions, the owner of the checkout's github.com `origin`; it names the
source on stderr. In a GitLab job or checkout it means
[the GitLab group](#a-gitlab-group-as-the-source) instead.

```console
$ rstest report --fleet gh:acme --sort regress
rstest: report: 12 repo(s) without rstest-seg-* artifacts from default-branch push runs
```

Each repo's `rstest-seg-<scope>--*` artifacts (what the bundled action
uploads on default-branch pushes, by default or with
`cache-backend: artifact`, or the
[artifact recipe](../guides/ci-shared-cache.md#github-native-no-external-cloud-no-secrets))
become one suite per scope, named `repo/scope`, pulled from the newest 20
runs that uploaded them. Only artifacts of `push` runs on the repo's
default branch are read, so a pull request's or a fork's never are.
Artifacts expire (GitHub's default is 90 days; the action keeps them 30, or 7
with `cache-backend: artifact`), which caps how far back the history reaches.

rstest drives the [`gh` CLI](https://cli.github.com/), which owns auth
and pagination: without `gh` on `PATH` the command exits `1` naming
`gh auth login`. The token needs `actions:read` on each repo; `GITHUB_TOKEN`
covers only its own repo, so an org's private repos need a GitHub App token
or a PAT (`GH_TOKEN`). A repo the token can't read gets an `unreachable`
row and the rest still report.

##### A GitLab group as the source

`gl:GROUP` reads every unarchived project of a GitLab group, its subgroups
included (or of a user); `gl:GROUP/PROJECT` reads one project, and
`gl:GROUP/SUBGROUP` one subgroup. Plain `--fleet`, with no SPEC, means the
top-level group of this GitLab CI job's project or, outside CI, of the
checkout's `origin` on gitlab.com or the `GITLAB_HOST` instance.

```console
$ rstest report --fleet gl:acme --sort regress
```

Each project's job artifacts named `rstest-seg-<scope>--*` (the
[GitLab recipe](../guides/ci-recipes.md#report-on-a-whole-group) uploads
them) become one suite per scope, named by the project's path inside the
group: `libs/core/py3.13`. They are read from the project's newest 20 push
pipelines on its default branch, so a merge request's, a fork's or a tag's
artifacts never are. A pipeline that uploaded none still counts toward the
20. Artifacts expire (`artifacts:expire_in`, else the instance's default),
which caps how far back the history reaches.

rstest drives the [`glab` CLI](https://docs.gitlab.com/cli/), which owns auth
and pagination: without `glab` on `PATH` the command exits `1` naming
`glab auth login`. In CI, set `GITLAB_TOKEN` to a group or personal access
token with `read_api`; do not set it to `CI_JOB_TOKEN`, which GitLab rejects
there. For a self-managed instance, set `GITLAB_HOST` too. A project the
token can't read gets an `unreachable` row and the rest still report.

### `since-green`

What changed since the last green run, without running tests: the commits
since its commit (`git log <green>..HEAD`), and changes to the interpreter
version, the installed third-party packages and a few test-relevant
environment variables.

```console
$ rstest since-green
rstest: changed since the last green run (3f9c2a1b7e, 6h ago):
  1 package(s):
    httpx 0.27.2 -> 0.28.1
```

Every whole-suite run that exits 0 on a clean tree (no `-k`, sub-path, nodeid,
`--lf`, `--changed`, `--shard` or similar narrowing; see the
[guide](../guides/since-green.md#what-changed-since-green)) records the state
compared against (`.rstest_cache/green_env.json`; a sharded run counts once
every shard is green, through the shared cache), and a run with failing tests prints the
same block on stderr when anything differs. When nothing differs this
command says so: the break is in the tests or what they call, not in the
environment. Uncommitted edits to tracked files are listed as a change, and so is a `HEAD`
checked out behind the green commit. Without a recorded green run it says
that instead.

`--json` writes a schema-stamped object on stdout (`{meta, found,
green_commit, green_epoch, commit, dirty, commits, python, packages, env}`); each
change is `{name, green, now}`, with `null` for the side where it is absent.
`commits` is `null` when git can't resolve the range (not a checkout, or the
green commit isn't fetched). Field reference:
[Since green JSON](output-schemas.md#since-green). It resolves the
interpreter (to find its packages) but starts no session, and exits `0`.
Not to be confused with the [`--since-green`](cli.md#-since-green) flag,
which selects tests; this command explains a red run. Details:
[What changed since green](../guides/since-green.md#what-changed-since-green).

### `verify-vendor`

Prove the vendored pytest tree in your installed rstest is intact. rstest ships
an unmodified copy of pytest inside its worker package; this rehashes every
file under `_vendor/` and compares it to the packaged manifest (`vendor.lock`),
catching an accidentally-edited, corrupted, or partial install. Run-less: it
verifies and exits without running your suite. It still needs a Python
interpreter (the check runs under it), so it exits 1 when none is found; pass
one with `--python`.

```console
$ rstest verify-vendor
vendored pytest 9.2.0: 85 files verified against vendor.lock
```

Exit 0 when the tree matches the manifest, 1 on any drift (each
offending file is listed as `MISSING`, `UNEXPECTED` or `MISMATCH`) or when
`vendor.lock` or `_vendor/` itself is missing. The check is **offline**: it does not contact
PyPI. Proving the vendored tree matches *upstream* pytest (not just what
shipped) is a separate maintainer/CI check (`vendor.yml` provenance job); see
[Security & supply chain](security.md#verifying-the-vendored-copy-is-unmodified).

## Agent skills

### `install-skills`

Write the agent skills bundled with this rstest (`migrate-to-rstest`,
`rstest-triage`) into a skills directory, so a coding agent can drive rstest's
migration and triage workflows. The bundled copy matches the binary, so every
flag and subcommand the skills mention exists in your version. Run-less: it
needs no interpreter and runs no tests.

```console
$ rstest install-skills
  migrate-to-rstest: installed
  rstest-triage: installed
rstest 0.18.0 skills in /path/to/project/.claude/skills. Claude Code picks up project and user skills live; if they don't show up, start a new session.
The skills use rstest's MCP tools when connected: claude mcp add rstest -- rstest mcp
```

| Flag | Effect |
|------|--------|
| (none) | Write `./.claude/skills/` |
| `--user` | Write `~/.claude/skills/` (`~/.agents/skills/` with `--agents`) |
| `--agents` | Write `.agents/skills/`, the layout Codex and other agents read |
| `--dir DIR` | Write `DIR/<skill>/`; overrides `--user` / `--agents` |
| `--force` | Overwrite installed skills that differ from the bundled copy |

A skill already installed with the same contents is reported up to date. One
whose files differ is left alone and the command exits `1`, unless `--force`.
`--force` overwrites only the files rstest ships; files you added to a skill
directory are kept. Installing as a Claude Code plugin instead, and what to do
when the skills don't appear: [Agent skills](../guides/agent-skills.md).

### `mcp`

Serve rstest to a coding agent over the Model Context Protocol, on stdin and
stdout. The agent calls `run`, `explain`, `flaky`, `bisect` and `replay` as
tools and gets JSON results: `run` returns the counts and only the failures,
with their failure text. Each tool call runs rstest in the server's directory.
It runs until the agent closes stdin and exits `0`.

```bash
claude mcp add rstest -- rstest mcp
```

The Claude Code plugin registers it for you. Tools, arguments and result
shapes: [MCP server](../guides/mcp.md).
