//! `--quarantine` and `--auto-quarantine`: the quarantine set (file patterns
//! plus history flippers), the post-run demotion, and the exit status after it.

use std::io::Write;

use anyhow::Result;

use crate::cli::Cli;
use crate::reporting::report;
use crate::reporting::sink::Sink;
use crate::scheduling::{pool, worker};

/// Apply `--quarantine` BEFORE any output or exit-code consumer: classification,
/// counts, junit, report-json, and the sessionfinish envelope must all see the
/// demoted outcomes consistently. Inert under passthrough (no aggregate Run).
pub(super) fn apply_quarantine(
    cli: &Cli,
    quarantine: Option<&Quarantine>,
    outcome: &mut pool::PoolOutcome,
    passthrough: bool,
    sink: &mut Sink,
) -> Result<()> {
    if passthrough {
        // Only the explicit flag warns: a [tool.rstest] key would nag every -s run.
        if cli.quarantine.is_some() {
            warn_quarantine_passthrough(sink.err());
        }
        return Ok(());
    }
    let Some(q) = quarantine else {
        return Ok(());
    };
    let (matcher, auto_applied) = q.demotion_matcher(&outcome.run, sink);
    let demoted = outcome.run.quarantine(|id| matcher.is_match(id));
    if auto_applied {
        // The run's auto-quarantined tests (passing ones included), for the
        // HTML report.
        let ran: std::collections::BTreeSet<String> = q
            .auto()
            .iter()
            .filter(|id| outcome.run.tests().contains_key(*id))
            .cloned()
            .collect();
        outcome.run.auto_quarantined = ran;
    }
    outcome.exitstatus = quarantined_exit(
        outcome.exitstatus,
        !demoted.is_empty(),
        outcome.run.all_passed(),
        outcome.run.stopped_after.is_some(),
        !auto_applied,
    );
    Ok(())
}

/// The exit status once quarantined failures are demoted.
fn quarantined_exit(
    status: i32,
    demoted: bool,
    all_passed: bool,
    stopped: bool,
    over_cap: bool,
) -> i32 {
    // A session's own count skips quarantined failures, so the single-session
    // path can report 0 over the auto set's failures the demotion then keeps
    // (over its cap): those still fail the run. Any other 0 is the session's
    // own call (`pytest.exit(returncode=0)`, a plugin), kept as under pytest.
    if status == 0 && over_cap && !all_passed {
        return 1;
    }
    // pytest exit 1 = tests failed; if every failure was quarantined the run is
    // green by policy. Exit codes 2+ (usage/internal errors) are never touched.
    // A run -x / --maxfail cut short stays failed: demoted failures never
    // count toward the limit (auto ones count only past the cap, when none is
    // demoted), so a real failure tripped it.
    if demoted && status == 1 && all_passed && !stopped {
        return 0;
    }
    status
}

/// Note (to `w`) that `--quarantine` is inert under passthrough IO (-s/--pdb/--co):
/// there is no aggregate Run to demote outcomes in.
fn warn_quarantine_passthrough(w: &mut dyn Write) {
    let _ = writeln!(
        w,
        "rstest: --quarantine has no effect in passthrough mode; ignoring"
    );
}

pub(super) use crate::scheduling::orchestrator::Quarantine;

impl Quarantine {
    /// Matcher for the post-run demotion, and whether it includes the auto
    /// set. When more auto-set tests failed
    /// this run than `max_pct` percent of the run's tests (at least one),
    /// the environment is the likelier culprit: warn and demote only the
    /// file's tests, so those failures count as usual.
    pub(super) fn demotion_matcher(
        &self,
        run: &report::Run,
        sink: &mut Sink,
    ) -> (&regex::RegexSet, bool) {
        let failed = run
            .tests()
            .iter()
            .filter(|(id, e)| {
                e.any_phase_failed() && self.auto.contains(*id) && !self.file.is_match(id)
            })
            .count();
        let total = run.cap_total.unwrap_or_else(|| run.tests().len());
        let cap = crate::scheduling::orchestrator::auto_quarantine_cap(total, self.max_pct);
        if failed <= cap {
            return (&self.all, true);
        }
        sink.warn(&format!(
            "rstest: --auto-quarantine: {failed} auto-quarantined test(s) failed, over the cap \
             of {cap} ({}% of {total} tests in this run); quarantining none of them, the \
             environment looks broken (raise the cap with --auto-quarantine-max=PCT)",
            self.max_pct
        ));
        (&self.file, false)
    }

    /// The auto-quarantined nodeids (from the history; empty when off).
    pub(super) fn auto(&self) -> &std::collections::HashSet<String> {
        &self.auto
    }
}

/// The set as the workers get it; `None` when it matches nothing.
pub(super) fn worker_quarantine(q: &Quarantine) -> Option<worker::WorkerQuarantine> {
    (!q.all.is_empty()).then(|| worker::WorkerQuarantine {
        file: q.file.patterns().join("\n"),
        auto: q
            .auto
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n"),
        max_pct: q.max_pct,
    })
}

/// Build the run's [`Quarantine`], announcing the auto set on stderr (the run
/// log is the audit trail, there is no committed list). `None` when nothing
/// can be quarantined.
pub(super) fn quarantine_set(
    file: Option<&std::path::Path>,
    auto: u32,
    max_pct: u32,
    history: &mut crate::reporting::history::RunHistory,
    sink: &mut Sink,
) -> Result<Option<Quarantine>> {
    let file_patterns = match file {
        Some(p) => quarantine_patterns(p, sink)?,
        None => Vec::new(),
    };
    let ids = if auto == 0 {
        Vec::new()
    } else {
        history.get().flippers(auto)
    };
    if file.is_none() && ids.is_empty() {
        return Ok(None);
    }
    if !ids.is_empty() {
        sink.warn(&format!(
            "rstest: --auto-quarantine: {} test(s) flipped pass/fail {auto}+ times in recent history:\n  {}",
            ids.len(),
            ids.join("\n  ")
        ));
    }
    let all = file_patterns
        .iter()
        .cloned()
        .chain(ids.iter().map(|id| format!("^{}$", regex::escape(id))));
    Ok(Some(Quarantine {
        all: regex::RegexSet::new(all)?,
        file: regex::RegexSet::new(file_patterns)?,
        auto: ids.into_iter().collect(),
        max_pct,
    }))
}

/// The --quarantine file as anchored regexes: exact nodeids or `*` globs,
/// one per line, `#` comments and blanks skipped. A trailing comment
/// (whitespace then `#`, e.g. `test_a  # JIRA-1`) is stripped too.
fn quarantine_patterns(path: &std::path::Path, sink: &mut Sink) -> Result<Vec<String>> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("--quarantine: cannot read {}: {e}", path.display()))?;
    let patterns: Vec<String> = text
        .lines()
        .map(strip_quarantine_comment)
        .filter(|l| !l.is_empty())
        .map(|l| {
            format!(
                "^{}$",
                l.split('*')
                    .map(regex::escape)
                    .collect::<Vec<_>>()
                    .join(".*")
            )
        })
        .collect();
    if patterns.is_empty() {
        sink.warn(&format!(
            "rstest: --quarantine: {} lists no patterns",
            path.display()
        ));
    }
    Ok(patterns)
}

/// One quarantine line without its comment: a leading `#` blanks the line,
/// and a `#` preceded by whitespace ends the pattern. A `#` glued to the
/// nodeid (a param id like `test_a[#1]`) stays part of the pattern.
fn strip_quarantine_comment(line: &str) -> &str {
    let line = line.trim();
    if line.starts_with('#') {
        return "";
    }
    let end = line
        .char_indices()
        .find(|&(i, c)| c == '#' && line[..i].ends_with(char::is_whitespace))
        .map_or(line.len(), |(i, _)| i);
    line[..end].trim_end()
}

#[cfg(test)]
mod tests;
