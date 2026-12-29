---
name: migrate-to-rstest
description: >-
  Migrate a pytest suite to rstest or make a slow test suite faster.
  Use whenever the user wants to run pytest tests in parallel or across
  workers, switch a suite or its CI from pytest or pytest-xdist to rstest,
  check whether a suite is parallel-safe or fix what blocks the first parallel
  run ("-n auto fails but plain pytest passes", "workers collected different
  test sets", shared state, fixed ports), set up rstest config, CI or
  sharding, or find where test time goes (slowest tests and files, wait-bound
  tests, the test that caps parallelism, expensive fixtures), even if they
  never say "rstest". A multi-step workflow with judgment calls; use it rather
  than running one command ad hoc. Not for failures on a suite already on
  rstest (use rstest-triage), ordinary single-process pytest work (writing
  tests, fixtures, unittest conversion, upgrade breakage, coverage, test
  quality), making application code thread-safe, or non-Python tests.
---

# Adopt & tune rstest

rstest runs an existing pytest suite **in parallel by default**, byte-exact to
pytest at `-n 0`. Two reasons people come to it; handle whichever the user
needs (often both):

- **Readiness / migration**: get the suite green under parallel execution and
  switch over (incl. CI). The work is finding the few tests that aren't
  *parallel-safe* and fixing them.
- **Speed**: a suite is slow; find where the time actually goes and cut it.

Both lanes are driven by a self-documenting rstest command that does the
analysis; this skill is for the judgment around it (which fix vs. stopgap, what
to leave alone, what to change). Read the matching reference when you reach it:

- `references/fix-playbook.md`: the fix for every `migrate-check` verdict.
- `references/doctor-playbook.md`: the speed action for every `--doctor` finding.
- `references/flag-map.md`: pytest/pytest-xdist → rstest flags, `[tool.rstest]`,
  and the CI setup (GitHub Action, sharding, shared cache).

Once the suite is on rstest, later failures (a red CI run that passes locally,
a polluter, a recurring flake) belong to the `rstest-triage` skill, which
drives `replay`, `bisect`, `audit`, `explain`, `flaky` and `since-green`.

Install rstest into the project's environment first (`uv pip install rstest`).
It runs its own vendored pytest 9.2.0 core, not the installed pytest, but it
loads the project's conftest and installed plugins. A suite pinned to pytest 8
may need the upgrade steps in `docs/guides/upgrade-to-pytest9.md`.

---

## Lane A: readiness / migration

1. **Baseline + contract.** Quickest: `rstest try` runs the suite under both
   pytest and `rstest -n auto` and reports parity (identical outcomes?) plus the
   speedup: the whole "is it safe and worth it" answer in one command. (Or do
   it by hand: record `pytest` pass/fail + wall time, then confirm `rstest -n 0`
   matches pytest exactly.) A parity diff is either an unstable id or a real
   compatibility issue. Surface it, don't paper over it; `migrate-check`
   classifies it. `try` also lists installed plugins and conftests that expect
   an xdist controller (`⚠ plugins that expect an xdist controller:`); handle
   each per `flag-map.md` § Unlisted plugins. On a normal run the same check is
   `--warn-on-dead-master-path`. For an in-house plugin with its own test
   suite, `rstest plugin-check` run in the plugin's repo says whether it works
   in the pool, only at `-n 0`, or not at all. When the user has to justify the
   switch to others, `rstest evaluate` adds a pytest-xdist leg and cold and
   warm rstest legs and prints one markdown table; it costs four full runs.
2. **Preflight + fix.** `rstest migrate-check --migrate-check-json findings.json`. Work each
   finding via `fix-playbook.md`; re-run until it reports **ready**. (It blocks
   on unstable-id "WILL bail" findings before the parallel phase can even run;
   fix those first.)
3. **Configure + CI.** `[tool.rstest]` defaults; swap the CI command to `rstest`
   (or the bundled GitHub Action), persist `.rstest_cache` so scheduling and
   flake history carry over, upload the replay journal on failure, and add a
   `--migrate-check-json` gate (`flag-map.md`).
4. **Verify.** `rstest` green, outcomes match the pytest baseline, report the
   speedup.
5. **Drop pytest-xdist** (if the project uses it). rstest is the parallel
   runner, so the package is dead weight once no CI job falls back to it. Run
   `rstest xdist-removal-check --fix --xdist-trial`: it scans config, sources and
   installed plugins for what breaks without it (`-n` / `--dist` in
   `addopts`, `pytest-xdist` in `required_plugins`, `import xdist`, xdist hooks
   not marked `optionalhook=True`, `hasplugin("xdist")` gates), then runs the
   suite with xdist hidden. `--fix` rewrites the config findings itself
   (xdist flags out of `addopts`, `-n` / `--dist` into `[tool.rstest]`,
   `pytest-xdist` out of `required_plugins`); show the user the `git diff`.
   Fix each remaining `BLOCKS` finding with its `FIX` line, review
   the `CHANGES` ones, and re-run until it prints **ready**. Tests it lists as
   flaky failed for another reason and don't block. Then remove pytest-xdist
   from every dependency list (`pyproject.toml`, requirements files, the lock
   file) and drop xdist-only flags left in CI.

### Judgment calls (where you earn your keep)

- **Prefer the upstream fix over the stopgap.** Stable `ids=`, a reset fixture,
  an ephemeral port (`bind 0`), a mocked clock *remove* the problem; `-n 0` /
  `-n 4` / `@pytest.mark.serial` only cap parallelism. Offer both, recommend the
  fix.
- **Leave pre-existing failures alone.** Anything `migrate-check` calls
  NOT PARALLEL-SPECIFIC was already failing under pytest, not rstest's to fix.
  INTRINSIC FLAKE is flaky under any runner, so it isn't a migration blocker
  either; offer the fix in `references/fix-playbook.md` but don't make it part
  of the migration. Report the counts; don't delete/skip them to force green.
  Conflating "already red" with "rstest broke it" is the #1 migration mistake.
- **Ask before editing** tests or CI: show the diff and the why. (Non-
  interactive: default to the upstream fix and say so.)
- **Gate CI on *new* issues**, tolerate triaged ones with
  `--migrate-allow <substring>`.
- **Keep pytest-xdist while it's the fallback.** During a staged rollout a
  pytest-xdist CI job may still run beside rstest; uninstall only once it's
  gone. A "session did not start" trial is real: the suite breaks without
  xdist under plain pytest too. Fix the cause in the error it prints (e.g. a
  plugin's deprecation warning raised under `filterwarnings = error`: upgrade
  the plugin or ignore that one warning) rather than keep xdist for it.
- **`migrate-check` or `audit`?** `migrate-check` is the onboarding preflight
  (unstable ids first, then classification). Once it's clean, `rstest audit`
  is the faster repeat check and prints a paste-ready `@pytest.mark.serial`
  block for the isolation, wall-clock and concurrent-race failures.

---

## Lane B: speed

1. **Diagnose.** `rstest --doctor` (or `--doctor-json` for a machine-readable,
   versioned report). It runs the suite once and reports, from data it already
   has: **slowest files**, **wait-bound** tests (wall ≫ cpu: sleeping/waiting),
   the **parallel floor** (the longest test caps any worker count), and
   **fixture hotspots** (setup time, with scope advice). If the rstest MCP
   server is connected, its `run` tool with `doctor: true` returns the same
   analysis as JSON.
2. **Act per finding** using `references/doctor-playbook.md`. The biggest wins
   are almost always wait-bound tests (mock the clock / shrink timeouts) and the
   parallel-floor gate test (split it). Tuning `-n`/`--dist`/`collect`/
   `--fork-pool` is secondary; the report tells you when it helps. Running
   fewer tests (`--changed`, `--since-green`, `--incremental`) is its own lever
   for local loops and PR jobs.
3. **Re-measure.** Compare wall time before/after; report the delta.
4. **Keep it fast.** Offer CI gates so the win doesn't erode:
   `--durations-regress 2` (fail when a test doubles its baseline: the median
   of its recent passing runs, or its cached time with less history) and
   `--doctor-fail-on 'parallel_efficiency<30'` (see `doctor-playbook.md`).

Note: the *parallel-safety* findings ("which tests aren't parallel-safe", "why
does -n auto fail") belong to Lane A's `migrate-check`, not `--doctor`;
`--doctor` is purely about where time goes.

---

A good outcome: green at `-n auto`, parity with pytest preserved, measurably
faster, CI gated, and the edits are ones the upstream maintainers would accept,
not just things that quiet the runner.
