# Replaying a CI failure locally

A test that fails on CI but passes on your machine is usually an ordering
problem: on CI it shared a worker with a test that leaked state, and locally
the scheduler put them apart. Every parallel run (`-n >= 2`) records which
worker ran which tests, in what order, to `.rstest_cache/replay/latest.json`.
Keep that file when a job fails and [`rstest replay`](../reference/cli-commands.md#replay)
re-runs the same schedule on your machine.

The workflow has three steps: upload the journal from the failing CI job,
download it next to a checkout of the failing commit, and replay it.

## 1. Upload the journal when the tests fail

The bundled action does this for you: when tests fail in a parallel
run, it uploads `latest.json` as the artifact
`rstest-replay-<artifact-suffix>` (for example
`rstest-replay-Linux-py3.13`), with `-shard-K` appended under the `shard`
input. Turn it off with `upload-replay: false`.
When a [`--stress-new`](flaky-tests.md#keep-new-flakes-out-stress-new) round
failed, the artifact also holds that round's journal, `stress.json`.
Two jobs in one run with the same OS, Python version and working directory
get the same name, and the later upload replaces the earlier one. Give each
its own `artifact-suffix` to keep both journals.
Skip to step 2.

Without the action, or with an older one, add the upload step yourself,
after the action:

```yaml
      - uses: KovantAI/rstest-action@v0.18.0
        id: rstest
        with:
          python-version: "3.13"
          args: "-n auto"
      - uses: actions/upload-artifact@v7
        if: always() && steps.rstest.outputs.exit-code != '0'
        with:
          name: rstest-replay-${{ github.job }}-${{ strategy.job-index }}
          path: |
            .rstest_cache/replay/latest.json
            .rstest_cache/replay/stress.json
          include-hidden-files: true
          if-no-files-found: ignore
```

The condition reads the action's `exit-code` output, not `failure()`. With
`fail-under-ratio` set, the action's step can pass while tests failed, and
`failure()` would then skip the upload. `if-no-files-found: ignore` covers a
run that recorded nothing (for example `-n auto` resolving to one worker).
`include-hidden-files: true` is required: `upload-artifact` (v4.4 and later)
skips anything under a dot-directory such as `.rstest_cache`, even a path
named in full, and without it the artifact would be empty.

The job name and matrix index in the artifact name keep the uploads apart
when a matrix (Python versions, OSes) fails in several jobs at once:
`upload-artifact` (v4 and later) refuses a second artifact with the same name
in a run. Outside a matrix, `strategy.job-index` is `0`. When the matrix is
your shards, end the name with the shard instead
(`rstest-replay-${{ github.job }}-shard-${{ matrix.shard }}`), so `--leg
shard-2` finds it.

With raw YAML, put the same `upload-artifact` step after your `rstest -n auto`
step, with `if: failure()`. On other CI systems, save
`.rstest_cache/replay/latest.json` as a failure artifact the same way you
save `junit.xml`, and `stress.json` beside it if you use `--stress-new`.

### Where the journal lands

- **With a `working-directory`**, prefix the path with it
  (`libs/core/.rstest_cache/replay/latest.json`).
- **At a monorepo root**, each project records its own journal inside the
  project directory. Upload them all with a glob and keep the directory
  layout, so you know which project each came from. Keep
  `include-hidden-files: true` here too:

    ```yaml
          path: "**/.rstest_cache/replay/latest.json"
          include-hidden-files: true
    ```

    Replay from inside that project's directory, not from the root.

- **With `RSTEST_CACHE` set**, journals move with the cache:
  `$RSTEST_CACHE/replay/latest.json` for a single project, or
  `$RSTEST_CACHE/<slug>/replay/latest.json` per project at a monorepo root.

## 2. Check out the failing commit

```console
$ git checkout <failing-sha>
$ pip install -r requirements.txt          # same deps as CI (use your lockfile)
```

## 3. Replay it

With the [GitHub CLI](https://cli.github.com/) (`gh`) installed and logged
in, pass the run id or the run's URL. rstest downloads the run's
`rstest-replay-*` artifact and replays it:

```console
$ rstest replay --ci https://github.com/OWNER/REPO/actions/runs/123
rstest: replay: fetched .rstest_cache/replay/ci/123/latest.json
```

When several matrix legs failed, the run has one journal per leg, and rstest
lists them. Pick one with `--leg` and any part of its name:
`rstest replay --ci 123 --leg py3.12`.

A sharded job has one journal per failing shard, holding that shard's tests
only. Pick it the same way: `rstest replay --ci 123 --leg shard-2`. If several
names contain the text, those that end with it win, so `shard-1` doesn't match
`shard-10`. Pass no `--shard` to replay: the journal already says which tests
to run.

If a `--stress-new` round failed, `--ci` replays the first failing round
instead of the main run, and prints the command for the main run's journal.

Elsewhere, or for a journal uploaded under another name, download it and pass
the file:

```console
$ gh run download <run-id> -n rstest-replay-tests-0 -D ci-replay
$ rstest replay --journal ci-replay/latest.json
rstest: replay: run 18d93d9429580fb015f7d (0.18.0 recorded), 4 worker(s), 22 test(s) across 4 slot(s)
rstest: replay: args: tests -k 'not slow'
...
--- FAILED [gw0] tests/test_m2.py::test_victim ---
```

Check the `args:` line before the tests start. It shows the pytest
arguments the CI run was given on the command line (paths, `-k`, `-p` and
so on), `(none)` if there were none. rstest's own flags such as `-n` are
not part of it, and neither are `addopts` or `PYTEST_ADDOPTS`, which
replay reads from your checkout. Replay hands the recorded arguments to
pytest as they are, so only replay journals from runs you trust
(see [Security: replay journals](../reference/security.md#replay-journals)).
To pick the interpreter, pass `--python`:
`rstest replay --journal ci-replay/latest.json --python .venv/bin/python`.

Replay forces the recorded worker count (even on a laptop with fewer cores),
runs each worker's recorded tests in the recorded order, and turns off reruns
(`@pytest.mark.flaky` and `[tool.rstest] reruns` included), work stealing and
shuffling. Auto-quarantine is off too, but the quarantine file
(`--quarantine` or `[tool.rstest] quarantine`) still applies: a failure in a
test it lists is demoted and doesn't fail the replay. `@pytest.mark.serial` tests still run alone, after every other
worker has finished, as they did on CI. A worker that crashes is replaced and
the replacement picks up where it died. The test args (paths, `-k`, `-m`) come
from the journal, so pass none. Recorded `--lf`/`--sw` are ignored with a note:
they would select by your local pytest cache, not CI's.

The failing test's `[gwN]` tag tells you which worker to look at: the tests
that ran before it on that worker hold the likely polluter. To narrow them
down to the exact polluting test, run
[`rstest bisect <nodeid>`](../reference/cli-commands.md#bisect-nodeid). Once
you have a fix, run the same replay command again. Green means the fix holds
for the schedule that broke CI, as long as the failing test isn't in the
quarantine file. If it is, check the summary line shows no `quarantined`
count.

The same journal also times the run: `rstest report --timeline --journal
ci-replay/latest.json` draws when each CI worker was busy, which shows what
ran next to the failing test on the other workers
([`report --timeline`](../reference/cli-commands.md#report-timeline)).

## Keeping a journal portable

- **Run from the same directory as CI.** Nodeids are relative to the rootdir,
  so in a monorepo replay from the package directory the CI job ran in.
- **Keep test paths inside the project.** Absolute paths under the directory
  rstest ran in (`$GITHUB_WORKSPACE/tests`) are stored relative to it, so they
  resolve on your checkout. A path outside it is stored as given; replay
  warns when such a path doesn't exist on your machine.
- **Match the code and dependencies.** If the suite changed since the
  recording, replay says so, runs the tests that still match, and reports how
  many recorded tests no longer collect. The reproduction may then be lost.
- **Only parallel runs record.** `-n 0`/`-n 1` and `--dist each` write no
  journal. A `--collect lazy` run records too, and replay re-runs its schedule
  with full collection. That imports every test file, so a failure that depends
  on which files a worker imported may not reproduce.
- **Keep journals out of the CI cache.** If you cache `.rstest_cache`
  yourself, exclude `.rstest_cache/replay`; see
  [Keep replay journals out of the cache](ci-shared-cache.md#keep-replay-journals-out-of-the-cache).

## What replay does not reproduce

Replay reproduces what each worker ran and in what order, which is what
state-leak and ordering failures depend on. How the workers' timing lines up
with each other is not reproduced, so a true timing race (two workers touching
the same file or port at the same moment) may need several replays or may
not show up at all.

For an order-dependent failure you found with `--shuffle` rather than on CI,
the run prints its seed: rerun with `--shuffle=SEED` to get the same order
back. For the wider triage workflow (known-flaky tests, quarantine, reruns),
see [Flaky tests](flaky-tests.md).
