//! Coverage plumbing for a `--cov` run: the covtool command, the diff-coverage
//! inputs and score, and folding unrun tests' coverage back into the index.
//! The gate that drives it is `gate_coverage` in [`super::gates`].

use std::io::Write;

use anyhow::Result;

use super::PostRun;
use crate::incremental::coverage_skip;
use crate::reporting::report;
use crate::scheduling::worker;
use crate::{cache, remote, select};

/// Build the covtool [`std::process::Command`] without spawning it. covtool
/// runs coverage.py, which loads the project's coverage plugins and config, so
/// it gets the same secret scrubbing as a test worker.
pub(super) fn covtool_command(python: &std::path::Path, args: &[String]) -> std::process::Command {
    let mut cmd = std::process::Command::new(python);
    cmd.args(["-m", "rstest_worker.covtool"])
        .args(args)
        .env("PYTHONPATH", worker::worker_pythonpath())
        // Same cache dir the Rust side reads (cache::dir()) so the index
        // lands where load_coverage_index / --cache-push look for it.
        .env("RSTEST_CACHE", cache::dir())
        // Index keys are relative to the rootdir the cache belongs to (as
        // the nodeids are), so a run from a subdirectory writes the same
        // keys as one from the root.
        .env("RSTEST_ROOTDIR", cache::base_dir())
        // Never reads stdin; inheriting it hangs on Windows under
        // `--watch`, whose `q` listener holds a blocking read on it.
        .stdin(std::process::Stdio::null());
    worker::scrub_secrets(&mut cmd);
    cmd
}

/// Whether the coverage-reporting subprocess breached (exited non-zero, e.g. a
/// missed `--cov-fail-under`). `status` is `Ok(success)` once the child exited,
/// `Err(msg)` if it never ran: a spawn error warns (to `w`) but is no breach.
pub(super) fn cov_failed(w: &mut dyn Write, status: Result<bool, String>) -> bool {
    match status {
        Ok(ok) => !ok,
        Err(e) => {
            let _ = writeln!(w, "rstest: coverage reporting failed to run: {e}");
            false
        }
    }
}

/// Decide the `--cov-diff-fail-under` outcome from covtool's scored diff
/// coverage. `pct` is the covered-added-lines percentage covtool wrote, or
/// `None` when there was no result to read (nothing scored / covtool produced
/// no output). Returns whether the gate breached and the message to warn.
fn diff_cov_gate(pct: Option<f64>, threshold: f64) -> (bool, String) {
    match pct {
        // The 1e-9 slop keeps a value that rounds to the threshold from failing.
        Some(p) if p + 1e-9 < threshold => (
            true,
            format!("rstest: --cov-diff-fail-under: diff coverage {p:.1}% is below {threshold}%"),
        ),
        Some(p) => (
            false,
            format!("rstest: --cov-diff-fail-under: diff coverage {p:.1}% meets {threshold}%"),
        ),
        None => (
            false,
            "rstest: --cov-diff-fail-under: no added executable lines to score \
             (nothing changed, or the changed files aren't under --cov)"
                .to_string(),
        ),
    }
}

/// Prepare covtool's diff-coverage inputs: on the changed-lines map, write the
/// POSIX-normalized `{path: [lines]}` to a temp file and return that path plus
/// the path covtool will score into. On a git error, warn (to `w`) and return
/// `None` so the run continues without the diff gate.
pub(super) fn build_diff_lines(
    w: &mut dyn Write,
    changed: Result<std::collections::BTreeMap<std::path::PathBuf, Vec<u32>>>,
) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    match changed {
        Ok(map) => {
            let lines_path = crate::scratch::dir().join("difflines.json");
            let out_path = crate::scratch::dir().join("diffcov.json");
            // JSON object keys are strings; POSIX-normalize the paths.
            let smap: std::collections::BTreeMap<String, Vec<u32>> = map
                .into_iter()
                .map(|(k, v)| (k.to_string_lossy().replace('\\', "/"), v))
                .collect();
            // A string-keyed map always serializes; a failed write just leaves
            // covtool nothing to score, which the gate reports without failing.
            let _ = crate::cache::write_atomic(
                &lines_path,
                &serde_json::to_vec(&smap).unwrap_or_default(),
            );
            Some((lines_path, out_path))
        }
        Err(e) => {
            let _ = writeln!(w, "rstest: --cov-diff-fail-under: {e}");
            None
        }
    }
}

/// Apply the diff-coverage gate: read covtool's scored percentage from `out_path`,
/// gate it against `threshold`, warn the verdict (to `w`), and return whether it
/// breached. A missing/unreadable result scores as `None`, which
/// `diff_cov_gate` reports without failing.
pub(super) fn apply_diff_cov_gate(
    w: &mut dyn Write,
    out_path: &std::path::Path,
    threshold: f64,
) -> bool {
    let pct = std::fs::read(out_path)
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v.get("pct").and_then(|p| p.as_f64()));
    let (breached, msg) = diff_cov_gate(pct, threshold);
    let _ = writeln!(w, "{msg}");
    breached
}

/// Copy covtool's scored result at `src` to the `--cov-diff-json` `dst`. A copy
/// failure warns (to `w`) but never gates — the run's verdict already stands.
pub(super) fn copy_diff_cov_json(w: &mut dyn Write, src: &std::path::Path, dst: &std::path::Path) {
    if let Some(parent) = dst.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(e) = std::fs::copy(src, dst) {
        let _ = writeln!(
            w,
            "rstest: could not write --cov-diff-json {}: {e}",
            dst.display()
        );
    }
}

/// Fold the prior coverage of every test this run did not execute back into
/// the index, and record the `--incremental` green set.
pub(super) fn carry_forward_coverage(
    scope: &std::path::Path,
    python: &std::path::Path,
    post: &PostRun,
    run: &report::Run,
    prev_index: &select::CoverageIndex,
    fresh_index: bool,
) {
    let PostRun {
        incremental_active,
        config,
        ..
    } = *post;
    // Fold the prior coverage of every test this run did not execute
    // (cached ones, and the rest of the suite on a subset run) back into
    // the index covtool just rewrote, so they stay skippable / selectable.
    let cached = run.cached_nodeids();
    let ran: std::collections::HashSet<String> = run
        .tests()
        .keys()
        .filter(|id| !cached.contains(*id))
        .cloned()
        .collect();
    if fresh_index || !cached.is_empty() {
        let mut new_index = remote::load_local_cov_index();
        coverage_skip::carry_forward_unrun(prev_index, &mut new_index, &ran);
        if new_index != *prev_index || fresh_index {
            coverage_skip::write_index(&new_index);
        }
    }
    if incremental_active {
        coverage_skip::record(
            scope,
            config,
            run.green_nodeids(),
            run.green_linenos(),
            &ran,
            Some(python),
            &run.inputs,
        );
    }
}

#[cfg(test)]
mod tests;
