//! `rstest --watch`: rerun on file change.
//!
//! A change set of only test files reruns exactly those; any other .py
//! change goes through import-graph selection (`select::affected_tests`),
//! full selection when affected tests can't be resolved. `q` + Enter on stdin
//! ends the session cleanly; Ctrl+C still works.

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, SystemTime};

use anyhow::Result;
use notify::{RecursiveMode, Watcher};

use crate::cli::Cli;
use crate::reporting::color::Palette;
use crate::reporting::sink::Sink;
use crate::run::execute;
use crate::{collect, config, select};

const DEBOUNCE: Duration = Duration::from_millis(300);

/// What the watch loop wakes up for: a filesystem change, or a quit request
/// read from stdin.
enum Event {
    Changed(PathBuf),
    Quit,
}

pub fn watch_loop(cli: &Cli, base_args: &[String]) -> Result<()> {
    let session_cli = with_watch_default(cli, cfg!(unix));
    let cli = &session_cli;
    let cwd = std::env::current_dir()?;
    let mut sink = Sink::stdio(Palette::detect(base_args));
    let project = config::discover(&cwd, sink.err());
    // Incremental collection: the import-graph index is rebuilt on every source
    // change to find affected tests, and its per-file import scan dominates that
    // latency on large suites. This cache, held for the watch session, lets each
    // reselection re-read only the files whose stamp moved (see
    // `select::CollectionCache`).
    let mut collect_cache = select::CollectionCache::new();

    let (tx, rx) = mpsc::channel::<Event>();
    let quit_by_q = stdin_quit_enabled(cli, base_args, stdin_is_background_tty());
    if quit_by_q {
        let quit_tx = tx.clone();
        // Detached: it blocks on stdin for the whole session and dies with the
        // process. A clean return (rather than a kill) also lets instrumented
        // builds flush their coverage profile.
        std::thread::spawn(move || listen_for_quit(std::io::stdin().lock(), &quit_tx));
    }
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let Ok(event) = res {
            for path in changed_paths(event) {
                let _ = tx.send(Event::Changed(path));
            }
        }
    })?;
    // Stamped before watching starts: anything changed earlier is not an edit
    // made during the session (see `changed_since`).
    let session_start = SystemTime::now();
    watcher.watch(&cwd, RecursiveMode::Recursive)?;

    // `--fork-pool=app` under --watch: keep one template server for the session
    // (Unix, like `=app` itself).
    #[cfg(unix)]
    if cli.fork_pool == Some(crate::scheduling::warm::ForkPool::App) {
        crate::scheduling::worker::enable_template();
    }
    let mut status = execute(cli, base_args)?;
    // Later cycles append to `--stream-json`: a reader tailing the file sees
    // each cycle end at its `rundone` event instead of the file restarting.
    let appending = Cli {
        stream_json_append: true,
        ..cli.clone()
    };
    let cli = &appending;
    loop {
        let waiting = || sink.warn(&waiting_message(quit_by_q, status));
        // Paths that don't join the change set (edits that landed mid-run,
        // directory events) still reach the graph: a created file can't be
        // found by re-statting known ones.
        let note = |paths: Vec<PathBuf>| collect_cache.note_changed(&project.rootdir, &paths);
        let Some(changed) = next_change_set(&rx, DEBOUNCE, session_start, note, waiting)? else {
            return Ok(());
        };

        // Only test files touched -> rerun just those. Source changes go
        // through the import graph; full rerun only when the graph can't
        // answer (config change etc.).
        let (args, mode) = match plan_rerun(&changed, &project, &cwd, base_args, &mut collect_cache)
        {
            Plan::Skip => {
                sink.warn("[watch] change affects no tests; waiting");
                continue;
            }
            Plan::Run { args, mode } => (args, mode),
        };

        // Interactive terminals only: TERM=dumb, NO_COLOR, --color=no and CI
        // get no escape sequences (see `Palette::live`).
        if sink.palette().live() {
            sink.out_inline("\x1b[2J\x1b[H"); // clear screen, home cursor
        }
        sink.warn(&format!(
            "[watch] {} changed; rerunning {}",
            changed
                .iter()
                .map(|p| rel(p, &cwd))
                .collect::<Vec<_>>()
                .join(", "),
            mode
        ));
        #[cfg(unix)]
        crate::scheduling::worker::drop_stale_template();
        status = execute(cli, &args)?;
    }
}

/// The paths a watcher event changed. Access events (inotify `IN_OPEN` /
/// `IN_CLOSE_*`, on by default in notify 9) are reads, not edits: pytest or a
/// worker opening `pyproject.toml` after the stale drain would otherwise
/// trigger a spurious full rerun.
fn changed_paths(event: notify::Event) -> Vec<PathBuf> {
    if event.kind.is_access() {
        return Vec::new();
    }
    event.paths
}

/// `--watch` keeps a warm template for the session by default on Unix
/// (`--fork-pool=app`): each cycle then forks workers that already imported the
/// app instead of importing it again. An explicit `--fork-pool[=core]` wins.
/// `--cov` included: the template measures its own imports. Not under an outer
/// pytest-cov, which the template refuses: there the default stays the plain
/// spawn path rather than a note every cycle.
fn with_watch_default(cli: &Cli, unix: bool) -> Cli {
    let mut cli = cli.clone();
    if cli.fork_pool.is_none() && unix && !crate::scheduling::warm::inherited_coverage() {
        cli.fork_pool = Some(crate::scheduling::warm::ForkPool::App);
    }
    cli
}

/// The between-runs prompt. Offers `q` only when the stdin listener runs:
/// elsewhere nothing reads it, and a typed `q` would sit in stdin until the
/// next run's pdb prompt or `input()` consumed it.
fn waiting_message(quit_by_q: bool, status: i32) -> String {
    let quit = if quit_by_q {
        "q + Enter or Ctrl+C"
    } else {
        "Ctrl+C"
    };
    format!("\n[watch] waiting for changes... ({quit} to quit, last exit: {status})")
}

/// Whether `q` + Enter on stdin may end the session. Not in passthrough modes
/// (`--pdb`, `--trace`, `-s`, `--debug`, ...): the worker inherits stdin there
/// and owns it (a debugger prompt, `input()`), so a listener would steal its
/// lines, and pdb's own `q` would end the whole watch session. Not from a
/// background job on a terminal (`rstest --watch &`) either: reading the tty
/// there raises SIGTTIN, which stops the whole process, watcher included.
fn stdin_quit_enabled(cli: &Cli, base_args: &[String], background_tty: bool) -> bool {
    !background_tty && !crate::session_args::needs_passthrough_io(base_args) && cli.debug.is_none()
}

/// Stdin is a terminal whose foreground process group is not ours, i.e. we
/// were started as a background job. A pipe or file (CI, `< /dev/null`, the e2e
/// gate) is never "background": reading it cannot stop the process. Checked
/// once at startup; a session later moved with Ctrl+Z + `bg` can still be
/// stopped by its pending read (bring it back with `fg`).
#[cfg(unix)]
fn stdin_is_background_tty() -> bool {
    // SAFETY: isatty/tcgetpgrp/getpgrp take no pointers and only query state;
    // tcgetpgrp returns -1 on error, which (conservatively) reads as background.
    unsafe {
        libc::isatty(libc::STDIN_FILENO) == 1
            && libc::tcgetpgrp(libc::STDIN_FILENO) != libc::getpgrp()
    }
}

/// No job-control stop on read outside Unix.
#[cfg(not(unix))]
fn stdin_is_background_tty() -> bool {
    false
}

/// Read `input` line by line and send [`Event::Quit`] on a `q` / `quit` line.
/// EOF (or a read error) just ends the listener: a watch started with stdin
/// closed or redirected from `/dev/null` (`nohup`, `< /dev/null`) must keep
/// watching, not exit on its first read.
fn listen_for_quit(input: impl BufRead, tx: &mpsc::Sender<Event>) {
    for line in input.lines() {
        let Ok(line) = line else { return };
        if matches!(line.trim(), "q" | "quit") {
            let _ = tx.send(Event::Quit);
            return;
        }
    }
}

/// One wait cycle: drain stale events, announce the wait, then block for the
/// next change set. Stale = events the run itself produced and anything queued
/// while it executed; they must not trigger a rerun (a slow run's prior-cycle
/// events, e.g. the initial collection, would coalesce with the next edit), so
/// their graph-relevant paths go to `note` instead. So do directory events
/// seen while collecting (see [`graph_dir`]), and paths not changed since
/// `since` (see [`changed_since`]): a set made only of those keeps waiting. A
/// quit typed during the run is honored, not discarded. `None` = quit.
fn next_change_set(
    rx: &mpsc::Receiver<Event>,
    debounce: Duration,
    since: SystemTime,
    mut note: impl FnMut(Vec<PathBuf>),
    on_wait: impl FnOnce(),
) -> Result<Option<Vec<PathBuf>>> {
    let (quit, stale) = drain_stale(rx);
    if quit {
        return Ok(None);
    }
    note(stale);
    on_wait();
    loop {
        let mut dirs = Vec::new();
        let Some(changed) = collect_changes(rx, debounce, &mut dirs)? else {
            return Ok(None);
        };
        let (fresh, old): (Vec<_>, Vec<_>) =
            changed.into_iter().partition(|p| changed_since(p, since));
        dirs.extend(old);
        note(dirs);
        if !fresh.is_empty() {
            return Ok(Some(fresh));
        }
    }
}

/// Whether `path` changed at or after `since`. macOS FSEvents can report
/// files written just before the watcher started, after the first run is
/// over; without this they joined the first edit's change set and widened
/// it (a test-file edit rerun as "affected tests"). Unix uses the inode
/// change time, which `mv` and `cp -p` move forward while keeping the old
/// mtime. A path that is gone counts: a deletion is a change.
fn changed_since(path: &Path, since: SystemTime) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return true;
    };
    #[cfg(unix)]
    let stamp = {
        use std::os::unix::fs::MetadataExt;
        let (secs, nanos) = (meta.ctime(), meta.ctime_nsec());
        u64::try_from(secs).ok().and_then(|s| {
            SystemTime::UNIX_EPOCH.checked_add(Duration::new(s, u32::try_from(nanos).unwrap_or(0)))
        })
    };
    #[cfg(not(unix))]
    let stamp = meta.modified().ok();
    stamp.is_none_or(|t| t >= since)
}

/// Empty the queue: whether a quit request was in it, and the paths the graph
/// should hear about (relevant files and [`graph_dir`]s).
fn drain_stale(rx: &mpsc::Receiver<Event>) -> (bool, Vec<PathBuf>) {
    let mut quit = false;
    let mut stale = Vec::new();
    while let Ok(event) = rx.try_recv() {
        match event {
            Event::Quit => quit = true,
            Event::Changed(path) if relevant(&path) || graph_dir(&path) => stale.push(path),
            Event::Changed(_) => {}
        }
    }
    (quit, stale)
}

/// A directory event the import graph must hear about: moving or copying a
/// package in (`mv`, `cp -r`) often reports only the directory, never the
/// `.py` files inside it. Not a rerun trigger on its own.
fn graph_dir(path: &Path) -> bool {
    !ignored(path) && path.is_dir()
}

/// Block for the first relevant change, sleep `debounce` to let the edit's
/// burst arrive, then drain and return the deduped, sorted set. Irrelevant
/// events (caches, non-Python) are filtered out; a change set is only returned
/// once at least one relevant path has landed. [`graph_dir`] events seen on
/// the way are pushed to `dirs`. `None` when a quit request arrives, before or
/// during the debounce window.
fn collect_changes(
    rx: &mpsc::Receiver<Event>,
    debounce: Duration,
    dirs: &mut Vec<PathBuf>,
) -> Result<Option<Vec<PathBuf>>> {
    let mut changed: Vec<PathBuf> = Vec::new();
    loop {
        // watcher thread lives as long as we do
        match rx.recv()? {
            Event::Quit => return Ok(None),
            Event::Changed(path) if relevant(&path) => {
                changed.push(path);
                break;
            }
            Event::Changed(path) if graph_dir(&path) => dirs.push(path),
            Event::Changed(_) => {}
        }
    }
    std::thread::sleep(debounce);
    while let Ok(event) = rx.try_recv() {
        match event {
            Event::Quit => return Ok(None),
            Event::Changed(path) if relevant(&path) => changed.push(path),
            Event::Changed(path) if graph_dir(&path) => dirs.push(path),
            Event::Changed(_) => {}
        }
    }
    changed.sort();
    changed.dedup();
    Ok(Some(changed))
}

/// What a change set should trigger. `Skip` = nothing runnable (deleted test
/// files only, or a source change the import graph maps to no tests).
enum Plan {
    Skip,
    Run {
        args: Vec<String>,
        mode: &'static str,
    },
}

/// Decide what to rerun for a change set. Pure over the filesystem + import
/// graph so it's testable without the watcher/executor:
/// - only test files touched -> rerun exactly those (`changed files`)
/// - a source change -> import-graph selection (`affected tests`)
/// - graph can't answer (config/non-Python change) -> `full selection`
fn plan_rerun(
    changed: &[PathBuf],
    project: &config::ProjectConfig,
    cwd: &Path,
    base_args: &[String],
    collect_cache: &mut select::CollectionCache,
) -> Plan {
    let only_tests = changed.iter().all(|p| collect::is_test_file(p, project));
    if only_tests {
        // Bypasses the graph, so tell it: a new or re-importing test file must
        // be in the index the next source edit is selected from.
        collect_cache.note_changed(&project.rootdir, changed);
        let mut args: Vec<String> = changed
            .iter()
            .filter(|p| p.exists())
            .map(|p| rel(p, cwd))
            .collect();
        if args.is_empty() {
            return Plan::Skip; // deleted test files only - nothing to run
        }
        args.extend(flags_only(base_args));
        return Plan::Run {
            args,
            mode: "changed files",
        };
    }
    match select::affected_tests_cached(&project.rootdir, project, changed, false, collect_cache) {
        Ok(select::Selection::Tests(tests)) if tests.is_empty() => Plan::Skip,
        Ok(select::Selection::Tests(tests)) => {
            // Rootdir-relative: re-anchor at the cwd pytest runs in.
            let mut args = select::targets_as_args(&project.rootdir, cwd, &tests);
            args.extend(flags_only(base_args));
            Plan::Run {
                args,
                mode: "affected tests",
            }
        }
        _ => Plan::Run {
            args: base_args.to_vec(),
            mode: "full selection",
        },
    }
}

/// Worth a rerun? Python sources and config files; never caches/VCS/venvs.
fn relevant(path: &Path) -> bool {
    if ignored(path) {
        return false;
    }
    match path.extension().and_then(|e| e.to_str()) {
        Some("py") => true,
        Some("toml" | "ini" | "cfg") => path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| crate::config::CONFIG_NAMES.contains(&n)),
        _ => false,
    }
}

/// Under a VCS, cache, or virtualenv directory: never watched.
fn ignored(path: &Path) -> bool {
    path.components().any(|c| {
        matches!(
            c.as_os_str().to_str().unwrap_or(""),
            ".git"
                | "__pycache__"
                | ".pytest_cache"
                | ".rstest_cache"
                | ".venv"
                | ".gate-venv"
                | "node_modules"
                | "target"
        )
    })
}

/// The user's non-path args (flags and their values), for targeted reruns.
fn flags_only(args: &[String]) -> Vec<String> {
    crate::session_args::without_path_args(args)
}

fn rel(path: &Path, cwd: &Path) -> String {
    path.strip_prefix(cwd).unwrap_or(path).display().to_string()
}

#[cfg(test)]
mod tests;
