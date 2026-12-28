use clap::Parser;

use super::{head_to_none, resolve_changed_base};
use crate::cli::Cli;
use crate::reporting::sink::Sink;

#[test]
fn head_to_none_maps_head_to_working_tree() {
    // HEAD is the "diff the working tree" sentinel => None for the git helpers.
    assert_eq!(head_to_none("HEAD"), None);
    assert_eq!(head_to_none("origin/main"), Some("origin/main"));
    assert_eq!(head_to_none("HEAD~3"), Some("HEAD~3"));
}

#[test]
fn resolve_changed_base_is_none_without_request() {
    // No --changed and no --changed-strict => no changed-selection, and
    // crucially no git shell-out (kept hermetic).
    assert!(
        resolve_changed_base(&Cli::parse_from(["rstest"]), &mut Sink::captured().0)
            .unwrap()
            .is_none()
    );
}
