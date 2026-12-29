# Top 100 pytest plugins: rstest compatibility

The 100 most-downloaded pytest plugins (30-day PyPI counts via
[pythontest.com/top-pytest-plugins](https://pythontest.com/top-pytest-plugins/),
Aug–Sep 2026), each classified for how it behaves under rstest's parallel pool.
Ranks 1–50 are all runtime-verified; ranks 51–100 are
classified by category, with the code-touched and genuinely-risky ones
(pytest-mypy, the report aggregators), the plugins a corpus suite loads in
parallel, and the plugins whose own test suites pass `rstest plugin-check`
also runtime-`V`.

**Verdicts**

| Mark | Meaning |
|---|---|
| ✅ Works | Parallel-safe as-is; no change needed. |
| 🟦 Native | Works, but rstest ships a built-in that supersedes it (prefer the native flag). |
| ⚠️ Caveat | Works with a stated limitation, usually a subset that needs `-n 0`. |
| 🔶 `-n 0` | Run single-worker for this plugin's feature (terminal painting, benchmarks, ordering). |
| ➖ N/A | Unaffected by parallelism (assertion / fixture / format helpers). |

**Verified** column: **V** = exercised by an e2e gate, loaded by a
corpus suite, or the plugin's own test suite identical to pytest under the
pool ([plugin sweep](#plugin-sweep)) (per-plugin notes are in the
[tested-compat table](../guides/plugins.md#tested-compatibility); the runtime inventory is in
[Plugins exercised by the corpus](corpus-plugins.md)), or checked by hand on a
small suite where the note says so; **i** = inferred from the
plugin's category, not yet runtime-verified.

Plugin authors: `rstest plugin-check` in your plugin's repo prints your
plugin's row from its own test suite
([`plugin-check`](cli-commands.md#plugin-check)).

| # | Plugin | ~Downloads | Verdict | V | Note |
|---|---|---|---|---|---|
| 1 | pytest-asyncio | 275.9M | ✅ Works | V | Per-test event loop; vetted (rstest provides the worker context it sniffs). |
| 2 | pytest-json-ctrf | 273.0M | ✅ Works | V | Report aggregator: at `-n ≥ 2` the workers' reports are replayed into one controller-side session after the run, so the file lists every test (e2e gate). |
| 3 | pytest-cov | 235.9M | 🟦 Native | V | rstest orchestrates coverage combine across workers; native `--cov`. Vetted. `--cov` must be on the command line: from `addopts` it isn't combined at `-n ≥ 2` ([Coverage](../guides/coverage.md)). |
| 4 | pytest-xdist | 177.1M | ➖ N/A | V | Neutralized inside workers: rstest *is* the parallel runner; its options parse but stay inert. |
| 5 | pytest-mock | 105.0M | ✅ Works | V | Per-test `mocker` fixture; vetted. |
| 6 | pytest-timeout | 103.1M | 🟦 Native | V | Its ini `timeout =` setting fires in both modes. rstest has a native `--timeout` and honors `@pytest.mark.timeout` itself at every worker count; a command-line `--timeout` is rstest's and never reaches the plugin. To avoid two SIGALRM timers, uninstall the plugin or pass `-p no:timeout`. See [Plugins](../guides/plugins.md#tested-compatibility). |
| 7 | pytest-rerunfailures | 79.1M | 🟦 Native | V | [Unregistered in the pool](../concepts/xdist-hooks.md#when-self-provisioning-cant-apply-pytest-rerunfailures); rstest owns reruns (`--reruns`, `@mark.flaky`). |
| 8 | hypothesis | 48.3M | ✅ Works | V | Vetted; property-based per worker. Known gap: shared `.hypothesis` DB untested past `-n 8`. |
| 9 | pytest-metadata | 35.2M | ➖ N/A | V | Session metadata for report plugins; plugin active on workers, no parallel hazard (e2e gate). |
| 10 | pytest-env | 24.0M | ✅ Works | V | Env vars set on every worker (its hook runs in each worker session; e2e gate). |
| 11 | pytest-httpx | 22.9M | ✅ Works | V | Per-test httpx mock fixture; works under the pool (e2e gate runs one test at `-n 2`, so per-worker isolation itself isn't exercised). |
| 12 | pytest-html | 21.8M | ✅ Works | V | Its writer runs only on the xdist controller; at `-n ≥ 2` rstest replays the workers' reports into one controller-side session, so its report covers the whole suite (e2e gate). A command-line `--html` is rstest's native report; pytest-html's own takes `--html` from `addopts` or after `--`. |
| 13 | pytest-django | 21.6M | ✅ Works | V\* | Per-worker test DB suffixed by `workerid`. [Verified on SQLite only](corpus-plugins.md#what-pytest-djangos-evidence-covers). |
| 14 | pytest-split | 21.0M | 🟦 Native | V | Group selection is deselection (honored under the pool: e2e gate); rstest sharding is native `--shard K/N`. |
| 15 | pytest-repeat | 15.5M | ✅ Works | V | `@mark.repeat(N)` and `--count` expand at collection, so the copies distribute across workers, each run exactly once (e2e gate). |
| 16 | pytest-json-report | 15.0M | ✅ Works | V | Report aggregator, replayed controller-side at `-n ≥ 2`: every test, a crashed one as failed, a `--reruns` attempt as a rerun (e2e gate). |
| 17 | pytest-benchmark | 14.2M | ⚠️ Caveat | V | With a measuring flag (`--benchmark-only`, `--benchmark-json`, `--benchmark-autosave`, ...) benchmark tests run alone on one worker after the parallel phase, so the numbers are real; the table prints in the run's summary. Without one it stays auto-disabled (target runs once). `--benchmark-compare-fail` fails the run at any `-n`. e2e gate: JSON, autosave, `--benchmark-only` and `--benchmark-compare-fail` at `-n 2`, each benchmark after every plain test. |
| 18 | pytest-socket | 13.9M | ✅ Works | V | Loads under the pool in the langchain and urllib3 corpus suites at `-n auto`; `--allow-hosts` fails a hidden call on every worker, alongside `--doctor` (e2e `pytest-socket` gate); `--disable-socket` is not exercised. The recommended way to fail the calls doctor's NETWORK ACCESS lists. |
| 19 | syrupy | 13.4M | ✅ Works | V | Snapshot asserts are per-test; `--snapshot-update` runs in one process automatically (no same-file write races). Corpus: langchain (`libs/core`) + langgraph snapshot asserts at `-n auto`. |
| 20 | pytest-unordered | 11.0M | ➖ N/A | V | Assertion helper; works under the pool (e2e gate). |
| 21 | pytest-base-url | 10.2M | ✅ Works | V | Config/fixture only; `--base-url` reaches the fixture under the pool (e2e gate with one test, so one worker). |
| 22 | pytest-randomly | 10.0M | ✅ Works | V | rstest synthesizes the `randomly_seed` the controller would inject (one run-level seed, all workers agree); vetted. Native `--shuffle` also available. |
| 23 | pytest-icdiff | 9.7M | ➖ N/A | V | Assertion-diff repr; side-by-side diff reaches worker failure output (e2e gate). |
| 24 | pytest-playwright | 9.6M | ✅ Works | V | Per-worker browser context; `page` fixture works under the pool (e2e `plugin-services` gate). Its `--output DIR` reaches the plugin unless DIR is one of rstest's `--output` style names (then use `-- --output DIR`; see [shadowed flags](cli.md#shadowed-flags)). |
| 25 | pytest-homeassistant-custom-component | 9.4M | ✅ Works | V | Fixture bundle; per-worker `hass` fixture works under the pool (e2e `plugin-services` gate). |
| 26 | pytest-dependency | 8.9M | ✅ Works | V | The tests a `depends` entry links run as one chain on one worker, in collection order, under every `--dist` mode (e2e gate: cross-file, warm-cache and auto-lazy cases). Chain members are not rerun. An explicit `--collect lazy` can split a chain across files (it warns; auto-lazy stays off for such suites). |
| 27 | pytest-sugar | 8.2M | 🔶 `-n 0` | V | Terminal-rendering; sugar itself paints at `-n 0` only (rstest owns the terminal). Under the pool, use `--output bar` (the default on a live terminal at `-n ≥ 2`), rstest's parallel equivalent; `--force-sugar` at `-n ≥ 2` warns. Corpus-flagged as a benign silent/terminal case. |
| 28 | allure-pytest | 8.1M | ✅ Works | V | Writes one result file per test to a results dir: one file per test across workers (e2e gate). |
| 29 | pytest-custom-exit-code | 7.9M | ✅ Works | V | rstest applies `--suppress-tests-failed-exit-code` and `--suppress-no-test-exit-code` to the merged exit status, from the command line or `addopts` (e2e gate). A failure from an rstest gate (`--durations-regress`, `--fail-on-leak`, `--doctor-fail-on`, diff coverage) still fails the run. |
| 30 | pytest-instafail | 7.3M | 🟦 Native | V | Coexists under the pool (e2e gate); its inline failure printing is terminal-owned, and rstest streams failures natively (live progress). |
| 31 | pytest-postgresql | 6.6M | ✅ Works | V | Per-worker DB instance on a free port (e2e `plugin-services` gate). |
| 32 | pytest-recording | 6.1M | ✅ Works | V | VCR cassettes are per-test files; record and replay both parallel-safe. Corpus: langchain (`libs/langchain_v1` unit tests) VCR replay at `-n auto`. |
| 33 | pytest-order | 6.1M | ✅ Works | V | Ordered tests run as one chain on one worker, in the plugin's order, under every `--dist` mode (e2e gate); `--order-scope` gives one chain per module or class. Order relative to unmarked tests (`last` after everything else) holds only at `-n 0`. Chain members are not rerun. |
| 34 | pytest-aiohttp | 6.0M | ✅ Works | V | Vetted; per-test aiohttp loop. |
| 35 | pytest-dotenv | 5.5M | ✅ Works | V | `.env` loaded per worker (e2e gate). |
| 36 | pytest-subtests | 4.9M | ✅ Works | V | Sub-results ride the normal report hook; failing subtests attributed per worker (e2e gate). |
| 37 | pytest-testmon | 4.8M | 🟦 Native | V | Prefer rstest's native `--incremental` / coverage-skip. The plugin's shared `.testmondata` isn't concurrency-safe, so run it at `-n 0` if you keep it (e2e gate). |
| 38 | pytest-check | 4.0M | ➖ N/A | V | Soft multi-assert per test; all soft failures survive the merge (e2e gate). |
| 39 | pytest-httpserver | 3.9M | ✅ Works | V | Per-test server fixture works under the pool (e2e gate with one test). |
| 40 | pytest-timeouts | 3.7M | 🟦 Native | V | Phase timeouts; loads and coexists under the pool (e2e gate, which doesn't set its timeout options). rstest has native `--timeout` / `--worker-timeout`. |
| 41 | pytest-github-actions-annotate-failures | 3.7M | 🟦 Native | V | Coexists under the pool; rstest emits GitHub `::error` annotations natively via `--output github` (e2e gate). |
| 42 | pytest-bdd | 3.6M | ✅ Works | V | Generates items from `.feature` at collection; scenario runs under the pool (e2e gate). |
| 43 | pytest-durations | 3.5M | 🟦 Native | V | Coexists under the pool (e2e gate, without the plugin's own flag); its duration summary is terminal-owned. Prefer rstest's `--durations` and `--doctor`. |
| 44 | pytest-memray | 2.9M | ⚠️ Caveat | V | `@limit_memory` is enforced per worker process: same pass/fail under the pool as at `-n 0` (e2e gate). The `--memray` report prints in the run's summary, one per worker (e2e gate). Caveat: `--most-allocations` ranks within each worker, not across the suite. |
| 45 | pytest-codspeed | 2.9M | ⚠️ Caveat | V | The `benchmark` fixture + `@mark.benchmark` coexist under the pool, and `--codspeed` measures at any `-n` with each worker's results table in the run's summary (e2e gate). Caveat: benchmarks share the machine with the parallel tests; measure at `-n 0` for stable numbers. |
| 46 | pytest-random-order | 2.8M | ✅ Works | V | rstest seeds the `workerinput["random_order_seed"]` its `pytest_configure` reads unconditionally: without it the plugin KeyError'd every `-n ≥ 2` run (a dead controller path, now closed; e2e gate). All workers share the seed; global execution order still follows rstest's duration-first dispatch, so use `-n 0` or native `--shuffle` for a strict end-to-end shuffle. |
| 47 | pytest-factoryboy | 2.8M | ✅ Works | V | Fixture generation; registered factory fixture resolves on workers (e2e gate). |
| 48 | pytest-ordering | 2.8M | ✅ Works | V | Same as pytest-order: the `@mark.run(order=N)` tests run as one chain on one worker, in order (e2e gate). |
| 49 | pytest-snapshot | 2.6M | ✅ Works | V | Asserts parallel-safe; `--snapshot-update` runs in one process automatically, asserts under the pool (e2e gate). |
| 50 | pytest-retry | 2.6M | ✅ Works | V | [Each worker runs its own report server](../concepts/xdist-hooks.md#numprocesses-visibility), with or without pytest-xdist (e2e gate, langgraph corpus). Native reruns also available. |
| 51 | pytest-docker | 2.4M | ⚠️ Caveat | V | Session docker-compose fixture → one stack **per worker**. Fine if the service is per-worker; for one stack per run set [`shared-fixtures = ["@docker"]`](../guides/parallel-safety.md#share-one-session-fixture-across-workers) (e2e gate, Linux). |
| 52 | pytest-vcr | 2.3M | ✅ Works | V | Per-test VCR cassette files; record/replay parallel-safe (same class as pytest-recording #32). Own suite: 21 tests identical to pytest at `-n 2` ([plugin sweep](#plugin-sweep)). |
| 53 | pytest-lazy-fixtures | 2.2M | ➖ N/A | V | Resolves fixture *values* inside `parametrize`; no parallel interaction. Own suite: 43 tests identical to pytest at `-n 4` ([plugin sweep](#plugin-sweep)). |
| 54 | pytest-flakefinder | 2.1M | ✅ Works | V | Multiplies each item N× at collection; the copies distribute across workers like any parametrization. Own suite: 16 tests identical to pytest at `-n 2` ([plugin sweep](#plugin-sweep)). |
| 55 | pytest-profiling | 1.9M | ✅ Works | V | One whole-suite `prof/combined.prof`, `combined.svg` (`--profile-svg`) and summary table at any `-n`, merged after the run ([replay](#report-plugins-under-the-pool)). At `-n ≥ 2` the per-test `.prof` files are in `prof/gwN/` (`<pstats-dir>/gwN/`), one folder per worker (e2e gate). |
| 56 | pytest-celery | 1.9M | ⚠️ Caveat | V | **Set `PYTHONHASHSEED=0` for the run:** the plugin parametrizes over sets of brokers and backends, so test order differs per process and rstest usually refuses to start with `workers collected different test sets` ([why](../concepts/compatibility.md#unstable-parametrize-ids)). With it set, its own unit and integration suites (338 tests) match pytest at `-n 14`; its smoke tests were not run. Its broker, backend and worker containers are per test (function-scoped, parametrized), so there is nothing to share. celery's own `celery_session_app` / `celery_session_worker` run per worker and are refused in [`shared-fixtures`](../guides/parallel-safety.md#share-one-session-fixture-across-workers); for one broker per run, list your own session fixture that returns its URL. |
| 57 | pytest-watcher | 1.8M | 🟦 Native | V | External file-watch rerun wrapper around the pytest process, with no pytest plugin to load; rstest has native watch (`rstest --watch`, e2e gates). |
| 58 | pytest-datadir | 1.8M | ✅ Works | V | Per-test copied data-dir fixture; isolated per test/worker. Own suite: 17 tests identical to pytest at `-n 3` ([plugin sweep](#plugin-sweep)). |
| 59 | pytest-docker-tools | 1.7M | ⚠️ Caveat | V | Session-scoped fixtures (images, `scope="session"` containers) run **per worker**; [`shared-fixtures = ["@docker"]`](../guides/parallel-safety.md#share-one-session-fixture-across-workers) shares them all, Docker client included (e2e gate, Linux). |
| 60 | pytest-test-groups | 1.6M | 🟦 Native | V | `--test-group`/`--test-group-count` selection is deselection (honored under the pool); rstest sharding is native `--shard K/N`. Own suite: 17 tests identical to pytest at `-n 2` ([plugin sweep](#plugin-sweep)). |
| 61 | pytest-testinfra | 1.5M | ✅ Works | V | Per-test host/connection fixtures (ssh/docker/local); isolated per test. Its own suite (187 tests, Docker backends included) matches pytest at `-n 3`. |
| 62 | pytest-flask | 1.5M | ✅ Works | V | `live_server` binds an ephemeral port per worker; app/client fixtures are per-test. Own suite: 35 tests identical to pytest at `-n 6` ([plugin sweep](#plugin-sweep)). |
| 63 | pytest-freezegun | 1.4M | ✅ Works | V | In-process time freeze per worker (see the freezegun note in [Tested compatibility](../guides/plugins.md#tested-compatibility): don't put `now()` in parametrize IDs). It imports `distutils`: from Python 3.12 on, install setuptools too. Own suite: 13 tests identical to pytest at `-n 2`, on Python 3.11 ([plugin sweep](#plugin-sweep)). |
| 64 | pytest-freezer | 1.4M | ✅ Works | V | Same in-process time-freeze model as pytest-freezegun. Own suite: 6 tests identical to pytest at `-n 2` ([plugin sweep](#plugin-sweep)). |
| 65 | pytest-alembic | 1.3M | ✅ Works | V | Migration tests against your engine fixture: give each test or worker its own database. A SQLite migration suite passes at `-n 3` (e2e gate); no server database is exercised. |
| 66 | pytest-pretty | 1.2M | 🔶 `-n 0` | V | Rich terminal painting; rstest owns the terminal at `-n ≥ 2`, so its output shows only at `-n 0`. Results are unaffected: own suite: 2 tests identical to pytest at `-n 2` ([plugin sweep](#plugin-sweep)). |
| 67 | pytest-opentelemetry | 1.2M | ✅ Works | V | Emits a span per test on each worker; aggregate at the collector (per-worker exporters, no shared controller state). Own suite: 122 tests identical to pytest at `-n 14` ([plugin sweep](#plugin-sweep)). |
| 68 | pytest-qt | 1.2M | ✅ Works | V | Per-worker Qt app / `qtbot` fixture (needs a display, xvfb or `QT_QPA_PLATFORM=offscreen`, as under any runner). Own suite: 403 tests identical to pytest at `-n 9`, with PyQt6 ([plugin sweep](#plugin-sweep)). Its signal tests are timing-sensitive: one of seven pool runs had 2 differ. |
| 69 | pytest-describe | 1.2M | ✅ Works | V | Generates items from `describe`/`it` blocks at collection; distribute normally. Own suite: 58 tests identical to pytest at `-n 12` ([plugin sweep](#plugin-sweep)). |
| 70 | pytest-sftpserver | 1.1M | ✅ Works | V | Per-test SFTP server fixture on its own port (pytest-httpserver class #39). Own suite: 49 tests identical to pytest at `-n 2` ([plugin sweep](#plugin-sweep)). |
| 71 | pytest-regressions | 1.0M | ✅ Works | V | Data-file regression asserts are parallel-safe; `--force-regen` runs in one process automatically (no same-file write races, snapshot class #49). Own suite: 155 tests identical to pytest at `-n 9` ([plugin sweep](#plugin-sweep)). |
| 72 | pytest-deadfixtures | 1.0M | ✅ Works | V | `--dead-fixtures` is a whole-suite static scan; rstest runs it in one process with pytest's own output automatically (e2e gate). |
| 73 | pytest-cases | 1.0M | ⚠️ Caveat | V | Case collection/parametrization at collection time; no parallel hazard. But 3.10.1, the latest release, doesn't load on pytest 9 (`IdMaker.__init__()` `TypeError`), so with it installed every run stops at startup under rstest's vendored pytest 9.2, as under pytest 9.2 itself. Checked by hand. |
| 74 | pytest-reportportal | 1.0M | ✅ Works | V | One launch for the run: rstest starts a controller session before the pool for `--reportportal` ([live controller](../guides/plugins.md#live-controller-pytest-reportportal)). |
| 75 | pytest-ansible | 983K | ✅ Works | V | Per-test ansible host/inventory fixtures. Own suite: 394 tests identical to pytest at `-n 14` ([plugin sweep](#plugin-sweep)). |
| 76 | pytest-find-dependencies | 983K | ✅ Works | V | `--find-dependencies` reorders the whole suite to detect inter-test coupling; rstest runs it in one process with pytest's own output automatically. Own suite: 35 tests identical to pytest at `-n 2` ([plugin sweep](#plugin-sweep)). |
| 77 | pytest-watch | 946K | 🟦 Native | V | External rerun wrapper (`ptw`) with no pytest plugin to load; rstest has native watch (`rstest --watch`, e2e gates). |
| 78 | pytest-azurepipelines | 858K | ✅ Works | V | Under Azure Pipelines (`TF_BUILD`) a pool run replays its reports controller-side, so the `##vso[results.publish` line and its NUnit file cover the whole suite (e2e gate). |
| 79 | pytest-picked | 819K | 🟦 Native | V | Runs tests from git-changed files (selection = deselection); rstest has native changed-based selection. Own suite: 39 tests identical to pytest at `-n 2` ([plugin sweep](#plugin-sweep)). |
| 80 | pytest-anyio | 809K | ✅ Works | V | An empty package that installs `anyio`, whose built-in plugin runs the async tests per worker; that plugin is corpus-loaded in parallel (7 suites). |
| 81 | pytest-reportlog | 802K | ✅ Works | V | `--report-log` at `-n ≥ 2`: one file with every test, replayed controller-side after the run (e2e gate). |
| 82 | pytest-race | 793K | ✅ Works | V | `--race` runs one test concurrently in threads to surface races; per-test, in-process. Own suite: 1 test identical to pytest at `-n 2` ([plugin sweep](#plugin-sweep)). |
| 83 | pytest-assume | 790K | ➖ N/A | V | Soft multi-assert; all assumptions ride the normal report (pytest-check class #38). Own suite: 42 tests identical to pytest at `-n 2` ([plugin sweep](#plugin-sweep)). |
| 84 | pytest-md | 737K | ✅ Works | V | `--md` at `-n ≥ 2`: the whole-suite report, replayed controller-side after the run (e2e gate). |
| 85 | pytest-harvest | 731K | 🔶 `-n 0` | V | Collects fixture/test results into a whole-session store. At `-n ≥ 2` each worker's store holds only its own tests, so a test that reads it needs `-n 0` (e2e gate). It imports `distutils`: from Python 3.12 on, install setuptools too. |
| 86 | pytest-cache | 688K | ➖ N/A | V | Legacy backport of the now-core `cacheprovider`; pytest's own takes over, and a run with it installed passes at `-n 2`. Checked by hand. |
| 87 | pytest-doctestplus | 678K | ✅ Works | V | Enhanced doctests collected at collection time; rstest also has native `--doctest-modules`. Own suite: 71 tests identical to pytest at `-n 3` ([plugin sweep](#plugin-sweep)). |
| 88 | pytest-mpl | 677K | ✅ Works | V | Per-test matplotlib image compare; `--mpl-generate-path` / `--mpl-generate-hash-library` run in one process automatically. Own suite: 143 tests identical to pytest at `-n 13` ([plugin sweep](#plugin-sweep)). |
| 89 | pytest-variables | 661K | ✅ Works | V | `--variables <file>` delivered to every worker as a fixture (pytest-base-url class #21). Own suite: 31 tests identical to pytest at `-n 2` ([plugin sweep](#plugin-sweep)). |
| 90 | pytest-clarity | 651K | ➖ N/A | V | Assertion-diff prettifier; its diff reaches worker failure output at `-n 2` (e2e gate, with `-vv`). |
| 91 | pytest-nunit | 629K | ✅ Works | V | NUnit XML at `-n ≥ 2`: one file with every test, replayed controller-side after the run (e2e gate). |
| 92 | pytest-pylint | 616K | ✅ Works | V | Pylint-as-tests collected per file; runs per worker (shared pylint cache is a mild contention caveat). Own suite: 40 tests identical to pytest at `-n 2` ([plugin sweep](#plugin-sweep)). |
| 93 | pytest-lazy-fixture | 608K | ⚠️ Caveat | V | Legacy `lazy_fixture`; value-level, no parallel hazard. But 0.6.3, its last release (2020), breaks on pytest 8+: with it installed, every file with a parametrized test fails to collect (`CallSpec` has no `funcargs`), under pytest 9.2 as under rstest. Switch to pytest-lazy-fixtures (#53). Checked by hand. |
| 94 | pylint-pytest | 601K | ➖ N/A | V | A **pylint** plugin: it runs inside `pylint`, never in the test session, so rstest doesn't affect it. It needs the pytest package in the lint environment; 1.1.9.post1 crashes on pytest 9.2, so use `pytest<9.2` there until the [merged upstream fix](https://github.com/pylint-dev/pylint-pytest/pull/164) is released. Checked by hand. |
| 95 | pytest-examples | 595K | ✅ Works | V | Code-example / docstring testing. Own suite: 83 tests identical to pytest at `-n 7` ([plugin sweep](#plugin-sweep)). |
| 96 | pytest-pytestrail | 566K | ✅ Works | V | One TestRail run for the pool run, created and closed by rstest's controller session; a steps case runs on one worker ([pytest-pytestrail](../guides/plugins.md#pytest-pytestrail)). |
| 97 | pytest-mypy | 557K | ✅ Works | V | **Dead controller path closed.** Its worker branch reads `workerinput["mypy_config_stash_serialized"]`, a key only its xdist controller sets, so merely installing it `KeyError`'d every `-n ≥ 2` run. rstest now seeds a unique per-worker mypy results-cache path; mypy runs lazily per worker (`MypyResults.from_session`), so type errors surface identically at `-n auto` and `-n 0` (e2e gate). |
| 98 | pytest-csv | 552K | ✅ Works | V | `--csv` at `-n ≥ 2`: one CSV with every test, written once after the workers exit (e2e gate). |
| 99 | pytest-subprocess | 515K | ✅ Works | V | Per-test `fake_process` fixture; isolated per test. Own suite: 311 tests identical to pytest at `-n 11` ([plugin sweep](#plugin-sweep)). |
| 100 | pytest-flake8 | 506K | ⚠️ Caveat | V | flake8-as-tests collected per file. But 1.3.0, the latest release, doesn't load on pytest 9 (its `pytest_collect_file` takes the removed `path` argument), so with it installed every run stops at startup under rstest's vendored pytest 9.2, as under pytest 9.2 itself. Uninstall it and run `flake8` as its own step. Checked by hand. |

`V` = runtime-verified (an e2e gate exercises the feature, a corpus suite loads
the plugin at `-n auto`, the plugin's own suite passes the
[plugin sweep](#plugin-sweep), or a check by hand the note describes); `V*` = for pytest-django,
[verified only on SQLite](corpus-plugins.md#what-pytest-djangos-evidence-covers); `i` = inferred from
the plugin's category, not yet runtime-verified. No row is `i` today.

### Plugin sweep

`corpus/plugin_sweep.py` runs [`rstest plugin-check`](cli-commands.md#plugin-check)
on the plugins listed in `corpus/plugins.toml`, each at a pinned commit with
pytest pinned to the vendored version. A row it verifies says so in its note:
the plugin's own suite gave the same per-test outcomes under pytest and in
rstest's pool. That confirms the plugin coexists with the pool; it does not
promote 🟦 Native or ➖ N/A, which stay judgment calls. Identical can also mean
the same tests fail in both, so a red pytest baseline needs a look before its
row counts. Last run: rstest 0.17.0 plus unreleased changes, Python 3.14
(pytest-freezegun: 3.11), pytest 9.2.0 (2026-12-29).

## Summary by verdict (ranks 1–50)

- **✅ Works, 32:** the majority need nothing (json-ctrf, html, json-report, asyncio, mock, hypothesis, env, httpx, django, repeat, socket, syrupy, base-url, randomly, playwright, homeassistant, allure, custom-exit-code, postgresql, recording, order, ordering, aiohttp, dotenv, subtests, httpserver, bdd, factoryboy, snapshot, retry, random-order, dependency).
- **🟦 Native, 9:** rstest has a first-class replacement (cov, timeout, rerunfailures, split, instafail, testmon, timeouts, durations, github-actions-annotate).
- **🔶 `-n 0`, 1:** terminal painting wants single-worker (sugar).
- **⚠️ Caveat, 3:** works with a limit (benchmark, memray, codspeed).
- **➖ N/A, 5:** no parallel interaction (xdist neutralized, metadata, unordered, icdiff, check).

**46 of 50 run unchanged, via a native flag, or are unaffected; 3 more work
with a caveat; the last, pytest-sugar, wants `-n 0` for its terminal painting.** None of them crash under the pool.

The recurring fault line: a plugin that reads xdist-**controller**-injected
`workerinput` keys, aggregates from a single controller, or paints the terminal.
rstest closes the first class per plugin (seeding/emulation), replays worker
reports into one controller-side session for the second (the report plugins),
and owns the terminal and dispatch for the third.

## Summary by verdict (ranks 51–100)

- **✅ Works, 33:** profiling, reportlog, md, nunit, azurepipelines, reportportal, pytestrail, csv, vcr, flakefinder, datadir, testinfra, flask, deadfixtures, freezegun, freezer, find-dependencies, alembic, opentelemetry, qt, describe, sftpserver, regressions, ansible, anyio, race, doctestplus, mpl, variables, pylint, examples, mypy, subprocess.
- **🟦 Native, 4:** watcher, test-groups, watch, picked (rstest ships watch / sharding / changed-selection).
- **🔶 `-n 0`, 2:** harvest, pretty.
- **⚠️ Caveat, 6:** docker, celery, docker-tools; cases, lazy-fixture and flake8 are broken on pytest 9 itself.
- **➖ N/A, 5:** lazy-fixtures, assume, cache, clarity, pylint-pytest.

The fault line is the same as in the top 50: a plugin that reads
xdist-**controller**-injected `workerinput` keys (pytest-mypy, closed by seeding),
aggregates from a single controller (the reporters, replayed after the run),
or paints the terminal (pretty). None crash because of the pool.

## Report plugins under the pool

pytest-html, pytest-json-report, pytest-json-ctrf, pytest-reportlog,
pytest-md, pytest-nunit, pytest-csv and pytest-azurepipelines write their file
from the xdist controller only. Under the pool each worker spools the reports
a controller would receive; once the workers exit, rstest runs one
controller-side session that collects nothing and feeds those reports to the
plugins, so each writes its whole-suite file. pytest-profiling's per-test
profiles are merged in the same session. See
[report plugins under the pool](../guides/plugins.md#report-plugins-under-the-pool).
Other plugins that work only on the controller are not replayed:
[`--warn-on-dead-master-path`](cli.md#-warn-on-dead-master-path) names them.

No plugin has surfaced that works under pytest 9.2 and not under rstest.
