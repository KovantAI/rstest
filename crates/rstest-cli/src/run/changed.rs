//! `--changed` / `--since-green`: the diff base, and the args narrowed to the
//! tests it affects.

use std::ops::ControlFlow;

use anyhow::Result;

use crate::cli::Cli;
use crate::reporting::sink::Sink;
use crate::{config, select};

/// Resolve the effective `--changed` base rev: the flag's value, or `HEAD` when
/// `--changed-strict` implies it, run through git rev resolution. `None` = no
/// changed-selection requested.
pub(crate) fn resolve_changed_base(cli: &Cli, sink: &mut Sink) -> Result<Option<String>> {
    cli.changed
        .clone()
        .or_else(|| cli.changed_strict.then(|| "HEAD".to_string()))
        .map(|rev| select::resolve_base_rev("--changed", &rev, sink))
        .transpose()
}

/// `HEAD` means "diff the working tree" (no explicit rev); any other rev is the
/// diff base. The git-diff helpers take `Option<&str>` with that convention.
pub(crate) fn head_to_none(rev: &str) -> Option<&str> {
    (rev != "HEAD").then_some(rev)
}

/// `--changed`/`--since-green` selection: resolve the effective diff base
/// (`--since-green`'s last-green baseline overrides the `--changed-strict` HEAD
/// implication), then narrow `args` to the affected test targets.
/// `ControlFlow::Continue(args)` carries the narrowed (or unchanged) args on;
/// `ControlFlow::Break(code)` means nothing is affected — the caller returns
/// `code` as the process exit status (advancing the green baseline first under
/// `--since-green`), so the single `process::exit` stays in `main`.
/// `changed_base` ([`resolve_changed_base`]) and `since_green`/`head`/`env_fp`
/// are computed by the caller (they outlive selection: the base feeds the
/// diff-coverage gate, the rest the post-run green-baseline record).
pub(super) fn apply_selection(
    cli: &Cli,
    mut args: Vec<String>,
    changed_base: Option<String>,
    since_green: bool,
    head: &Option<String>,
    env_fp: &str,
    sink: &mut Sink,
) -> Result<ControlFlow<i32, Vec<String>>> {
    let mut effective_changed = changed_base;
    if since_green {
        // --since-green owns the diff base: its last-green baseline drives
        // selection, OVERRIDING the "HEAD" base that --changed-strict would
        // otherwise imply (changed_strict is a gating modifier here, not a base;
        // an explicit --changed is already excluded by `since_green`). No
        // baseline yet -> a full run to establish one.
        match crate::incremental::baseline(&std::env::current_dir()?, env_fp) {
            Some(sha) => {
                sink.warn(&format!(
                    "rstest: --since-green: selecting changes since last green run ({})",
                    &sha[..sha.len().min(12)]
                ));
                effective_changed = Some(sha);
            }
            None => {
                sink.warn(
                    "rstest: --since-green: no prior green run recorded; \
                     running everything to establish the baseline",
                );
                effective_changed = None;
            }
        }
    }
    if let Some(rev) = &effective_changed {
        let rev = head_to_none(rev);
        let cwd = std::env::current_dir()?;
        let mut project = config::discover(&cwd, sink.err());
        // With no config file, discover() falls back to the cwd, which from a
        // subdirectory (`cd q && rstest --changed ../tests`) limits the diff
        // to that subtree. Use pytest's rootdir for the args instead, the one
        // the cache is anchored at.
        if project.inifile.is_none() {
            project.rootdir = crate::cache::base_dir();
            // Run from below the repo with no config (`cd tests && rstest
            // --changed`), pytest's rootdir is that subdirectory too and a
            // change outside it is invisible. Say so rather than report a
            // quiet "no tests affected".
            let below_toplevel = select::git_toplevel(&project.rootdir)
                .and_then(|top| crate::cache::relative_to(&project.rootdir, &top))
                .is_some_and(|rel| !rel.as_os_str().is_empty());
            if below_toplevel {
                sink.warn(&format!(
                    "rstest: --changed: no pytest config file, so the rootdir is {} and \
                     changes outside it are not seen; add a pytest.ini or pyproject.toml \
                     at the project root",
                    project.rootdir.display()
                ));
            }
        }
        // Coverage-aware selection: uses the line->test index when it is warm
        // (any --cov-context=test run writes it), else falls back per-file to
        // import-graph reachability, so --changed only ever gets tighter.
        // Paths are rootdir-relative and cover the whole project, whichever
        // subdirectory rstest was started from.
        let changes = select::changed_line_ranges(&project.rootdir, rev)?;
        // Coverage-map health, for the "of K mapped" ratio and the cold-map hint.
        let mapped = select::mapped_test_count(&project.rootdir);
        let selection = select::affected_with_coverage(
            &project.rootdir,
            &project,
            &changes,
            cli.changed_strict,
            rev,
        );
        let mut selection = selection?;
        if since_green {
            let failed = crate::incremental::baseline_quarantined(&cwd, env_fp);
            add_quarantined(&mut selection, &failed, &project.rootdir, sink);
        }
        // One-line nudge when the map is cold BUT a source (non-test) .py file
        // changed — exactly the case where a warm map would have selected fewer
        // tests than the import graph is about to. Silent when coverage wouldn't
        // help (test-only / config / non-Python changes), so it never nags a
        // user who doesn't run coverage - including when such a change forces
        // a full run alongside a source edit (the graph isn't used then).
        if mapped.is_none()
            && !matches!(selection, select::Selection::FullRun(_))
            && changes.keys().any(|f| {
                f.extension().and_then(|e| e.to_str()) == Some("py")
                    && !crate::collect::is_test_file(&project.rootdir.join(f), &project)
                    // A warm map routes conftest.py to the graph too.
                    && f.file_name().and_then(|n| n.to_str()) != Some("conftest.py")
            })
        {
            sink.warn(
                "rstest: --changed is using the import graph (no coverage map). A prior \
                 `--cov --cov-context=test` run enables coverage-precise selection \
                 (usually fewer tests).",
            );
        }
        match selection {
            select::Selection::FullRun(reason) => {
                sink.warn(&format!(
                    "rstest: --changed falling back to full run ({reason})"
                ));
            }
            select::Selection::Tests(tests) if tests.is_empty() => {
                match mapped {
                    // Keep the cold-map wording as the prefix: scripts grep for it.
                    Some(m) => sink.out_line(&format!(
                        "rstest: no tests affected by {} changed file(s) (0 of {m} mapped)",
                        changes.len()
                    )),
                    None => sink.out_line(&format!(
                        "rstest: no tests affected by {} changed file(s)",
                        changes.len()
                    )),
                }
                // Nothing affected since the last green run is itself a green
                // outcome: advance the baseline to HEAD so unrelated commits
                // don't force a re-run next time. Clean tree only: uncommitted
                // edits can mask a red HEAD (a local revert of a bad commit
                // diffs as "nothing changed" against the old baseline).
                if since_green {
                    if let Some(h) = &head {
                        if !crate::incremental::record_green_if_clean(
                            &cwd,
                            &cli.run_outputs(),
                            h,
                            env_fp,
                            &[],
                        ) {
                            sink.warn(crate::incremental::DIRTY_TREE_NOTICE);
                        }
                    }
                }
                // Strict gating still wins on the exit code: it needs to
                // DISTINGUISH "ran nothing" from "everything passed" (pytest's
                // nothing-collected code), even under --since-green. Break with
                // the sentinel; main owns the actual process::exit.
                return Ok(ControlFlow::Break(if cli.changed_strict { 5 } else { 0 }));
            }
            select::Selection::Tests(tests) => {
                // With a warm map, report the savings ratio (affected of mapped);
                // cold, just the affected-target count. Only `file::test` targets
                // came from the map, so they alone are "of K mapped"; whole-file
                // targets (graph fallback, changed test files) are counted apart.
                match mapped {
                    Some(m) => {
                        let from_map = tests
                            .iter()
                            .filter(|t| t.to_string_lossy().contains("::"))
                            .count();
                        let files = tests.len() - from_map;
                        let extra = if files > 0 {
                            format!(" + {files} whole-file target(s)")
                        } else {
                            String::new()
                        };
                        sink.warn(&format!(
                            "rstest: {} changed file(s) -> {from_map} of {m} mapped test(s) \
                             affected{extra}",
                            changes.len(),
                        ));
                    }
                    None => sink.warn(&format!(
                        "rstest: {} changed file(s) -> {} affected test target(s)",
                        changes.len(),
                        tests.len()
                    )),
                }
                let mut selected = select::targets_as_args(&project.rootdir, &cwd, &tests);
                // Keep the user's flags; drop any explicit path args in
                // favor of the selection.
                selected.extend(crate::session_args::without_path_args(&args));
                args = selected;
            }
        }
    }
    Ok(ControlFlow::Continue(args))
}

/// Add the files of the tests that `failed` under quarantine in the baseline
/// run. That run exited 0 and moved the baseline past the change that broke
/// them, so the diff alone would drop them while they are still red. Whole
/// files: a test renamed since would be a usage error as a nodeid.
fn add_quarantined(
    selection: &mut select::Selection,
    failed: &[String],
    rootdir: &std::path::Path,
    sink: &mut Sink,
) {
    let select::Selection::Tests(tests) = selection else {
        return; // a full run has them
    };
    let files: std::collections::BTreeSet<&str> = failed
        .iter()
        .map(|id| crate::text::nodeid_file(id))
        .filter(|f| rootdir.join(f).is_file())
        .collect();
    if files.is_empty() {
        return;
    }
    sink.warn(&format!(
        "rstest: --since-green: also running {} file(s) with quarantined failures in the last \
         green run",
        files.len()
    ));
    tests.retain(|t| !files.contains(crate::text::nodeid_file(&t.to_string_lossy())));
    tests.extend(files.into_iter().map(std::path::PathBuf::from));
}

#[cfg(test)]
mod tests;
