<!-- Generated from the Rust type by `cargo test -p rstest-cli schema`. Do not edit by hand; regenerate with RSTEST_BLESS_SCHEMAS=1. -->

## Plugin-check

Source: `plugin-check --plugin-check-json`

The `--plugin-check-json` document (schema 1). Written only when there is a verdict; a run with none removes a stale file instead.

| Field | Type | Required | Description |
|---|---|---|---|
| `dead_master` | array of string | yes | The dead-master-path warnings from the pool run, verbatim. |
| `legs` | array of Leg | yes | The legs that ran, baseline first. |
| `meta` | MigrateMeta | yes | Envelope: producer, document kind (`"plugin-check"`) and schema version. |
| `plugin` | PluginInfo | yes | The plugin under test. |
| `row` | string | yes | The top-100 table row, as printed. |
| `verdict` | Verdict | yes | The verdict. |

### Leg

One leg's result.

| Field | Type | Required | Description |
|---|---|---|---|
| `differ` | integer or null | no | Tests that differ from the pytest baseline (outcome, or present on one side only). Absent for the baseline itself. |
| `label` | string | yes | `pytest`, `rstest` (the pool) or `rstest -n 0`. |
| `n` | string | yes | The `-n` it ran at (`–` for pytest). |
| `tests` | integer | yes | Tests recorded. |
| `wall` | number | yes | Wall time, seconds. |

### MigrateMeta (Plugin-check)

Envelope metadata shared by the migrate documents.

| Field | Type | Required | Description |
|---|---|---|---|
| `kind` | string | yes | Constant discriminator: the producing subcommand (`"migrate-check"`, `"xdist-removal-check"`). |
| `runner` | string | yes | Constant producer tag: always `"rstest"`. |
| `schema` | integer | yes | Document schema version. |

### PluginInfo

The plugin under test, from the probe.

| Field | Type | Required | Description |
|---|---|---|---|
| `entry_points` | array of string | yes | Its `pytest11` entry points (`name = module`); empty when it has none, in which case workers load it only through the suite's own conftest. |
| `loaded` | boolean | yes | Whether the pool's workers loaded it through its entry point (report-json's `meta.plugins`). False also when the suite loads it by module name. |
| `name` | string | yes | The distribution installed from the cwd, else `[project].name` from `./pyproject.toml`, else the cwd's name; PEP 503-normalized. |
| `shadowed_flags` | array of string | yes | Its command-line flags that rstest owns too: before a `--`, rstest takes them and the plugin never sees them. |
| `terminal` | array of string | yes | What it paints on the terminal while tests run, not shown at `-n >= 2`: `pytest_report_teststatus`, or its `TerminalReporter` subclasses. |
| `version` | string or null | no | The installed distribution's version; absent when it isn't installed. |

### Verdict

The compatibility verdict, a subset of the top-100 marks: 🟦 Native and ➖ N/A are judgment calls this command never makes.
