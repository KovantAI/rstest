use clap::Parser;

use super::dispatch_command;
use crate::cli::Cli;
use crate::test_env;

#[test]
fn dispatch_shard_verify_surfaces_an_unreadable_report() {
    // shard-verify is interpreter-free: a missing report errors straight
    // through dispatch, no Python resolved.
    let cli = Cli::parse_from(["rstest", "shard-verify", "/nonexistent/rstest-report.json"]);
    let err = dispatch_command(&cli, &[]).expect_err("missing report => error");
    assert!(err.to_string().contains("reading"), "{err}");
}

#[test]
fn dispatch_resolves_python_only_for_the_modes_that_need_it() {
    // verify-vendor needs an interpreter: an unusable --python fails it in
    // dispatch, before the mode runs.
    let cli = Cli::parse_from(["rstest", "verify-vendor", "--python", "/nonexistent/python"]);
    let err = dispatch_command(&cli, &[]).expect_err("no interpreter => error");
    assert!(err.to_string().contains("no usable Python"), "{err}");
}

#[test]
fn dispatch_cache_compact_without_remote_errors() {
    // cache-compact resolves the remote from the flag or RSTEST_CACHE_REMOTE;
    // with neither set it fails before touching Python or any transport.
    let held = test_env::lock();
    let _env = test_env::remove_var(&held, "RSTEST_CACHE_REMOTE");
    let cli = Cli::parse_from(["rstest", "cache-compact"]);
    let err = dispatch_command(&cli, &["rstest".into(), "cache-compact".into()])
        .expect_err("no remote => error");
    assert!(err
        .to_string()
        .contains("cache-compact needs --cache-remote"));
}
