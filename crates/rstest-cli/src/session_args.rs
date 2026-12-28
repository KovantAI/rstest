//! Readers of the pytest session args (the argv rstest forwards): short-switch
//! clusters, positionals, and the pytest and plugin flags rstest acts on too.
//! Splitting argv into rstest's own flags and these is `cli`'s job.

/// pytest short options that take a value. In a cluster (`-rA`, `-ksmoke`,
/// `-pno:cov`) everything after one of these is its value, not more switches.
pub(crate) const SHORT_VALUE_FLAGS: &[char] = &['k', 'm', 'p', 'c', 'o', 'W', 'r', 'n'];

/// The short switches in one pytest argv token, the way argparse expands a
/// cluster: `-sv` -> `['s', 'v']`, `-xrA` -> `['x', 'r']` (`A` is `-r`'s value).
/// Empty for long options, a bare `-`, and positionals.
pub(crate) fn short_switches(arg: &str) -> Vec<char> {
    let Some(rest) = arg.strip_prefix('-') else {
        return Vec::new();
    };
    if rest.starts_with('-') {
        return Vec::new();
    }
    let mut out = Vec::new();
    for c in rest.chars() {
        out.push(c);
        if SHORT_VALUE_FLAGS.contains(&c) {
            break;
        }
    }
    out
}

/// Does this argv token set short switch `c`, alone or clustered (`-x`, `-xv`)?
pub(crate) fn has_short(arg: &str, c: char) -> bool {
    short_switches(arg).contains(&c)
}

/// Session (pytest and common plugin) long options whose value can be the
/// next token (`--ignore tests/slow`). Mined from the vendored core's
/// `addoption` calls, plus the logging options and the plugins rstest's
/// docs name. A plugin option missing here still works in `--opt=value` form.
const SESSION_VALUE_FLAGS: &[&str] = &[
    // pytest core
    "--assert",
    "--basetemp",
    "--capture",
    "--code-highlight",
    "--color",
    "--confcutdir",
    "--config-file",
    "--deselect",
    "--doctest-glob",
    "--doctest-report",
    "--durations",
    "--durations-min",
    "--ignore",
    "--ignore-glob",
    "--import-mode",
    "--junit-prefix",
    "--junit-xml",
    "--junitprefix",
    "--junitxml",
    "--last-failed-no-failures",
    "--lfnf",
    "--log-auto-indent",
    "--log-cli-date-format",
    "--log-cli-format",
    "--log-cli-level",
    "--log-date-format",
    "--log-disable",
    "--log-file",
    "--log-file-date-format",
    "--log-file-format",
    "--log-file-level",
    "--log-file-mode",
    "--log-format",
    "--log-level",
    "--max-warnings",
    "--maxfail",
    "--override-ini",
    "--pastebin",
    "--pdbcls",
    "--pythonwarnings",
    "--report-chars",
    "--rootdir",
    "--show-capture",
    "--tb",
    "--verbosity",
    // plugins
    "--cov-config",
    "--cov-context",
    "--cov-fail-under",
    "--cov-report",
    "--dc",
    "--ds",
    "--hypothesis-profile",
    "--hypothesis-seed",
    "--max-worker-restart",
    "--maxprocesses",
    "--randomly-seed",
    "--report-log",
    "--rerun-except",
    "--reruns-delay",
    "--rsyncdir",
    "--rsyncignore",
    "--timeout-method",
    "--tx",
];

/// Session options with an *optional* value (argparse `nargs="?"`): the next
/// token is the value unless it looks like another option (`--cov src`).
const SESSION_OPT_VALUE_FLAGS: &[&str] = &["--cache-show", "--cov"];

/// Which session args are positionals (paths, nodeids, `@argsfile`) rather
/// than options or an option's separate value, the way pytest's argparse
/// reads them: `-k api` / `--ignore tests/slow` / `-xk api` name no path,
/// even when `api` or `tests/slow` exists on disk.
pub(crate) fn positional_mask(args: &[String]) -> Vec<bool> {
    let mut mask = vec![false; args.len()];
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let takes_next = if a == "--" {
            mask[i + 1..].iter_mut().for_each(|m| *m = true);
            break;
        } else if a.starts_with("--") {
            !a.contains('=')
                && (SESSION_VALUE_FLAGS.contains(&a)
                    || (SESSION_OPT_VALUE_FLAGS.contains(&a)
                        && args.get(i + 1).is_some_and(|n| !n.starts_with('-'))))
        } else if a.len() > 1 && a.starts_with('-') {
            // `-k VALUE` / `-xk VALUE`: the cluster ends on a value flag
            // with nothing attached, so the value is the next token.
            let sw = short_switches(a);
            sw.len() == a.len() - 1 && sw.last().is_some_and(|c| SHORT_VALUE_FLAGS.contains(c))
        } else {
            mask[i] = true;
            false
        };
        i += if takes_next { 2 } else { 1 };
    }
    mask
}

/// Positional session args naming an existing path (a pytest `@argsfile`
/// counts by its file): the explicit selection.
pub(crate) fn path_args(args: &[String]) -> Vec<&String> {
    args.iter()
        .zip(positional_mask(args))
        .filter(|(a, pos)| *pos && std::path::Path::new(a.strip_prefix('@').unwrap_or(a)).exists())
        .map(|(a, _)| a)
        .collect()
}

/// The session args minus the explicit path selection: the flags, with
/// their values, to keep when rstest substitutes its own selection
/// (`--changed`, `--watch` reruns).
pub(crate) fn without_path_args(args: &[String]) -> Vec<String> {
    args.iter()
        .zip(positional_mask(args))
        .filter(|(a, pos)| {
            !*pos || !std::path::Path::new(a.strip_prefix('@').unwrap_or(a)).exists()
        })
        .map(|(a, _)| a.clone())
        .collect()
}

/// -x / --maxfail=N from the session args (also forwarded: each worker
/// session stops itself; the orchestrator does the global coordination).
/// Argv only: a limit from ini `addopts` arrives later, from the workers.
pub(crate) fn parse_maxfail(args: &[String]) -> Option<u64> {
    let mut limit = None;
    let mut it = args.iter().peekable();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--exitfirst" => limit = Some(1),
            "--maxfail" => {
                if let Some(v) = it.peek().and_then(|v| v.parse().ok()) {
                    limit = Some(v);
                }
            }
            _ if has_short(a, 'x') => limit = Some(1),
            _ => {
                if let Some(v) = a.strip_prefix("--maxfail=").and_then(|v| v.parse().ok()) {
                    limit = Some(v);
                }
            }
        }
    }
    limit.filter(|&v| v > 0)
}

/// --durations=N / --durations-min=X from the session args. Workers also
/// receive them (harmless; their terminals are nulled); the orchestrator
/// owns the rendered block. Returns (N, min_secs); N == 0 means all.
pub(crate) fn parse_durations(args: &[String]) -> Option<(usize, f64)> {
    let mut n: Option<usize> = None;
    let mut min = 0.005;
    let mut it = args.iter().peekable();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--durations" => {
                if let Some(v) = it.peek().and_then(|v| v.parse().ok()) {
                    n = Some(v);
                }
            }
            "--durations-min" => {
                if let Some(v) = it.peek().and_then(|v| v.parse().ok()) {
                    min = v;
                }
            }
            _ => {
                if let Some(v) = a.strip_prefix("--durations=").and_then(|v| v.parse().ok()) {
                    n = Some(v);
                }
                if let Some(v) = a
                    .strip_prefix("--durations-min=")
                    .and_then(|v| v.parse().ok())
                {
                    min = v;
                }
            }
        }
    }
    n.map(|n| (n, min))
}

/// Session flags that need pytest's own terminal (or stdin): run a single
/// worker with inherited stdio and let the vendored core render. Stepwise is
/// here too because it is inherently sequential and wants `-n 0` like xdist,
/// and so are [`SINGLE_PROCESS_PLUGIN_FLAGS`].
pub(crate) fn needs_passthrough_io(session_args: &[String]) -> bool {
    passthrough_trigger(session_args).is_some()
}

/// Plugin flags whose feature needs one process: a whole-suite tool that
/// prints its own report (`--dead-fixtures`, `--find-dependencies`), or a
/// write mode where workers race on the same baseline files (syrupy /
/// pytest-snapshot `--snapshot-update`, pytest-regressions `--force-regen`,
/// pytest-mpl `--mpl-generate-path` / `--mpl-generate-hash-library`).
const SINGLE_PROCESS_PLUGIN_FLAGS: &[&str] = &[
    "--dead-fixtures",
    "--find-dependencies",
    "--snapshot-update",
    "--force-regen",
    "--mpl-generate-path",
    "--mpl-generate-hash-library",
];

/// The first session flag that forces the passthrough path (for messages),
/// matching [`needs_passthrough_io`]. `-s` counts clustered too (`-sv`), and
/// `--capture` in both its `=VALUE` and two-token (`--capture no`) forms.
pub(crate) fn passthrough_trigger(session_args: &[String]) -> Option<&str> {
    session_args
        .iter()
        .find(|a| {
            matches!(
                a.as_str(),
                "--collect-only"
                    | "--co"
                    | "--capture"
                    | "--pdb"
                    | "--trace"
                    | "--sw"
                    | "--stepwise"
                    | "--sw-skip"
                    | "--stepwise-skip"
                    | "--sw-reset"
                    | "--stepwise-reset"
            ) || a.starts_with("--capture=")
                || has_short(a, 's')
                || SINGLE_PROCESS_PLUGIN_FLAGS
                    .iter()
                    .any(|f| a == f || a.strip_prefix(f).is_some_and(|r| r.starts_with('=')))
        })
        .map(String::as_str)
}

pub(crate) fn is_collect_only(session_args: &[String]) -> bool {
    session_args
        .iter()
        .any(|a| a == "--collect-only" || a == "--co")
}

/// Whether the pytest args request coverage this run (so covtool will refresh
/// the coverage index). `--incremental` relies on the index advancing each run;
/// without `--cov` the index is never rewritten, so a test whose dependency
/// changed re-runs on every invocation until a coverage run refreshes it.
pub(crate) fn coverage_requested(args: &[String]) -> bool {
    args.iter().any(|a| a == "--cov" || a.starts_with("--cov="))
}

/// Just the args that shape what coverage measures (`--cov` in all forms and
/// `--cov-config`), in order, so a later run WITHOUT coverage can rebuild the
/// scope of the run that wrote the coverage index ([`CovScope::resolve`] reads
/// nothing else).
pub(crate) fn coverage_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut it = args.iter().peekable();
    while let Some(a) = it.next() {
        if a == "--cov" {
            out.push(a.clone());
            if let Some(v) = it.next_if(|n| !n.starts_with('-')) {
                out.push(v.clone());
            }
        } else if a == "--cov-config" {
            out.push(a.clone());
            if let Some(v) = it.next() {
                out.push(v.clone());
            }
        } else if a.starts_with("--cov=") || a.starts_with("--cov-config=") {
            out.push(a.clone());
        }
    }
    out
}

/// Every `--cov` occurrence in `args`: `Some(v)` for `--cov=v` or the space form
/// `--cov v` (pytest-cov's `--cov` is `nargs="?"`, so argparse consumes a
/// following non-option arg as its value), `None` for a bare `--cov`.
pub(crate) fn cov_values(args: &[String]) -> Vec<Option<&str>> {
    let mut out = Vec::new();
    let mut it = args.iter().peekable();
    while let Some(a) = it.next() {
        if a == "--cov" {
            match it.next_if(|n| !n.starts_with('-')) {
                Some(v) => out.push(Some(v.as_str())),
                None => out.push(None),
            }
        } else if let Some(v) = a.strip_prefix("--cov=") {
            out.push(Some(v));
        }
    }
    out
}

#[cfg(test)]
mod tests;
