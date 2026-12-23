<!-- Generated from the Rust type by `cargo test -p rstest-cli schema`. Do not edit by hand; regenerate with RSTEST_BLESS_SCHEMAS=1. -->

## Flake log

Source: `.rstest_cache/flakes.json`

The flake log as stored.

| Field | Type | Required | Description |
|---|---|---|---|
| `schema` | integer | yes | File format version, currently 1. A file of another version (or an unversioned one from an older rstest) is ignored and read as empty. |
| `tests` | object of FlakeStats | yes | Each test's flake and failure counts, keyed by node id. Sparse: only tests that flaked or failed inside the retention window. |

### FlakeStats (Flake log)

| Field | Type | Required | Description |
|---|---|---|---|
| `failed` | integer | yes | Runs where the test hard-failed (quarantined failures included). |
| `flaky` | integer | yes | Runs where the test passed only after rerun(s). |
| `last_epoch` | integer | yes | Unix epoch of the last recorded event (flake or failure). |
| `last_failed_epoch` | integer | yes | Unix epoch of the last hard failure. 0 = none, or a cache written before this field existed (readers then fall back to `last_epoch` when `failed` is non-zero). |
