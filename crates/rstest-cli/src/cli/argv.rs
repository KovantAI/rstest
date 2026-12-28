//! The argv pre-scan: partition rstest-owned flags from pytest session args
//! (clap can't mirror pytest's plugin-extensible flag surface). Reading the
//! session args is [`crate::session_args`]'s job.

use std::path::Path;

/// Split argv into rstest-owned args (fed to clap) and session args
/// (paths + pytest flags, forwarded verbatim).
pub(crate) fn split_argv() -> (Vec<String>, Vec<String>) {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    // Fail fast, before any worker spawns, like clap's own usage errors.
    if let Some(msg) = misplaced_subcommand(&argv).or_else(|| detached_auto_quarantine(&argv)) {
        eprintln!("{msg}");
        std::process::exit(2);
    }
    if let Some(msg) = shadowed_path(Path::new("."), &argv) {
        eprintln!("{msg}");
    }
    split_args(argv)
}

/// Subcommands whose every later token is a clap positional or a local flag
/// (see [`split_args`]): their own flags never go through the tables.
const CONSUMES_ALL: &[&str] = &[
    "shard-verify",
    "replay",
    "bisect",
    "explain",
    "flaky",
    "since-green",
    "report",
    "install-skills",
    "mcp",
];

/// rstest's own flag spellings by arity, and its subcommand names, read from
/// the clap command tree ([`super::flags_doc`]) once per process, so a new
/// flag can't be left out and forwarded to pytest by mistake.
#[derive(Default)]
pub(super) struct Owned {
    /// Switches: never take a value.
    pub(super) switch: Vec<String>,
    /// Optional value, `=VALUE` only (`num_args = 0..=1`).
    pub(super) optional: Vec<String>,
    /// A value: the next token or `=VALUE`.
    pub(super) required: Vec<String>,
    pub(super) subcommands: Vec<String>,
}

/// The top-level flags (globals included), plus the own flags of subcommands
/// whose tokens [`route`] splits (`cache-compact --keep-last`). Not `--fix`:
/// it is `migrate-check` / `xdist-removal-check`'s only, and a pytest
/// plugin's everywhere else (see [`split_args`]).
pub(super) fn owned() -> &'static Owned {
    use super::flags_json::Value;
    static OWNED: std::sync::OnceLock<Owned> = std::sync::OnceLock::new();
    OWNED.get_or_init(|| {
        let doc = super::flags_doc();
        let routed = doc
            .subcommands
            .iter()
            .filter(|s| !CONSUMES_ALL.contains(&s.name.as_str()))
            .flat_map(|s| &s.flags)
            .filter(|f| f.long.as_deref() != Some("--fix"));
        let mut o = Owned {
            subcommands: doc.subcommands.iter().map(|s| s.name.clone()).collect(),
            ..Owned::default()
        };
        for f in doc.flags.iter().chain(routed) {
            let list = match f.value {
                Value::None => &mut o.switch,
                Value::Optional => &mut o.optional,
                Value::Required => &mut o.required,
            };
            for tok in [&f.long, &f.short].into_iter().flatten().chain(&f.aliases) {
                if !list.contains(tok) {
                    list.push(tok.clone());
                }
            }
        }
        o
    })
}

/// The `--output` styles rstest renders. `--output` with any other value is a
/// plugin's flag (pytest-playwright's `--output DIR`) and is forwarded to the
/// pytest session instead (see [`split_args`]).
pub(crate) const OUTPUT_STYLES: &[&str] = &[
    "dots",
    "verbose",
    "bar",
    "github",
    "gitlab",
    "buildkite",
    "teamcity",
    "azure",
    "tap",
    "json",
];

/// `--output VALUE` (or `--output=VALUE`) whose VALUE is not one of
/// [`OUTPUT_STYLES`]: the plugin's flag, not rstest's.
fn foreign_output(arg: &str, next: Option<&String>) -> bool {
    let value = match arg.strip_prefix("--output=") {
        Some(v) => Some(v),
        None if arg == "--output" => next.map(String::as_str),
        None => None,
    };
    value.is_some_and(|v| !OUTPUT_STYLES.contains(&v))
}

/// The value of an `--output` that [`split_args`] forwarded to the session.
pub(crate) fn forwarded_output(session_args: &[String]) -> Option<&str> {
    let mut it = session_args.iter();
    while let Some(a) = it.next() {
        if a == "--output" {
            return it.next().map(String::as_str);
        }
        if let Some(v) = a.strip_prefix("--output=") {
            return Some(v);
        }
    }
    None
}

/// The rstest-owned tokens `split_args` routed (program name dropped), one
/// entry per flag: its long name and its tokens, as typed (`["--dist",
/// "load"]`, `["--dist=load"]`, `["-n4"]` named `--numprocesses`).
pub(crate) fn own_flags(own: &[String]) -> Vec<(&str, &[String])> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < own.len() {
        let a = own[i].as_str();
        let n = if is_value_flag(a) { 2 } else { 1 }.min(own.len() - i);
        let name = match a.split('=').next().unwrap_or(a) {
            n if n.starts_with("-n") => "--numprocesses",
            "--junit-xml" => "--junitxml",
            n => n,
        };
        out.push((name, &own[i..i + n]));
        i += n;
    }
    out
}

fn is_value_flag(arg: &str) -> bool {
    owned().required.iter().any(|f| f == arg)
}

fn is_subcommand(arg: &str) -> bool {
    owned().subcommands.iter().any(|f| f == arg)
}

/// True when `arg` is the `=`-joined form of flag `f` (e.g. `--dist=load` for
/// `--dist`, `-n=4` for `-n`).
fn is_eq_form(arg: &str, f: &str) -> bool {
    arg.strip_prefix(f)
        .is_some_and(|rest| rest.starts_with('='))
}

/// rstest-owned tokens clap consumes as a single argv item, no following value:
/// boolean switches, optional-value flags (bare or `=VALUE`), `=`-joined value
/// flags, and the attached short numprocesses forms `-n4` / `-n=4` (bare `-n`
/// is a value flag handled by the caller). Exactness matters: `--durations`,
/// `--durations-min`, `--collect-only`, `--co` are NOT prefixes of any table
/// entry, so they correctly stay session args.
fn owned_without_value(arg: &str) -> bool {
    let o = owned();
    o.switch.iter().any(|f| f == arg)
        || o.optional.iter().any(|f| arg == f || is_eq_form(arg, f))
        || o.required.iter().any(|f| is_eq_form(arg, f))
        || (arg.starts_with("-n") && arg != "-n")
}

/// pytest switches that never take a value, so a token after them is never
/// their argument. Only these (plus rstest's own flags and self-contained
/// `--flag=value` forms) may precede a subcommand: see [`subcommand_index`].
const PYTEST_SWITCHES: &[&str] = &[
    "--quiet",
    "--verbose",
    "--exitfirst",
    "--showlocals",
    "--lf",
    "--last-failed",
    "--ff",
    "--failed-first",
    "--nf",
    "--new-first",
    "--sw",
    "--stepwise",
    "--sw-skip",
    "--stepwise-skip",
    "--cache-clear",
    "--strict-markers",
    "--strict-config",
    "--strict",
    "--disable-warnings",
    "--disable-pytest-warnings",
    "--no-header",
    "--no-summary",
    "--runxfail",
    "--setup-show",
    "--full-trace",
];

/// A value-less pytest switch: one of [`PYTEST_SWITCHES`] or a cluster of the
/// value-less short flags `-q -v -x -s -l` (`-q`, `-vv`, `-xs`).
pub(super) fn is_pytest_switch(arg: &str) -> bool {
    PYTEST_SWITCHES.contains(&arg)
        || arg.strip_prefix('-').is_some_and(|rest| {
            !rest.is_empty()
                && rest
                    .chars()
                    .all(|c| matches!(c, 'q' | 'v' | 'x' | 's' | 'l'))
        })
}

/// Where the run-less subcommand sits in argv, if there is one.
///
/// The leading token always counts (`rstest try ...`; `./try` or `-- try`
/// reach a path literally named after a subcommand). A later token counts
/// only when everything before it is an option that cannot swallow it as a
/// value: an rstest-owned flag (with its value), a value-less pytest switch
/// (`-q`, `-x`, ...), or a self-contained `--flag=value`. So `rstest -q try`
/// and `rstest --python X migrate-check` select the subcommand, while
/// `rstest -k try` (the `-k` expression) and `rstest tests/ audit` don't. A
/// non-leading match that exists as a path in the cwd stays a pytest path.
pub(super) fn subcommand_index(argv: &[String]) -> Option<usize> {
    let mut i = 0;
    while let Some(arg) = argv.get(i) {
        if is_subcommand(arg) {
            return (i == 0 || !std::path::Path::new(arg).exists()).then_some(i);
        }
        if foreign_output(arg, argv.get(i + 1)) {
            return None;
        }
        if is_value_flag(arg) {
            i += 2;
        } else if owned_without_value(arg)
            || is_pytest_switch(arg)
            || (arg.starts_with("--") && arg.contains('='))
        {
            i += 1;
        } else {
            return None;
        }
    }
    None
}

/// A subcommand name that [`subcommand_index`] did not select but that sits
/// where a test path would (not right after a flag that could take it as a
/// value, not after `--`, not an existing path): almost certainly a misplaced
/// subcommand, as in `rstest -k foo try`. Returns the usage error to print
/// instead of letting pytest report `file or directory not found: try` after
/// spawning workers.
pub(crate) fn misplaced_subcommand(argv: &[String]) -> Option<String> {
    if subcommand_index(argv).is_some() {
        return None;
    }
    let end = argv.iter().position(|a| a == "--").unwrap_or(argv.len());
    (1..end).find_map(|i| {
        let tok = argv[i].as_str();
        let prev = argv[i - 1].as_str();
        let may_be_value = prev.starts_with('-') && !prev.contains('=');
        (is_subcommand(tok) && !may_be_value && !std::path::Path::new(tok).exists()).then(|| {
            format!(
                "rstest: `{tok}` is a subcommand, but subcommands must come first: \
                     `rstest {tok} ...` (options after it). To run a test path named \
                     `{tok}`, write `./{tok}`."
            )
        })
    })
}

/// A leading subcommand name that is also an existing path (`rstest flaky`
/// with a `flaky/` test dir): the subcommand wins, so the tests never run and
/// a CI job goes green on nothing. Returns the warning naming the escape.
/// `cwd` is where the path would resolve (`.` outside tests).
pub(crate) fn shadowed_path(cwd: &Path, argv: &[String]) -> Option<String> {
    let tok = argv.first()?;
    (subcommand_index(argv) == Some(0) && cwd.join(tok).exists()).then(|| {
        format!(
            "rstest: warning: `{tok}` runs the `{tok}` subcommand, not the path `{tok}` here. \
             To run that path's tests, write `./{tok}`."
        )
    })
}

/// `--auto-quarantine N` with a space: an optional-value flag never takes the
/// next token, so `N` would run as a test path (pytest: "file or directory
/// not found: 0") while the flag stays at its default. A bare number that is
/// not a path is the usage error; `./0` still runs a path named `0`.
pub(super) fn detached_auto_quarantine(argv: &[String]) -> Option<String> {
    let end = argv.iter().position(|a| a == "--").unwrap_or(argv.len());
    argv[..end].windows(2).find_map(|w| {
        let n = w[1].as_str();
        (w[0] == "--auto-quarantine"
            && !n.is_empty()
            && n.bytes().all(|b| b.is_ascii_digit())
            && !std::path::Path::new(n).exists())
        .then(|| {
            format!("rstest: write `--auto-quarantine={n}`: the value must be attached with `=`")
        })
    })
}

/// Route argv tokens to `own` (rstest flags, fed to clap) or `session`
/// (pytest args, forwarded verbatim).
fn route(argv: impl IntoIterator<Item = String>, own: &mut Vec<String>, session: &mut Vec<String>) {
    let mut argv = argv.into_iter().peekable();
    while let Some(arg) = argv.next() {
        if arg == "--" {
            session.extend(argv.by_ref());
        } else if foreign_output(&arg, argv.peek()) {
            // Not an rstest style: a plugin's `--output` (pytest-playwright),
            // forwarded whole so the plugin sees it at every worker count.
            let joined = arg.contains('=');
            session.push(arg);
            if !joined {
                session.extend(argv.next());
            }
        } else if owned_without_value(&arg) {
            own.push(arg);
        } else if is_value_flag(&arg) {
            own.push(arg);
            if let Some(v) = argv.next() {
                own.push(v);
            }
        } else {
            session.push(arg);
        }
    }
}

pub(crate) fn split_args(argv: impl IntoIterator<Item = String>) -> (Vec<String>, Vec<String>) {
    let mut own = vec!["rstest".to_string()];
    let mut session = Vec::new();
    let mut argv: Vec<String> = argv.into_iter().collect();
    // A run-less subcommand: the leading token, or the first positional after
    // options that can't take it as a value (see `subcommand_index`). Options
    // before it route as usual (clap accepts rstest's own before the
    // subcommand; pytest switches like `-q` go to the session), and the
    // subcommand's paired flags (all `global` on `Cli`) may follow it.
    let Some(at) = subcommand_index(&argv) else {
        route(argv, &mut own, &mut session);
        return (own, session);
    };
    let mut rest = argv.split_off(at + 1);
    let sub = argv.pop().expect("subcommand token at `at`");
    route(argv, &mut own, &mut session);
    // `shard-verify` (report-json paths), `replay` (a run-id / `--journal`),
    // `bisect` (a single nodeid), `explain` (a nodeid) and `install-skills`
    // (its own flags) build no pytest session from argv: every token after
    // them is a clap positional or a subcommand-local flag, so route them all
    // to `own` rather than forwarding non-flag tokens to the (nonexistent
    // argv-built) session. The nodeids contain `::`, which the flag tables
    // would otherwise route to the session and hide from clap. `replay` gets
    // its real session args from the journal, not argv.
    let consumes_all = CONSUMES_ALL.contains(&sub.as_str());
    let own_fix = matches!(sub.as_str(), "xdist-removal-check" | "migrate-check");
    own.push(sub);
    // `--fix` is the subcommand's own flag after these two, and a pytest
    // plugin's (forwarded) everywhere else.
    if own_fix {
        let end = rest.iter().position(|a| a == "--").unwrap_or(rest.len());
        if let Some(i) = rest[..end].iter().position(|a| a == "--fix") {
            own.push(rest.remove(i));
        }
    }
    if consumes_all {
        own.extend(rest);
    } else {
        route(rest, &mut own, &mut session);
    }
    (own, session)
}
