<!-- Generated from the Rust type by `cargo test -p rstest-cli schema`. Do not edit by hand; regenerate with RSTEST_BLESS_SCHEMAS=1. -->

## Timeline

Source: `report --timeline --json`

`rstest report --timeline --json`.

| Field | Type | Required | Description |
|---|---|---|---|
| `pool_seconds` | number | yes | Pool wall time: spawn to the end of the run. |
| `run_uid` | string | yes | The recorded run's uid. |
| `schema` | integer | yes | Document schema version. |
| `shard` | string or null | no | `K/N` when the run was one `--shard` of the suite; absent otherwise. |
| `untracked` | integer | yes | Rerun attempts and redistributed tests the journal does not time; their time shows as idle. |
| `workers` | integer | yes | Worker count. |
| `workers_detail` | array of WorkerRow | yes | One row per worker. |

### Span

One drawn test.

| Field | Type | Required | Description |
|---|---|---|---|
| `nodeid` | string | yes | The test's nodeid. |
| `start` | number | yes | Seconds since the pool spawned. |
| `stop` | number | yes | Seconds since the pool spawned. |

### WorkerRow

One worker's row.

| Field | Type | Required | Description |
|---|---|---|---|
| `busy_seconds` | number | yes | Seconds spent inside tests. |
| `idle_tail_seconds` | number | yes | Seconds from its last test's end to the end of the run. |
| `ready_seconds` | number | yes | Seconds from spawn to the worker's first event. |
| `spans` | array of Span | yes | Its tests in run order. |
| `tests` | integer | yes | Tests drawn on this row. |
| `worker` | string | yes | Slot name, `gw0`, `gw1`, ... |
