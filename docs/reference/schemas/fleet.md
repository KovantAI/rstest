<!-- Generated from the Rust type by `cargo test -p rstest-cli schema`. Do not edit by hand; regenerate with RSTEST_BLESS_SCHEMAS=1. -->

## Fleet

Source: `report --fleet --json`

One report across many suites' shared caches.

| Field | Type | Required | Description |
|---|---|---|---|
| `fixtures` | array of FleetFixture | yes | Each suite's costliest fixtures per run, at most 5 per suite. |
| `flaky` | array of FleetFlaky | yes | The flakiest tests across every suite, most flips first, at most 20. |
| `meta` | Meta | yes | Envelope metadata. |
| `suites` | array of Suite | yes | One row per SPEC: slowest median first, then suites without runs, then unreachable ones. |

### FleetFixture

One of a suite's costliest fixtures, medians over the runs that set it up.

| Field | Type | Required | Description |
|---|---|---|---|
| `fixture` | string | yes | `baseid::argname`, relative to that suite's project. |
| `per_run_seconds` | number | yes | Seconds per run: setup and teardown of every setup. |
| `runs` | integer | yes | Runs that set it up. |
| `scope` | string | yes | The fixture's scope. |
| `setup_seconds` | number | yes | Setup seconds per setup. |
| `suite` | string | yes | The suite's name. |
| `teardown_seconds` | number | yes | Teardown seconds per setup. |

### FleetFlaky

A flaky test and the suite it belongs to.

| Field | Type | Required | Description |
|---|---|---|---|
| `auto_quarantined` | boolean | yes | Whether `--auto-quarantine` quarantines it at the current threshold. |
| `failed` | integer | yes | Runs that failed (`failed`, `errors`, `crashed` or `quarantined`). |
| `flaky` | integer | yes | Runs that passed only on rerun. |
| `flips` | integer | yes | Flips in the recorded history: a `flaky` pass, or a failure right after a pass. |
| `last_flip_epoch` | integer | yes | Epoch seconds of the newest flip. |
| `nodeid` | string | yes | The test's nodeid. |
| `outcomes` | array of string | yes | Outcome per run, oldest first (same values as `explain`'s history). |
| `runs` | integer | yes | Recorded runs of this test. |
| `suite` | string | yes | The suite's name. |
| `trend` | string | yes | `failing` when the last 3 pass/fail results all failed; otherwise `worse` / `better` when the newer half of the history has at least 2 more / fewer flips than the older half, else `steady`. |

### Meta (Fleet)

Envelope metadata for the fleet document.

| Field | Type | Required | Description |
|---|---|---|---|
| `kind` | string | yes | Constant discriminator: always `"fleet"`. |
| `rstest_version` | string | yes | The rstest version that wrote the document. |
| `runner` | string | yes | Constant producer tag: always `"rstest"`. |
| `schema` | integer | yes | Document schema version. |

### Suite

One suite: one remote.

| Field | Type | Required | Description |
|---|---|---|---|
| `error` | string or null | yes | Why the remote could not be read; the other fields are then empty. |
| `flaky_tests` | integer | yes | Tests that flipped at least once. |
| `last_run_epoch` | integer or null | yes | Epoch seconds of the newest run. |
| `median_wall_seconds` | number or null | yes | Median run wall seconds over the runs that recorded it (rstest 0.16 on); see `wall_is_test_time`. |
| `name` | string | yes | The SPEC's name, or the remote's last path segment. |
| `remote` | string | yes | The remote as given. |
| `runs` | integer | yes | Recorded runs. |
| `trend` | Trend or null | yes | The newest run's metrics against the median of the 10 runs before it; absent when no run recorded them (before rstest 0.16). |
| `wall_is_test_time` | boolean | yes | No run recorded its wall, so `median_wall_seconds` is the median of summed test call seconds per run instead. |

### Trend

The newest run against the median of up to 10 runs before it. A change is absent when no earlier run has the metric.

| Field | Type | Required | Description |
|---|---|---|---|
| `efficiency_change_pt` | number or null | yes | Its change, in percentage points. |
| `efficiency_pct` | number or null | yes | Newest multi-worker run's parallel efficiency, in percent. |
| `long_pole_change_pct` | number or null | yes | Its change, in percent. |
| `long_pole_seconds` | number | yes | Newest run's longest test (setup and call), in seconds. |
| `wall_change_pct` | number or null | yes | Its change, in percent. |
| `wall_seconds` | number | yes | Newest run's wall seconds. |
