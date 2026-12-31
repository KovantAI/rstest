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
    let entries = match file {
        Some(p) => {
            let today = (crate::time::now_epoch_secs() / 86_400) as i64;
            read_quarantine(p, today, sink)?
        }
        None => FileEntries::default(),
    };
    let mut ids = if auto == 0 {
        Vec::new()
    } else {
        history.get().flippers(auto)
    };
    // An expired entry's failures count again: a flapping test must not go
    // straight from the file to the auto set.
    let expired = entry_set(&entries.expired)?;
    ids.retain(|id| !expired.is_match(id));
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
    let file = entry_set(&entries.active)?;
    let all = file
        .patterns()
        .iter()
        .cloned()
        .chain(ids.iter().map(|id| format!("^{}$", regex::escape(id))));
    Ok(Some(Quarantine {
        all: regex::RegexSet::new(all)?,
        file,
        entries: entries.active,
        auto: ids.into_iter().collect(),
        max_pct,
    }))
}

/// The `--quarantine` file, split by expiry.
#[derive(Default)]
struct FileEntries {
    /// Entries in force, as written (no comment or `until=`).
    active: Vec<String>,
    /// Entries past their `until=` date.
    expired: Vec<String>,
}

/// Read the --quarantine file: exact nodeids or `*` globs, one per line, `#`
/// comments and blanks skipped. A trailing comment (whitespace then `#`, e.g.
/// `test_a  # JIRA-1`) is stripped too. An entry may end in
/// `until=YYYY-MM-DD`, the last day (UTC) it applies; `today` is in days
/// since the epoch.
fn read_quarantine(path: &std::path::Path, today: i64, sink: &mut Sink) -> Result<FileEntries> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("--quarantine: cannot read {}: {e}", path.display()))?;
    let mut entries = FileEntries::default();
    let mut expired = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = strip_quarantine_comment(line);
        if line.is_empty() {
            continue;
        }
        let Some((pattern, date)) = split_until(line) else {
            entries.active.push(line.to_string());
            continue;
        };
        let Some(until) = parse_date(date) else {
            anyhow::bail!(
                "--quarantine: {}:{}: invalid date in until={date} (expected until=YYYY-MM-DD)",
                path.display(),
                i + 1
            );
        };
        if today > until {
            entries.expired.push(pattern.to_string());
            expired.push(line);
        } else {
            entries.active.push(pattern.to_string());
        }
    }
    if !expired.is_empty() {
        sink.warn(&format!(
            "rstest: --quarantine: {} expired {} in {}, failures count again (fix the test and \
             remove the entry, or move its date):\n  {}",
            expired.len(),
            if expired.len() == 1 {
                "entry"
            } else {
                "entries"
            },
            path.display(),
            expired.join("\n  ")
        ));
    } else if entries.active.is_empty() {
        sink.warn(&format!(
            "rstest: --quarantine: {} lists no patterns",
            path.display()
        ));
    }
    Ok(entries)
}

/// Entries (exact nodeids or `*` globs) as anchored regexes, in order.
fn entry_set(entries: &[String]) -> Result<regex::RegexSet> {
    Ok(regex::RegexSet::new(entries.iter().map(|e| {
        format!(
            "^{}$",
            e.split('*')
                .map(regex::escape)
                .collect::<Vec<_>>()
                .join(".*")
        )
    }))?)
}

/// Split a trailing `until=DATE` off an entry. A last word ending in `]` is
/// the tail of a param id with spaces (`test_a[wait until=5]`), not a date.
fn split_until(line: &str) -> Option<(&str, &str)> {
    let (pattern, last) = line.rsplit_once(char::is_whitespace)?;
    let date = last.strip_prefix("until=")?;
    (!date.ends_with(']')).then(|| (pattern.trim_end(), date))
}

/// `YYYY-MM-DD` as days since the epoch; `None` when it is no such date.
fn parse_date(s: &str) -> Option<i64> {
    let parsed: toml::value::Datetime = s.parse().ok()?;
    let date = parsed.date.filter(|_| parsed.time.is_none())?;
    Some(crate::time::epoch_day(
        date.year.into(),
        date.month.into(),
        date.day.into(),
    ))
}

/// Warn about `--quarantine` entries that match no test, when this run saw
/// every test there is: anywhere else an entry's test may just not have run.
pub(super) fn warn_unmatched(
    q: &Quarantine,
    ctx: super::GateCtx,
    outcome: &pool::PoolOutcome,
    sink: &mut Sink,
) {
    let run = &outcome.run;
    if q.entries.is_empty()
        || ctx.post.replay
        // The root's list is shared by every project; each sees only its own tests.
        || std::env::var_os("RSTEST_MONO_PROJECT").is_some_and(|p| !p.is_empty())
        // Tests that exist but never reported (an `-m` in addopts, a module
        // skipped or broken at collection).
        || run.deselected > 0
        || run.collect_skips > 0
        || !run.collect_errors().is_empty()
        || !super::record::covers_selection(ctx, outcome)
        || !super::record::whole_suite(ctx, run)
    {
        return;
    }
    let unmatched = unmatched_entries(q, run.tests().keys());
    if !unmatched.is_empty() {
        sink.warn(&format!(
            "rstest: --quarantine: {} {} no test (renamed or deleted? remove from the file):\n  {}",
            unmatched.len(),
            if unmatched.len() == 1 {
                "entry matches"
            } else {
                "entries match"
            },
            unmatched.join("\n  ")
        ));
    }
}

/// The file's entries that match none of `ids`, in file order.
fn unmatched_entries<'a>(q: &'a Quarantine, ids: impl Iterator<Item = &'a String>) -> Vec<&'a str> {
    let mut unmatched: std::collections::BTreeSet<usize> = (0..q.entries.len()).collect();
    for id in ids {
        for i in q.file.matches(id) {
            unmatched.remove(&i);
        }
    }
    unmatched.iter().map(|&i| q.entries[i].as_str()).collect()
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
