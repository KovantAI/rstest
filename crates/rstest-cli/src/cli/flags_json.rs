//! `--help-json`: rstest's own flag surface as JSON, read from the clap
//! command tree so it can't drift from what the parser accepts. Tools that
//! pass a user's args on to a subcommand use it to drop run flags (exit 2
//! there) while keeping the pytest options rstest forwards.

use clap::CommandFactory;
use serde::Serialize;

use super::Cli;

/// Bump on any breaking change to [`FlagsDoc`].
const SCHEMA: u32 = 1;

/// Envelope metadata.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
struct Meta {
    /// Constant producer tag: always `"rstest"`.
    runner: &'static str,
    /// Constant discriminator: always `"flags"`.
    kind: &'static str,
    /// Document schema version.
    schema: u32,
    /// The rstest version that wrote the document.
    rstest_version: &'static str,
}

/// Whether a flag takes a value.
#[derive(Serialize, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub(crate) enum Value {
    /// A switch: never takes a value (`--doctor`).
    None,
    /// The next argv token or `=VALUE` (`--dist load`, `--dist=load`).
    Required,
    /// Only `=VALUE`; a bare flag uses its default and never takes the next
    /// token (`--debug`, `--debug=5679`).
    Optional,
}

/// One rstest-owned flag.
#[derive(Serialize, Debug)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub(crate) struct Flag {
    /// Long form with dashes (`--numprocesses`), if any.
    pub(crate) long: Option<String>,
    /// Short form with a dash (`-n`), if any.
    pub(crate) short: Option<String>,
    /// Other spellings of the flag, with dashes (`--junit-xml` for
    /// `--junitxml`). Treat them like `long`.
    pub(crate) aliases: Vec<String>,
    /// Whether and how the flag takes a value.
    pub(crate) value: Value,
    /// Accepted after a subcommand token (`rstest audit --python X`). A
    /// top-level flag that is not global is a usage error (exit 2) there.
    pub(crate) global: bool,
}

/// A run-less subcommand and every flag it accepts.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub(crate) struct Subcommand {
    /// The subcommand token (`audit`).
    pub(crate) name: String,
    /// Every rstest flag accepted after it: the global ones plus its own.
    /// A top-level flag missing here is a usage error after this subcommand;
    /// an option in neither list is pytest's and is forwarded.
    pub(crate) flags: Vec<Flag>,
}

/// rstest's own flag surface. Any other option is forwarded to pytest.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub(crate) struct FlagsDoc {
    /// Envelope metadata.
    meta: Meta,
    /// Top-level flags (used without a subcommand, or after one when
    /// `global`).
    pub(crate) flags: Vec<Flag>,
    /// Run-less subcommands.
    pub(crate) subcommands: Vec<Subcommand>,
}

fn flags_of(cmd: &clap::Command) -> Vec<Flag> {
    cmd.get_arguments()
        .filter(|a| !a.is_positional())
        .map(|a| {
            let n = a.get_num_args().expect("built command sets num_args");
            Flag {
                long: a.get_long().map(|l| format!("--{l}")),
                short: a.get_short().map(|s| format!("-{s}")),
                aliases: a
                    .get_all_aliases()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|l| format!("--{l}"))
                    .chain(
                        a.get_all_short_aliases()
                            .unwrap_or_default()
                            .into_iter()
                            .map(|c| format!("-{c}")),
                    )
                    .collect(),
                value: if n.max_values() == 0 {
                    Value::None
                } else if n.min_values() == 0 {
                    Value::Optional
                } else {
                    Value::Required
                },
                global: a.is_global_set(),
            }
        })
        .collect()
}

pub(crate) fn flags_doc() -> FlagsDoc {
    let mut cmd = Cli::command();
    // Fills in num_args and the auto `--help` / `--version`.
    cmd.build();
    FlagsDoc {
        meta: Meta {
            runner: "rstest",
            kind: "flags",
            schema: SCHEMA,
            rstest_version: env!("CARGO_PKG_VERSION"),
        },
        flags: flags_of(&cmd),
        subcommands: cmd
            .get_subcommands()
            .map(|s| Subcommand {
                name: s.get_name().to_string(),
                // Built: the globals are propagated into each subcommand.
                flags: flags_of(s),
            })
            .collect(),
    }
}

/// Print [`flags_doc`] to stdout.
pub(crate) fn print_flags_json() {
    println!(
        "{}",
        serde_json::to_string_pretty(&flags_doc()).expect("flags doc serializes")
    );
}
