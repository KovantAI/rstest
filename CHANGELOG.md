# Changelog

All notable changes to rstest. Pre-1.0: minor behavior changes may occur
between 0.x releases and are listed here.

## Unreleased

### Features

- **Quarantine entries can expire.** End a line in the `--quarantine` file
  with `until=YYYY-MM-DD` and the test's failures count again after that day
  (UTC). The run lists expired entries, and `--auto-quarantine` doesn't pick
  them up. See
  [the guide](docs/guides/flaky-tests.md#expire-an-entry-until).
- **A full parallel run warns about `--quarantine` entries that match no
  test**, so entries for renamed or deleted tests don't pile up.

## 0.18.0 (2026-12-30)

### Features

- **`--stress-new N` catches a flaky test before it merges.** After the run,
  the tests that are new or edited in the diff run `N` more times, in fresh
  processes and a different order each time, and any failure exits 1 with the
  failure count, the traceback and a `rstest replay` command. The rounds record
  nothing in the run history. The GitHub Action uploads the failing round's
  schedule, and `rstest replay --ci` re-runs it. See
  [the guide](docs/guides/flaky-tests.md#keep-new-flakes-out-stress-new).
- **`rstest plugin-check` catches more of what the pool changes.** A plugin
  that paints the terminal (a `TerminalReporter` subclass or a
  `pytest_report_teststatus` hook) is now ⚠️ Caveat instead of ✅ Works, so
  the exit code is `1`. The row names the plugin's flags that rstest owns, and
  a note says when the workers never loaded the plugin. `--plugin-check-json`
  has them as `plugin.terminal`, `plugin.shadowed_flags` and `plugin.loaded`.
  See [`plugin-check`](docs/reference/cli-commands.md#plugin-check).
- **`--report-json` lists the loaded plugins** in `meta.plugins`, with their
  versions.
- **A flag that does nothing from `addopts` now warns.** In a parallel run,
  `--junitxml`, `--reruns`, `-n` and `--dist` set only in `addopts` or
  `PYTEST_ADDOPTS` were ignored without a word. rstest now prints one line per
  flag at the start of the run, with the fix; the exit code is unchanged. It
  stays quiet once the flag is on the rstest command line or in
  `[tool.rstest]`, so the `addopts` copy can stay for a pytest job. The
  existing `--cov` warning moved from the end of the run to the start. See
  [`addopts` and `PYTEST_ADDOPTS`](docs/guides/migrate-from-pytest.md#addopts-and-pytest_addopts).
- **Sharded runs can be replayed.** A `--shard K/N` run now writes a replay
  journal of its own tests, with full or lazy collection, so `rstest replay` and
  `rstest report --timeline` work on a failing shard. The GitHub Action uploads
  one per failing shard. `rstest replay --ci <run> --leg shard-1` picks shard 1
  even when there is a shard 10: a name that ends with the text wins. See
  [Replaying a CI failure](docs/guides/replay.md#3-replay-it).
- **`rstest shard-verify` covers `--collect lazy` shards.** It exited 1 with
  `no shard metadata` on their reports, so a CI gated on it could not use lazy
  collection. Their `--report-json` now has a `meta.shard_files` block, and the
  check goes by test file: each on exactly one shard, all collected without an
  error, every collected test reported. A mix of lazy and full shards fails.
  The job that runs `shard-verify` needs this version too. See
  [Lazy shards](docs/guides/sharding.md#lazy-shards).
- **Releases include a source distribution.** `pip install rstest` on a
  platform without a wheel, such as an Intel Mac, now compiles rstest instead
  of failing with "no matching distribution". It needs Rust 1.91 or newer. See
  [From source](docs/getting-started/installation.md#from-source).

### Behavior changes

- **Lazy collection runs a file over the fair share longest test first.** A
  file whose cached time is more than a second over an even per-worker share
  was already split across workers, but in file order, so a long test late in
  the file could start late and end the run alone. Its tests cached at 1s or
  more now go first, each followed by a shorter one. aiohttp at `-n 8`: 57s,
  from 81s (full collection: 67s). `--dist loadfile` keeps every file whole
  and in order. See
  [when lazy doesn't win](docs/concepts/lazy-collection.md#when-it-doesnt).

### Performance

- **A slow test no longer waits behind a slower one.** A worker is sent the
  test after the one it runs, and near the start of a `--dist load` run that
  was the next slow test, which then waited out the first while other workers
  went idle. It is a short test now, and slow tests stay queued for the next
  free worker. Costly module groups and pytest-dependency chains count as
  slow tests here. See
  [Dispatch order](docs/concepts/scheduling.md#dispatch-order).
- **Tests that are slow to tear down are scheduled as slow tests.** The
  duration cache held a test's call time and the setup of its own
  function-scoped fixtures, but not their teardown, so a test with a 3s
  teardown looked instant and several could land on one worker. The teardown
  is now recorded and counted, in shared caches too. Module, class and session
  fixtures torn down by the last test that used them are not charged to it.
  Everything that reads the cached times moves with it: `--shard` splits,
  `-n auto` worker counts and `--budget` picks can change once, after the
  first run with this version. Upgrade all shards of a run together.
  `--durations-regress` still compares call time only.

### Fixes

- **`--incremental` works in a suite that touches its own templates.** A
  non-Python file that coverage measures (a Jinja template) and that was
  touched while the tests ran made rstest drop the whole record of green tests,
  so a suite with a test that does so on every run never skipped anything
  (jinja2: 0 of 911 tests skipped, now 897). Only the tests that rendered the
  file run again now. A Python file saved during the run still drops the record.
- **`PYTEST_XDIST_WORKER` is set while conftests are imported.** Workers set it,
  `PYTEST_XDIST_WORKER_COUNT` and `PYTEST_XDIST_TESTRUNUID` only once pytest was
  configured, after the initial conftests were imported. A conftest that picks
  its database from the worker id at import, which works under pytest-xdist,
  saw no id, so every worker used the same database.
- **`--since-green` keeps running a test that failed under quarantine.** A run
  whose only failures are quarantined exits 0 and moves the baseline, so the
  next run no longer selected the broken test: it said "no tests affected"
  while a full run without the quarantine failed. The test's file is now
  selected again on every run until it passes.
- **`--cov-fail-under` in `addopts` is enforced in a parallel run.** With
  `--cov` on the command line and the threshold in `addopts` or
  `PYTEST_ADDOPTS`, pytest exited 1 below it and rstest exited 0. The other
  `--cov-*` flags there (`--cov-report`, `--cov-config`, ...) are read too, and
  the command line wins. A job that runs only part of the suite (a shard,
  `--changed`) can now fail such a threshold, as under pytest: pass
  `--cov-fail-under=0` there. See [Coverage](docs/guides/coverage.md).
- **`-o addopts=...` replaces the ini `addopts` everywhere.** rstest still read
  the ini value for its own decisions, such as the coverage scope.
- **`worker_id` and `testrun_uid` raise no pytest deprecation.** Every test
  using them failed in setup under `-W error::pytest.PytestDeprecationWarning`,
  the check the [pytest 9 guide](docs/guides/upgrade-to-pytest9.md) recommends.
- **The automatic lazy choice notices tests lazy collection loses.** A test
  whose parameters come from what another test file registers on import doesn't
  exist when that file was not imported first, so a run auto switched to lazy
  could stay green without it (pandas: 2 tests). rstest now warns when a lazy
  run it chose reports fewer tests from an unchanged file, and uses full
  collection for those args until the file is edited. See
  [Lazy collection](docs/concepts/lazy-collection.md#the-compatibility-trade).
- **The automatic lazy choice counts on lazy splitting a long file.** Lazy
  collection splits a file well over the fair share across workers, but the
  choice still judged it as pinned to one, and kept full collection for any
  suite with such a file. A file counts against lazy now only when lazy keeps
  it whole (`--dist loadfile`) or its tests are too short for a split to pay
  off (under 1ms on average). A single long test, which full collection can't
  split either, no longer counts. See
  [Lazy collection](docs/concepts/lazy-collection.md#auto-default).
- **Tests a run deselects or skips no longer weigh on its lazy collection.** The
  times of an opt-in tier stayed in the duration cache and counted for every
  file the tier shares with other tests. They kept default runs on full
  collection, and raised the fair share so far that a long file was not split.
  rstest now records what each file's tests cost per set of run args.
- **A run of a few files no longer replaces the whole suite's records.**
  `collect.json` and `mode_wall.json` held one record each, so after any narrow
  run the automatic lazy choice had nothing to compare. They are kept per set
  of run args now, the wall times per worker count too. Files in the old format
  are rebuilt.
- **The automatic lazy choice can find out that lazy is slower.** It compares
  the last lazy run with the last full one, but once it picked lazy it never
  ran full collection again, so with the full record aged out, or taken at
  another worker or test count, a slower lazy stayed picked. The next run with
  the same args now uses full collection once, with a note, and the faster
  mode is kept. The first run with a cold cache no longer counts as the full
  measurement: it was scheduled without timings. See
  [Lazy collection](docs/concepts/lazy-collection.md#auto-default).
- **Tests that skip from a slow fixture are scheduled by the time they take.**
  A skip in setup has no call phase, so the duration cache left the test out
  and its file looked free. With 16 tests that each waited 8s for a missing
  Redis before skipping, `--collect lazy` kept them all on one worker: 130s.
- **`--collect lazy` can use more workers than there are test files.** The
  count was capped at the number of files, even when one file was heavy enough
  to be split across workers. It now goes past that by as many workers as the
  heavy file's tests can keep busy (never under `--dist loadfile`).
- **Lazy collection calls `pytest_report_collectionfinish` once per worker.**
  Each batch of files a lazy worker collected called every plugin's hook
  again, for report lines a worker never shows. tach's plugin walks its whole
  test cache there, even without `--tach`, which cost about 8s per worker on
  a 360-file suite.
- **`audit` and `bisect` no longer write to the project's `.rstest_cache`.**
  Their child runs were recorded like real ones: a test only `bisect` made
  fail gained failures in `flakes.json`, and `rstest replay` after an `audit`
  replayed the audit's run. They now use a private copy of the cache, deleted
  at the end. `migrate-check` and `xdist-removal-check` do too, so a first
  `migrate-check` no longer leaves recorded durations behind.
- **Idle lazy workers no longer sit on their last test.** Under
  `--collect lazy` a worker holds its last test until no more work can reach
  it, and another worker's own queue or collection counted as such work even
  when nothing could be taken from it. The held test, however long, waited for
  that worker to get through its queue.
- **pytest-profiling no longer turns a green parallel run red, and profiles
  the whole suite.** At `-n 2` and above every worker wrote and read back the
  same `prof/combined.prof`, so `--profile` often ended in
  `ERROR <session: EOFError>`, and the file held one worker's tests. Per-test
  files now go to `prof/gwN/` (under `--pstats-dir` when set), and after the
  run rstest merges them into one `prof/combined.prof`, one `combined.svg`
  with `--profile-svg`, and one summary table.
  See [the plugin table](docs/reference/top-100-plugins.md).
- **`rstest plugin-check` no longer reports a difference for plugins that
  remember passed files.** Its runs shared one pytest cache, so pytest-pylint
  skipped in the later runs what had passed in the first. Each run has its own
  cache directory now.
- **Windows: plugin summary sections are no longer lost in single-process
  runs.** At `-n 0`, rstest took a piped stdout for `NUL` and dropped what
  plugins print in `pytest_terminal_summary`, such as pytest-profiling's
  table.

## 0.17.0 (2026-12-28)

### Features

- **`rstest replay --ci <run>` replays a failed GitHub Actions run.** Pass
  the run id or URL: rstest fetches the run's `rstest-replay-*` journal with
  the `gh` CLI and replays it, no manual download. `--leg` picks one when a
  matrix uploaded several. The bundled action now uploads that journal when
  tests fail (new `upload-replay` input, on by default; not under `shard`),
  so the upload step in the replay guide is no longer needed. See
  [Replaying a CI failure locally](docs/guides/replay.md).
- **`--watch --incremental` reruns only the edited tests.** With
  `--cov=. --cov-context=test`, a save skips the tests in the picked files
  that were green and whose body, covered functions and imports are
  unchanged. A watch cycle on one file usually sizes `-n auto` to one
  worker, which turned `--incremental` off with "needs the parallel pool"
  on every cycle; at `-n 0/1` under `--watch` it now runs a one-worker pool
  instead. See
  [test-level reruns](docs/guides/watch-mode.md#test-level-reruns).
- **`rstest report --fleet` reports across many suites' shared caches.**
  Pass each suite's `--cache-remote` (or a local `.rstest_cache` dir), named
  with `name=` when needed: it lists the suites by median wall, the
  flakiest tests across all of them and each suite's fixture hotspots, as
  text, `--json` or an `--out` HTML page. An unreadable remote gets one row
  and the rest still report. See
  [many suites at once](docs/reference/cli-commands.md#many-suites-at-once-fleet).

- **`rstest report` charts run metrics over time.** The dashboard now draws
  wall time, parallel efficiency (with worker imbalance) and the long pole
  per run, so a slow drop in efficiency or a growing slowest test shows up
  without passing `--doctor` on every run. Derived from what every run
  since 0.16 already records; older runs show as gaps. With no local
  history in a GitHub checkout, it reads the repo's `rstest-seg-*`
  artifacts through `gh`. See [`report`](docs/reference/cli-commands.md#report).
- **`rstest report --fleet gh:ORG` reads a whole GitHub org.** Each repo's
  `rstest-seg-*` artifacts from default-branch push runs become one suite
  per scope, through the `gh` CLI; `--fleet` with no SPEC uses this job's
  or checkout's owner. Each suite now shows its newest run's wall,
  efficiency and long pole against the median of the 10 runs before it,
  and `--sort regress` ranks suites by wall rise. See
  [a GitHub org as the source](docs/reference/cli-commands.md#a-github-org-as-the-source).
- **`rstest report --fleet gl:GROUP` reads a whole GitLab group.** Each
  project's `rstest-seg-*` job artifacts from default-branch push pipelines
  become one suite per scope, subgroups included, through the `glab` CLI.
  In a GitLab CI job or a GitLab checkout, `--fleet` with no SPEC uses the
  top-level group, and plain `rstest report` with no local history reads
  the project. See
  [a GitLab group as the source](docs/reference/cli-commands.md#a-gitlab-group-as-the-source).
- **The bundled action uploads each default-branch push's history by
  default.** With the default `actions-cache` backend it now publishes one
  `rstest-seg-*` artifact per push to the default branch (kept 30 days), so
  `rstest report --fleet gh:ORG` sees the repo with no setup. It needs
  rstest 0.16 or later; `upload-history: false` turns it off. See
  [Org-wide report](.github/actions/rstest/README.md#org-wide-report).

### Behavior changes

- **A monorepo's worker split no longer swings from run to run.** Projects
  were weighted by their last wall time, which depends on the workers they
  got: a big share made a project look cheap and cost it workers on the next
  run. They are now weighted by work (test calls plus fixture setup and
  teardown), recorded in `wall.json`. The first run after the upgrade still
  uses the old weight. See
  [Worker budget and scheduling](docs/concepts/monorepo.md#worker-budget-and-scheduling).
- **The corpus bench gate warns on noise instead of failing.**
  `corpus/bench.py` re-measures slow outlier runs on the gated points, keeps
  every raw wall in `bench.json`, and warns (job green) when the best speedup
  is within `--floor-tolerance` (default 10%) under `--floor` or the runs stay
  noisy. `--floor` now defaults to 1.2x with `--cold` (2.0x warm), since a
  cold run can't spread one long file across workers.
- **Every JSON cache file carries a schema version.** `flakes.json`,
  `durations.json`, `memory.json`, `wall.json`, `collect.json`,
  `mode_wall.json`, `scope_costs.json` and the warm template's
  `manifest.json` now hold a `schema` field, so a future format change
  starts that cache cold instead of misreading it. A file written by an
  earlier release has no version and is ignored: the first run after the
  upgrade has no cached durations, flake history or walls, and rebuilds
  them. `flakes.json` keeps its entries under `tests`
  ([flake log schema](docs/reference/schemas/flake-log.md)); tools that
  read it need that one change. Share a cache only between machines on
  this release or later
  ([Reliability](docs/guides/ci-shared-cache.md#reliability)).
- **The `--since-green` baseline is now `since_green_baseline.json`.** It
  was `last_green.json`, a name easy to confuse with `green_env.json`, the
  environment of the last whole-suite green run that `rstest since-green`
  reads. The two record different runs, so both stay. The old file is not
  read: the first `--since-green` run after the upgrade runs everything and
  sets the new baseline. Delete a leftover `last_green.json` by hand. See
  [Caching](docs/concepts/caching.md) for which file holds what, including
  why `flakes.json` and the run history can disagree
  ([Flake counts and run history](docs/concepts/caching.md#flake-counts-and-run-history)).

### Performance

- **`--output json` and `--stream-json` cost less per test.** A passed
  test's call and teardown reports now reach the controller in one write
  with the end of the test instead of one write each; its setup report
  still goes out at once, so an editor marks the test running when it
  starts. Under `--output json` stdout is buffered and flushed every
  100ms, as `--stream-json` already was. On 100k trivial tests at `-n 8`
  the controller's CPU drops from about 6.1s to 3.5s (plain output: 2.0s).

### Fixes

- **`-n 1` no longer holds back finished tests' JSON lines during a slow
  test.** The single-worker run flushes `--stream-json` (and now
  `--output json`) before it waits for the next event, so a reader sees
  every finished test while the next one still runs.
- **A green `--shard` no longer advances the `--since-green` baseline.** One
  passing shard recorded `HEAD` as green for the whole suite, so a later
  `--since-green` run could skip tests that were failing on another shard.
  A sharded run now keeps the old baseline and says so, as `-k` and
  `--budget` runs do. See
  [How the baseline advances](docs/guides/since-green.md#how-the-baseline-advances).
- **The action's `cache-backend: artifact` uploads its segments.** They are
  staged in a dot-directory, which `actions/upload-artifact` skips by
  default, so nothing was uploaded and later runs never warmed from them.

## 0.16.0 (2026-12-22)

### Features

- **`rstest report --timeline` draws when each worker was busy.** One row
  per worker of a parallel run: startup, busy and idle time as a text
  gantt, then each worker's busy share, test count, idle tail and the
  longest test. It reads the replay journal, which now also records each
  test's start and stop, so `--journal latest.json` draws a CI run too;
  `--json` gives the same data. See
  [`report --timeline`](docs/reference/cli-commands.md#report-timeline).

- **`rstest plugin-check`: a compatibility row from a plugin's own suite.**
  Run inside a pytest plugin's repo, it runs the plugin's test suite under
  pytest, under rstest in a pool and, when the pool differs, at `-n 0`, then
  prints one row in the top-100 table format: ✅ Works, ⚠️ Caveat, 🔶 `-n 0`
  or ❓ Differs serially. `--plugin-check-json` writes it for CI. Exit `0`
  for Works, `1` otherwise, `2` with no verdict. See
  [`plugin-check`](docs/reference/cli-commands.md#plugin-check).
- **`--python 3.10,3.12,3.13t` runs a Python version matrix in one
  invocation.** Each interpreter runs the suite at the same time, sharing
  one `-n` budget, with its own cache dir (`.rstest_cache/matrix/<label>`).
  One summary gives a verdict per interpreter, the exit code is the worst,
  `--report-json` is merged (keys `py3.12/<nodeid>`, per-label status under
  `meta.interpreters`), and `--junitxml` / `--html` get one file per label.
  Entries must already have rstest and the project's deps installed. Ranges
  like `>=3.12,<3.13` still mean one interpreter. See
  [`--python`](docs/reference/cli.md#-python-path-or-version).
- **`shared-fixtures = ["django_db_setup"]`: migrate once, clone per
  worker.** One worker migrates a template test database and every worker
  clones it (Postgres `CREATE DATABASE ... TEMPLATE`, a file copy for
  SQLite), instead of each worker running `migrate`. The template is kept
  and reused while the migration files are unchanged. Listing
  pytest-django's `django_db_setup` was refused before; an override of it in
  a conftest still is. See
  [Migrate a Django test database once](docs/guides/parallel-safety.md#migrate-a-django-test-database-once).
- **Plugins' terminal summaries show under the pool.** At `-n ≥ 2` worker
  stdout is not the terminal, so whatever a plugin or conftest wrote from
  `pytest_terminal_summary` (pytest-memray's report, a custom section) or
  printed at session finish (pytest-codspeed's results table) was lost.
  Workers now send that output to rstest, which prints it in the run's
  summary where pytest does: one section per worker, a section every worker
  sent alike once. pytest-benchmark's table moves there from stderr. See
  [Hook coverage](docs/guides/plugins.md#hook-coverage).
- **`rstest xdist-removal-check --fix` rewrites the pytest config for you.**
  It drops the xdist flags from `addopts` and moves `-n` / `--dist` to
  `[tool.rstest]` (`--dist no` becomes `numprocesses = 0`). It also removes
  `pytest-xdist` from `required_plugins` and xdist's ini keys. Comments,
  quoting, other keys, line endings and permissions stay as they were. With
  no `pyproject.toml` up the tree it creates one holding only
  `[tool.rstest]`. The config is re-scanned after the write, and the
  original files come back if anything is off. A conflicting
  `[tool.rstest]` value, `PYTEST_ADDOPTS` and source findings are left as
  reported. The JSON report gains a `fixed` field per finding. See
  [`--fix`](docs/reference/cli-commands.md#-fix).
- **`shared-fixtures = ["@testcontainers"]`: one container per run.** The
  `@testcontainers` set shares every session fixture whose code uses
  testcontainers, without listing names. Each worker gets the container bound
  to its own Docker client. A member whose value can't be shared (a client
  that does not pickle, or `None` from a fixture that sets an env var) now
  stays per worker with a warning instead of failing; this applies to
  `@docker` members too. See
  [Share one session fixture](docs/guides/parallel-safety.md#share-one-session-fixture-across-workers).
- **`shared-fixtures = ["@docker"]`: one Docker stack per run.** The `@docker`
  set shares pytest-docker's `docker_services` and every session-scoped
  pytest-docker-tools fixture, without listing names. pytest-docker-tools
  values hold a Docker client, which does not pickle: each worker now gets the
  value bound to its own client. See
  [Share one session fixture](docs/guides/parallel-safety.md#share-one-session-fixture-across-workers).
- **Single-process plugin flags run in one process automatically.**
  `--dead-fixtures`, `--find-dependencies`, `--snapshot-update`,
  `--force-regen`, `--mpl-generate-path` and `--mpl-generate-hash-library`
  now switch the run to one process with pytest's own output, like `--pdb`.
  Under the pool the deadfixtures and find-dependencies reports went to a
  worker's `/dev/null`, and baseline writes from several workers raced on
  the same files. An explicit `-n N` with one of these flags warns that it
  is ignored.
- **Report plugins write whole-suite files under the pool.** pytest-html,
  pytest-json-report, pytest-json-ctrf, pytest-reportlog, pytest-md,
  pytest-nunit, pytest-csv and pytest-azurepipelines write from the xdist
  controller only, so at `-n ≥ 2` they wrote nothing, an empty report or a
  racy per-worker file. Each pool worker now spools its reports, and after
  the run rstest replays them into one controller-side session: every
  plugin writes its file for the whole suite, crashed tests included as
  failures and `--reruns` attempts as reruns. Under Azure Pipelines
  (`TF_BUILD`) pytest-azurepipelines gets its `##vso` lines the same way.
  The warning that these flags produce no usable report under the pool is
  gone. See
  [Report plugins under the pool](docs/guides/plugins.md#report-plugins-under-the-pool).
- **pytest-reportportal reports the pool run into one launch.** The plugin
  starts its launch on the xdist controller and hands it to workers from
  `pytest_configure_node`, so at `-n ≥ 2` every worker stopped with
  `KeyError: 'py_test_service'`. With `--reportportal`, rstest now starts a
  controller session before the pool: it starts the launch, gives each
  worker the plugin's `workerinput` keys, and finishes the launch after the
  run. See
  [Live controller: pytest-reportportal](docs/guides/plugins.md#live-controller-pytest-reportportal).
- **pytest-pytestrail reports the pool run into one TestRail run.** The
  plugin has no xdist support, so at `-n ≥ 2` each worker created its own
  run (`--tr-project-id`), closed its run while others still reported
  (`--tr-close-on-complete`), and a steps case was sent with only the steps
  its last worker ran. With `--pytestrail` (or ini `pytestrail = true`),
  rstest's controller session now creates the run and closes it after the
  run, workers report into it, and every step of a steps case runs on one
  worker, in order. See
  [pytest-pytestrail](docs/guides/plugins.md#pytest-pytestrail).
- **`rstest report --cost` shows what CI runs cost and how far `-n` can
  drop.** Every run now records its wall time, worker count, the runner's
  core count and each worker's busy time in the run history. `rstest report
  --cost` reads them per runner size and `-n`: median wall, billed
  core-minutes per run, how busy the workers were, how many sat idle 40% or
  more of the run, and the smallest `-n` that keeps the wall within 10%
  (`--json` for dashboards). Before, only `--doctor` showed worker load, for
  one run. The history file moves to schema 4: share a cache only between
  machines on this release or later
  ([Reliability](docs/guides/ci-shared-cache.md#reliability)). See
  [What runs cost](docs/reference/cli-commands.md#what-runs-cost-cost).

### Fixes

- **No false `--benchmark-compare-fail` warning under the pool.** rstest
  warned that a pytest-benchmark regression fails the run only at `-n 0`. It
  already failed a pool run too (exit 1, `ERROR <session:
  PerformanceRegression>`); the warning is gone.
- **A shared fixture's `request.addfinalizer` teardown waits for every
  worker.** It ran when the worker that set the fixture up ended its session,
  so a shared pytest-docker-tools container was removed while other workers
  still used it. It now runs with the shared teardown. celery's
  `celery_session_app` and `celery_session_worker` are refused in
  `shared-fixtures`, since their worker thread runs only in one process.
- **pytest-custom-exit-code's flags now set rstest's exit status.**
  `--suppress-tests-failed-exit-code` and `--suppress-no-test-exit-code`
  changed each worker's status but not the merged one rstest exits with, so
  a failing run under the pool (or with `--reruns`) still exited 1. rstest
  now applies them itself, from the command line or `addopts`. A failure
  from an rstest gate (`--durations-regress`, `--fail-on-leak`,
  `--doctor-fail-on`, diff coverage) still fails the run.
- **`--force-sugar` under the pool now says why nothing paints.** At
  `-n ≥ 2` pytest-sugar runs in workers whose stdout is not the terminal, so
  `--force-sugar` did nothing, silently. rstest now warns and points at
  `--output bar`, its parallel equivalent (the default on a live terminal).
  See [pytest-sugar](docs/guides/plugins.md).

- **Auto-lazy judges the files this run selects, not the whole cache.** One
  `-m` run of an expensive opt-in tier cached a long-pole file, and every
  later default run kept full collection over a file it never ran. rstest
  now records, per set of run args, which files reported tests
  (`.rstest_cache/selected_files.json`) and the automatic collection choice
  weighs only those. A selection seen for the first time is judged on the
  whole cache, as before. See [Lazy collection](docs/concepts/lazy-collection.md).
- **A failed subtest's traceback header names the subtest.** The failures
  section printed the bare nodeid for both the subtest and its parent, so two
  identical `--- FAILED t.py::test_x ---` headers appeared. The subtest's now
  reads `--- FAILED t.py::test_x (i=1) ---`, as pytest's does.

## 0.15.0 (2026-12-21)

### Features

- **`--help-json`: rstest's flags, machine-readable.** Prints every
  rstest-owned flag as JSON (long and short form, whether it takes a value,
  whether it is accepted after a subcommand) plus, per subcommand, every
  flag it accepts, then exits. Editor and CI integrations that pass user args on to a
  subcommand can drop rstest's run flags (a usage error there) and keep the
  pytest options, instead of hand-copying the flag list. See
  [`--help-json`](docs/reference/cli.md#-help-json).

- **One session fixture for the whole run.** List session fixtures in
  `[tool.rstest] shared-fixtures = ["docker_services"]` and the first worker
  that needs one sets it up; every other worker gets its (pickled) value, and
  it is torn down once, after the last worker using it. One docker-compose
  stack or broker per run instead of one per worker, for conftest and plugin
  fixtures alike (pytest-docker, pytest-celery, pytest-docker-tools).
  `django_db_setup` is refused: sharing it would leave every worker but
  one on the real database. See
  [Share one session fixture across workers](docs/guides/parallel-safety.md#share-one-session-fixture-across-workers).

- **`rstest evaluate`: the adoption benchmark as one command.** Runs the
  suite under pytest (serial), pytest-xdist `-n auto` when installed, and
  rstest `-n auto` cold (empty private cache) then warm, and prints one
  markdown table of wall time, speedup and per-test parity against pytest,
  ready to paste into a pull request. The project's `.rstest_cache` is left
  alone. Exits 1 when rstest's outcomes differ from pytest's. See
  [`evaluate`](docs/reference/cli-commands.md#evaluate).

- **Salvage hung and cancelled jobs.** `--deadline 25m` stops the whole run
  when the time passes, names and fails each running test, and writes the
  summary, replay journal and reports before exiting 2. Set it under the CI
  job limit so a hang still leaves its artifacts. On Windows, Ctrl+C,
  Ctrl+Break and a CI job cancellation now do the same instead of ending the
  run with nothing written. Also settable as `[tool.rstest] deadline`. See
  [`--deadline`](docs/reference/cli.md#-deadline-duration).

- **`rstest mcp`: an MCP server for coding agents.** Gives an agent `run`,
  `explain`, `flaky`, `bisect` and `replay` as tools with JSON results, so it
  no longer parses terminal output. `run` returns the exit status, the counts
  and only the failures, with their failure text, shared causes and import
  errors. Cancelling a call stops the run. The Claude Code plugin registers
  the server, and `rstest install-skills` prints the `claude mcp add` line.
  The `rstest-triage` skill uses the tools when they are connected. See
  [MCP server](docs/guides/mcp.md).

- **Faster first run without a duration cache.** With no recorded duration
  for any test, `--dist load` now sends chunks about 16x smaller, so a file
  of slow tests spreads over the workers instead of landing on one as a
  single chunk. aiohttp at `-n 8`, cold: 150s to 72s (warm: 67s); fastapi
  16s to 7s; urllib3 at `-n 4` 55s to 29s; packaging (61,000 fast tests)
  unchanged. Modules spread over more workers on that run, so a race between
  tests that share state across modules can show up sooner. See
  [Scheduling](docs/concepts/scheduling.md#dispatch-order).

- **`--fork-pool=app` works with `--cov`.** The warm template now measures
  its own imports, with the workers' `--cov` settings, and the combined
  report merges them, so `def` and `class` lines and other module-level code
  still count though no worker runs them again. `--cov` used to turn `app`
  off, and `--watch` with `--cov` now keeps its warm template too. `--cov`
  set only in `addopts` still turns `app` off: pass it on the command line.
  See [`--fork-pool`](docs/reference/cli.md#-fork-pool).

- **pytest-xdist's `-n logical`, `--dist worksteal` and `--dist no` are
  accepted**, so xdist CI lines run on rstest unchanged. `-n logical` runs
  as `-n auto`, `--dist worksteal` as `load`, and `--dist no` as `load` with
  `-n` or single-worker mode without it (as in xdist). All three used to be
  rejected. See [Migrating from pytest-xdist](docs/guides/migrate-from-xdist.md#flag-map).

### Performance

- **Less per-test overhead in the workers.** A passed test now costs one
  pipe write instead of four: its reports go out with `item_done`, while a
  failure, a skip and anything a live stream (`--stream-json`, `--output
  json`) shows still go out at once. Passed setup and teardown reports carry
  only their outcome and duration. The per-test hooks for `--timeout`, the
  network guard, input tracking and doctor CPU times are dropped after
  collection when none of those is on. The orchestrator reads a busy worker's
  pipe without a `poll()` before every read. 10,000 trivial tests: `-n 1`
  2.21s to 2.05s, `-n 4` 0.78s to 0.76s. A worker killed while its test is
  in teardown (a hang under `--timeout`) no longer reports that test's
  passed call phase: the test shows as the crash.

### Behavior changes

- **Lazy collection splits a file that would hold up the run.** A file whose
  cached time (plus the per-test cost the cache doesn't time) is more than a
  second over an even per-worker share no longer runs whole on one worker:
  once no files are left to hand out, an idle worker takes half the rest of
  its tests and collects that file again. Every other file still runs whole,
  in file order. One 4s file among twelve small ones at `-n 4`: 4.4s to
  2.4s. Part of a split file now runs alongside the rest on another worker,
  and its module fixtures are set up once more there, so a file whose tests
  depend on running in order can fail; `--dist loadfile` keeps every file
  whole. aiohttp at `-n 8` under `--collect lazy`: 158s to 81s. Automatic
  collection still keeps full collection for a suite with such a file: the
  split still loses to it (aiohttp: 67s). See
  [Lazy collection](docs/concepts/lazy-collection.md#when-it-doesnt).

### Fixes

- **A session error no longer stops a `--collect lazy` run.** An error that
  escapes a worker's pytest session (a warning raised at unconfigure under
  `filterwarnings = error`, such as a leaked socket's `ResourceWarning`) was
  taken for a collection error: the run exited 2 instead of 1. It now exits
  1, as with full collection and pytest.

- **pytest-benchmark measures under the pool.** `-n 2 --benchmark-only` failed
  with "Can't have both --benchmark-only and --benchmark-disable", and
  `--benchmark-json` / `--benchmark-autosave` wrote nothing at `-n ≥ 2`. With
  a measuring flag, tests using the `benchmark` fixture now run alone on one
  worker after the parallel phase, write the JSON, and print the table.
  `--benchmark-compare-fail` still fails the run only at `-n 0` (rstest warns).

- **pytest-dependency works under the pool.** It keeps each test's outcome
  in the process that ran it, so a dependent on another worker than its
  dependency was skipped although the dependency passed: always for a
  cross-file `scope="session"` dependency, and from the second run on for a
  dependent slow enough that the duration cache sent it out first. The run
  stayed green. Now the tests a `depends` entry links form a chain that runs
  on one worker, in collection order, under every `--dist` mode, `--shard`,
  `--incremental` and `--budget`. Chain members are not rerun (a retry on
  another worker would skip instead of failing). Auto-lazy collection stays
  off for a suite with a chain across files, and an explicit `--collect lazy`
  warns about it.

- **pytest-order and pytest-ordering hold under the pool.** Both sort the
  collected tests, but at `-n >= 2` the sorted tests went to different
  workers and ran concurrently, so `@pytest.mark.order(2)` could run before
  `order(1)`, or without it on its worker. Now the ordered tests form one
  chain, the same as pytest-dependency's: one worker runs them in the
  plugin's order, under every `--dist` mode. pytest-order's `--order-scope`
  gives one chain per module or class, and a `before=`/`after=` mark pulls in
  the test it names. Order relative to unmarked tests (`last` after
  everything else) still holds only at `-n 0`.

- **`--incremental` no longer records a stale green after a save during
  the run.** The hashes stored for the next run were read after the run, so
  a test file (or a file it imports or covers) saved while the run was going
  was stored as green under its new content, although the run tested the
  old one. The next run skipped it, even if the edit broke it. Most likely
  under `--watch`, where you save while a cycle runs. Now such a save drops
  the record, and the next run skips nothing and records afresh.

## 0.14.0 (2026-12-11)

### Features

- **`--report-json` records duration regressions and leaks per test.** A
  test that `--durations-regress` flags now carries
  `"duration_regressed": {"baseline": ..., "new": ...}`, and a test the leak
  check (`--fail-on-leak` / `--doctor`) caught leaking carries
  `"leaked": {"threads": ..., "fds": ...}`, with `allowed` when the leak is
  expected (xfail or `xleak`). Both used to reach only the terminal output
  and the doctor report. Optional fields, so `meta.schema` stays `5`. See
  [Run report](docs/reference/report-json.md).

- **A `rundone` event marks the end of every run.** `--output json` and
  `--stream-json` now end with `{"event": "rundone", "exitstatus": N}`,
  written after the post-run gates and every report file, so a client knows
  when `--report-json` / `--doctor-json` are ready. `sessionfinish` comes
  before those files are written. Under `--watch` it closes each cycle, and
  later cycles now append to the `--stream-json` file instead of truncating
  it. See [Streaming JSON](docs/reference/report-json.md#streaming-json).

- **Live `testreport` events flag quarantined failures.** A failed report
  whose test is on the `--quarantine` list or in the auto-quarantine set now
  streams with `"quarantined": true`, so an editor can show it as
  quarantined while the run is still going instead of red. The flag is
  provisional (the auto set's cap is applied after the run); `--report-json`
  stays authoritative.

- **Live `testreport` events carry `start` and `stop`.** Each phase's
  wall-clock start and end (epoch seconds, from pytest's own report) now
  ride the `--output json` / `--stream-json` events, so an editor can draw a
  per-worker timeline of the run. Sent only when a live stream is on, so a
  plain run does no extra work.

## 0.13.0 (2026-12-10)

### Features

- **Scheduling counts a test's function fixtures.** The duration cache used
  to hold each test's call time only, so a test whose time went into its
  function-scoped fixtures (a 2s database fixture around a 1ms body) was
  scheduled as fast and could start last. Each test's own fixture setup is
  now recorded next to its call time in `durations.json` and added to it for
  dispatch order, sharding, `-n auto` and `--budget`. The setup of session,
  package, module and class fixtures a test happened to set up first is left
  out (`scope_costs.json` already holds it), which also stops `--budget`
  counting those fixtures twice. See
  [Scheduling](docs/concepts/scheduling.md#dispatch-order).

- **Fixture times are recorded on every run, per fixture.** Each run now
  times every fixture's setup and teardown, keyed by where it is defined
  (`tests::db` is `db` from `tests/conftest.py`, so two `db` fixtures stay
  apart), and keeps them in the run history. `rstest report` lists the
  slowest fixtures (median time per run, setup and teardown per setup) and
  fixture drift, the doctor's DURATION DRIFT section lists fixtures whose time
  per setup keeps rising (`drift.fixtures` in `--doctor-json`), and `rstest
  explain` shows the times of each fixture the test declares (`fixtures` in
  `--json`). Before, per-fixture time was measured only under `--doctor`, for
  that run, and teardown not at all. The doctor's FIXTURE HOTSPOTS uses the
  same times: fixtures are named `baseid::argname` there too and show their
  teardown (`--doctor-json` `fixtures[].teardown_seconds`; the doctor JSON
  moves to `schema: 4`, since `fixtures[].name` changed from the bare name).
  The history file moves to schema 3:
  share a cache only between machines on this release or later. See
  [`rstest report`](docs/reference/cli-commands.md#report).

- **`fail-on-leak` can be set in `pyproject.toml`.** `[tool.rstest]
  fail-on-leak = true` gates every run on resource leaks, the same as passing
  `--fail-on-leak`, so CI and local runs no longer need the flag. See
  [Resource leaks: gate](docs/guides/resource-leaks.md#gate-fail-on-leak).

- **Known resource leaks can be marked as expected, like xfail.** A leak
  you accept (a library's monitor thread, a pool a real-network tier keeps
  open) no longer has to be deselected from the `--fail-on-leak` run. Mark the
  test, class or module `@pytest.mark.xleak(reason, threads=N, fds=N)`, or
  list nodeid globs in `[tool.rstest] xleak` or `--xleak`. An xfailed test's
  leak is expected too, since it usually raised before its cleanup ran. The
  gate lists expected leaks as `xleaked` and counts them but does not fail
  the run; a leak past the marker's cap, or from an xpassed test, still
  fails it. The doctor shows them under XLEAKED, and `--doctor-json` gives
  them an `"allowed"` field. A marked test that leaked nothing gets a
  warning, or fails the gate under `[tool.rstest] xleak-strict = true`. See
  [Resource leaks: expected leaks](docs/guides/resource-leaks.md#expected-leaks-xleak).

- **The doctor names tests that leave a wait for the next test.** A test that
  leaves work running when it ends (a request a single-threaded test server
  keeps serving after the client gave up, a thread still holding a lock)
  makes the next test on its worker wait it out, and that wait used to be
  blamed on the next test. The new ABSORBED WAITS section (also in
  `--doctor-json` as `absorbed_waits`, and in the markdown report) names the
  test that leaves the wait, its typical size, and the tests that absorbed
  it, from the run history and the replay journals of recent parallel runs.
  A test that carried such a wait no longer pays for it later: its fastest
  recorded time goes to the duration cache, so the next run doesn't schedule
  it as a long pole, and `--durations-regress` doesn't judge it (it says so
  on stderr). `rstest explain <nodeid>` shows the wait a test leaves or the
  waits it carried (`waits` in `--json`). See
  [Doctor: absorbed waits](docs/guides/doctor.md#absorbed-waits).

- **`--incremental` re-runs fewer tests after a function-body edit.** A
  test is re-run when a function it ran changed, not on any edit to a file
  it covered or a module it imports: an edit to one function in a file
  re-runs the tests that ran that function, and a module-level edit (a
  constant, a decorator, a class body) still re-runs every test that covered
  or imports the file. Bodies that run at import time or in a fixture's
  setup count as module-level, and a module imported before coverage starts
  (for example by a plugin) is still compared whole. Modules a `conftest.py`
  imports are measured too: pool workers keep the coverage pytest-cov took
  while conftests loaded. A test file
  measured by coverage counts the same way, so editing one test re-runs that
  test, not the whole file, and an edit that only touches comments or blank
  lines re-runs nothing. A test skipped after such an edit stays skipped on
  the next run too: its coverage moves with the code it ran, past comments
  added inside a function and on module-level lines. The first
  `--incremental` run after upgrading runs everything once (the stored
  outcomes format changed). See
  [`--incremental`](docs/reference/cli.md#-incremental).

- **Editing docs or CI files no longer re-runs the whole `--incremental`
  suite.** A changelog entry, a README, a file under `docs/` or `.github/`
  used to disable skipping for the run, as any git-tracked non-Python file
  does. Workers now record which files the tests open and which directories
  they list, and such a file that no test could have read is left out: a
  change to it re-runs only the tests that started a process. Over the last
  300 commits of 16 popular projects, 54% disabled skipping only because of
  such files. See [`--incremental`](docs/reference/cli.md#-incremental).

- **Runs end sooner: workers skip Python's interpreter teardown.** A worker
  still joins its non-daemon threads, shuts down `concurrent.futures` pools,
  runs `atexit` handlers and flushes stdout and stderr, then exits without
  tearing down modules and collecting the heap, which rstest used to wait
  out before returning. A suite of 10,000 trivial tests went from 2.50s to
  2.32s at `-n 1` (0.64s to 0.59s at `-n 8`). What no longer runs is what
  only that teardown did: the `__del__` of an object a module still holds,
  and the flush of a file nobody closed.

- **Less per-test overhead when no test uses `flaky` or `isolated`.** The
  worker plugins behind `@pytest.mark.flaky` reruns and
  `@pytest.mark.isolated` now step out of the session after collection when
  no selected test carries their mark, so pytest no longer calls them for
  every test. 10,000 trivial tests at `-n 1`: about 50ms faster. Lazy
  collection keeps them, since a later file may carry the mark.

- **The GitHub Action has its own repo, listed on the Marketplace.** Use
  `KovantAI/rstest-action@vX.Y.Z` (or the moving `@v0`) in place of
  `KovantAI/rstest/.github/actions/rstest@vX.Y.Z`. Each release tag copies
  the action there, so inputs and behavior are unchanged; the old path keeps
  working. See [CI quickstart](docs/guides/ci-quickstart.md).

### Fixes

- **`--incremental` re-runs the tests that use a fixture whose helper
  changed.** When a shared fixture in a `conftest.py` called into a module
  that only the conftest imports, an edit to that module re-ran only the
  first test that set the fixture up on each worker. The other tests using
  the fixture stayed cached and could pass stale. Each test file's import
  guard now includes the modules imported by the `conftest.py` files above
  it.

- **`RSTEST_CACHE` now relocates the `--since-green` and `--incremental`
  records too.** `last_green.json` and `incremental_outcomes.json` stayed in
  the project's own `.rstest_cache` while every other cache file followed
  `RSTEST_CACHE`, so a relocated cache (or one restored in CI) left them
  behind. With `RSTEST_CACHE` set, the first run after upgrading has no prior
  record and runs everything once.

- **The doctor's markdown report says when a list was cut.** The GitHub job
  summary, the Buildkite annotation and `--doctor-md` now end a shortened
  table with `... and N more`, as the terminal report does, for worker load,
  coverage waste, timeouts, duration drift, network access and resource
  leaks. Before, a reader couldn't tell that rows were missing.

## 0.12.0 (2026-11-18)

### Features

- **`--watch` no longer re-imports your app on every save** (macOS and
  Linux). A watch
  session keeps a template process that has imported your app's modules and
  forks each cycle's workers from it (`--fork-pool=app`, now the `--watch`
  default). On a test file importing scikit-learn, a save went from
  ~900ms to ~520ms at `-n 2`. The template is rebuilt when a module it
  imported, an installed package or the pytest config changes, and modules
  whose import isn't safe to share across workers are imported per worker.
  Opt out with `--fork-pool` or `--fork-pool=core`. See
  [Watch mode](docs/guides/watch-mode.md#warm-template).
- **`--fork-pool=app`** (Unix): the per-run fork pool can also import your
  app's modules, as recorded by earlier runs in `.rstest_cache/warm/`. Bare
  `--fork-pool` is unchanged (`=core`).

- **`--order fail-fast` runs tests near your changes early.** After tests
  that recently failed, and before flaky ones, it now runs tests close to
  what changed: a test file edited in the working tree first, then test files
  changed since the last green run, then tests that reach a changed source
  file (coverage map when warm, else the import graph). The diff is against
  the last green run's commit, or `HEAD` when none is recorded, so a cold
  cache still gets a useful order. A change that reaches more than a quarter
  of the run (a core module) doesn't reorder anything. See
  [Fail-fast ordering](docs/concepts/scheduling.md#fail-fast-ordering-order-fail-fast).

- **`--order fail-fast` learns which tests fail together.** From the run
  history it pairs tests that hard-failed in the same runs. When a test fails,
  its partners that haven't run yet jump the queue, so with `--maxfail N` or
  under `--watch` the next red from the same cause surfaces next. Before the
  run, a leading test that nearly always fails with one ahead of it moves
  back, so the first tests out cover distinct failures. Flaky reruns, worker
  crashes and mass failures are ignored. The history loads in the background
  while workers start. See
  [Fail-fast ordering](docs/concepts/scheduling.md#fail-fast-ordering-order-fail-fast).

- **`-v` says what `--order fail-fast` put first**: how many tests lead
  because they recently failed, are near changes, or are flaky.

- **`--budget DURATION` runs what fits in a time budget.** It picks the
  tests most worth running in that much wall time (`90s`, `5m`): tests in
  changed test files always, then recently failed, near-change and flaky
  tests, then the rest shortest first while they fit. A test costs its
  recorded call time plus its median setup time, and module/class fixtures
  are counted once. What's left out is reported as deselected, and a budget
  run never counts as green. Implies `--order fail-fast`. See
  [`--budget`](docs/reference/cli.md#-budget-duration).

- **`--warn-on-dead-master-path` finds plugins that expect an xdist
  controller.** Opt-in: it reads the installed plugins and loaded conftests
  for code that only works on xdist's controller, which rstest doesn't run,
  and warns before the run: a `workerinput["k"]` read that will `KeyError`
  at `-n >= 2`, or controller-only work (a plugin registered, a file written)
  that silently never happens. `rstest try` turns it on and lists the
  findings in its summary. See
  [`--warn-on-dead-master-path`](docs/reference/cli.md#-warn-on-dead-master-path).

- **Lazy collection works with `--pyargs`.** Each `--pyargs` name now
  resolves the way pytest resolves it (a module's file, a package's
  directory) and the lazy file walk starts there, for `--collect lazy` and
  the automatic choice alike. A name that doesn't resolve that way (a
  namespace package, or one only importable through an ini `pythonpath`)
  keeps full collection, with a warning under `--collect lazy`. pandas,
  `--pyargs pandas -n 8`: 34s against 44s with full collection.

- **The automatic lazy choice weighs what lazy collection saves.** Under full
  collection every worker collects the whole suite; rstest now records how
  long that takes (`.rstest_cache/collect.json`, from the last
  full-collection run) and lets the heaviest file run that much past its
  per-worker share before it keeps full collection. The fixed one-second
  allowance it used before flipped pandas between modes from run to run at
  `-n 8` and always kept full collection at `-n 14`, where lazy takes 27s
  against 55s. See
  [Lazy collection](docs/concepts/lazy-collection.md#auto-default).

- **rstest warns when pytest's rootdir differs from its own.** rstest keys its
  duration cache on the rootdir it works out before the run; when pytest's
  turns out different, cached durations can't match any test and scheduling
  silently ignores them. The warning names both directories; pass
  `--rootdir` to pin it.

- **The automatic lazy choice learns from its own runs.** rstest records each
  parallel run's wall time per collection mode (`.rstest_cache/mode_wall.json`),
  and once lazy has measured more than 5% slower than full at the same worker
  count on about the same suite, it keeps full collection there. Its other
  checks can't see every cost: a suite of 360 files in one flat `tests/`
  directory, whose files share one-time setup, passed them all yet ran 52s
  under lazy against 47s full. Records age out like `wall.json`, and auto then
  tries lazy again.

### Fixes

- **Lazy collection no longer merges same-named tests across files on
  Windows.** Run with no path arguments from a directory whose path is
  spelled differently from its canonical form (an 8.3 short name such as
  GitHub's `RUNNER~1` temp dir, or a symlink), workers were sent absolute
  file paths outside pytest's rootdir. pytest then dropped the file part of
  every nodeid, so `test_a.py::test_x` and `test_b.py::test_x` both became
  `::test_x` and counted as one test. File paths are now made relative to
  the working directory whichever spelling it uses.
- **Lazy collection keeps related files together.** It handed out every file
  heaviest first, which scattered neighbouring files (often sharing imports
  and fixtures) over all the workers, so each paid their one-time setup: a
  360-file suite in one flat `tests/` directory took 65s under lazy against
  53s now. Files now go out in path order, and only the long poles (a file
  of at least a sixteenth of one worker's share of the cached time) go
  first, so none starts late. pandas is unchanged (35-36s at `-n 8`).
- **`--fork-pool=app` no longer forks workers from a half-imported template.**
  A module that failed partway through its import in the template was denied,
  but whatever its code had already done stayed: sqlmesh patches sqlglot's
  parser and then hit a denied import, so every worker inherited the patch
  without sqlmesh, imported sqlmesh again and recursed until it crashed at
  conftest import. When a failed import leaves modules behind, that run's
  workers now start without the template, and the next run leaves the module
  out.
- **`--fork-pool=app` reruns a run its template broke.** When every worker
  forked from the warm template dies before any test runs (on macOS, a
  library's thread can trip the Objective-C runtime's fork-safety abort),
  rstest runs the suite again without the template instead of failing, and
  records the template afresh next time. A run where tests already ran still
  fails, so their side effects are never repeated.
- **rstest refuses a worker of another version.** The `rstest` command and
  the rstest installed in the project's environment (whose worker runs the
  tests) can differ, for example a `uv tool` or `pipx` install next to a
  project that pins an older release. They exchange messages that change
  between releases, and a mismatched pair could misreport or hang a run. Each
  worker now checks the command's version at startup and exits with a message
  naming both versions and how to fix it.
- **A `--rootdir` in `PYTEST_ADDOPTS` now moves `.rstest_cache` too.**
  pytest reads `PYTEST_ADDOPTS` (and expands `@argsfile`s) before it settles
  the rootdir, but rstest read the command line only, so it kept the cache
  at the project root while pytest's rootdir was elsewhere, and cached
  durations never matched. For runs that set it there, the cache moves to
  pytest's rootdir and starts cold once.
- **The duration cache drops timings whose test file is gone.** Timings
  without a recorded source file (from older rstest versions, or runs that
  couldn't locate it) were kept forever, including ones from another rootdir
  that never match a test again (177,000 in one pandas cache). They also
  stopped the automatic lazy choice, whose check needs every cached file in
  the walk. Now they're dropped once their test file no longer exists.
- **The automatic lazy choice counts per-test overhead.** It judged balance by
  cached call time alone, so a file of many near-instant tests looked light:
  packaging keeps 84% of its 61,573 tests in one file, and lazy collection
  ran them all on one worker, 18s against 10s with full collection. Each
  test now also counts the per-test overhead `-n auto` sizing already uses.
- **`--collect lazy` no longer piles the heaviest files on one worker.** File
  batches were sized by count, so with files ordered heaviest first the first
  worker to ask took the heaviest batch (pandas, `-n 8`: one worker ran 40%
  of the tests), and with lazy's file affinity nothing moved them later.
  Batches are now sized by cached duration, and a worker takes new files only
  once its queued tests run low. pandas, `-n 8`: lazy 28s against 40s for
  full collection (lazy was about 2x slower than full before).
- **Lazy file ordering and `--shard` now use the duration cache when pytest's
  rootdir isn't the current directory.** Files were matched to cached tests
  relative to the current directory, but cached test ids are relative to the
  rootdir, so in that layout nothing matched and both fell back to path
  order (lazy) or equal weights (`--shard`).
- **`--collect lazy` handles a conftest that skips its directory.** A
  `conftest.py` calling `pytest.importorskip(...)` made each file below it a
  collection error, which aborted the run and could drop healthy tests. The
  directory is now skipped and counted once, as with full collection.
- **A `::` in an option value no longer turns lazy collection off.**
  `-W default::SomeWarning` or `--deselect tests/a.py::test_x` was read as a
  nodeid selection, so `--collect lazy` (and the auto default) fell back to
  full collection. Only positional nodeids count now.
- **Django suites no longer lose a worker's test database under lazy
  collection.** With `--collect lazy` (which rstest picks on its own for large
  suites with a warm cache), each file batch replaced pytest's list of the
  session's tests. pytest-django chooses which test databases to create from
  that list, so when a worker collected a file without database tests just
  before running its first database test, it created none, and every database
  test on that worker failed with `no such table`. It happened now and then,
  more often on a busy machine. The list now keeps every test the worker has
  collected.

## 0.11.1 (2026-11-11)

### Fixes

- **`--fork-pool` runs end sooner.** Waiting for forked workers to exit
  checked every 10ms; it now starts at 0.5ms and backs off, so a worker that
  exits at once is noticed within ~1ms instead of 10ms.
- **Less per-test overhead in the worker.** The `isolated`, `flaky` and
  `timeout` marker checks now skip pytest's walk up the node chain when the
  test has no such marker, about 1µs per test.
- **Each worker starts ~8ms faster.** It no longer imports the junit writer,
  the `--doctor` network recorder or the message schema unless the run uses
  them, and the plugin pin check skips importing `packaging` when no plugin
  requires pytest.
- **Parallel runs start their first tests sooner.** The first worker no longer
  computes every test's source location and marker names after collection
  (only `--collect-only --report-json` uses them): ~12ms per 1,000 tests that
  every worker was waiting on.
- **Less per-test overhead in pool workers on macOS.** The check for a
  pending command before each test now uses `select()` instead of `poll()`,
  which costs ~6µs per call on macOS (0.3µs now).
- **Less wait at both ends of a run.** Clearing temp folders left by killed
  runs now happens in the background instead of before the run starts (it
  lists the whole temp dir), and the duration, flake and history saves now
  overlap worker shutdown instead of waiting for it. rstest still waits for
  both before it exits.
- **`-n auto` no longer runs a big suite of very fast tests on one worker.**
  Worker sizing allowed one worker per 2s of cached test time, and tests that
  finish in well under a millisecond are cached as 0s, so 10,000 of them got 1
  worker and ran slower than plain pytest. Sizing now counts the per-test
  framework cost too and allows one worker per 0.25s of work (an extra worker
  costs ~7ms to start): that suite now gets 9 workers, 2.57s down to 0.78s on an
  M4 Max. A suite under about a second still runs on one worker.
- **`--collect lazy` no longer slows down quadratically with files per
  directory.** Each worker collected one file per `perform_collect` call, and
  each call listed the file's whole directory again: 1000 files in one
  directory took 24.7s at `-n 4` against 2.1s for `--collect full`. Workers
  now take files in batches and list a directory once per batch (2.9s). Auto
  mode picks lazy collection for large suites at `-n 8` and up, so this also
  hit default runs.

## 0.11.0 (2026-11-09)

### Fixes

- **`xdist-removal-check --xdist-trial` doesn't blame a flaky test on the
  uninstall.** The trial ran the suite once with pytest-xdist loaded and once
  hidden, and any test that passed in the first and failed in the second
  blocked the removal, a flaky one included (django-allauth: 4 tests that also
  fail at random with xdist loaded). Those tests are now re-run on their own
  with xdist hidden, up to twice: one that passes is listed as flaky and
  doesn't block; one that fails every time is still a regression. The JSON
  report's `trial` gains a `flaky` list.

- **The `migrate-to-rstest` skill ends with removing pytest-xdist.** It drives
  `xdist-removal-check --xdist-trial` to **ready**, then drops the package
  from the project's dependency lists, as the migration guide already did.

- **An explicit `--randomly-seed=N` applies at `-n 2` and up with
  pytest-randomly 5.1.** From 5.1 a worker takes its seed from the xdist
  master and ignores its own `--randomly-seed`. rstest has no master and
  always sent a seed derived from the run id, so `--randomly-seed=1234` was
  ignored. rstest now sends the explicit seed.

- **`-v` shows passed and skipped subtests at `-n 2` and up.** pytest prints
  `SUBPASSED(i=0)` / `SUBSKIPPED[msg]` lines and counts them in the summary
  (`1 skipped, 2 subtests passed`) whenever `verbosity_subtests` is above 0,
  which `-v` sets. A parallel run printed only `SUBFAILED` lines and left both
  counts out. It now matches pytest, in the dots stream too (`u`, `-`). TAP
  and TeamCity output still emit one result per test.

- **`--doctor` counts child-process CPU on Windows.** `os.times()` reports
  no child CPU there, so a test that ran a CPU-heavy tool through
  `subprocess.run` read as waiting. Each worker now runs in its own job
  object and reads CPU time from it, which also counts children the test
  never waited for.

- **The run history costs less per run.** `.rstest_cache/history.msgpack`
  was decoded at the start of every run, again to record the run, and once
  more for each of `--doctor`, `--html` and `--durations-regress`. It is now
  read at most once, only when something needs it (not at start with
  `--auto-quarantine=0`), and stored by column (schema 2) instead of one
  msgpack value per field, so it decodes about 3x and encodes about 1.5x
  faster. On pandas (193k tests, 50 runs of history) the per-run overhead
  drops from 0.85s to 0.40s. A schema 1 file converts on first read.
  Builds up to 0.10.x can't read schema 2: they treat a local file as
  corrupt and start it over, and fail to pull a shared cache base a newer
  build compacted. Upgrade every machine that shares a cache together.

- **`@serial` tests of one module share its module and class fixtures.** The
  serial phase reaches the designated worker a few tests at a time, and the
  last test of each batch ran as if it were the session's last, tearing down
  its module and class fixtures for the next serial test from the same module
  to set up again. Each is now set up once, as under pytest.

- **`-v` shows skip and xfail reasons at `-n 2` and up.** pytest prints
  `SKIPPED (no db)`, `XFAIL (upstream bug)` and `XPASS (reason)`, trimmed to
  the terminal width at `-v` and whole at `-vv`; a parallel run printed the
  bare word. It now matches pytest.

- **`--fail-on-leak` and `--doctor` catch wide fixtures that leak.** A class,
  module or package fixture whose thread or fd was still alive after its
  teardown went unreported. It is now reported as a fixture leak
  (`+3 threads  [module fixture] server`) and fails `--fail-on-leak`, once at
  least two of its setups leaked in one worker. A suite that passed the gate
  before can fail it now. Session fixtures are not checked.

## 0.10.1 (2026-11-06)

### Fixes

- **The duration cache stays fast on large suites.** A run parsed
  `.rstest_cache/durations.json` up to four times and checked each entry's
  source file separately, and entries left by an earlier rootdir were never
  dropped. On pandas (193k tests) the file reached 112 MB and cost about 3s
  per run before any test started. rstest now parses it once per run, checks
  each source file once, and drops entries recorded under another rootdir, so
  the file shrinks back on the next run (pandas: 55 MB).

- **`migrate-check` finds the polluter from a subdirectory.** The polluter
  bisect passed rootdir-relative file paths to child runs, which resolved
  them from the current directory. From `tests/` it selected
  `tests/tests/...`, collected nothing, and reported every victim as "not
  reproducible serially". The bisect now anchors the paths at the rootdir and
  pins the config, as the discriminator runs already did.

- **`migrate-check`'s polluter bisect lifts `-x`.** With `-x` or `--maxfail`
  in `addopts`, an unrelated failing test run before the victim ended the
  session, and the victim again read as "not reproducible serially".

- **`rstest try` compares whole runs under `-x`.** pytest stopped at the
  first failure while rstest's other workers ran on, so `try` reported the
  rest as "only in rstest" and exited 1 on a suite where both runners agree.
  `-x`/`--maxfail` is now lifted on both sides.

- **`rstest try` turns reruns off.** `[tool.rstest] reruns` applied to its
  rstest run, so a failure could pass on a retry: a parallel-only failure
  then read as "identical outcomes ... drop-in ready".

- **`-n auto` parallelizes `--pyargs` runs.** Run from a folder with no
  Python files, the test-file walk found nothing and auto sizing read that as
  an empty suite, so `rstest --pyargs pkg` ran on one worker: pandas took
  321s instead of 51s. An import-path selection now skips that shortcut.

- **A single-worker run shows errors raised after the test session.** A
  warning raised at session end under `filterwarnings = error` (for example
  pytest failing to clean an old temp dir) made rstest exit 1 below a "491
  passed" summary, with no word of why. Plain pytest prints that traceback;
  rstest now prints it too, as `ERROR <session: ...>`. `--report-json` also
  gains `collect_error_reprs`, each collect error's traceback keyed by its
  path, so CI can show why without the terminal log.

- **`migrate-check` says why the parallel pass didn't run.** When the two
  collections agreed but the pool still refused to dispatch (ids that differ
  per worker, or a set order both collections happened to share), it printed
  only "could not capture outcomes (no snapshot)". It now shows the run's
  error, which names the cause.

- **`migrate-check` on an empty selection says so.** A `-k`/`-m` matching no
  test was reported as "no snapshot", as if the run had failed. It now reads
  "no tests were selected".

- **`migrate-check`'s UNSTABLE NODEIDS header counts only per-process ids.**
  Its "N per-process" figure also counted the order-unstable ids, which have
  their own UNSTABLE ORDER section.

- **`audit` and `migrate-check` count a failure plain pytest has too as
  pre-existing.** Their `-n 0` check ran only the files with parallel
  failures, so a test polluted by another file passed it, and a test that
  `pytest` and `rstest -n 0` both fail read as failing "only under
  parallelism"; `audit` even listed it in its serial fix-list, which can't
  fix it. When anything fails in parallel, one more `-n 0` run now covers the
  whole selection, and a test that fails there is NOT PARALLEL-SPECIFIC.

- **An empty `--migrate-allow` allows nothing.** `--migrate-allow ""` (an
  unset CI variable) matched every finding as a substring, so `migrate-check`
  and `xdist-removal-check` passed the gate whatever they found. Empty entries
  are now ignored.

- **`audit`'s parallel-safe line counts only tests that pass at `-n 0`.** "all
  N tests that pass at -n 0" included the tests already failing there.

- **`migrate-check`'s ready line no longer counts skipped tests as passing.**
  It now reads "none of N tests fails in parallel".

- **`xdist-removal-check` reports `pytest.importorskip("xdist")`.** It printed
  `ready` for a test module that skips itself without pytest-xdist, so the
  uninstall silently skipped those tests. `--xdist-trial` can't show it either
  (`-p no:xdist` leaves xdist importable). It is now a non-blocking finding,
  like a `hasplugin("xdist")` gate.

- **`rstest try` tells a skipped test from a passed one.** A test that ran
  under pytest but skipped under rstest (a `skipif` on `PYTEST_XDIST_WORKER`,
  which only rstest sets), or the reverse, counted as identical outcomes.
  A skip on one side and a pass on the other is now a parity difference.

- **`xdist-removal-check --xdist-trial` counts a test that only skips without
  pytest-xdist as a regression.** A test that passed with xdist loaded and
  skipped with it hidden read as "none regressed", though the uninstall
  drops it from the run.

- **`xdist-removal-check` reports a skip under a guarded `import xdist`.** A
  `try: import xdist` whose `except ImportError` branch calls `pytest.skip`
  was fine to the scan, and the trial can't show it, so the uninstall
  silently skipped those tests. It is reported like
  `pytest.importorskip("xdist")`.

## 0.10.0 (2026-11-01)

### Features

- **`--dist load` keeps a module with costly fixtures on one worker.** Tests
  went out in small chunks, so a long module was spread over several workers
  and each set up its module- and class-scoped fixtures again. rstest now
  times those fixtures on every run (`.rstest_cache/scope_costs.json`), and
  from the next run sends the tests of a module or class whose setup takes
  0.5s or more to one worker, ahead of the rest. It splits such a module only
  when that saves more wall time than the setup it repeats. Off under
  `--shuffle` and `--order fail-fast`; lazy collection already sends whole
  files. The costs ride `--cache-push` / `--cache-pull`, so a fresh CI runner
  groups from its first run, and `--doctor` gets a FIXTURE GROUPING section
  (`fixture_grouping` in `--doctor-json`) with the setup time saved.

- **`@pytest.mark.isolated` runs a test in a forked process.** What the test
  changes in its worker (module globals, `os.environ`, `sys.modules`, a
  monkeypatch it never undid, a thread it left running) dies with the fork,
  so a known polluter stays in the parallel run without breaking the tests
  after it. Fixtures stay balanced: the worker keeps what it had set up, and
  the fork tears down only what it added. A fork that dies is one failed
  test, not a crashed worker. Works at any `-n` and with `--collect lazy`;
  Unix only (Windows runs the test in its worker, with a warning). `rstest
  bisect`, the doctor's leak section and `--fail-on-leak` now suggest it.

- **`-n auto` sizes the pool by memory too.** Every worker reports its peak
  RSS when its session ends, and rstest keeps the largest of each of the last
  5 runs in `.rstest_cache/memory.json`. The next `-n auto` runs no more
  workers than fit in 80% of the memory limit (the cgroup limit on Linux, so a
  container's, else physical RAM) and says so: `rstest: -n auto capped at 3
  workers by memory (peak worker RSS 2.1 GiB recorded, 8.0 GiB available)`.
  An explicit `-n` is never capped. A worker killed by a SIGKILL rstest didn't
  send now reads `killed by signal 9 (SIGKILL: likely the out-of-memory
  killer; ...)` instead of a bare crash. Not on Windows yet.

- **Per-test run history, shown by `rstest explain`.** rstest now keeps each
  test's last 50 runs in `.rstest_cache/history.msgpack` (outcome, call and
  setup time, commit). `rstest explain`
  shows the outcome strip (`✓✓✗✗`), call-time median and p95, the commit the
  test last passed at and the commit it started failing at; `explain --json`
  adds the same under `history`. Set the window with `RSTEST_HISTORY_RUNS`;
  runs older than `RSTEST_FLAKE_RETENTION_DAYS` are dropped. A run on a tree
  with uncommitted changes records its commit as `<sha>-dirty`. Every run now
  reads the commit and checks for uncommitted changes (a few git calls), not
  only `--since-green` runs.

- **Tests that keep flipping are auto-quarantined (on by default).** rstest
  reads the per-test run history and quarantines every test that flipped
  between pass and fail at least 3 times: a failure right after a pass on the
  same clean commit and environment, or a pass only on rerun. A test that broke and stays broken flips once, so a real
  regression still fails the run. The set is printed at the start of the run,
  unions with `--quarantine FILE`, and shrinks on its own as flips age out of
  the history. `--auto-quarantine=N` sets the threshold, `--auto-quarantine=0`
  turns it off. `--auto-quarantine-max PCT` (default 5) is a safety cap:
  when more auto-quarantined tests fail than that share of the run's tests,
  none of them is quarantined and the run warns, since a broken environment
  is the likelier cause. `[tool.rstest]` takes `quarantine`, `auto-quarantine` and
  `auto-quarantine-max`.

- **`rstest flaky` ranks the suite's flaky tests.** A run-less command that
  reads the per-test run history and lists every test that flipped between
  pass and fail, ranked by flips, with its recent outcome strip, trend
  (`worse`, `better`, `steady`, or `failing` when it broke and stays broken),
  flaky and failed counts, the age of its last flip, and whether the next run
  auto-quarantines it. `--top N` sets how many to show (default 20, `0` for
  all), and `--json` writes the same ranking for dashboards.

- **The run history rides the shared cache.** `--cache-push` segments now
  carry the run's per-test history entries, `--cache-pull` merges them into
  the local `history.msgpack` (each run once, by run id), and `cache-compact`
  folds them into `base.json`, dropping runs past
  `RSTEST_FLAKE_RETENTION_DAYS`. Sharded and ephemeral CI runners now build
  one history, so `explain`, `rstest flaky` and auto-quarantine see every run.
  Older segments without history still merge. In `base.json` the history is
  one compressed field (base64 of gzipped msgpack), a few MB on a large suite
  instead of tens of MB, which releases that predate it ignore.

- **`explain` names the commits that broke a test.** For a failing test it
  lists the commits between its last pass and its first failure (`git log`,
  up to 10, all of them in `--json` as `history.suspect_commits`), and says
  when the environment (interpreter, lockfiles, installed packages) changed
  across the break (`history.env_changed`).
- **`--durations-regress` judges a test against its own history.** With 5 or
  more passing runs in the run history, the baseline is the median of their
  call times (or the last recorded time, if higher), and a time inside the
  test's usual spread (median plus 3 scaled MADs) no longer fails the gate.
  Rows say which baseline they used. A flagged run's time is also kept out of
  the history, so the gate keeps firing until the slowdown is accepted, which
  is still one run without `--durations-regress`.

- **The HTML report shows each test's history.** A new "earlier runs" column
  shows each test's last 20 outcomes from the run history, tests the run
  auto-quarantined carry an `auto` badge, and the header counts them.
- **`explain` says whether a test will be auto-quarantined.** It shows the
  test's flip count and whether the next run auto-quarantines it (`--json`:
  `history.flips`, `history.auto_quarantine_at`,
  `history.auto_quarantined_next_run`).

- **`--doctor` suggests a `--timeout`.** A new TIMEOUTS section (also in
  `--doctor-json` as `timeouts` and in `--doctor-md`) reads each test's
  slowest recorded passing run from the run history, suggests a suite
  `--timeout` that covers 95% of the tests, and lists the slower tests with a
  `@pytest.mark.timeout(N)` to paste (a test's limit: 3x its slowest run, at
  least +1s). A test whose own marker already covers its limit is not listed,
  and one whose marker is lower shows it (`(now 10)`; `--doctor-json`:
  `current`, plus `marker_covered`). Appears once tests have 5 passing runs in
  the history.

- **A red run says what changed since the last green one.** Every whole-suite
  run that exits 0 on a clean tree (no `-k`, sub-path, nodeid, `--lf`,
  `--changed`, `--shard` or other narrowing) records its commit, interpreter
  version, installed packages and a
  few test-relevant environment variables (`.rstest_cache/green_env.json`).
  A run with failing tests then prints the commits since, and any
  interpreter, package or environment change, on stderr. `rstest
  since-green` (`--json` too) shows the same diff without running tests.
- **`--doctor` reports duration drift.** A new DURATION DRIFT section (and
  `drift` in `--doctor-json`) lists tests whose call time rose step by step
  across their recorded runs, in steps too small for `--durations-regress`.

- **`rstest report` writes a history dashboard.** A run-less command that
  turns the per-test run history into one self-contained HTML page: failing
  and flaky tests per run, test call time per run, the flaky ranking, the
  slowest tests, duration drift and the runs table. Written to
  `.rstest_cache/report.html` (or `--out PATH`); opens from disk, no server.
  Runs older than what `RSTEST_HISTORY_RUNS` kept for every test are left
  out (with a note saying how many), so trimmed runs never chart as a drop.

- **Failures are grouped by cause.** Failed tests that raised the same
  exception, with the same message (numbers and addresses masked), through
  the same project frame (the deepest traceback line outside `site-packages`)
  print as one "failures by cause" block above the summary
  (`38 tests: ConnectionRefusedError ... at app/db.py:12`). The `github` and
  `azure` output emit one annotation per group instead of one per test, and
  `--report-json` adds `failure_groups`. Every traceback still prints.

- **`--doctor` finds hidden network calls.** A new NETWORK ACCESS section
  (and `network` in `--doctor-json`) lists every test that connected outside
  loopback and `[tool.rstest] network-allow` (hostnames or CIDRs), with the
  host it reached. It only reports; pytest-socket (`--allow-hosts=...`)
  fails such tests.

- **`audit` and `migrate-check` name the shared resource behind a
  parallel-only failure.** When the error text shows a fixed port
  ("Address already in use"), one shared database ("database ... already
  exists", "database is locked") or a shared home directory, a `CAUSE:`
  line under the test names it and the fix, pointing at the established
  plugins (pytest-asyncio's `unused_tcp_port`, pytest-postgresql or
  pytest-django, pytest-home's `tmp_home_dir`). `--audit-json` carries the
  same fix.

- **Parallel runs no longer leave a temp folder behind
  ([#173](https://github.com/KovantAI/rstest/issues/173)).** Every run with
  2 or more workers left `$TMPDIR/rstest-<pid>/` (the workers' `tmp_path`
  roots) in place, often hundreds of MB per run, until the disk filled.
  rstest now deletes it when the run ends, together with the other temp
  files it keeps there (the no-cacheprovider scratch cache, bisect,
  migrate-check, `rstest try`, diff-coverage and monorepo report files).
  Each run holds a lock on its folder, so a run killed too hard to clean up
  (SIGKILL, out of memory) has its folder deleted by the next rstest run.
  The first run after upgrading also deletes the folders older releases left
  behind (any `rstest-<pid>` folder more than an hour old). A user-provided
  `--basetemp` is never deleted.
- **Parallel runs print pytest's short test summary and head errors by
  phase.** With 2 or more workers there was no `short test summary info`
  block, even with `-rA`, and a setup or teardown error was headed
  `--- FAILED ... ---`. rstest now prints the block for the `-r` chars in
  effect (`fE` by default; `-r` from `addopts` and `PYTEST_ADDOPTS` counts
  too), with the same lines pytest prints: messages trimmed to the terminal,
  or whole on CI and at `-vv`. Lines follow file and line order, so they
  don't change between runs. Errors are headed `ERROR at setup of`,
  `ERROR at teardown of` and `ERROR collecting`, as in pytest.

### Behavior changes

- **The vendored pytest core is now 9.2.0** (was 9.1.1), copied unmodified
  and verified against the upstream wheel. Your suite runs pytest 9.2's
  semantics whatever pytest is installed. What changes for a suite:
  `parametrize`'s `indirect`, `ids` and `scope` are keyword-only; a `str` or
  `bytes` parameter over 100 characters gets a short id (`test_s[s0]`), so
  those nodeids change and rstest's durations and run history start over for
  them (`parametrize_long_str_id_strategy = "legacy"` keeps the old ids); a
  `-c` path that doesn't exist is a usage error; and a plugin that can't be
  found exits 4, one that fails to import exits 3. rstest's runtime
  dependencies follow pytest 9.2's: `pluggy>=1.6`, `iniconfig>=2`,
  `packaging>=24`, `pygments>=2.15` (and `tomli>=2` below Python 3.11).
  Plugins that use pytest internals need a 9.2-ready release (pytest-bdd
  9.0.1, pytest-benchmark 5.3.1); pytest-forked 1.7.5 fails every forked test
  on 9.2 until its upstream fix ships. See
  [Upgrading to pytest 9](docs/guides/upgrade-to-pytest9.md).

### Fixes

- **A test that a plugin reports in a phase of its own counts as failed,
  not as an error.** pytest-forked reports a crashed child as one
  `when="???"` report; rstest dropped it, so the test showed no progress
  line and the summary counted an error. Any phase but setup and teardown
  now counts as the test itself, as in pytest.

- **The GitHub Action's `rerun-on` takes a regex with a comma.** Entries are
  split on commas, so `timeout{1,3}` became two broken patterns. Write a comma
  inside a regex as `\,` (`timeout{1\,3}`); it reaches `--only-rerun` as a
  plain comma.

- **At `-n 0`, a SIGINT sent to rstest's pid alone stops the session.**
  `kill -INT <pid>` was recorded but never reached pytest, which ran every
  remaining test. The pytest session now tells rstest when it got a SIGINT
  itself; if it says nothing within half a second, rstest passes the signal
  on, so a test stuck in a sleep or on a lock stops on the first signal. A
  Ctrl-C or CI cancel, which reaches the whole process group, is still never
  sent twice.

- **`@pytest.mark.flaky`'s `only_rerun`, `rerun_except` and `reruns_delay`
  are honored.** They were ignored, so a failure the mark excluded was still
  retried. They now filter and delay as pytest-rerunfailures does (each
  exception in the chain matched as `Type: message`, or an exception class),
  at every worker count. In a pool the worker waits `reruns_delay` after every
  failed attempt that may be retried, the last one included.

- **`--collect lazy` collects a file named on the command line whatever its
  name**, as pytest does. A file outside `python_files` (`check_x.py`) was
  dropped from the run.

- **A lazy-collection run no longer aborts on a send to a dead worker.** A
  worker that died between two dispatches made the run exit with
  `Error: Broken pipe`; its tests are now requeued as they are on any worker
  crash. And tests still handed to the last worker when its session ended on
  its own are reported as not run (`not run: its worker's session ended
  ...`), not silently dropped with exit 0.

- **`--fork-pool` prints a startup error once**, not once per worker. A
  broken `conftest.py` printed its `ImportError` from every forked worker,
  which shared the zygote's stderr; each now has its own stderr pipe, deduped
  as in the plain pool, and a forked worker that dies names its last stderr
  lines as a spawned one does.

- **`audit` and `migrate-check` no longer call a race an order dependency.**
  A test alone in its file that passes under `--dist loadfile` has no in-file
  order for loadfile to keep: it won a race against another file's test for
  a shared resource. It is now a CONCURRENT RACE (`audit` lists it with the
  `@pytest.mark.serial` fixes) instead of ORDER DEPENDENCY with
  `--dist loadfile` advice.

- **The parallel warnings summary and short summary print as pytest's.** Each
  warning is listed under the tests that raised it (or the file and line, for
  one outside a test; per-file counts from 10 tests on) with its source line,
  where it showed only `path:line: Category` and the message. A failed subtest
  reads `SUBFAILED(i=1) nodeid - message` in the short summary, not `FAILED`.

- **The short test summary matches pytest's markup and width.** With color
  on, the test part of each nodeid is bold. Messages are trimmed by terminal
  columns, not characters, so a message with wide characters (CJK, emoji) no
  longer runs past the terminal edge.

- **A failed subtest shows as pytest's `u` in the progress line** and as
  `SUBFAILED(<desc>)` under `-v`. It no longer counts as an extra finished
  test, which gave an early or repeated `[100%]`.

- **`--lf` keeps a recovered file's unrun tests after a parallel run.** When a
  file that failed to collect last time collects again, its tests that did
  not run (deselected with `-k` / `-m`, or cut by `-x` / `--maxfail`) stay
  recorded as failed, as in pytest. The file used to drop out of the
  last-failed cache, so the next `--lf` skipped them.

- **`--shard` and lazy scheduling use cached durations on Windows.** File
  paths were matched against the duration cache with backslash separators,
  so every file looked untimed and shards and file order were not balanced by
  runtime.

## 0.9.0 (2026-10-06)

### Features

- **`rstest install-skills`: install the bundled agent skills.** The
  `migrate-to-rstest` and `rstest-triage` skills now ship inside the binary.
  `rstest install-skills` writes them into `.claude/skills/` (or
  `~/.claude/skills/` with `--user`, `.agents/skills/` with `--agents`, any
  directory with `--dir`), matching the installed version's flags and
  subcommands. Skills you edited are left alone unless `--force`.
- **The rstest repository is a Claude Code plugin marketplace.**
  `/plugin marketplace add KovantAI/rstest` then `/plugin install rstest@rstest`
  makes both skills available in every project. The skills moved from
  `.claude/skills/` to `plugins/rstest/skills/`.
- **GitHub action: new `warm-run-id` input.** The artifact backend resolves
  the warm run inside each job, so shards of one matrix could warm from
  different runs. Pass one run id resolved upstream to every shard to share a
  snapshot in a gating pipeline.

### Behavior changes

- **Behavior change: a project `.venv` without rstest stops the run.**
  rstest used to skip it silently and run the workers under another
  interpreter on `PATH`, so every test failed on the project's own imports.
  It now exits with an error naming the venv and the install command
  (`uv pip install --python .venv/bin/python rstest`). Pass `--python` to use
  another interpreter on purpose. A stale `.python-version` no longer rejects
  the project's own `.venv`, and a pin that can't be met names its file.
- **Behavior change: `.rstest_cache` lives at the pytest rootdir.** It used to
  be created in whatever directory you ran from, so a run from `tests/unit/`
  kept its own durations, flake history, replay journals and `explain` data.
  It now sits next to `.pytest_cache`, resolved the way pytest finds its
  rootdir. Both caches get a `.gitignore` and `CACHEDIR.TAG`, so a run leaves
  the git tree clean. `--incremental` and the coverage index key their paths
  by rootdir too.
- **Behavior change: `--output VALUE` with a value that is not an rstest
  style goes to pytest.** pytest-playwright's `--output <dir>` used to be
  swallowed (with a fallback to `dots`), at every `-n`. A typo now fails with
  pytest's usage error plus a hint naming rstest's styles.
- **Behavior change: `-p no:cacheprovider` writes no cache.** rstest no longer
  creates `.rstest_cache` or `.pytest_cache` when pytest's cache plugin is
  disabled; the run behaves like a cold one. `--collect lazy` with
  `-p no:cacheprovider` no longer crashes.
- **Behavior change: terminal output follows pytest's color rules.**
  `--color`, `PY_COLORS`, `NO_COLOR`, `FORCE_COLOR` and `TERM=dumb` are
  honored in that order. Without color (or under `CI`) there is no live
  footer and no `bar` view, so `NO_COLOR` and `--color=no` now mean zero
  escape codes. `FORCE_COLOR` colors piped output. The live footer fits the
  terminal width.
- **Behavior change: `rstest try` refuses to compare nothing.** A collection
  error or zero tests on either side now prints "could not compare" and exits
  2 instead of "drop-in ready". The speed line names the worker count
  (`at -n auto = -n 4`).
- **Behavior change: a session-scoped fixture's resources are never charged
  to a test by the leak check.** See the leak check entry below.

- **Sharded CI gets a green baseline.** Each green shard (`--shard K/N`, no
  other narrowing) pushes its environment snapshot through the shared cache;
  once every shard of the same commit has, the run counts as green and the
  next `--cache-pull` writes it to `green_env.json`, so a red shard prints
  what changed since. A red shard pushes nothing, and shards of an
  incomplete run wait in `base.json` across compactions.

### Fixes

- **`--durations-regress` keeps firing when the change also edited the test's
  file.** Saving the duration cache dropped a changed file's entries as stale,
  including the baseline of a test the gate had just flagged, so the next run
  had nothing to compare with and passed. A pull request that saves its own
  cache passed the gate on its second push. A flagged test now keeps its old
  time.
- **A bad `--durations-regress` ratio is refused before the run.** A ratio of
  `1.0` or less used to be rejected only after the whole suite had run.
- **`--incremental`'s cached tests keep their line in report-json and HTML.**
  The line was restored only after the reports were written, so cached
  entries had none.
- **The `breakpoint()` hint under `--reruns` names a fix that works.** With
  `--reruns` at `-n 0`/`-n 1` the run uses a one-worker pool, so the hint's
  "rerun with -n 0" failed the same way. It now says to add `-s` or pass
  `--reruns 0`.
- **`--looponfail` no longer hangs the run.** pytest-xdist's loop-on-fail
  flag was forwarded to every worker session, where xdist's loop took the
  session over and the run never finished. On rstest's command line
  `--looponfail` / `-f` (also clustered, such as `-fv`) is now refused with
  exit 1 and a pointer to `--watch`; from ini `addopts` it is switched off
  inside the workers.
- **unittest `subTest` and `subtests` failures count as failures.** In
  parallel runs a failing subtest was reported passed, and report-json said
  `failed: 0` even at `-n 0`, so a CI gate reading it went green. Counts now
  match pytest, in the summary, report-json, JUnit and `rstest try`.
- **A user `--basetemp` is split per worker.** Every worker shared it and wiped
  it at startup, so `tmp_path` tests failed at random. Each worker now uses
  `<basetemp>/gwN`, as with pytest-xdist.
- **`--changed` and `--watch` select tests through `conftest.py`.** A changed
  module imported by a conftest now selects every test under that conftest;
  before, those tests were skipped and a broken test passed unnoticed.
- **`--cov-fail-under` matches pytest-cov.** It is checked exactly once in
  every report mode (it was skipped with `--cov-report=` or `annotate` in
  parallel runs), honors `.coveragerc` `fail_under` and precision, and uses
  pytest-cov's rounding. `--cov-config`, `show_missing` and `skip-covered`
  are honored, and `-n 0` no longer prints the table twice.
- **`-x` and `--maxfail` with reruns, `@flaky` or a quarantine.** A test
  waiting for its rerun could stop a worker and drop the rest of its queue,
  so a run with a failing test passed, or hung. A quarantined failure counted
  toward `-x` and the run exited 0. The orchestrator now owns maxfail for
  retryable and quarantined failures, and a run that maxfail stopped never
  exits 0.
- **`-x` stops at once.** Workers drop their queued tests on the stop, and the
  run prints `stopping after N failures`.
- **`@pytest.mark.flaky` reruns at `-n 0`.** The mark was ignored in
  single-worker mode. A positional reruns count and `condition=` are now read
  as pytest-rerunfailures does.
- **`@pytest.mark.flaky` alone no longer fails a green run.** A marked test
  that recovered on retry without a global `--reruns` printed
  `1 flaky, ... passed` but exited 1. It now exits 0, like `--reruns`.
- **A flaky test is counted once.** It used to count as both `flaky` and
  `passed` (two tests read `1 flaky, 2 passed`). The summary and the
  report-json `counts` now put it in `flaky` only, so the counts add up to
  the tests run.
- **`--durations-regress` keeps firing until the test is fast again.** Each run
  used to overwrite the baseline with its own times, so the gate fired once
  and a re-run passed; a failing run also stored its near-zero time. Failed
  and regressed tests no longer update `durations.json` or the shared remote
  cache.
- **Doctor numbers include fixture time.** Efficiency, worker load, the long
  pole, slowest files and WAIT-BOUND now count setup and teardown, so a
  fixture-heavy suite no longer reads as 7% efficient. CPU spent in child
  processes counts as computing, not waiting. `-n 0` reports 1 worker.
- **`--doctor-fail-on` gates what it measures.** `wait_seconds`, `wait_pct`
  and `long_pole_seconds` are evaluated whenever measured, at any worker
  count; they were skipped below the report's display threshold. A skipped
  condition is reported as skipped, not passed, and NaN or infinite
  thresholds are rejected.
- **The leak check blames the test that leaked.** It tracks thread and file
  descriptor identities instead of net counts, so one test's leak is no
  longer cancelled by another test's cleanup. Resources a wider-scoped
  fixture creates (and releases at scope end) are not charged to any test.
- **SIGTERM/SIGINT stop a parallel run cleanly.** rstest used to die on the
  spot: no summary, no replay journal, no reports, and its workers kept
  running, reparented to init. Now it stops and reaps every worker, names the
  test each was running and records it failed ("interrupted by SIGTERM after
  12.3s"), writes the journal and any `--junitxml`/`--report-json`, and exits
  2. A second signal exits at once. A CI job killed by its timeout now leaves
  a `rstest replay` journal and the name of the hung test.
- **Ctrl-C keeps the history honest.** Tests running at the interrupt are no
  longer recorded as failures in `lastfailed` or the flake history or given
  a zero duration, and the summary says how many tests did not run. At `-n 0`
  rstest no longer dies on Ctrl-C: it exits 2 and writes its reports, and it
  passes SIGTERM on to the test session.
- **`lastfailed` is merged like pytest's.** A passing subset run no longer
  wipes earlier failures.
- **`breakpoint()` in a parallel run fails with a hint.** It used to end in a
  bare `BdbQuit` and could lose the next test on that worker. It now fails
  the test with "rerun with -n 0 (or -s)" and every test is still reported.
- **Startup errors print once.** A bad nodeid, missing path, unknown flag or
  broken conftest printed its error once per worker. The usage line now says
  `rstest`, not `pytest.main()`.
- **The parallel summary reads like pytest's.** `1 error` and `1 warning`
  (not `1 errors`), collection errors counted once and as errors, an
  `N deselected` count, and pytest's warnings footer.
- **Tracebacks keep their indentation and `--tb` works.** The first source
  line of a parallel failure kept losing its indent, and `--tb=no` /
  `--tb=line` printed full blocks.
- **Collection errors reach CI.** `--output tap` emits a failed point with the
  traceback instead of a passing `1..0`, and `github`, `azure` and `teamcity`
  annotate each broken module. Azure issues show the exception line, and
  GitHub `file=` paths are relative to the repository, so annotations land on
  the PR diff under `working-directory`.
- **An unwritable `GITHUB_STEP_SUMMARY` is a warning.** It used to fail a green
  run and skip `--report-json`.
- **`--shard` spreads zero-duration tests.** A warm cache with many 0.0s
  timings put almost every test in one shard. Shard assignment is also the
  same on every machine for near ties in lazy mode.
- **The GitHub Action checks its inputs.** `shard` without `shard-total` (or
  the reverse) fails the step instead of running the whole suite, and
  `rerun-on` / `doctor-fail-on` values reach rstest unchanged (quotes and
  backslashes were mangled).
- **`-n auto` sizes the pool by what you selected.** One selected test runs in
  single-worker mode, and a one-file suite of slow tests runs in parallel once
  its timings are cached.
- **The pool spreads long tests and groups.** Startup gave each early worker
  two items, so cached long tests and `xdist_group` / `loadfile` groups
  stacked on one worker.
- **`bisect` finds a polluter that collects after the victim.** When the
  preceding tests don't reproduce the failure, bisect now also runs the victim
  after every other test before concluding it's not order-dependent. Before,
  a polluter later in collection order (one that ran first on another
  worker's CI schedule) was reported as a likely concurrency bug.
- **`migrate-check` and `audit` really run in parallel.** Their parallel pass
  could resolve to one worker and report "ready". `migrate-check` also flags
  collections whose order changes between runs (for example parametrizing
  over a `set`).
- **Trailing `# comments` work in `--quarantine` files.** A line such as
  `tests/test_q.py::test_broken  # JIRA-1` was read as one pattern, comment
  included, and silently matched nothing. A `#` after whitespace now starts a
  comment; a `#` inside a nodeid (`test_x[#1]`) is still part of it.
- **Lazy collection finds what pytest finds.** It honors `norecursedirs`,
  expands glob `testpaths`, and ignores `.ignore` files.
- **`@serial` tests share the designated worker's session.** Session fixtures
  were set up again for every serial test.
- **`--pdb` works with a leftover `addopts = -n N` and pytest-xdist
  installed.** xdist's own `pytest_cmdline_main` rejected the run with
  `--pdb is incompatible with distributing tests` before rstest turned xdist
  off. rstest now switches off xdist's distribution options in a
  `pytest_cmdline_main` wrapper, which runs before every other impl.
- **Python 3.9 is rejected up front.** Interpreter discovery accepted 3.9
  although the vendored pytest core and the worker need 3.10, so a 3.9
  environment got past discovery and failed later with an obscure
  `ImportError` (for example `cannot import name 'TypeAlias'`). It is now
  listed as `older than the required 3.10` like any other rejected
  candidate.
- **GitHub action: `changed` no longer passes green without running a test.**
  On a push with no `base-ref`, the action diffed against `HEAD`, which in a
  clean checkout selects nothing, so the job passed (or exited 5 under
  `strict`) without running anything; `base-ref: origin/main` on a push to
  main did the same. It now diffs a push against `github.event.before`, falls
  back to that when the base is the pushed commit itself, and with no usable
  base (a new branch, `schedule`, `workflow_dispatch`) warns and runs the full
  suite.
- **GitHub action: a monorepo root is refused with a pointer to the recipe.**
  At a monorepo root the action cached the wrong directory, uploaded no JUnit
  (each project writes `junit.<slug>.xml`), left the fail-ratio gate nothing
  to read, and with `cache-backend: artifact` exited 1 on `--cache-pull`. It
  now stops before install with an error naming the subprojects, using the
  same rule rstest uses to enter monorepo mode, and points at the
  one-job-per-package matrix recipe (`working-directory` set to the package).
- **Smaller fixes.**
  - `rstest -q try` runs `try`; a subcommand name in a later position gets a
    clear error.
  - `testrun_uid` is a 32-character uuid hex, as with pytest-xdist.
  - `xdist-removal-check` gives the right advice for `import xdist.plugin`.
  - A wrong interpreter under pre-commit gets a hint naming the project's
    `.venv` when imports fail.
  - The doctor's PARALLEL FLOOR no longer fires on a perfectly balanced pool.
- **Docs.** The Azure shared-cache recipe now fails the step when tests fail.
  The `--shuffle` docs point to `rstest replay` for an exact reproduction.

## 0.8.0 (2026-09-30)

- **`rstest xdist-removal-check`: a readiness check for uninstalling
  pytest-xdist.** It scans the pytest config and `PYTEST_ADDOPTS` for xdist
  flags that become a usage error once the package is gone (`--tx`,
  `--rsyncdir`, `-d`, `--maxprocesses`, `--looponfail`, `-p xdist`, ...) and
  for `-n` / `--dist`, which rstest never read from `addopts` (so a
  `--dist loadgroup` there already lost its grouping); `pytest-xdist` in
  `required_plugins`; unguarded `import xdist` sites in the project and in
  installed plugins; xdist hook implementations not marked
  `optionalhook=True`; and `hasplugin("xdist")` gates in the project and in
  installed plugins. Each
  finding prints its fix. Exits non-zero on any blocking finding;
  `--migrate-allow` accepts known ones and `--xdist-removal-json` writes a
  versioned document for CI. `--xdist-trial` also runs the suite with xdist
  hidden (`-p no:xdist`) and names the tests that only pass with it.
- **`pip install rstest` works on Python 3.10 without pytest.** The vendored
  pytest core imports `exceptiongroup` and `tomli` below Python 3.11 (and
  `colorama` on Windows), but rstest didn't declare them, so a fresh 3.10
  environment without pytest failed to start any worker. They are now
  declared with pytest's own markers, and CI checks a clean install.
- **A worker that dies says why.** Its failure now carries the exit code (or
  the signal) and the last lines it wrote to stderr, so the report, junit and
  report-json name the actual error (for example a `ModuleNotFoundError` at
  startup). A worker that dies before sending anything reads "exited during
  startup" instead of msgpack's "failed to fill whole buffer". Worker stderr is
  still shown live; outside `-s`/`--pdb` it now reaches the terminal through
  rstest, so it is no longer a TTY for the worker.
- **`--junit-xml` is intercepted like `--junitxml`.** pytest's alias used to
  reach every worker session, which then all wrote the same file.
- **Worker messages are size-capped.** One worker-to-orchestrator message is
  capped at 256 MiB, so a crashed or wedged worker can't drive an unbounded
  read. Raise it with `RSTEST_MAX_MESSAGE_BYTES` for the rare suite that
  genuinely exceeds it.
- **JSON Schemas for `audit`, `bisect` and `explain`.** `--audit-json`,
  `--bisect-json` and `explain --json` are now built from typed structs and
  get generated field references and full draft-07 schemas on the
  [Output schemas](docs/reference/output-schemas.md) page, checked by the same
  golden test as the others. The emitted JSON is unchanged. All schemas now
  describe what rstest writes: a field that is omitted when empty is optional
  and never `null`, and a field always written is required.
- **`--collect` now defaults to auto.** With neither the `--collect` flag nor
  `[tool.rstest] collect` set, rstest picks `lazy` collection for a big-enough
  parallel run: at least 2000 known tests (from `.rstest_cache/durations.json`)
  and a `tests × workers` product of at least 16 000, on a file-affine dist
  (`--dist load`/`loadfile`). Otherwise it picks `full`. This drops the
  `(workers − 1)` redundant full collections large parallel runs paid before,
  without touching small suites (which keep full collection's locality). A cold
  cache counts as zero tests, so the first run of a suite stays `full`. Auto
  also stays `full` for path or `--changed` selections, when doctests are
  enabled, when the cache has tests from files the lazy walk can't see, or
  when one file would hold up the run, and under `--shard`, `--shuffle`,
  `--incremental` or a fail-fast `--order` (so `--watch` stays `full`). Without
  an explicit `--dist load`, lazy runs each file whole on one worker, and it
  has no cross-worker collection comparison. Pin `--collect full` for xdist's
  exact collection model. Lazy workers (auto or explicit) now
  honor `norecursedirs`, `collect_ignore` and `--ignore` for the files they are
  handed, as eager recursion does. A banner
  reports the choice when auto picks `lazy`. Force either with `--collect full`
  / `--collect lazy`. See
  [Lazy collection](docs/concepts/lazy-collection.md#auto-default).
- **`--fork-pool` prewarms the worker pool (Unix).** A zygote imports the
  vendored pytest core once and forks the initial workers off it, so the core
  import is no longer paid once per worker. Off by default; a no-op on
  Windows, single-worker runs and `-s`/`--pdb`/`--co`. Crash-respawned workers
  use the normal spawn path. `--doctor` now prints a `startup:` line with the
  pool spawn time and suggests `--fork-pool` when startup is a real share of a
  short run; doctor JSON gains `startup_seconds` and `fork_prewarm`. At
  a monorepo root the flag is forwarded to every project. See
  [`--fork-pool`](docs/reference/cli.md#-fork-pool).
- **`--incremental` no longer caches a test on a stale pass when coverage
  measures only part of the project.** First-party files that coverage never
  measures used to be invisible to `--incremental`, so editing one left
  dependent tests cached. Those files are now folded into the skip fingerprint:
  editing any of them re-runs the suite (`--cov=.` with no `include`/`omit`
  keeps per-file granularity). The measured set is read the way pytest-cov and
  coverage.py build it: `--cov` values from the command line, the ini `addopts`,
  and `PYTEST_ADDOPTS` (space form, dotted module names, `src/` layouts, and
  absolute paths included); a bare `--cov` narrowed by `[run] source` /
  `source_pkgs` / `source_dirs`; and `[run] include` / `omit`, from
  `.coveragerc`, `setup.cfg`, `tox.ini`, `pyproject.toml`, or `--cov-config`,
  in coverage.py's lookup order. The files checked come
  from one directory walk that skips dot-folders, virtualenvs, and caches, so
  gitignored first-party code (e.g. generated `*_pb2.py`), submodules, and
  nested repos count too; inside git, unchanged tracked files reuse git's own
  hashes instead of being re-read, and symlinked files and package folders are
  followed and hashed by their target's content. A run without `--cov` reuses
  the scope of the coverage run that wrote the index it relies on. `omit` /
  `include` patterns support `[...]` character classes, either path separator,
  and Windows drive paths, and match case-insensitively on Windows. Test-named files are tracked
  separately: a changed test module re-runs only its own tests, while a changed test-named
  helper with no tests of its own (`test_utils.py`, a `TestMixin` base)
  re-runs the suite. A `--cov` scope matching nothing in the project gets a
  warning. Existing `--incremental` baselines reset once after upgrading.
- **`--since-green` detects in-place dependency upgrades.** The environment
  fingerprint now includes every installed distribution in the venv's
  site-packages (`*.dist-info`, legacy `*.egg-info` / `*.egg-link`), so a
  `pip install -U` that leaves the lockfile alone still resets the baseline.
  The project's own editable or in-project install is keyed by name only, so a
  git-derived version bump (setuptools-scm, hatch-vcs) does not force a full
  run. Existing baselines reset once after upgrading rstest.
- **`rstest replay`: re-run a recorded parallel schedule.** Every parallel run
  (`-n >= 2`, except `--dist each` and `--shard`) journals
  which worker ran which tests, in what order, to
  `.rstest_cache/replay/latest.json` (opt out with `RSTEST_NO_REPLAY_JOURNAL=1`).
  `rstest replay --journal <file>` pins that schedule back, so an
  order-dependent failure seen on CI reproduces locally. The journal is keyed by
  nodeid and stores paths relative to the project, so it survives the machine
  hop. Replay turns off reruns (`--reruns`, `[tool.rstest] reruns` and
  `@pytest.mark.flaky`), keeps `@pytest.mark.serial` tests exclusive, respawns a
  crashed worker with only its remaining tests, and ignores recorded
  `--lf`/`--sw`. See *Replaying a CI-only failure locally* in the CI quickstart.
  The bundled GitHub Action now leaves `.rstest_cache/replay` out of the cache
  it persists; the changed path spec makes the first run after upgrading miss
  the cache once.
- **Report files create their parent directory.** `--junitxml`,
  `--report-json`, `--html`, `--stream-json`, `--doctor-json`/`--doctor-md`,
  `--cov-diff-json`, the merged monorepo report and the
  `migrate-check`/`audit`/`bisect` JSON outputs now create a missing
  parent directory, as pytest does for `--junitxml`. Before, a path such as
  `test-results/junit.xml` on a fresh checkout ran the whole suite and then
  exited 1 with `No such file or directory`. A write that still fails names
  the path.
- **Verdict subcommands exit 2 on an error.** `try`, `migrate-check`, `audit`
  and `bisect` use exit `1` for "found something". An error inside them (no
  usable interpreter, a failed spawn) now exits `2` with an `Error:` line
  instead of `1`, and `migrate-check` exits `2` when its parallel pass
  produced no outcomes to judge. When such an error happens before the run
  (for example no usable interpreter), `--bisect-json` still records it in
  `error`, `--audit-json` says `ran: false`, and a stale `--migrate-check-json`
  is removed, so a CI gate never reads an earlier run's result.
- **`rstest try --python` reaches both runs.** The `rstest -n auto` half of
  `try` now uses the same interpreter as the pytest baseline; before, it
  re-ran discovery and, outside an activated venv, could find none.
- **The remote cache token is kept out of test processes' environment.**
  `RSTEST_CACHE_REMOTE_TOKEN` is removed from the environment of workers and
  of the pytest baseline `rstest try` runs. This is defense in depth: a test
  running as the same user can still read the rstest process's environment,
  so jobs that run untrusted code need a read-only token.
- **pytest-randomly works with pytest-xdist installed.** With both plugins
  installed, every `-n >= 2` run failed with an internal error, `TypeError:
  can only concatenate str (not "int") to str`: randomly's xdist hook copied its
  unresolved `"default"` seed over the one rstest broadcasts. A
  `pytest_configure_node` hook called while its plugin registers may now add
  `workerinput` keys but not overwrite them; it is called again at session
  start, as under a real xdist controller.
- **The hang watchdog is sized per test.** The watchdog rstest arms from a
  timeout used one limit for the whole run, 3 × `--timeout` + 10 s, so a
  test with a longer `@pytest.mark.timeout` was killed at the global limit
  (`timeout(300)` under `--timeout 30` died at 100 s). Each test's watchdog
  is now 3 × its own timeout + 10 s: its marker, else `--timeout`. A marker
  also arms the watchdog without `--timeout`, which gives Windows (no
  in-process interrupt) a backstop for marked tests. An explicit
  `--worker-timeout` still sets one limit for every test. Watchdog kills now
  say which limit fired.
- **GitHub action: `cache-push` input.** Decides which runs write the cache
  other jobs trust. With the default `auto`, the `remote` backend pushes only
  on `push` / `schedule` / `workflow_dispatch` runs of `warm-from-branch` and
  on `merge_group`, and the `actions-cache` backend no longer saves on
  `pull_request_target`, `issue_comment` or `workflow_run`. `true` always
  writes, `false` never does. The action also hands `cache-remote-token`
  only to the rstest command instead of its whole run step.
- **Byte-exact mode now prints pytest's own terminal output.** At `-n 0` /
  `-n 1` (and `-n auto` capped to one worker), with no `--output` set, the
  pytest session writes to stdout directly instead of rstest re-rendering it:
  the session header, `ERRORS` / `FAILURES` sections, warnings summary,
  `short test summary info`, `-r`, `--durations`, `-x`, and any plugin's
  `pytest_report_header` / `pytest_terminal_summary` lines now match plain
  pytest byte for byte. rstest prints no banner or summary of its own there,
  only its additions after pytest's (quarantined failures, doctor, coverage,
  gate messages); `--junitxml`, `--report-json`, `--html` and `--stream-json`
  are still written. Pass `--output dots|verbose|bar|...` to keep rstest's
  renderer. `-n ≥ 2` is unchanged.
- **`--junitxml` writes pytest's own document.** Each worker now runs
  pytest's junitxml plugin and streams every finished `<testcase>` element,
  and rstest merges them in collection order, so the file matches plain
  pytest's (apart from `time` / `timestamp` / `hostname`) at every `-n`:
  suite `pytest` in `<testsuites name="pytest tests">`, pytest's run order,
  real `message` attributes, `type="pytest.skip"` / `pytest.xfail`, and
  `junit_family`, `junit_logging`, `junit_suite_name`, `--junit-prefix`,
  `record_property`, `record_xml_attribute` and `record_testsuite_property`
  honored. Previously rstest wrote its own document (suite `rstest`, tests
  sorted by nodeid, `message="failed"`), and the `record_*` fixtures were
  lost. rstest's additions are standard `<property>` extensions: `flaky` on
  a test that passed after reruns, and `quarantined` on a quarantined
  failure, whose `<failure>` is removed so junit-gated CI agrees with the
  exit status. In byte-exact mode, pytest's closing summary is now followed
  by `rstest: N failures above are quarantined and do not fail the run`.
- **An empty folder runs one worker and says `no tests ran`.** `rstest` with
  nothing to collect started a full pool (one worker per core) and printed an
  empty summary line (` in 0.15s`). `-n auto` now drops to one worker when
  the collection walk finds no Python file at all and no argument names a
  path, and an empty run's summary reads `no tests ran`, like pytest.
- **`-x` / `--maxfail` from ini `addopts` now stop the whole run.** Only a
  command-line `-x` was coordinated across workers; one in `addopts` or
  `PYTEST_ADDOPTS` stopped each worker's own session, so the other workers
  kept going. Workers now report pytest's resolved limit and the
  orchestrator applies it globally, in both the eager and lazy pools.
- **Combined short flags are recognized.** `-sv` and `-vs` now force the
  single-process passthrough like `-s`, `-xv` is a global fail-fast like
  `-x`, `-sv` / `-v -v` count toward verbose output, and the two-token
  `--capture no` is treated like `--capture=no`. Previously only the exact
  tokens matched.
- **`--changed` and `--watch` no longer drop option values that are paths.**
  When replacing your positional paths with their selection they dropped
  every argument naming an existing path, including option values: with an
  `api/` directory, `-k api` lost `api` and broke the command line, and
  `--ignore tests/slow` lost its value. Lazy collection similarly collected
  an `--ignore`d directory as a test path. Option values are now kept; a
  plugin option not in rstest's table still works as `--option=value`.
- **Benchmarks re-measured under one methodology, plus CPU-bound results.**
  Every published number is now the median of 5 runs after a warm-up, with
  rstest and pytest-xdist at the same `-n`, on a documented machine. Numbers
  that moved: pandas `-n 8` is now 43s for rstest against 89s for xdist (the
  old single run had them at parity, 63s vs 61s; xdist's controller is the
  bottleneck on 193k tests), django-allauth at matched `-n 8` is 5.8s against
  8.9s (the old row compared xdist `-n 8` with rstest `-n 4`), and aiohttp's
  cold run is 150s at `-n 8` (was 126s). New: sympy and scikit-learn sweeps
  (parity with xdist, gains up to the performance-core count), a measured
  per-worker memory model, and a worker x BLAS-thread grid, which replaces
  the "one thread per worker is usually faster" advice. Tooling:
  `examples/cpu-bench`, and `corpus/bench.py --sweep-workers`, `--xdist`,
  `--memory`, `--grid`, `--cold`.
- **GitHub action: the fail-ratio gate no longer masks non-test failures.**
  With `fail-under-ratio` set, the gate used to judge only the JUnit ratio, so
  an interrupt (exit 2), a lost worker (3), a pytest usage error (4), or an
  empty collection (5) could pass green. It now fails the job on any rstest
  exit other than 0/1, and on exit 1 with no failing test (a gating flag such
  as `doctor-fail-on` fired, or rstest refused the run). An exit-0 run that
  wrote no JUnit (`changed` found nothing affected) passes instead of failing
  with "JUnit not found".
- **GitHub action: inputs can no longer inject shell code.** Every input now
  reaches the action's scripts through `env:` rather than being pasted into
  them. `args` is split with shell quoting rules (`-k "a and b"` stays one
  argument) and is never glob-expanded or evaluated.
- **GitHub action: "Re-run failed jobs" no longer fails at artifact upload.**
  Artifact names are unique per run across attempts, so a re-run hit a name
  conflict uploading its cache segment and JUnit. Segment names now carry the
  attempt (`rstest-seg-<suffix>--<run_id>-<attempt>-<shard>`; the warm pattern
  is unchanged and merges every attempt), and the JUnit upload overwrites the
  failed attempt's report under its stable name.
- **GitHub action: matrix legs no longer collide or mix caches.** Artifact
  names now carry a per-leg suffix (new `artifact-suffix` input; default
  `<os>-py<version>[-<working-directory>]`): segments are
  `rstest-seg-<suffix>--<run_id>-<attempt>-<shard>` and JUnit artifacts
  `rstest-junit-<suffix>[-shard-K]`, and the warm step pulls only its own
  leg's segments. **Upgrade note:** the first artifact-backend run after
  upgrading starts cold, and workflows that download JUnit by exact name need
  the new names (`pattern: rstest-junit-*` covers every leg).
- **GitHub action: only trusted runs seed the artifact cache.** The warm
  lookup is filtered to `warm-from-event` (new input, default `push`), so a
  pull_request run, including a fork PR from a branch named `main`, can never
  become the warm source.
- **GitHub action: warns when the rstest version is unpinned.**
- **rstest warns when `-s`/`--pdb`/`--capture=no` silently drop `-n`.** Those
  flags (and `--trace`, stepwise, `--debug`) run the session in one process
  with pytest's own output, so `rstest -n 4 -s` quietly ran unparallelized
  with no banner. An explicit worker count above 1 (flag or
  `[tool.rstest]`) now gets a one-line stderr warning naming the flag. The
  default `-n auto` and `--co` stay quiet.
- **Workers no longer inherit rstest's internal variables.** `RSTEST_WORKER_ID`,
  `RSTEST_DOCTOR`, `RSTEST_TIMEOUT` and the other orchestrator-to-worker
  variables (plus `PYTEST_XDIST_WORKER[_COUNT]` outside a pool) are now
  cleared before each worker starts, so a value exported in the shell, in CI,
  or by an outer rstest (a test that runs rstest itself) can no longer reach
  an `-n 0` test or switch on worker instrumentation. rstest itself no longer
  reads `RSTEST_DOCTOR` either: `export RSTEST_DOCTOR=1` has no effect (use
  `--doctor`), and `migrate-check`'s child runs request their instrumentation
  through an internal flag instead.
- **Parallel workers no longer inherit a stale `PYTEST_XDIST_WORKER`.** A
  `PYTEST_XDIST_WORKER` / `PYTEST_XDIST_WORKER_COUNT` already exported in the
  caller's environment used to win over each worker's real values, so every
  worker saw the same id and per-worker resources (test databases, ports,
  temp dirs keyed on it) collided. Workers now always set their own values.
- **`testrun_uid` works with pytest-xdist installed.** xdist's own
  `testrun_uid` fixture won over rstest's and read `workerinput["testrunuid"]`,
  a key rstest did not set, so any test using the fixture failed with
  `KeyError: 'testrunuid'` at `-n 2` or more. `workerinput` now carries both
  `testrunuid` (xdist's key) and `testrun_uid`, and `PYTEST_XDIST_TESTRUNUID`
  is set alongside `PYTEST_XDIST_WORKER`.
- **rstest's `worker_id` / `testrun_uid` fixtures take precedence over
  xdist's.** With pytest-xdist installed, the `--reruns` one-worker pool at
  `-n 0/1` reported `worker_id == "gw0"` (xdist's definition) instead of the
  documented `"master"`. rstest's definitions now win (a conftest or test
  module override still wins over both); in a pool of two or more workers the
  values are unchanged.
- **Monorepo roots forward more flags, and refuse the rest.** `--timeout`,
  `--fail-on-leak`, `--durations-regress`, `--require-baseline`,
  `--reruns-only-known-flaky`, `--collect`, `--incremental`, `--shuffle` and
  `--html` used to be dropped silently at a monorepo root; they now reach
  every project. Gates apply per project and a failing project fails the root.
  `--html` is written per project (`out.html` -> `out.libs-core.html`), and
  `--shuffle` picks one seed for every project (printed, so `--shuffle=SEED`
  reproduces the whole run). `--debug`, `--shard`, `--cov-diff-fail-under`,
  `--cov-diff-json`, `--stream-json` and `--since-green` (without `--changed`)
  now exit 1 with a message saying to run them inside a project. See
  [Flags at a monorepo root](docs/concepts/monorepo.md#flags-at-a-monorepo-root).
- **`RSTEST_CACHE` is namespaced per monorepo project.** Every project's
  rstest inherited the root's value as-is, so an absolute `RSTEST_CACHE` made
  all projects share one cache dir (durations and flake history mixed), a
  relative one resolved inside each project, and the root planner still read
  `<project>/.rstest_cache`. Each project now gets `<RSTEST_CACHE>/<slug>` (a
  relative value resolves against the monorepo root), and the planner weights
  projects from the same dirs. Unset, projects keep their own `.rstest_cache`
  as before.
- **`[tool.rstest]` typos are reported.** An unknown key or a wrong-typed value
  was silently ignored; it now prints one stderr warning naming the file and
  key (with a `did you mean` hint for a snake_case spelling such as
  `worker_timeout`) and falls back to the default, as before. Only types are
  checked at this point; values are validated when the run starts, unchanged.
- **pytest 9 config files are recognized.** rstest's own config lookup (used
  for `-n auto` sizing, `--collect lazy`, `--watch`, monorepo discovery and
  `bisect`) now probes `pytest.toml`, `.pytest.toml`, `pytest.ini`,
  `.pytest.ini`, `pyproject.toml`, `tox.ini` and `setup.cfg` in pytest 9's
  order, and reads pyproject's native `[tool.pytest]` table. A `pytest.ini`
  without a `[pytest]` section now counts as the config file, as in pytest.
- The "no surviving worker to run pytest_testnodedown" warning no longer
  carries a run of stray spaces mid-sentence.
- **Single-worker mode prints pytest's `[ NN%]` progress column.** `-n 0`/`-n 1`
  output used to drop it (`..F` instead of `..F [100%]`, and `-v` lines with
  no percentage) because the session never reported its collected count. The
  `-s`/`--pdb` passthrough path is unchanged: pytest itself hides the column
  when capture is off.
- **Monorepo merged `--report-json` now stamps the current schema.** The merged
  root document hard-coded `"schema": 4` while carrying schema-5 fields
  (`quarantined`); it now shares the single-project writer's version constant.
- **rstest warns about plugins pinned to an older pytest.** When a loaded
  plugin's own metadata excludes the pytest rstest runs (for example it declares
  `pytest<9`), rstest prints one `rstest: warning: ...` line to stderr per run.
  Such a pin only ever constrained pip: `import pytest` inside the plugin still
  gets the vendored pytest 9.1.1, so the pin was silently inert. Requirements
  behind an extra are ignored, and the run itself is unaffected.
- **Autogenerated output schemas in the docs.** The stable JSON outputs now
  publish a machine-readable [JSON Schema](https://json-schema.org/) (draft-07)
  plus a field-reference table, generated directly from the Rust types
  (`schemars`) and embedded into the docs so they can never drift from what the
  CLI emits. Covers `--report-json`, `--doctor-json`,
  `--collect-only --report-json` (discovery), `migrate-check --migrate-check-json`,
  and the `flakes.json` flake log (the audit, bisect, explain and
  xdist-removal-check outputs got schemas in separate entries of this
  release); see the new *Output schemas* reference page.
  The three previously hand-built (`serde_json::json!`) outputs are now emitted
  from typed structs with unchanged bytes. A golden test enforces schema
  freshness (`RSTEST_BLESS_SCHEMAS=1 cargo test -p rstest-cli schema`).
- **`--doctor` coverage-waste section: slow tests that add no unique coverage.**
  When the doctor run itself collects per-test coverage
  (`--doctor --cov --cov-context=test`), `--doctor` now flags slow passing tests
  whose every executed product line is also executed by another kept passing
  test, so they can all be deleted or merged together without dropping a
  covered line (duplicates are picked slowest first). An index from an earlier
  run or a cache is never used. Reports the reclaimable time, the count, and per-test detail
  (lines covered, distinct other tests sharing them). Emitted in the terminal
  report, the markdown report, and `--doctor-json` as `coverage_waste` (doctor
  JSON `schema` bumped to `3`). Silent without this run's coverage index.
- **`--changed` now reports coverage-map health (test impact analysis).**
  `--changed` has been coverage-aware since 0.4.0 (a warm
  `.rstest_cache/coverage_index.json` maps changed lines to the exact covering
  tests); it now makes that observable. With a warm map the selection banner
  shows the savings ratio (`N changed file(s) -> M of K mapped test(s)
  affected`), with any whole-file fallback targets counted separately. With a **cold** map and a changed non-test source file (exactly
  where coverage precision would have narrowed the set), it prints a one-line
  hint that it fell back to the import graph and that a prior
  `--cov --cov-context=test` run enables coverage-precise selection. No new
  flags; the hint is silent for test-only / config / non-Python changes.
- **`--watch` reselects incrementally and quits on `q`.** The import graph
  behind affected-test selection is kept warm for the session: each save
  re-checks every file's mtime and size and re-reads only the changed ones, and
  adding or deleting a `.py` file re-resolves every
  import against the new file set while reusing each untouched file's parse.
  Typing `q` then Enter now ends the session cleanly with exit 0 (`Ctrl+C` still
  works); closing stdin does not, and in modes that hand stdin to the test
  process (`--pdb`, `-s`, `--debug`, ...) only `Ctrl+C` exits. A watch started
  in the background (`rstest --watch &`) never reads the terminal, so the shell
  does not suspend it.
- **The duration cache self-heals when tests change.** `durations.json` now
  tags each entry with its test file's path and a sha256 of its contents. On
  load, an entry whose source file changed (edited body) or vanished
  (deleted/renamed) is dropped, so an edited test re-times on fresh numbers
  rather than scheduling on stale ones, and gone tests stop accumulating in the
  file forever. The hash is content-based and ignores line endings, so a
  restored cache still matches after a fresh clone or CI checkout. The path is
  recorded from the rootdir pytest reports on the run that timed the test, so
  runs with different rootdirs share one cache, and a test edited mid-run
  re-times next run. Entries a run cannot locate (such as `-n 0` runs of tests
  never timed in parallel) are kept untagged, as before. `--durations-regress`
  still compares an edited file's tests against their previous timings. `wall.json`,
  a whole-suite aggregate with no per-test source to fingerprint, instead ages
  out on `RSTEST_WALL_TTL_DAYS` (default 30, `0` disables). Both formats are
  read back-compatibly, so an upgrade keeps existing caches. (Issue #18.)
- **Fixture scope-promotion advisor in `--doctor`.** Doctor already flags hot
  function-scoped fixtures; it now *checks* the case for promoting them. Under
  `--doctor` each function-scoped fixture's produced value is fingerprinted on
  every call, and a fixture that returned the same value every time (in every
  worker) is reported as a `scope="session"` candidate with a projected saving:
  the largest per-worker `(calls − 1) × mean setup time`, the redundant
  re-setups removed, as wall time. New terminal "SCOPE-PROMOTION CANDIDATES"
  section and markdown table; the `--doctor-json` document (now `schema: 3`) carries `constant` and
  `projected_saving_seconds` per fixture. Conservative: only immutable
  builtin values (`str`, numbers, `bytes`, and tuples/frozensets of them)
  qualify, and fixtures with per-test teardown (`yield`,
  `request.addfinalizer`), narrower-scoped dependencies, parametrize
  arguments, or failed/skipped setups are never flagged. See
  [doctor guide](docs/guides/doctor.md#scope-promotion-candidates).
- **`rstest audit`: one-command parallel-safety check.** Runs the suite at
  `-n auto` (repeat with `--audit-repeat` to catch probabilistic races), diffs
  against the `-n 0` oracle, and classifies every test that fails *only* in
  parallel (reusing `migrate-check`'s `-n 0` ×2 + `--dist loadfile`
  discriminators and verdicts). Prints the serial-fixable (isolation and
  wall-clock) failures with a ready-to-paste `conftest.py` block that marks
  exactly those nodeids `@pytest.mark.serial` (one paste, no per-test edits),
  plus the real per-verdict fix. Order-dependent failures get a
  `--dist loadfile` recommendation instead, since serial would separate them
  from the tests they depend on. Intrinsic flakes, inconclusive results and
  pre-existing `-n 0` failures are called out separately. Exits non-zero on any parallel-only failure (CI-gateable);
  `--audit-json` writes the findings, the serial set, and the conftest block.
  See [`audit`](docs/reference/cli-commands.md#audit).
- **Fail-fast dispatch ordering (`--order fail-fast`).** A new
  `--order <throughput|fail-fast>` flag chooses how `--dist load` sequences the
  ready queue. `throughput` (default) keeps the slow-tests-first packing that
  optimizes wall-clock. `fail-fast` orders for the earliest red signal:
  recently-failed tests first, then the flakiest (both from
  `.rstest_cache/flakes.json`), then the usual throughput order for clean
  tests, so a broken run paired with `--maxfail`/`-x` dies in seconds. Both
  input signals were already cached; no new data collection. Auto-selected under
  `--watch`; also settable as `[tool.rstest] order`. See
  [`--order`](docs/reference/cli.md#-order-throughputfail-fast).
- **`rstest bisect <nodeid>`: order-dependency polluter finder.** For a test
  that fails only when run after some other test, bisect delta-debugs the
  predecessor set at `-n 0` (`ddmin`) down to the minimal set of earlier tests
  that reproduce the failure (the polluters) and prints a shell-quoted minimal
  reproducing command (`rstest -n 0 <culprit…> <victim>`). Serial by
  construction, so it isolates ordering (not concurrency); handles a single
  polluter and interacting pairs, bounded to ~80 child runs. Uses pytest's
  own rootdir and collects the whole suite even from a subdirectory, keeps
  child runs on the collection's interpreter, rootdir and config file,
  disables pytest-randomly and uses a private cleared cache so the victim
  always runs last (`--ff`/`--lf`/`-x` in `addopts` included; `--nf`/`--sw`
  are refused by name), leaves your `.pytest_cache` untouched, scales past the
  OS argv limit, and forwards pytest options given after `--`. Exits `0` when a culprit is found, `1` when the test isn't
  order-dependent (fails alone / no reproduction from order), `2` for an
  unknown nodeid. `--bisect-json` writes the result. See
  [`bisect`](docs/reference/cli-commands.md#bisect-nodeid).
- **`rstest shard-verify`: prove a `--shard` matrix covered the whole suite.**
  Sharding partitions the suite independently in each job, so a divergent
  duration cache or a differently collected suite could silently drop or
  double-run tests and still exit 0. A `--shard` run's `--report-json` now
  carries a `meta.shard` stamp (`k`, `n`, and the sha256 `collection_hash` and
  size of the full collection), and `rstest shard-verify shard.*.json`
  reconciles the per-shard reports in a final job. Exits `0` only when the
  shards agree on one collection, the shard set is exactly `1..=N`, and every
  collected test ran on exactly one shard; exits `1` on any drop, overlap,
  missing or duplicate shard, or divergent collection. Reads only the JSON
  files, so it needs no interpreter. Full-collection runs only (`--collect
  lazy` shards stamp no hash). See
  [`shard-verify`](docs/reference/cli-commands.md#shard-verify).
- **`rstest explain <nodeid>`: one test's dossier from the caches.** Merges
  the duration cache, flake/fail log, last-green outcome set, and coverage
  index for a single nodeid (last duration, flake history, last outcome, files
  and lines covered) without running anything or needing an interpreter.
  `--json` prints a schema-stamped object for editors and CI steps. See
  [`explain`](docs/reference/cli-commands.md#explain).
- **`migrate-check` child runs honor `--python`.** Its serial, loadfile and
  polluter discriminator runs re-resolved an interpreter from the environment
  and could land on a different one than the collection used; they are now
  pinned to the same interpreter. Its polluter search also disables
  pytest-randomly, which could shuffle the candidates after the victim.
- **`migrate-check` discriminator runs ignore rstest `reruns`.** A configured
  `[tool.rstest] reruns` routed its serial runs through the one-worker pool
  (duration-ordered) and a passing rerun could hide the failure being
  classified; the child runs now pin `--reruns 0`, and pass their pytest args
  after `--` so no rstest flag among them changes how the child runs.
- **Id-bearing collection works with `-p no:cacheprovider`.** The worker read
  `config.cache` unguarded, so with the cacheprovider disabled the collection
  report was never sent.
- **A pytest `@argsfile` counts as an explicit selection.** At a monorepo root
  with no pytest config, `rstest @tests.txt` fanned out over every subproject
  instead of running the listed tests as one project.
- **Heads-up when a parallel run pairs with a "dark" report plugin.** At
  `-n ≥ 2`, invoking a flag whose plugin aggregates on the (absent) xdist master
  (`--json-report`, `--report-log`, `--ctrf`, `--nunit-xml`, `--md`, `--csv`,
  `--benchmark*`) now prints a warning before the run naming the plugin and the
  parallel-safe alternative (native `--report-json` / `--junitxml`, or `-n 0`).
  Argv-driven, so it never flags rstest's own merged `--html` / `--junitxml` /
  `--report-json`, and stays silent at `-n 0`.
- **Plugin compatibility matrix extended to the top 100.** The
  [compatibility reference](docs/reference/top-100-plugins.md) now classifies
  the 100 most-downloaded pytest plugins (was 50) for behavior under the
  parallel pool.
- **pytest-mypy no longer crashes under the pool.** Its worker branch reads
  `workerinput["mypy_config_stash_serialized"]` (the mypy results-cache path an
  xdist controller injects), so merely installing it raised
  `KeyError: 'mypy_config_stash_serialized'` at `-n ≥ 2` (rstest runs no
  controller). rstest now seeds a unique per-worker cache path; mypy runs lazily
  on each worker (`MypyResults.from_session`), so type errors surface identically
  at `-n auto` and `-n 0`.
- **pytest-random-order no longer crashes under the pool.** Its
  `pytest_configure` reads `workerinput["random_order_seed"]` unconditionally
  whenever `workerinput` exists (even with reordering disabled, the default),
  so merely installing the plugin raised `KeyError: 'random_order_seed'` at
  `-n ≥ 2`. rstest now seeds that key like it does `randomly_seed`: a single
  run-derived value shared by every worker (so the shuffled collection hashes
  agree), keeping the plugin's `default:` prefix so order is untouched unless
  you opt in with `--random-order[-bucket|-seed]`; an explicit
  `--random-order-seed=<n>` is honored.

## 0.7.0 (2026-09-10)

- **Live progress while testing.** Runs now report ongoing progress as
  tests complete, so long suites give continuous feedback instead of going
  silent until the end.
- **Debugger support (`--debug[=PORT]`).** Run under
  [debugpy](https://github.com/microsoft/debugpy) for editor debugging
  (VS Code and any DAP client). Like `--pdb`, this forces the debugger:
  rstest starts debugpy in the worker and blocks until a client attaches.
  Bare `--debug` listens on `127.0.0.1:5678`; `--debug=PORT` overrides the
  port. The target interpreter (`--python`) must have `debugpy` installed;
  without it the run proceeds without a debugger and prints a hint.

## 0.6.1 (2026-09-08)

- The worker record file (`rstest-pytest-record.json`, or the path in
  `RSTEST_RECORD`) is now written atomically: the recorder writes to a
  `.tmp` sibling and `os.replace`s it into place, so a concurrent reader
  never observes a truncated or partially written JSON document.

## 0.6.0 (2026-09-07)

- **BREAKING: run-less modes are now subcommands, not flags.** The four
  modes that never run your suite are invoked as a leading subcommand:
  - `rstest --verify-vendor` → `rstest verify-vendor`
  - `rstest --try` → `rstest try`
  - `rstest --migrate-check` → `rstest migrate-check`
  - `rstest --cache-compact` → `rstest cache-compact`

  Their paired options are unchanged and now follow the subcommand token:
  `rstest migrate-check --migrate-check-json out.json --migrate-allow SUBSTR`
  and `rstest cache-compact --cache-remote URL`. The subcommand must be the
  first argument (`rstest verify-vendor --python 3.12`); a path literally named
  after a subcommand is disambiguated with `rstest ./try` or `rstest -- try`.

  The old flags no longer exist. Passing `--try` / `--migrate-check` /
  `--verify-vendor` / `--cache-compact` now forwards them to the pytest session
  (pytest then rejects the unknown argument), so **update CI scripts, aliases,
  and Makefiles**. Also note `rstest migrate-check` is now required to run the
  preflight: a bare `--migrate-check-json` no longer triggers it implicitly.

- pytest-retry now works under the pool without pytest-xdist installed. The
  plugin gates its report server on `has_plugin("xdist")` and only reads
  `workerinput["server_port"]` on the worker side; rstest is not xdist but does
  set `workerinput`, so each worker fell through to the client branch and
  `KeyError`'d on a port no master had provisioned (aborting collection at
  `-n > 1`). Each worker now stands up pytest-retry's own report server and
  seeds that port, so retries and the `flaky` marker work unmodified at any
  worker count. (When pytest-xdist *is* installed, the plugin self-provisions
  as before and rstest stays out of the way.)

- Monorepo worker planning now weights each project by its recorded
  whole-suite **wall time** (fixture setup/teardown included), not by the sum
  of test *call* durations. A fixture-bound project (one whose per-test call
  time is near zero but whose fixtures cost tens of seconds) was rated
  near-free on the warm run and starved to a single worker, so it serialized
  and dominated the monorepo wall (a warm run could run *slower* than the
  cold, cache-less run). Projects that pin their own `numprocesses` are
  unaffected; caches predating this release fall back to call-duration
  weighting until their first run under 0.6.0.

## 0.5.0 (2026-09-06)

- Incremental testing based on coverage: `--changed` now leans on the
  recorded coverage index to select only the tests whose coverage touches
  changed lines, falling back to the import graph on a cold cache.
- Dispatch-level result caching: `--incremental` collects the whole suite,
  then skips tests that were green last run and whose covered source files
  (and own test file) are all byte-identical now, injecting them as cached
  passes. Opt-in; a config or conftest change disables skipping for that run.
- Native timeout: per-test timeouts enforced by rstest directly, without
  `pytest-timeout`, and honored under parallelism.
- Native HTML report: an HTML report rendered by the orchestrator that
  works with any worker count (`pytest-html` only supports `-n 1`).
- Leak detection: fail a test that leaves open file descriptors behind.
- Cache: refactored to fix corruption and consistency issues.

## 0.4.0 (2026-08-31)

- Coverage overhaul: full pytest-cov parity under parallelism:
  `--cov=PKG` measured in every worker, all `--cov-report` targets
  (`term`/`term-missing`, `xml`, `html`, `json`, `lcov`, `annotate`)
  rendered by the orchestrator after combining, and `--cov-fail-under=N`
  enforced post-merge. `--cov-context=test` records which test covered
  each line, preserved through the parallel merge, and also writes a
  line→test index to `.rstest_cache/coverage_index.json`. `--changed`
  becomes coverage-aware: with a warm index it maps changed lines to only
  the tests whose recorded coverage touches them; a cold cache or
  unmeasured/brand-new code falls back to the import graph. `--cov-branch`
  forwards through. See the Coverage guide.
- `--reruns-only-known-flaky`: with `--reruns` active, spend the rerun
  budget only on tests the flake history already knows: new failures
  fail fast instead of being retried, while genuine known-flakes are
  still rescued. Also settable as `[tool.rstest] reruns-only-known-flaky`.
  See the Flaky tests guide.
- GitHub Action: run rstest in CI without a manual install/setup step.

## 0.3.1 (2026-08-30)

- Version bump only; no changes since 0.3.0.

## 0.3.0 (2026-08-30)

- Cache invalidation support.
- `--doctor` threshold option.
- Fixed compatibility with `pytest-rerunfailures`; allow reruns below 2
  workers.
- Mimic `pytest-randomly` `workerinput` handling and fix xdist hookspec
  handling.
- Fixed not persisting negative cache keys.

## 0.2.1 (2026-07-15)

- Release CI fixes only; no user-facing behavior changes. Corrected the
  build cache handling in the release workflow and dropped a step
  unsupported on the free tier.

## 0.2.0 (2026-07-15)

- `--doctor` PARALLEL EFFICIENCY section: the realized parallel speedup
  measured from the run just finished (`test time / wall` vs worker
  count), the per-worker busy-time load balance, and the long pole that
  caps it: the after-the-fact answer to "why isn't `-n auto` faster?".
  Emitted for multi-worker runs in the terminal report, `--doctor-md`,
  and `--doctor-json`; the doctor JSON schema is bumped `1` → `2`
  (adds `parallel_efficiency`).
- `--shard <K/N>`: split one suite across `N` independent CI jobs and run
  only shard `K` (1-based). Buckets are balanced by the duration cache
  (longest-processing-time-first bin-packing; even count split on a cold
  cache), disjoint, and cover the whole suite, so merging the per-job
  JUnit reconstructs the full run. Orthogonal to `-n`; shards at file
  granularity under `--collect lazy`; composes with `--changed`. Under an
  affinity `--dist` mode (`loadfile`/`loadscope`/`loadgroup`) it partitions
  at whole-group granularity, so a file/scope/xdist_group never splits
  across shards (the run-together / in-order contract those modes provide).
  Requires `-n >= 2`; refused with `--shuffle` and `--dist each`. See the
  Sharding guide.

- Flake history now **ages out**. A test with no flake or failure inside
  the retention window (default 90 days) is dropped from
  `.rstest_cache/flakes.json` on the next run, so a fixed test stops
  carrying "flaked _N_x before" annotations and the ranked candidate list
  stays current. Tune with `RSTEST_FLAKE_RETENTION_DAYS`; `0` keeps history
  forever. See the Flaky tests guide.

- Interpreter-probe cache now keys on file size **and** mtime, not mtime
  alone. A same-second in-place rewrite or an mtime-preserving restore
  (`cp -p`, `touch -r`, tar/rsync `--times`, reinstalling the same version)
  no longer serves a stale probe for a swapped binary. Old cache files load
  unchanged and re-probe on first use.

- `--shard <K/N>`: split one suite across `N` independent CI jobs and run
  only shard `K` (1-based). Buckets are balanced by the duration cache
  (longest-processing-time-first bin-packing; even count split on a cold
  cache), disjoint, and cover the whole suite, so merging the per-job
  JUnit reconstructs the full run. Orthogonal to `-n`; shards at file
  granularity under `--collect lazy`; composes with `--changed`. Under an
  affinity `--dist` mode (`loadfile`/`loadscope`/`loadgroup`) it partitions
  at whole-group granularity, so a file/scope/xdist_group never splits
  across shards (the run-together / in-order contract those modes provide).
  Requires `-n >= 2`; refused with `--shuffle` and `--dist each`. See the
  Sharding guide.

- `--output azure`: Azure Pipelines style: the normal `dots` log plus a
  `##vso[task.logissue type=error;sourcepath=;linenumber=]` command per
  failure (inline issue on the PR file), and `type=warning` for
  flaky-passed tests.
- Flaky-passed tests (`--reruns`) now surface in every CI `--output`
  style, not just `github`: `azure` emits a `type=warning` logissue,
  `teamcity` a `WARNING`-status build message, `buildkite` a `warning`
  annotation on the build page (via `buildkite-agent`), and `gitlab`
  folds the flaky block into its own collapsed section (GitLab has no
  per-line warning command).

- Four new CI `--output` styles beyond `github`: `gitlab` (failures
  folded in collapsible job-log sections), `buildkite` (failures under
  auto-expanded `+++` groups), `teamcity` (service messages per test,
  grouped so parallel results never interleave), and `tap` (a pure TAP
  version 13 stream with a trailing plan, no human chrome). Like
  `--output json`, `tap` is refused at a monorepo root (concatenated
  child streams would not be one valid TAP document).

- `--durations-regress <RATIO>`: gate CI on per-test duration
  regressions vs the duration cache the scheduler already maintains.
  Tests grown past RATIO x baseline are listed and the run exits 1;
  jitter floors (50ms baseline, 0.5s absolute growth) keep CI noise
  from flagging. Cold cache skips the comparison.

- `--shuffle[=SEED]`: run tests in a seeded random order to flush out
  order dependencies on demand (pytest-randomly for the dispatch
  queue). The seed is printed for reproduction; affinity modes shuffle
  group order and keep in-group order intact. Single-worker mode,
  `--collect lazy`, and `--dist each` are refused rather than silently
  ignored.

- `--output github`: tests that passed only after reruns now emit a
  `::warning` annotation (`flaky: passed only after N reruns`): the
  run stays green, but the flake shows up inline on the PR.

- Flake history + `--quarantine <file>`: every run records per-test
  flaky/failed counts to `.rstest_cache/flakes.json` (sparse: only
  tests with events). `--quarantine` demotes failures matching a list
  of nodeids/globs to a non-fatal "quarantined" outcome: own summary
  count and section (with history annotations), junit/report-json
  property (report-json schema 5 adds the flag and counts key), exit 0
  when every failure is quarantined. New failures outside the list
  still fail the run.
- `--doctor-md <path>`: the doctor analysis as GitHub-flavored markdown
  (job-summary tables). Under GitHub Actions any doctor run now appends
  this markdown to `$GITHUB_STEP_SUMMARY` automatically, so the report
  shows up on the run page without a post-processing step.
- `--changed` is PR-aware in CI: on a GitHub Actions pull_request job
  (`GITHUB_BASE_REF` set), bare `--changed` diffs against the merge-base
  with the PR base branch instead of `HEAD`, so a clean checkout of the
  PR commit selects exactly the PR's files. An unfetched base ref is an
  error (fetch-depth: 0), never a silent full skip; an explicit rev
  disables the auto-targeting.

## 0.1.0 (2026-06-23)

- Vendored pytest upgraded 9.0.3 → 9.1.1 (re-extracted verbatim from the
  PyPI wheel; no local modifications). rstest's runner hooks are unaffected;
  the full e2e gate passes.

## 0.0.5 (2026-06-13)

- Windows promoted from experimental to supported: the full test gate
  runs on `windows-latest` in CI every commit (not just a wheel smoke
  test) and passes. Large-suite corpus validation remains macOS/Linux.


- `--report-json` schema 3: the envelope now carries `counts`
  (pytest-accounting outcome totals, the same numbers as the terminal
  summary line, so consumers never re-derive them by walking `tests`),
  `duration_seconds`, `started_at_epoch`, `workers`, and `argv`. The
  monorepo merged report aggregates grand totals and adds per-project
  `counts` under `meta.projects`.

- Monorepo `--report-json` now writes ONE merged document: root-relative
  nodeid keys, merged `meta.exitstatus`, and per-project status (incl.
  `--changed` skips) under `meta.projects`: no more globbing slugged
  files and client-side merging. junit stays per-project (one testsuite
  file per package).

- `--changed-strict`: `--changed` hardened for gating CI. A changed
  source file unreachable from any test via the import graph forces a
  full run instead of a silent skip; in monorepos, undeclared
  cross-project imports are detected by scanning and counted as
  dependency edges (the shared-venv trap); "nothing affected" exits 5
  instead of 0. Implies `--changed` when given alone.

- `--report-json` schema 2: `meta.schema` version field, `longrepr`
  (failure text, capped 20k) on failed tests, and `crashed: true` on
  outcomes fabricated by the orchestrator (worker crash /
  `--worker-timeout` kill), so machine consumers no longer re-parse
  terminal output or mistake a crash for an assertion failure.

- xdist environment parity: workers now set `PYTEST_XDIST_WORKER` and
  `PYTEST_XDIST_WORKER_COUNT`, and `workerinput` carries `testrun_uid`
  (one uid per run, shared across workers; monorepo children inherit
  the root's), so plugins and conftests that grep the environment work
  without edits.

- Round-four documentation review fixes: report-json field table
  repaired and version history completed; the CI duration-cache recipe
  no longer freezes (actions/cache keys are immutable: unique key +
  restore-keys); watch-mode rerun policy corrected in two stale pages
  (source changes select via the import graph, not the full
  selection); crash-handling now distinguishes passive worker-id-keyed
  resources (reuse is the point) from hook-provisioned ones (use uuid
  idents); the SQLAlchemy at-scale claim names its backend and worker
  count; exit-code special cases (`--changed` nothing-affected,
  monorepo merging) documented; which xdist master hooks are CALLED vs
  silent no-ops enumerated; monorepo slug derivation, skipped-project
  file absence, small-runner oversubscription, and tox/nox guidance
  written down.

- Documentation hardening from the third persona review: master-side
  hook emulation scoped precisely (per-node-stateless contract, the
  N-concurrent-hooks divergence from xdist's serialized master, the
  crash-cleanup ordering hazard and the uuid-ident remedy), `-n 1`
  semantics vs xdist, `--dist each` scope, monorepo `--changed`
  false-skip warning (declared-metadata edges only; keep merge-queue
  gating on full runs), per-project coverage verified by the gate, and
  the worker-runtime vs tool-install mechanism spelled out.

- Monorepo mode: at a repo root with per-package pytest configs, rstest
  discovers the subprojects and runs each as its own session group in
  one command: own rootdir/ini/conftest semantics per project (cwd
  switched), merged exit codes, per-project `--junitxml`/`--report-json`
  files, and a summary table. Auto-engages when the cwd has no pytest
  config but subdirectories do; `[tool.rstest] projects = [globs]`
  pins the set; an explicit path argument opts out. Projects run
  CONCURRENTLY under one worker budget, split by each project's
  last-known suite time (duration caches; even split on first run),
  output printed whole per project in completion order. Validated
  against langchain-ai/langgraph: 8 libs auto-discovered, per-lib
  outcomes matched to the digit, and one command replaces six serial
  pytest invocations at 126s vs 853s (6.8x). `--changed` is
  monorepo-aware: directly-changed projects narrow via their own import
  graph, dependents (through pyproject dependency names incl.
  dependency-groups, transitively) run full, unaffected projects are
  skipped, and out-of-project changes run everything. A project-local
  `.venv` is used automatically. Per-project `[tool.rstest]` settings
  apply per project: a `numprocesses` pin survives the worker planner
  (`numprocesses = 0` = that project runs pytest-exact while siblings
  split the rest). (`git diff --relative` fix rides along: `--changed`
  from any repo subdirectory now sees its own files.)

- `--collect lazy` (D5 single-point collection): each test file is
  collected exactly once, on one worker, on demand, instead of every
  worker collecting the whole suite. One distributed collection pass;
  the collection-mismatch failure class cannot occur by construction.
  3x faster narrow `-k` selections on big suites (aiohttp). Strict
  file affinity by default; an explicit `--dist load` enables
  work-stealing for suites with giant files. Session fixtures persist
  across per-file collection; module fixtures tear down exactly at
  file boundaries. Suites that depend on whole-suite import side
  effects (sys.modules-reading skipifs, cross-file registries,
  run-order pollution) should stay on `--collect full`: every
  divergence found in the corpus reproduces under plain pytest with
  the same isolation or ordering. `[tool.rstest] collect` configures
  it per project.

- `--dist loadscope` and `--dist loadgroup` (with
  `@pytest.mark.xdist_group`): xdist's remaining affinity modes.

- `--dist each` (xdist's last mode): every worker runs the full suite
  (multi-environment validation). Outcomes are keyed `nodeid [gwN]`,
  counts are per-worker totals, a crash replacement runs only the dead
  worker's remaining items (xdist semantics), and the duration cache is
  left untouched. `--reruns` is rejected in this mode.

- xdist MASTER-side hooks emulated in workers: `pytest_configure_node`,
  `pytest_testnodeready`, `pytest_testnodedown`. Suites whose conftest
  fills `node.workerinput` from the controller now run in parallel:
  SQLAlchemy's follower-database provisioning (`follower_ident`) was
  the canonical blocker: its suite now runs at `-n 4` in 76s vs 519s
  under sequential pytest, outcome-identical. The configure_node call
  fires synchronously at plugin registration (sqlalchemy registers its
  hooks mid-configure and reads the result on the next line; a plain
  trylast hook call misses that window). pytest-cov's and xdist's own
  master hooks are excluded: rstest already emulates those handshakes
  directly. Crash cleanup included: workers ship a
  `workerinput` snapshot after configure, and when one crashes the
  orchestrator hands it to a surviving worker, whose
  `pytest_testnodedown` then runs with the dead worker's idents
  (best-effort, like xdist's own master).

- Live status footer (terminal only): per-worker current test with elapsed
  time, plus overall progress and ETA, rendered below the streaming dots.
  Piped/CI output is unchanged.
- Worker attribution: `-v` lines and failure headers carry `[gwN]`
  (xdist's convention); `--report-json` gains a per-test `worker` field.
  Single-worker runs stay unprefixed.

- `--durations=N` / `--durations-min=X`: pytest's slowest-durations
  block, rendered by the orchestrator (it was silently swallowed before,
  since worker terminals are captured). Merged across workers, pytest's
  phase granularity, hidden-note wording, and `-vv` behavior.

- `--doctest-modules` verified working in pool and single-worker modes
  (vendored core collects, items dispatch normally, failures render);
  now covered by the gate.

- Rust unit tests (`cargo test`, wired into CI alongside the gate):
  dispatch scheduling for every `--dist` mode, exit-code merging,
  wire-protocol kind strings and Python-shaped event decoding, summary
  accounting, junit rendering, `[tool.rstest]`/ini parsing, argv
  splitting, and import-graph scanning for `--changed`.

- Fixed: parallel runs now abort on collection errors like pytest does
  (exit 2, no tests run). The guard lives inside pytest's default
  `pytest_runtestloop`, which rstest's item dispatch replaces, so pool
  mode previously ran the collectable remainder of the suite past the
  errors. `--continue-on-collection-errors` is honored.

- Better collection-mismatch refusal: when workers collect the same
  number of tests but different IDs (pytest-randomly, time-derived
  parametrize IDs), the error now names the common causes and the
  workarounds (`-p no:randomly`, stable IDs, or `-n 0`), and workers
  exit quietly instead of printing broken-pipe tracebacks.

- Fixed: tests that spawn subprocesses via `multiprocessing` spawn mode
  or `anyio.to_process` now work under workers. Both re-import the
  parent's `__main__` file without package context; the worker entry
  point used a relative import (ImportError in the child), ran `main()`
  unguarded, and re-prepended the vendored-pytest path (making child
  `sys.path` differ from the parent's). Found via anyio's own suite:
  28 tests, including `test_identical_sys_path`.

- Public-suite corpus: `corpus/run.py` reproduces parity + timing runs
  against 31 well-known pytest suites (pandas, fastapi, aiohttp, …)
  with SHA-pinned checkouts and a strict network-then-offline phase
  split. Baseline pytest is pinned to the vendored version.

## 0.0.4 (2026-06-11)

- `@pytest.mark.flaky(reruns=N)` per-test rerun budgets and
  `--only-rerun REGEX` (pytest-rerunfailures semantics); the plugin is
  neutralized inside workers to prevent double reruns.

- `[tool.rstest]` in pyproject.toml: project-level defaults for
  `numprocesses`, `dist`, `reruns`, `worker-timeout` (CLI wins).
- Rerun reliability: workers now stay connected after draining, so
  failures in a worker's final batch (including single-test runs) are
  retried like any other; previously tail-of-queue failures could not
  rerun. Sessions close via an explicit end-of-run signal.

- Release workflow: tag-triggered wheel builds for linux/macos/windows,
  signed with GitHub artifact attestations (Sigstore provenance,
  `gh attestation verify`), staged as a draft GitHub release with
  SHA256SUMS.

- `--worker-timeout SECS`: hang backstop that kills and replaces a worker
  stuck on one test, reporting that test failed (off by default).

- Experimental Windows support: anonymous-pipe worker transport
  (CreatePipe + inheritable handles), `Scripts/python.exe` venv discovery,
  platform-correct `PYTHONPATH` joining. CI builds and smoke-tests a
  Windows wheel; the full compatibility battery has not yet run on
  Windows.
- JUnit XML: flaky tests (passed after `--reruns`) carry a
  `<property name="flaky" value="true"/>`.

## 0.0.3 (2026-06-11)

- Fixed: `-n auto`'s suite-size heuristic undercounted suites using the
  `*_test.py` naming convention (pytest's default matches both `test_*.py`
  and `*_test.py`), capping parallelism to one worker.
- Added: gate checks for both test-file naming conventions.

## 0.0.2 (2026-06-11)

- Parallel by default: `-n auto`, suite-aware (capped by test-file count
  and cached suite duration); header line announces the worker count.
- Parallel wind-down (worker teardowns overlap; removes the post-summary
  pause on small suites).
- `@pytest.mark.serial` (exclusive post-parallel phase) and
  `--dist loadfile`.
- Crash recovery: exact attribution, fail-don't-retry, requeue, same-`gwN`
  respawn with a capped restart budget.
- `--watch` with import-graph-targeted reruns.
- `--doctor` and `--doctor-json` (schema 1).
- pytest-cov support under parallelism (combine + reports +
  `--cov-fail-under`).
- Global `-x`/`--maxfail`, merged `--lf`/`--ff`, orchestrator-rendered
  `--junitxml`, warnings summary, captured-output sections, ANSI colors,
  `-v` mode.
- Nested pytest-xdist neutralized inside workers.

## 0.0.1 (2026-06-10)

- Initial wheel: Rust orchestrator + vendored pytest 9.0.3 core
  (`rstest_worker._vendor`), item-level dispatch across workers,
  duration-aware scheduling, live progress, pytest-style summaries.
- Verified: 100% per-test outcome parity vs pytest baselines on pandas
  (193,627 tests), aiohttp, django-allauth, and rich, with real plugins.
