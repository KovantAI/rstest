# Your plugin stack

A playbook for checking that the pytest plugins you rely on work under rstest
before you switch.

## Who this is for

You maintain a suite that leans on the common pytest plugin stack
(pytest-django, pytest-asyncio, hypothesis, pytest-cov, pytest-mock,
pytest-html, pytest-sugar, freezegun, pytest-timeout, pytest-rerunfailures,
pytest-xdist), and the one question that matters
before switching runners is: *will these keep working under rstest's
parallel pool and its vendored pytest 9 core?*

The one-line reassurance: **every plugin in this stack either works as-is or
is replaced by an rstest-native equivalent (coverage, timeouts, reruns,
parallelism), and nothing needs porting**. The adjustments:

- **pytest-html**: rstest's native merged report replaces its `--html`.
- **pytest-sugar**: its terminal UI needs a `-n 0` run; under the pool,
  `--output bar` gives the same per-test view.
- **pytest-timeout**: rstest replaces it
  ([pytest-timeout](plugins.md#pytest-timeout)).
- **pytest-cov**: `--cov` belongs on the rstest command line rather than in
  `addopts`.
- **pytest-xdist**: its `--dist` mode moves to `[tool.rstest] dist`.

Plugins load through the standard `pytest11` entry points against a real
[pluggy](https://github.com/pytest-dev/pluggy), as under pytest
([Plugins](plugins.md)). The one thing to watch is flag names rstest owns,
such as `--timeout` and `--html`
([Flags rstest owns](migrate-from-pytest.md#flags-rstest-owns)).

The one command to check your own suite against the vendored core:

```console
$ rstest -n 0
```

This is a single vendored-pytest-9.2.0 session over your arguments
(single-worker mode; see [Compatibility](../concepts/compatibility.md)).
Green here means the whole stack is happy with pytest 9 before you add a
single worker.

## The typical-stack scorecard

Each plugin above has a row in the
[compatibility table](plugins.md#tested-compatibility), with its verdict, how
it was verified, and its caveat.

Seven of the eleven need no change on your side: five run as-is,
pytest-rerunfailures is replaced by rstest's own reruns, and pytest-xdist is
neutralized. Four need one: pytest-cov needs `--cov` on the rstest command
line (from `addopts` alone a parallel run writes no report), pytest-html's
`--html` becomes rstest's native report (pytest-html's own layout needs
`rstest -n 0 -- --html=...`), pytest-sugar needs a `-n 0` run for its
rendering (`--output bar` is the parallel equivalent), and pytest-timeout must be uninstalled or disabled with
`-p no:timeout`.

## Plugin versions vs the vendored pytest 9

rstest vendors **pytest 9.2.0**, unmodified, and plugins load *into* that
core, so each plugin's own code must support pytest 9 (its scorecard status
above is about parallel behavior only) and a `pytest<9` install pin is inert
at runtime; rstest warns when it sees one. The full rule is in
[Plugin versions vs the vendored core](../concepts/compatibility.md#plugin-versions-vs-the-vendored-core).

**`rstest -n 0` exercises every installed plugin against vendored pytest
9.2.0** and surfaces any pytest-9 incompatibility *exactly as a real pytest
upgrade would*, because that is effectively what it is. Clear it there first.

A stack that is warning-clean on a recent pytest 8.x is almost always
already pytest-9-clean; if it isn't, clear the deprecations *before* you
switch the runner
([Your suite runs on pytest 9](../getting-started/installation.md#your-suite-runs-on-pytest-9),
with the step-by-step in [Upgrading to pytest 9](upgrade-to-pytest9.md)).

### Known-good versions

The versions below are the ones the [compatibility corpus](../concepts/compatibility.md)
resolved and ran against vendored pytest 9.2.0. They are **known-good
floors to aim for, not proven minimums**: older releases were not tested,
and the corpus installs plugins unpinned, so a newer corpus run may resolve
newer versions. Every corpus run records the versions it installed, and the
rows are regenerated from that data with
`python3 corpus/plugin_versions.py --from-venvs` (reads the populated corpus
venvs under `corpus/work/*/venv`, so run the corpus first).
The declared range is the plugin's own `Requires-Dist` on pytest.

| Plugin | Verified with | Declared pytest range | Exercised by |
|---|---|---|---|
| pytest-django | 4.14.0 | `>=7.0.0` | django-allauth, pretix |
| pytest-asyncio | 1.4.0 / 1.4.1.post1 | `>=8.4` / `>=8.4,<10` | aiohttp, django-allauth, langchain, langgraph, pretix, structlog |
| hypothesis | 6.165.10 / 6.167.1 / 6.168.1 | `>=4.6` (`[pytest]` extra) | anyio, attrs, packaging, pandas, pydantic, python-dateutil, sympy |
| pytest-cov | 7.1.0 (coverage 7.16.0 / 7.17.2) | `>=7` | aiohttp, arrow, fastapi, langchain, pretix, pydantic, python-dateutil, requests |
| pytest-mock | 3.15.1 / 3.17.0 | `>=6.2.5` | aiohttp, anyio, arrow, langchain, langgraph, pretix, pydantic |
| pytest-sugar | 1.1.1 | `>=6.2.0` | fastapi, pretix |
| freezegun | 1.5.5 | none (no pytest dependency) | aiohttp, freezegun, itsdangerous, langchain, pretix, python-dateutil |
| pytest-html | 4.2.0 | `>=7` | e2e gate (`gate_pytest_html_real_plugin`), not a corpus suite |

If you are on an older release than the one listed, `rstest -n 0` is the
check: it either passes, or fails the same way a real pytest 9 upgrade would.

## What to move to `-n 0`, and why

pytest-html and pytest-sugar go quiet under the pool because rstest owns a
single merged terminal and runs no Python controller to aggregate worker
output. For HTML, a command-line `--html` is rstest's own merged report at
every worker count, so nothing moves. Only a workflow that needs
pytest-html's exact layout runs a `-n 0` pass, and it must pass the flag
after `--` (`rstest -n 0 -- --html=report.html`) or rstest takes it. The
parallel-safe report paths are in
[HTML & aggregated reporting](plugins.md#html-aggregated-reporting-under-parallelism).

## Go deeper

- [Plugins](plugins.md): how loading works, the tested-compatibility
  table, hook coverage, and the self-audit script for a home-grown reporter.
- [Top 100 plugin compatibility matrix](../reference/top-100-plugins.md):
  every plugin here except freezegun, plus 90 more, each with its verdict and V/i mark.
- [Plugins exercised by the corpus](../reference/corpus-plugins.md): the
  runtime inventory of which real suites load which plugins under rstest.
- [Compatibility](../concepts/compatibility.md): the parity contract, the
  vendored-pytest policy, and the known-gaps list.
- [Coverage](coverage.md): pytest-cov under the parallel pool, per-test
  contexts, and the diff-coverage gate.
