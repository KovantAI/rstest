<!-- Generated from the Rust type by `cargo test -p rstest-cli schema`. Do not edit by hand; regenerate with RSTEST_BLESS_SCHEMAS=1. -->

## Cost

Source: `report --cost --json`

What the recorded runs cost, per runner size.

| Field | Type | Required | Description |
|---|---|---|---|
| `groups` | array of CostGroup | yes | One group per core count and `-n`, fewest cores first. |
| `meta` | Meta | yes | Envelope metadata. |
| `runs_without_cost` | integer | yes | Recorded runs with no cost data (written before history schema 4). |
| `subset_runs` | integer | yes | Runs left out for running under 90% of their group's largest test count (`--changed`, `--lf`, `-k`). |

### CostGroup

Runs on one runner size with one `-n`. Every value is the median over the group's newest 20 whole-suite runs.

| Field | Type | Required | Description |
|---|---|---|---|
| `busy_seconds` | number | yes | Summed test time over every worker, in seconds. |
| `busy_share` | number | yes | Busy time over workers x wall, 0 to 1. |
| `core_minutes` | number | yes | Billed core-minutes per run: cores x wall. |
| `cores` | integer | yes | The runner's core count (`available_parallelism`). |
| `cpu_runs` | integer | yes | Of those, runs that measured CPU (`--doctor`, a live stream). |
| `idle_workers` | integer | yes | Workers idle 40% or more of the run. |
| `long_pole_seconds` | number | yes | The longest single test (setup and call), in seconds: no `-n` makes the wall shorter. |
| `runs` | integer | yes | Runs the medians are over. |
| `suggested_wall_seconds` | number or null | yes | That `-n`'s estimated wall seconds. |
| `suggested_workers` | integer or null | yes | The smallest `-n` whose estimated wall stays within 10% of today's; absent when no smaller `-n` does. |
| `wall_seconds` | number | yes | Run wall seconds. |
| `workers` | integer | yes | Pool size (`-n`); 1 for an in-process run. |

### Meta (Cost)

Envelope metadata for the cost document.

| Field | Type | Required | Description |
|---|---|---|---|
| `kind` | string | yes | Constant discriminator: always `"cost"`. |
| `rstest_version` | string | yes | The rstest version that wrote the document. |
| `runner` | string | yes | Constant producer tag: always `"rstest"`. |
| `schema` | integer | yes | Document schema version. |
