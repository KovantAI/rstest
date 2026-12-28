//! The closing terminal output of a run ([`finalize_output`]): failures,
//! warnings, durations, the summary line and the CI-native annotations.

use std::io::{IsTerminal, Write};
use std::time::Instant;

use crate::proto;
use crate::reporting::ci::{
    buildkite_flaky_annotate, print_azure_annotations, print_github_annotations,
};
use crate::reporting::sink::Sink;
use crate::reporting::{color, flakes, progress, report, status};
use crate::scheduling::pool;

/// The bar-mode closing "Results (…s): <bar> n/n" line. Pulls the pass/fail/
/// other tallies out of `counts` the way pytest-sugar's segmented bar does
/// (fail = failed+errors+collect_errors; other = skipped+xfailed+xpassed).
fn results_bar_line(
    counts: &std::collections::BTreeMap<&'static str, u64>,
    elapsed: f64,
    palette: &color::Palette,
) -> String {
    let g = counts["passed"];
    let r = counts["failed"] + counts["errors"] + counts["collect_errors"];
    let y = counts["skipped"] + counts["xfailed"] + counts["xpassed"];
    let n = g + r + y;
    format!(
        "\nResults ({elapsed:.2}s):\n  {} {n}/{n}",
        status::summary_bar(g as usize, r as usize, y as usize, palette),
    )
}

/// TeamCity flaky service messages (to `w`), one per flaky test; nothing when no
/// test needed a rerun.
fn write_teamcity_flaky(w: &mut dyn Write, flaky: &[(String, u32)]) {
    let msgs = progress::teamcity_flaky_messages(flaky);
    if !msgs.is_empty() {
        let _ = writeln!(w, "{msgs}");
    }
}

pub(super) fn finalize_output(
    outcome: &mut pool::PoolOutcome,
    passthrough: bool,
    mode: progress::Mode,
    durations: Option<(usize, f64)>,
    very_verbose: bool,
    start: Instant,
    sink: &mut Sink,
) {
    let palette = sink.palette();
    // Loaded before this run's events are recorded, so the history
    // annotations say "before this run".
    let flake_history = flakes::load();
    // Close the `--stream-json` side channel (if any) with the same
    // `sessionfinish` envelope shape as `--output json`, in every human output
    // mode. No-op under passthrough (no aggregate run) and when no stream is
    // attached. The Json branch below writes its own copy to stdout.
    if !passthrough {
        let envelope = serde_json::json!({
            "event": "sessionfinish",
            "exitstatus": outcome.exitstatus,
            "duration": (start.elapsed().as_secs_f64() * 100.0).round() / 100.0,
            "counts": outcome.run.counts(),
        });
        sink.emit_event(envelope);
    }
    // Machine-readable stdout has no room for plugins' summary sections.
    if !passthrough && matches!(mode, progress::Mode::Json | progress::Mode::Tap) {
        for text in &outcome.run.terminal_summaries {
            let _ = writeln!(sink.err(), "{text}");
        }
    }
    if !passthrough && mode == progress::Mode::Json {
        // Pure NDJSON: close the stream with a session-finish envelope
        // (counts + duration + exit status). No human summary/failures.
        outcome.prog.finish(sink);
        let envelope = serde_json::json!({
            "event": "sessionfinish",
            "exitstatus": outcome.exitstatus,
            "duration": (start.elapsed().as_secs_f64() * 100.0).round() / 100.0,
            "counts": outcome.run.counts(),
        });
        sink.out_line(&envelope.to_string());
    } else if !passthrough && mode == progress::Mode::Pytest {
        // pytest already printed failures, warnings, durations and the summary
        // line itself. Only rstest's own additions follow.
        outcome.run.print_session_errors(sink);
        outcome.run.print_quarantined(sink, &flake_history);
        // pytest's summary counted them as failed; say what rstest did instead.
        if let Some(note) = quarantine_note(outcome.run.counts()["quarantined"]) {
            sink.out_line(&palette.yellow(&note));
        }
        outcome.run.print_failure_groups(sink);
    } else if !passthrough && mode == progress::Mode::Tap {
        // Pure TAP: close the stream with the trailing plan. Failure text
        // already rode along as `#` diagnostics; no human summary.
        // Collection errors close the stream as `not ok` points so a run
        // that collected nothing never reads as skip-all.
        outcome.prog.finish(sink);
        outcome.prog.tap_plan(sink, outcome.run.collect_errors());
    } else if !passthrough {
        outcome.prog.finish(sink);
        let wrap = match mode {
            progress::Mode::Gitlab => report::FailureWrap::GitlabSection,
            progress::Mode::Buildkite => report::FailureWrap::BuildkiteGroup,
            _ => report::FailureWrap::Plain,
        };
        // Bar mode already inlines each failure as it happens; re-printing
        // the batched block would duplicate it.
        if mode != progress::Mode::Bar {
            outcome.run.print_failures(sink, wrap);
        }
        outcome.run.print_quarantined(sink, &flake_history);
        outcome.run.print_flaky(sink, &flake_history, wrap);
        print_warnings_summary(sink.out(), &outcome.warnings, &palette);
        if let Some((dn, dmin)) = durations {
            outcome.run.print_durations(dn, dmin, very_verbose, sink);
        }
        // Plugins' own summary sections, where pytest prints them: after its
        // built-in sections, before the short test summary.
        for text in &outcome.run.terminal_summaries {
            sink.out_line(text);
        }
        // One line per shared cause, above pytest's short test summary.
        outcome.run.print_failure_groups(sink);
        // pytest prints messages whole on CI and at -vv, else trimmed to the
        // terminal (compat.running_on_ci: CI or BUILD_NUMBER non-empty).
        let on_ci = ["CI", "BUILD_NUMBER"]
            .iter()
            .any(|v| std::env::var_os(v).is_some_and(|x| !x.is_empty()));
        let msg_width = (!very_verbose && !on_ci).then(crate::reporting::status::terminal_width);
        let chars = sink.report_chars().to_string();
        outcome.run.print_short_summary(sink, &chars, msg_width);
        let warn_total: u64 = outcome.warnings.iter().map(|w| w.count).sum();
        let elapsed = start.elapsed().as_secs_f64();
        // Bar mode closes with pytest-sugar's segmented results bar above
        // the stable summary line (which tooling/CI greps, so keep it intact).
        // The bar gives its own visual break; other modes get a blank line.
        if mode == progress::Mode::Bar && std::io::stdout().is_terminal() {
            let line = results_bar_line(&outcome.run.counts(), elapsed, &palette);
            sink.out_line(&line);
        } else {
            sink.out_line("");
        }
        // pytest's -x/--maxfail banner, so a cut-short run says why.
        if let Some(n) = outcome.run.stopped_after {
            sink.out_line(&palette.red(&stopping_banner(n)));
        }
        // pytest.exit() in a test: pytest's Exit banner, with its reason.
        if let Some(exit) = &outcome.run.session_exit {
            sink.out_line(&palette.red(&exit.banner()));
        }
        let cached = outcome.run.cached_count();
        let cached_note = if cached > 0 {
            format!(" ({cached} cached)")
        } else {
            String::new()
        };
        let summary = format!(
            "{} in {elapsed:.2}s{cached_note}",
            outcome.run.summary_line_with(warn_total)
        );
        let summary = if outcome.run.all_passed() {
            palette.green(&summary)
        } else {
            palette.red(&summary)
        };
        // An interrupted run says so above its summary, as pytest does, and
        // how many selected tests never started.
        if let Some(interruption) = &outcome.run.interruption {
            sink.out_line(&palette.red(&interruption.banner()));
        }
        sink.out_line(&summary);
        // CI-native surfaces emitted from the aggregate at end-of-run. Failures
        // already rode along above, so these add each platform's flake signal
        // (GitHub/Azure annotations here; TeamCity as live service messages).
        match mode {
            progress::Mode::Github => print_github_annotations(sink, &outcome.run),
            progress::Mode::Azure => print_azure_annotations(sink, &outcome.run),
            progress::Mode::Buildkite => buildkite_flaky_annotate(sink, &outcome.run),
            progress::Mode::Teamcity => {
                let msgs = progress::teamcity_collect_error_messages(outcome.run.collect_errors());
                if !msgs.is_empty() {
                    sink.out_line(&msgs);
                }
                write_teamcity_flaky(sink.out(), &outcome.run.flaky)
            }
            _ => {}
        }
    }
}

/// pytest's `-x`/`--maxfail` stop banner (`session.shouldfail`), word for word.
fn stopping_banner(failures: u64) -> String {
    format!("!!!!!!!!!! stopping after {failures} failures !!!!!!!!!!")
}

/// Under pytest's own terminal output, the one line that reconciles pytest's
/// "N failed" with rstest not failing the run for quarantined tests.
fn quarantine_note(quarantined: u64) -> Option<String> {
    match quarantined {
        0 => None,
        1 => Some("rstest: 1 failure above is quarantined and does not fail the run".into()),
        n => Some(format!(
            "rstest: {n} failures above are quarantined and do not fail the run"
        )),
    }
}

/// Sum identical fixtures reported by multiple workers.
pub(super) fn merge_fixtures(all: Vec<proto::FixtureStat>) -> Vec<proto::FixtureStat> {
    use std::collections::BTreeMap;
    let mut merged: BTreeMap<(String, String), proto::FixtureStat> = BTreeMap::new();
    for f in all {
        merged
            .entry((f.name.clone(), f.scope.clone()))
            .and_modify(|m| {
                m.count += f.count;
                m.total += f.total;
                // A promotion candidate only if constant in EVERY worker that
                // ran it: one worker seeing a varying value vetoes the advice.
                // Workers that ran it once report `true`, so they don't veto.
                // Each worker only compares its own calls, so also require
                // every worker to have seen the same value.
                m.constant &= f.constant && m.fingerprint == f.fingerprint;
                m.repeated |= f.repeated;
                m.redundant = m.redundant.max(f.redundant);
            })
            .or_insert(f);
    }
    merged.into_values().collect()
}

/// pytest's warnings summary (`TerminalReporter.summary_warnings`): one
/// block per distinct warning text, headed by the locations that raised it
/// (each test's nodeid, or per-file counts from 10 locations on), the text
/// indented under them. Writes to `w` (stdout at the call site) so the
/// grouping is unit-testable.
fn print_warnings_summary(
    w: &mut dyn Write,
    warnings: &[proto::WarningEntry],
    palette: &color::Palette,
) {
    if warnings.is_empty() {
        return;
    }
    // Text -> locations, one per occurrence as pytest keeps one report each.
    let mut groups: std::collections::BTreeMap<String, Vec<&str>> = Default::default();
    for e in warnings {
        let text = if e.text.is_empty() {
            format!("{}:{}: {}: {}", e.filename, e.lineno, e.category, e.message)
        } else {
            e.text.clone()
        };
        let locations = groups.entry(text).or_default();
        if !e.location.is_empty() {
            locations.extend(std::iter::repeat_n(e.location.as_str(), e.count as usize));
        }
    }
    let _ = writeln!(
        w,
        "\n{}",
        palette.yellow("=========== warnings summary ===========")
    );
    for (text, locations) in &groups {
        if locations.is_empty() {
            let _ = writeln!(w, "{}", text.trim_end());
        } else {
            if locations.len() < 10 {
                for l in locations {
                    let _ = writeln!(w, "{l}");
                }
            } else {
                let mut per_file: Vec<(&str, usize)> = Vec::new();
                for l in locations {
                    let file = crate::text::nodeid_file(l);
                    match per_file.iter_mut().find(|(f, _)| *f == file) {
                        Some((_, n)) => *n += 1,
                        None => per_file.push((file, 1)),
                    }
                }
                for (file, n) in per_file {
                    let _ = writeln!(w, "{file}: {n} warning{}", if n > 1 { "s" } else { "" });
                }
            }
            let indented: Vec<String> = text.lines().map(|l| format!("  {l}")).collect();
            let _ = writeln!(w, "{}", indented.join("\n").trim_end());
        }
        let _ = writeln!(w);
    }
    let _ = writeln!(
        w,
        "{}",
        palette.yellow("-- Docs: https://docs.pytest.org/en/stable/how-to/capture-warnings.html")
    );
}

#[cfg(test)]
mod tests;
