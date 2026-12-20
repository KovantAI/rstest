<!-- Generated from the Rust type by `cargo test -p rstest-cli schema`. Do not edit by hand; regenerate with RSTEST_BLESS_SCHEMAS=1. -->

## Flags

Source: `--help-json`

rstest's own flag surface. Any other option is forwarded to pytest.

| Field | Type | Required | Description |
|---|---|---|---|
| `flags` | array of Flag | yes | Top-level flags (used without a subcommand, or after one when `global`). |
| `meta` | Meta | yes | Envelope metadata. |
| `subcommands` | array of Subcommand | yes | Run-less subcommands. |

### Flag

One rstest-owned flag.

| Field | Type | Required | Description |
|---|---|---|---|
| `aliases` | array of string | yes | Other spellings of the flag, with dashes (`--junit-xml` for `--junitxml`). Treat them like `long`. |
| `global` | boolean | yes | Accepted after a subcommand token (`rstest audit --python X`). A top-level flag that is not global is a usage error (exit 2) there. |
| `long` | string or null | yes | Long form with dashes (`--numprocesses`), if any. |
| `short` | string or null | yes | Short form with a dash (`-n`), if any. |
| `value` | Value | yes | Whether and how the flag takes a value. |

### Meta (Flags)

Envelope metadata.

| Field | Type | Required | Description |
|---|---|---|---|
| `kind` | string | yes | Constant discriminator: always `"flags"`. |
| `rstest_version` | string | yes | The rstest version that wrote the document. |
| `runner` | string | yes | Constant producer tag: always `"rstest"`. |
| `schema` | integer | yes | Document schema version. |

### Subcommand

A run-less subcommand and every flag it accepts.

| Field | Type | Required | Description |
|---|---|---|---|
| `flags` | array of Flag | yes | Every rstest flag accepted after it: the global ones plus its own. A top-level flag missing here is a usage error after this subcommand; an option in neither list is pytest's and is forwarded. |
| `name` | string | yes | The subcommand token (`audit`). |

### Value

Whether a flag takes a value.
