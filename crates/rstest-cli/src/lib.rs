//! rstest: a fast, parallel, pytest-compatible test runner.

// Every `unsafe` block must carry a `// SAFETY:` justification. All unsafe here
// is thin FFI (libc / windows-sys) around pipe endpoints and process probes.
#![warn(clippy::undocumented_unsafe_blocks)]

mod cache;
mod cli;
mod collect; // D5: single-point collection
mod config;
mod cost;
mod dashboard;
mod discover;
#[cfg(test)]
mod doc_pages;
mod doctor;
mod explain;
mod flaky;
mod fleet;
mod incremental;
mod mcp;
mod migrate;
mod mono;
/// Orchestrator<->worker wire protocol. Public so the decode benchmark
/// (`benches/proto_decode.rs`) and the fuzz target can build frames and decode
/// them against the exact types the orchestrator uses.
pub mod proto;
mod remote;
mod replay;
mod reporting;
mod run;
mod scheduling;
#[cfg(test)]
mod schema;
mod scratch;
mod select;
mod session_args;
mod shardverify;
mod skills;
#[cfg(test)]
mod test_env;
mod text;
mod time;
mod timeline;
mod triage;
mod vendor;
mod watch;

use anyhow::Result;

pub use cli::Cli;
pub use run::execute;

/// Entry point shared by the `rstest` binary and integration tests. Parses
/// argv, dispatches to the watch loop or a single run, and returns the process
/// exit status (the bin turns it into `process::exit`).
pub fn run() -> Result<i32> {
    let (own_args, args) = cli::split_argv();
    let mut cli = Cli::parse_own(own_args);
    cli.accept_xdist_spellings();
    if cli.help_json {
        cli::print_flags_json();
        return Ok(0);
    }
    // Clear what killed runs left in the temp dir, on a thread: listing a temp
    // dir of thousands of entries costs ~15ms. Joined on return, so a run still
    // leaves it swept. Then hold this run's folder until return (subcommands
    // too: bisect and migrate-check use it).
    let _sweep = scratch::sweep_in_background();
    let _scratch = scratch::claim();
    // Anchor `.rstest_cache` at pytest's rootdir before anything reads it, so
    // a run from a subdirectory shares the project's cache (as `.pytest_cache`).
    if let Ok(cwd) = std::env::current_dir() {
        let rootdir = config::rootdir(&cwd, &config::session_args(&cwd, &args));
        cache::init(cwd, rootdir);
    }
    // Run-less subcommands (verify-vendor / try / migrate-check / cache-compact)
    // do their own thing and exit before the run pipeline is built.
    if let Some(code) = run::dispatch_command(&cli, &args)? {
        return Ok(code);
    }
    // `-p no:cacheprovider` (argv or addopts) keeps pytest from writing
    // `.pytest_cache`; keep `.rstest_cache` out of the project too, for the
    // runs only (the subcommands above exist to read an existing cache).
    if std::env::current_dir()
        .ok()
        .map(|cwd| incremental::cov_scope::effective_pytest_args(&cwd, &args))
        .is_some_and(|eff| cache::cacheprovider_disabled(&eff))
    {
        cache::disable_for_run(scratch::dir().join("nocache"));
    }
    if cli.watch {
        if cli.deadline.is_some() {
            anyhow::bail!("--deadline is not supported with --watch (it bounds one run)");
        }
        if cli.budget.is_some() {
            anyhow::bail!(
                "--budget is not supported with --watch (each save already runs \
                 the tests near the change first)"
            );
        }
        watch::watch_loop(&cli, &args)?;
        return Ok(0);
    }
    let code = execute(&cli, &args)?;
    // A usage error with a forwarded `--output`: most likely a mistyped style
    // that pytest (with no plugin defining `--output`) rejected.
    if code == 4 {
        if let Some(value) = cli::forwarded_output(&args) {
            eprintln!(
                "rstest: `--output {value}` is not an rstest output style ({}), so it went to \
                 pytest as a plugin option (pytest-playwright's --output). If pytest rejected \
                 it above, use one of the styles.",
                cli::OUTPUT_STYLES.join("|")
            );
        }
    }
    Ok(code)
}
