# Lazy collection

Collection has two strategies. `--collect full` has every worker collect
the whole suite: identical sessions, outcomes verified by count and
hash. Lazy mode collects each test file **exactly once, on one worker, on
demand**: the orchestrator walks test files (the same `python_files`
rules pytest uses), assigns them to workers, and the collecting worker
streams back the nodeids.

## Auto-default

![Ten checks in order (workers, size, dist, selection, features, doctests, file walk, balance, outcome, lost tests); any failure keeps full collection, and passing all of them picks lazy.](../assets/lazy-auto.svg)

Setting neither `--collect` nor `[tool.rstest] collect` selects the
strategy automatically. rstest picks `lazy` when all of these hold, and
`full` otherwise:

- **Workers:** 2 or more (auto never picks `lazy` at `-n 0` or `-n 1`).
- **Size:** at least **2000** known tests and a **`tests × workers` ≥
  16 000** product. Lazy's win is dropping the `(workers − 1)` redundant
  full collections, which only pays off once the suite and the worker count
  are both large; smaller suites keep full collection's locality.
- **Dist:** `--dist load` (the default, implicit or explicit) or
  `--dist loadfile`.
- **Selection:** no nodeid and no path selection (explicit paths, or
  `--changed`/`--since-green` narrowing). The test count covers the whole
  cached suite, so a run narrowed to a few files keeps full collection's
  per-test spread across workers. `--pyargs` names don't count as a
  selection: each resolves to its package or module path, the file walk
  starts there, and the walk check below confirms they cover the whole
  cached suite.
- **Features:** no `--shard`, `--shuffle`, `--incremental`, `--budget` or
  fail-fast `--order` (including the one `--watch` picks by default), and no
  pytest-dependency or pytest-order chain that spans files.
- **Doctests:** none enabled (argv, ini `addopts` or `PYTEST_ADDOPTS`). Lazy
  hands workers only `python_files` matches, so it would miss doctests in
  non-test modules, `--doctest-glob` files and plugin-collected non-`.py`
  items.
- **File walk:** every cached test's file is found by the lazy walk; a
  missing one means lazy would lose tests.
- **Balance:** no file holds up the run. By default
  lazy splits a file whose cached time is more than a second over an even
  per-worker share (`total time / workers`, see
  [When it doesn't](#when-it-doesnt)), so such a file doesn't count. Two kinds
  do: any file under `--dist loadfile`, and a file that is long only through
  its number of very short tests (under 1ms on average), since every worker that
  helps with it collects all of it again. Such a file may run
  past the share, or past the longest single test when that is longer (full
  collection can't split a test either), by what lazy saves each worker. Under
  full collection every worker collects the whole suite, and lazy spares it all
  but its own share of that. The allowance is the per-worker collection time
  the last full-collection parallel run with the same args recorded
  (`.rstest_cache/collect.json`) times `1 - 1/workers`, and at least one second
  (all of it before anything is recorded).
- **Outcome:** the last lazy run here wasn't more than 5% slower than the
  last full one. rstest records each parallel run's wall time per mode
  (`.rstest_cache/mode_wall.json`), and once both modes have run with the same
  args and worker count on about the same suite (test counts within 5%), a slower
  lazy run keeps auto on full. The checks above can't see every cost: a
  suite whose files share one-time setup can pass them all and still run
  slower lazy (52s against 47s full on a 360-file flat test directory).
  Records age out like `wall.json`, and auto then tries lazy again.
  When a lazy run of the whole suite has no full run to compare with (none
  recorded for these args and workers, aged out, or from another test count),
  the next run with the same args uses full collection once to measure it, and says so. A run
  with a cold cache is not recorded: it was scheduled without timings.

- **Lost tests:** lazy isn't known to lose tests here. When a lazy run reports
  fewer tests from an unchanged test file than the run before it with the same
  args, auto uses full collection for those args from then on, and the run it
  picked lazy for warns with the file and, when it can tell, the missing tests.
  Editing the file gives lazy another try, and so does a full run that doesn't
  find the tests either (a `conftest.py` change removed them, say). `--lf` and
  `--sw` runs are not compared. A test that runs but fails only under lazy is
  not detected.

The file walk and balance checks weigh only the tests the last parallel run
with the same args reported (`.rstest_cache/selected_files.json`), and so does
the choice of which files lazy splits. A tier that only `-m slow` selects,
cached by one such run, doesn't keep a `-m "not slow"` run on full collection,
even when it shares its files with other tests. The first run with new args
weighs every cached test. A run that covers only part of its selection (a
shard, `--budget`, `--incremental`, one stopped by `-x` or Ctrl-C) is not
recorded.

The test count comes from `.rstest_cache/durations.json`, so a **cold cache
counts as zero tests** and a suite's first run stays `full`; a warm run of a
large suite flips to `lazy`. When auto picks `lazy` it prints a banner
naming the test and worker counts. Auto never *rejects* a config: when a
condition fails it just stays `full`. Force either strategy with an explicit
`--collect full` / `--collect lazy`; the latter also uses lazy collection
for a suite the balance check turned down.

Files the walk finds but pytest would never recurse into (`norecursedirs`,
`collect_ignore`, `--ignore`) are safe in any lazy run: the worker applies
pytest's own ignore checks and reports them empty.

```console
$ rstest --collect lazy
$ rstest --collect lazy -k "test_keepalive"
```

Or per project:

```toml
[tool.rstest]
collect = "lazy"
```

## When it wins

**Narrow selections on big suites.** A `-k`/`-m` run in full mode still
collects everything in every worker before deselecting; that's the
entire cost of the run when only a few tests match. Lazy mode pays one
distributed collection pass instead of N identical ones:

| run | full | lazy |
|---|---|---|
| aiohttp `-k test_keepalive` (15 of 4,469 tests) | 2.1s | 0.7s |

The same shape applies to focused iteration loops on large suites:
collection work scales with what you select, not with worker count.

## When it doesn't

**Suites with a few giant files.** Under lazy collection the unit of
dispatch is the file, not the test. A file heavier than an even per-worker
share would pin one worker while the rest idle, so by default lazy
**steals** from that file alone: once the file queue is empty, an idle
worker takes half of the rest of its undispatched tests, paying one extra
collection of the file. A file counts when its cached time is more
than a second over `total / workers`. Every other file keeps strict file
affinity: its tests run on one worker, in file order. One 4s file among
twelve small ones at `-n 4` runs in 2.4s this way, against 4.4s whole;
aiohttp's 153s proxy-test file at `-n 8`, 57s against 158s. Its tests go
out one at a time, so the rest stay available to take. Tests cached at 1s or
more go first, longest first, each followed by a shorter one, so a long test
late in the file can't start late and end the run alone.

Lazy starts at most one worker per test file, plus the extra ones a split file
can keep busy: its cached time divided by its longest test. The first run has no
cached times, so it stays at one per file.

The split file's tests no longer run in file order or all on one worker, and its
module and class fixtures are set up once more on each worker that takes
part of it. Three ways to choose differently:

- `--dist loadfile` (or `[tool.rstest] dist = "loadfile"`) keeps every
  file whole, the giant one included;
- `--dist load` (or `dist = "load"`) lets an idle worker steal from any
  file, not only a giant one, which balances best but reorders more (see
  below);
- `--collect full` (often the right call for full runs of suites with
  giant files) dispatches tests, not files.

The command line wins over `[tool.rstest]`: `--dist loadfile` keeps every file
whole even when the config says `dist = "load"`.

Files go out in path order, so neighbouring files, which tend to share
imports and fixtures, reach the same worker and pay that setup once. Only
the long poles jump the queue, heaviest first: files whose cached time is at
least a sixteenth of one worker's share (cached total / (16 × workers)), so
none of them starts late and ends the run late. Sorting every file by time
instead scattered related files over the workers: a 360-file suite in one
flat `tests/` directory took 65s that way against 53s with this order, and
pandas stayed at 35-36s.

## The compatibility trade

Full collection imports **every** test module in every worker before
anything runs. Some suites depend on that, usually without knowing:

- `skipif` conditions that read `sys.modules`: starlette skips
  header-encoding tests when some *other* test file has imported
  `brotli`; under lazy that import never happens on this worker, so the
  test runs instead of skipping, and fails for unrelated reasons.
- Tests that only pass *because* a sibling module's import defined or
  registered something (attrs' forward-reference and version-metadata
  tests fail under plain `pytest tests/test_forward_references.py`
  too; isolation exposes them, and lazy is just systematic isolation).
- Tests that only **exist** because a sibling module was imported first.
  pandas parametrizes `test_setitem_with_ea_name` over a dtype registry that
  two other test files add to, so it has 17 tests under full collection and 15
  under lazy (or under plain pytest, run alone). Nothing fails: the two tests
  are just gone. When lazy was the automatic choice, rstest warns about this
  and goes back to full collection (see the **Lost tests** check above).
- Cross-file run-order pollution: rich's `test_table.py` mutates the
  `box.ASCII` singleton and never restores it; any scheduler that runs
  it before `test_box.py` (including plain pytest with the files
  reordered) sees the breakage. Lazy's long-poles-first file queue and
  stealing (from a giant file by default, from any file with `--dist load`)
  produce orders the default scheduler doesn't.

Every divergence we found in the public-suite corpus reproduces under
plain pytest with the same isolation or ordering: lazy doesn't break
correct suites; it surfaces order/import dependence that full-suite
alphabetical runs mask. But that distinction doesn't make a red CI
green: if your suite has these patterns, use `--collect full` (which
also overrides the auto default) or fix the tests.

## Semantics preserved

- Session-scope fixtures: one instance per worker for the whole
  session; repeated per-file collection keeps the same `Session` node.
- Module/class fixtures tear down exactly at file boundaries (the
  cross-file `nextitem` chain is maintained).
- `-k`/`-m`/marks apply per file, exactly as pytest applies them.
- `@pytest.mark.serial`, `@pytest.mark.flaky`, `--reruns`, crash
  redistribution (but not crashed-worker `pytest_testnodedown` cleanup;
  see [Crash cleanup](xdist-hooks.md#crash-cleanup)), `-x`/`--maxfail`,
  `--worker-timeout` all work; reruns and redistribution travel by nodeid
  (a worker re-collects the file for a nodeid it has never seen).
- Collection errors abort the run with exit 2 (pytest semantics);
  `--continue-on-collection-errors` is honored. In lazy mode an error
  can surface after some tests have already run: those outcomes stay
  reported.

## Restrictions

- `--dist loadscope` / `--dist loadgroup` are rejected: they
  consolidate groups across a global nodeid list that lazy never builds.
- `--dist each` is rejected too: it runs the full suite on every worker,
  so there is nothing to collect lazily.
- Nodeid arguments (`tests/test_x.py::test_y`) fall back to full
  collection automatically.
- `--pyargs` names resolve as pytest resolves them
  (`importlib.util.find_spec`: a module's file, a package's directory), and
  the file walk starts there. A name that doesn't resolve that way (a
  namespace package, or one importable only through an ini `pythonpath`)
  falls back to full collection with a warning.
- Collection-time side effects of *unselected* files never happen:
  the point of the mode, and the trade documented above.
