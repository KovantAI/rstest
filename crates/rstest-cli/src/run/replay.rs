//! `rstest replay`: re-run a recorded schedule. The journal itself (format,
//! recording, loading) is [`crate::replay`]; this fetches one from CI, rebuilds
//! the run from it and hands that to the pipeline.

use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::cache;
use crate::cli::Cli;
use crate::replay::{load, Journal, PinnedSchedule, DIR, LATEST, STRESS};

/// Render recorded args for display, quoting a token that has whitespace (or
/// is empty) so `-k 'not slow'` reads as the two tokens it is.
fn display_args(args: &[String]) -> String {
    if args.is_empty() {
        return "(none)".into();
    }
    args.iter()
        .map(|a| {
            // A journal may come from an untrusted run: print control characters
            // (ANSI escapes, carriage returns) escaped, so none can rewrite the
            // line the user is told to read before replaying.
            if a.chars().any(char::is_control) {
                format!("{a:?}")
            } else if a.is_empty() || a.chars().any(char::is_whitespace) {
                format!("'{a}'")
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Convenience for the command layer: load and hand back the [`PinnedSchedule`]
/// plus the whole journal (the caller needs `args`/`workers`/`dist` to rebuild
/// the run).
pub fn load_pinned(run_id: Option<&str>, path: Option<&Path>) -> Result<(Journal, PinnedSchedule)> {
    let journal = load(run_id, path)?;
    let pinned = journal.pinned();
    Ok((journal, pinned))
}

/// `rstest replay` entry point: load the journal, rebuild the run from it (force
/// `-n` to the recorded worker count, `--collect full`, no reruns/shuffle/shard/
/// incremental), and re-run it with the recorded per-worker schedule pinned.
/// Returns the run's exit status.
pub fn run_replay(
    cli: &Cli,
    run_id: Option<&str>,
    journal_path: Option<&Path>,
    ci: Option<(&str, Option<&str>)>,
    sink: &mut crate::reporting::sink::Sink,
) -> Result<i32> {
    let fetched = match ci {
        Some((run, leg)) => {
            let runner = crate::remote::gh::RealRunner;
            let path = fetch_ci_journal(&runner, run, leg, &cache::dir().join(DIR).join("ci"))?;
            sink.warn(&format!("rstest: replay: fetched {}", path.display()));
            let main = path.with_file_name(LATEST);
            if path.ends_with(STRESS) && main.is_file() {
                sink.warn(&format!(
                    "rstest: replay: this is the run's first failing --stress-new round; for its \
                     main run use: rstest replay --journal {}",
                    main.display()
                ));
            }
            Some(path)
        }
        None => None,
    };
    let journal_path = fetched.as_deref().or(journal_path);
    let (journal, pinned) = load_pinned(run_id, journal_path)?;
    sink.warn(&format!(
        "rstest: replay: run {} ({} recorded){}, {} worker(s), {} test(s) across {} slot(s)",
        journal.run_uid,
        journal.rstest_version,
        journal
            .shard
            .as_ref()
            .map_or(String::new(), |s| format!(", shard {s}")),
        journal.workers,
        journal.assigned(),
        journal.assignment.len(),
    ));
    // Always shown: these are handed to pytest verbatim, and a journal is often
    // a downloaded artifact (possibly from a fork's CI) the user never opened.
    sink.warn(&format!(
        "rstest: replay: args: {}",
        display_args(&journal.args)
    ));
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    if journal.workers > cores.saturating_mul(4) {
        sink.warn(&format!(
            "rstest: replay: the journal records {} workers and this machine has {cores} \
             core(s); replay starts all {} to keep the recorded assignment",
            journal.workers, journal.workers
        ));
    }
    for arg in missing_absolute_paths(&journal.args) {
        sink.warn(&format!(
            "rstest: replay: recorded arg {arg} is an absolute path that does not exist on \
             this machine; re-record with a path relative to the project"
        ));
    }
    let (args, dropped) = strip_cache_selection(&journal.args);
    if !dropped.is_empty() {
        sink.warn(&format!(
            "rstest: replay: ignoring recorded {} (they select tests from this machine's \
             pytest cache, not the recording's; the journal already pins what ran)",
            dropped.join(" ")
        ));
    }
    // Rebuild the CLI from the recording run's shape, neutralizing every mode
    // that would perturb the pinned schedule. The session args (paths/-k/-m/
    // plugins) come from the journal, not this invocation's argv.
    let mut c = cli.clone();
    c.command = None;
    c.numprocesses = Some(journal.workers.to_string());
    c.collect = Some("full".into());
    c.dist = Some(journal.dist.clone());
    // Some(0), not None: None falls back to `[tool.rstest] reruns`, and a
    // retried attempt has no queue to go to under replay, so the failure being
    // reproduced would be dropped.
    c.reruns = Some(0);
    c.shuffle = None;
    c.shard = None;
    c.incremental = false;
    c.since_green = false;
    c.changed = None;
    c.changed_strict = false;
    c.watch = false;
    c.stress_new = None;
    c.cache_pull = false;
    c.cache_push = false;
    super::execute_inner(&c, &args, Some(&pinned))
}

/// Artifact name prefix of an uploaded journal: the rstest action's
/// `rstest-replay-<artifact-suffix>`, and the replay guide's hand-written recipe.
const CI_ARTIFACT_PREFIX: &str = "rstest-replay-";

/// `rstest replay --ci`: find the run's journal artifact (narrowed by `leg`, a
/// substring of its name, when a matrix or shards uploaded several), download it under
/// `root/<run-id>/` and return the journal's path: a failing `--stress-new`
/// round's when there is one, else the main run's.
pub(crate) fn fetch_ci_journal(
    runner: &dyn crate::remote::gh::CommandRunner,
    run: &str,
    leg: Option<&str>,
    root: &Path,
) -> Result<PathBuf> {
    use crate::remote::gh;
    let run = gh::parse_run(run)?;
    let all: Vec<String> = gh::list_artifacts(runner, &run)?
        .into_iter()
        .filter(|n| n.starts_with(CI_ARTIFACT_PREFIX))
        .collect();
    let mut picked: Vec<&String> = all
        .iter()
        .filter(|n| leg.is_none_or(|l| n.contains(l)))
        .collect();
    // `shard-1` is also part of `shard-10`: a name that ends with it wins.
    if let Some(l) = leg {
        if picked.iter().any(|n| n.ends_with(l)) {
            picked.retain(|n| n.ends_with(l));
        }
    }
    let name = match picked.as_slice() {
        [one] => one.as_str(),
        [] if all.is_empty() => anyhow::bail!(
            "run {} has no {CI_ARTIFACT_PREFIX}* artifact. The journal is uploaded only \
             when tests fail in a parallel run (the rstest action's \
             upload-replay input, or the upload step in the replay guide), and \
             artifacts expire",
            run.id
        ),
        [] => anyhow::bail!(
            "no {CI_ARTIFACT_PREFIX}* artifact of run {} matches --leg {}; it has: {}",
            run.id,
            leg.unwrap_or_default(),
            all.join(", ")
        ),
        many => anyhow::bail!(
            "run {} has {} journals, one per failing matrix leg or shard; pick one with --leg \
             (any part of its name): {}",
            run.id,
            many.len(),
            many.iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    let dest = root.join(&run.id);
    gh::download_artifact(runner, &run, name, &dest)?;
    let found = [STRESS, LATEST].map(|f| dest.join(f));
    let Some(file) = found.into_iter().find(|f| f.is_file()) else {
        anyhow::bail!(
            "artifact {name} has no {LATEST} at its root (downloaded to {}); \
             replay the journal inside it with --journal <file>",
            dest.display()
        );
    };
    Ok(file)
}

/// pytest cacheprovider flags that FILTER the collection by the local cache
/// (`--lf` keeps last-failed, `--sw` skips up to the last stepwise failure).
/// Replayed from a CI journal they'd select by the developer's cache and drop
/// the very tests being reproduced. Reorder-only flags (`--ff`, `--nf`) are
/// harmless (replay maps by nodeid) and stay.
const CACHE_SELECTION_FLAGS: &[&str] = &[
    "--lf",
    "--last-failed",
    "--sw",
    "--stepwise",
    "--sw-skip",
    "--stepwise-skip",
    "--sw-reset",
    "--stepwise-reset",
];
/// Same family, taking a value (`--lfnf all` or `--lfnf=all`).
const CACHE_SELECTION_VALUED: &[&str] = &["--lfnf", "--last-failed-no-failures"];

/// `args` without the cache-driven selection flags, plus the dropped tokens
/// (for one warning).
fn strip_cache_selection(args: &[String]) -> (Vec<String>, Vec<String>) {
    let mut kept = Vec::with_capacity(args.len());
    let mut dropped = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let name = a.split_once('=').map_or(a.as_str(), |(f, _)| f);
        if CACHE_SELECTION_FLAGS.contains(&a.as_str()) {
            dropped.push(a.clone());
        } else if CACHE_SELECTION_VALUED.contains(&name) {
            dropped.push(a.clone());
            if !a.contains('=') {
                if let Some(v) = it.next() {
                    dropped.push(v.clone());
                }
            }
        } else {
            kept.push(a.clone());
        }
    }
    (kept, dropped)
}

/// Recorded args whose path part is absolute and missing here: the usual cause
/// of a replay that collects nothing (a journal from an older rstest, or a path
/// outside the project, still carries the CI machine's path).
fn missing_absolute_paths(args: &[String]) -> Vec<&str> {
    args.iter()
        .map(String::as_str)
        .filter(|a| {
            let val = match a.split_once('=') {
                Some((flag, val)) if flag.starts_with("--") => val,
                _ if a.starts_with('-') => return false,
                _ => a,
            };
            let path = crate::text::nodeid_file(val);
            let p = Path::new(path);
            p.is_absolute() && !p.exists()
        })
        .collect()
}

#[cfg(test)]
mod tests;
