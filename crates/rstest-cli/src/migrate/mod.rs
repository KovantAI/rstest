//! `migrate-check` and `try`: the pytest→rstest onboarding preflights.
//!
//! The run-snapshot model (`Outcomes`/`Rec`/`Phase`) and the child-session
//! runner these commands share live in [`crate::triage`]. [`classify`] owns the two
//! classifiers (unstable ids, parallel-only failures); [`check`] is the
//! `migrate-check` orchestrator; [`try_cmd`] is the `try` parity+speed run; [`evaluate`] adds
//! the xdist and cold/warm legs and a markdown report;
//! [`xdist_removal`] is the uninstall-pytest-xdist readiness check.

pub(crate) mod check;
pub(crate) mod classify;
mod evaluate;
pub(crate) mod plugin_check;
mod try_cmd;
mod xdist_fix;
pub(crate) mod xdist_removal;
mod xdist_scan;

pub use check::run_migrate_check;
pub use evaluate::run_evaluate;
pub use plugin_check::run_plugin_check;
pub use try_cmd::run_try;
pub use xdist_removal::run_xdist_removal_check;
