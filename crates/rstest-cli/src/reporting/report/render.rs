//! Terminal rendering for a [`Run`]: the `print_*` blocks that write the
//! flaky / quarantined / durations / failures sections to stdout. Split from the
//! data model in [`super`] so recording/accounting stays free of presentation.
//! A child module, so it still reaches `Run`'s private fields.

use super::{FailureWrap, Run, TbStyle, TestEntry};
use crate::reporting::sink::Sink;

impl Run {
    pub fn print_flaky(
        &self,
        sink: &mut Sink,
        history: &std::collections::HashMap<String, crate::reporting::flakes::FlakeStats>,
        wrap: FailureWrap,
    ) {
        if self.flaky.is_empty() {
            return;
        }
        let header = sink
            .palette()
            .yellow("=========== flaky tests (passed after rerun) ===========");
        // GitLab has no per-line warning command; fold the whole flaky block
        // into one collapsed section so it's tucked away but greppable - the
        // CI-native analogue of GitHub's `::warning` flaky annotations.
        let gitlab = wrap == FailureWrap::GitlabSection;
        let id = format!("rstest_flaky_{}", std::process::id());
        if gitlab {
            sink.out_line(&format!(
                "\n\x1b[0Ksection_start:{}:{id}[collapsed=true]\r\x1b[0K{header}",
                crate::time::now_epoch_secs()
            ));
        } else {
            sink.out_line(&format!("\n{header}"));
        }
        for (nodeid, attempts) in &self.flaky {
            let past = history
                .get(nodeid)
                .filter(|h| h.flaky + h.failed > 0)
                .map(|h| format!("; flaked {}x before, failed {}x", h.flaky, h.failed))
                .unwrap_or_default();
            sink.out_line(&format!(
                "  {nodeid}  ({attempts} rerun{}{past})",
                if *attempts > 1 { "s" } else { "" }
            ));
        }
        if gitlab {
            sink.out_line(&format!(
                "\x1b[0Ksection_end:{}:{id}\r\x1b[0K",
                crate::time::now_epoch_secs()
            ));
        }
    }

    /// The quarantined-failures section: visible (with tracebacks - a
    /// quarantined test still needs fixing), never fatal.
    pub fn print_quarantined(
        &self,
        sink: &mut Sink,
        history: &std::collections::HashMap<String, crate::reporting::flakes::FlakeStats>,
    ) {
        let quarantined: Vec<(&String, &TestEntry)> =
            self.tests.iter().filter(|(_, e)| e.quarantined).collect();
        if quarantined.is_empty() {
            return;
        }
        let palette = sink.palette();
        sink.out_line(&format!(
            "\n{}",
            palette.yellow("=========== quarantined failures (known-flaky, non-fatal) ===========")
        ));
        for (nodeid, entry) in quarantined {
            let past = history
                .get(nodeid)
                .filter(|h| h.flaky + h.failed > 0)
                .map(|h| format!("  (flaked {}x, failed {}x before)", h.flaky, h.failed))
                .unwrap_or_default();
            sink.out_line(&format!(
                "\n{}{past}",
                palette.yellow(&format!("--- QUARANTINED {nodeid} ---"))
            ));
            if let Some(repr) = entry
                .longrepr
                .as_ref()
                .filter(|_| sink.tb_style() != TbStyle::No)
            {
                sink.out_line(repr);
            }
        }
    }

    /// pytest's "slowest N durations" block (terminal summary_durations):
    /// every phase, sorted slowest first; below `min` hidden unless `vv`,
    /// with pytest's hidden-count note. `n == 0` means all.
    pub fn print_durations(&self, n: usize, min: f64, vv: bool, sink: &mut Sink) {
        if !self.track_phase_durations {
            return;
        }
        let mut rows: Vec<&(f64, String, String)> = self.phase_durations.iter().collect();
        rows.sort_by(|a, b| b.0.total_cmp(&a.0));
        if n > 0 {
            rows.truncate(n);
        }
        let header = if n > 0 {
            format!("=========== slowest {n} durations ===========")
        } else {
            "=========== slowest durations ===========".to_string()
        };
        sink.out_line(&format!("\n{}", sink.palette().yellow(&header)));
        let mut hidden = 0usize;
        for (duration, when, nodeid) in rows {
            if !vv && *duration < min {
                hidden += 1;
                continue;
            }
            sink.out_line(&format!("{duration:.2}s {when:<8} {nodeid}"));
        }
        if hidden > 0 {
            // pytest's exact wording - tooling greps for it.
            sink.out_line(&format!(
                "\n({hidden} durations < {min}s hidden.  Use -vv to show these durations.)"
            ));
        }
    }

    /// Errors that escaped the worker's whole pytest session (`<session: X>`,
    /// e.g. a warning raised at unconfigure under `filterwarnings = error`).
    /// They land after pytest's own summary, so in pytest-output mode nothing
    /// else shows them; plain pytest dumps the same traceback to stderr.
    pub fn print_session_errors(&self, sink: &mut Sink) {
        let palette = sink.palette();
        for (nodeid, longrepr) in &self.collect_errors {
            if nodeid.starts_with("<session: ") {
                sink.out_line(&format!(
                    "\n{}",
                    palette.bold_red(&format!("--- ERROR {nodeid} ---"))
                ));
                sink.out_line(longrepr.trim_end());
            }
        }
    }

    /// The "failures by cause" block: failures sharing an exception, message
    /// and project frame, one entry per group (see [`Run::failure_groups`]),
    /// so a broken dependency failing dozens of tests reads as one cause.
    /// Nothing when no two failures share a cause.
    pub fn print_failure_groups(&self, sink: &mut Sink) {
        const SHOWN: usize = 5;
        let groups = self.failure_groups();
        if groups.is_empty() {
            return;
        }
        let palette = sink.palette();
        sink.out_line(&format!(
            "\n{}",
            palette.bold_red("=========== failures by cause ===========")
        ));
        for g in &groups {
            let cause = if g.message.is_empty() {
                g.exception.clone()
            } else {
                format!("{}: {}", g.exception, g.message)
            };
            sink.out_line(&format!("{} tests: {cause}", g.count));
            if let Some(at) = &g.at {
                sink.out_line(&format!("  at {at}"));
            }
            for id in g.nodeids.iter().take(SHOWN) {
                sink.out_line(&format!("    {id}"));
            }
            if g.count > SHOWN {
                sink.out_line(&palette.dim(&format!("    ... and {} more", g.count - SHOWN)));
            }
        }
    }

    /// The failures block, with each failure optionally wrapped in a CI
    /// log-folding construct so the job UI collapses tracebacks per test.
    /// `--tb=no` prints nothing (pytest drops its FAILURES and ERRORS
    /// sections); `--tb=line` prints pytest's headerless form: the failure
    /// text, its captured output, then the `path:line: message` crash line
    /// the worker appended to the text. Headers name the phase as pytest
    /// does: `FAILED` for a test, `ERROR at setup of` / `ERROR at teardown
    /// of` for a fixture error, `ERROR collecting` for a collection error.
    pub fn print_failures(&self, sink: &mut Sink, wrap: FailureWrap) {
        let palette = sink.palette();
        let tb = sink.tb_style();
        if tb == TbStyle::No {
            return;
        }
        // `header` is the whole headline, e.g. `FAILED [gw0] a.py::t`.
        let open = |header: &str, idx: usize| -> String {
            match wrap {
                FailureWrap::Plain => {
                    format!("\n{}", palette.bold_red(&format!("--- {header} ---")))
                }
                FailureWrap::GitlabSection => {
                    // Section ids must be unique within the job log; the
                    // pid keeps concurrent monorepo children (whose output
                    // the parent reprints) from colliding.
                    let id = format!("rstest_fail_{}_{idx}", std::process::id());
                    format!(
                        "\n\x1b[0Ksection_start:{}:{id}[collapsed=true]\r\x1b[0K{}",
                        crate::time::now_epoch_secs(),
                        palette.bold_red(&format!("--- {header} ---"))
                    )
                }
                // The `+++` group header IS the headline in the Buildkite log
                // UI - no extra dashes.
                FailureWrap::BuildkiteGroup => {
                    format!("\n+++ {}", palette.bold_red(header))
                }
            }
        };
        let close = |idx: usize| -> Option<String> {
            (wrap == FailureWrap::GitlabSection).then(|| {
                let id = format!("rstest_fail_{}_{idx}", std::process::id());
                format!(
                    "\x1b[0Ksection_end:{}:{id}\r\x1b[0K",
                    crate::time::now_epoch_secs()
                )
            })
        };
        let mut idx = 0usize;
        for f in &self.failures {
            let (nodeid, longrepr) = (&f.nodeid, &f.longrepr);
            // Quarantined failures print in their own section instead.
            if self.tests.get(nodeid).is_some_and(|e| e.quarantined) {
                continue;
            }
            let attribution = f.worker.map(|w| format!("[gw{w}] ")).unwrap_or_default();
            let label = match f.when.as_str() {
                "setup" => "ERROR at setup of",
                "teardown" => "ERROR at teardown of",
                _ => "FAILED",
            };
            // Only a call-phase failure carries the crash line (pytest's
            // FAILURES section); setup/teardown errors keep their header,
            // as in pytest's ERRORS section.
            let line_form = tb == TbStyle::Line && f.when == "call";
            let (body, crash) = if line_form {
                match longrepr.rsplit_once('\n') {
                    Some((body, crash)) => (body, Some(crash)),
                    None => ("", Some(longrepr.as_str())),
                }
            } else {
                (longrepr.as_str(), None)
            };
            if !line_form || wrap != FailureWrap::Plain {
                // A failed subtest is named as pytest's head_line: `t (i=1)`.
                let desc = f.subtest_desc.as_deref().map(|d| format!(" {d}"));
                let desc = desc.unwrap_or_default();
                sink.out_line(&open(&format!("{label} {attribution}{nodeid}{desc}"), idx));
            } else if idx == 0 {
                // The blank line a header would have opened with.
                sink.out_line("");
            }
            if !body.is_empty() || crash.is_none() {
                sink.out_line(body);
            }
            for (name, content) in &f.sections {
                sink.out_line(&format!(
                    "{}\n{}",
                    palette.yellow(&format!("--------- {name} ---------")),
                    content.trim_end()
                ));
            }
            if let Some(crash) = crash {
                sink.out_line(crash);
            }
            if let Some(c) = close(idx) {
                sink.out_line(&c);
            }
            idx += 1;
        }
        for (nodeid, longrepr) in &self.collect_errors {
            // Synthetic `<...>` entries are orchestrator notes, not modules.
            let header = if nodeid.starts_with('<') {
                format!("ERROR {nodeid}")
            } else {
                format!("ERROR collecting {nodeid}")
            };
            sink.out_line(&open(&header, idx));
            sink.out_line(longrepr);
            if let Some(c) = close(idx) {
                sink.out_line(&c);
            }
            idx += 1;
        }
    }

    /// pytest's "short test summary info" block, driven by the resolved `-r`
    /// chars: one line per report in the chars' order (`FAILED`, `ERROR`,
    /// `PASSED`, `XFAIL`, `XPASS`, folded `SKIPPED [N]`). `msg_width` trims
    /// each failure message to its first line within that many columns, as
    /// pytest does off CI; `None` prints it whole (CI, `-vv`). Tests are
    /// listed in file and line order, so a parallel run prints a stable list.
    pub fn print_short_summary(&self, sink: &mut Sink, chars: &str, msg_width: Option<usize>) {
        let palette = sink.palette();
        let order = |nodeid: &str| {
            let file = crate::text::nodeid_file(nodeid);
            let line = self.tests.get(nodeid).and_then(|e| e.lineno);
            (file.to_string(), line, nodeid.to_string())
        };
        let mut failures: Vec<&super::Failure> = self
            .failures
            .iter()
            .filter(|f| !self.tests.get(&f.nodeid).is_some_and(|e| e.quarantined))
            .collect();
        failures.sort_by_cached_key(|f| order(&f.nodeid));
        let mut tests: Vec<(&String, &TestEntry)> =
            self.tests.iter().filter(|(_, e)| !e.cached).collect();
        tests.sort_by_cached_key(|(id, _)| order(id));

        let mut lines: Vec<String> = Vec::new();
        let node = |nodeid: &str| node_markup(palette, nodeid);
        let with_message = |word: String, nodeid: &str, msg: Option<&str>| -> String {
            let line = format!("{word} {}", node(nodeid));
            let Some(msg) = msg else { return line };
            match msg_width {
                None => format!("{line} - {msg}"),
                Some(width) => {
                    // pytest measures the marked-up line: with color on, the
                    // escapes make its wcswidth -1, so the message gets the
                    // full width plus one column, as pytest gives it.
                    let used = wcswidth(&line).map_or(-1, |w| w as isize);
                    match trim_message(msg, width as isize - used) {
                        Some(msg) => format!("{line} - {msg}"),
                        None => line,
                    }
                }
            }
        };
        for c in chars.chars() {
            match c {
                'f' | 'E' => {
                    if c == 'E' {
                        for (path, _) in &self.collect_errors {
                            lines.push(format!("{} {path}", palette.red("ERROR")));
                        }
                    }
                    for f in failures.iter().filter(|f| (f.when == "call") == (c == 'f')) {
                        // pytest's word for a failed subtest carries its
                        // description: `SUBFAILED(i=1)`.
                        let word = match (&f.subtest_desc, c) {
                            (Some(d), 'f') => format!("SUBFAILED{d}"),
                            (_, 'f') => "FAILED".to_string(),
                            _ => "ERROR".to_string(),
                        };
                        let word = word.as_str();
                        let msg = f
                            .crash
                            .as_deref()
                            .or_else(|| f.longrepr.lines().find(|l| !l.trim().is_empty()));
                        lines.push(with_message(palette.red(word), &f.nodeid, msg));
                    }
                }
                'p' => {
                    for (id, e) in &tests {
                        if !e.wasxfail && e.call.as_deref() == Some("passed") {
                            lines.push(format!("{} {}", palette.green("PASSED"), node(id)));
                        }
                    }
                }
                'x' | 'X' => {
                    let word = if c == 'x' { "XFAIL" } else { "XPASS" };
                    for (id, e) in &tests {
                        let skipped = e.setup.as_deref() == Some("skipped")
                            || e.call.as_deref() == Some("skipped");
                        let passed = e.call.as_deref() == Some("passed");
                        if e.wasxfail && (if c == 'x' { skipped } else { passed }) {
                            let mut line = format!("{} {}", palette.yellow(word), node(id));
                            if let Some(reason) = &e.xfail_reason {
                                line.push_str(&format!(" - {reason}"));
                            }
                            lines.push(line);
                        }
                    }
                }
                's' => {
                    // pytest folds skips sharing a location and reason.
                    // (path, line, reason, count), in first-seen order.
                    let mut folds = Vec::new();
                    for (_, e) in &tests {
                        let Some((path, line)) = &e.skip_location else {
                            continue;
                        };
                        let reason = e.skip_reason.as_deref().unwrap_or("");
                        match folds
                            .iter_mut()
                            .find(|(p, l, r, _)| *p == path && *l == line && *r == reason)
                        {
                            Some((_, _, _, n)) => *n += 1,
                            None => folds.push((path, line, reason, 1)),
                        }
                    }
                    for (path, line, reason, n) in folds {
                        let reason = reason.strip_prefix("Skipped: ").unwrap_or(reason);
                        let word = palette.yellow("SKIPPED");
                        lines.push(match line {
                            Some(l) => format!("{word} [{n}] {path}:{l}: {reason}"),
                            None => format!("{word} [{n}] {path}: {reason}"),
                        });
                    }
                }
                _ => {}
            }
        }
        if lines.is_empty() {
            return;
        }
        sink.out_line(&format!(
            "\n{}",
            palette.yellow("=========== short test summary info ===========")
        ));
        for line in lines {
            sink.out_line(&line);
        }
    }
}

/// pytest's `_get_node_id_with_markup`: the part after the file, bold.
fn node_markup(palette: crate::reporting::color::Palette, nodeid: &str) -> String {
    match nodeid.split_once("::") {
        Some((path, rest)) => format!("{path}::{}", palette.bold(rest)),
        None => nodeid.to_string(),
    }
}

/// pytest's `_pytest._io.wcwidth.wcswidth`: terminal columns, `None` (its
/// -1) when `s` holds a control char, an ANSI escape included. pytest NFC-
/// normalizes first; combining marks are zero-wide either way.
pub(crate) fn wcswidth(s: &str) -> Option<usize> {
    use unicode_width::UnicodeWidthChar;
    s.chars()
        .map(|c| match c as u32 {
            0x20..=0x7e => Some(1),
            0 | 0x200b..=0x200f | 0x2028..=0x202e | 0x2060..=0x2063 => Some(0),
            _ if c.is_control() => None,
            _ => Some(c.width().unwrap_or(0)),
        })
        .sum()
}

/// pytest's `_format_trimmed(" - {}", msg, available)`: the message's first
/// line, ellipsized to fit after the ` - ` separator; `None` when not even
/// the ellipsis fits. A message with no width (control chars) is never
/// trimmed, as in pytest. Also serves `" ({})"`, the same 3 columns.
pub(crate) fn trim_message(msg: &str, available: isize) -> Option<String> {
    let first = msg.lines().next().unwrap_or("");
    const SEP: isize = 3; // " - " or " ()"
    const ELLIPSIS: &str = "...";
    if SEP + ELLIPSIS.len() as isize > available {
        return None;
    }
    let fits = |s: &str, room: isize| wcswidth(s).is_none_or(|w| SEP + w as isize <= room);
    if fits(first, available) {
        return Some(first.to_string());
    }
    // pytest slices `available - 3` chars, then drops chars until it fits.
    let room = available - ELLIPSIS.len() as isize;
    let mut keep: String = first.chars().take(room as usize).collect();
    while !fits(&keep, room) {
        keep.pop();
    }
    Some(format!("{keep}{ELLIPSIS}"))
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests;
