//! Doctor output surfaces: the terminal report, the GitHub-flavored markdown
//! job summary, and the CI summary sinks (GitHub step summary, Buildkite
//! annotation). All read-only over a `DoctorReport`.

use super::drift::{Drift, DriftFixture, DriftTest};
use super::waste::{CoverageWaste, WasteTest};
use super::{
    DoctorReport, FileEntry, FixtureEntry, FixtureGrouping, GateTest, GroupEntry, Leak,
    NetworkAccess, NetworkTest, ParallelEfficiency, ParallelFloor, TimeoutAdvice, TimeoutOverride,
    WaitBound, WaitTest, WorkerLoad,
};
use crate::reporting::absorbed::AbsorbedWait;
use crate::reporting::sink::Sink;
use crate::text::plural;

/// The tuning hint a fixture hotspot warrants, from its scope + run profile.
/// The threshold ladder lived verbatim in both the terminal and markdown
/// renderers; classify once here, let each surface word it (the wordings
/// differ, so this returns the category, not the text).
enum FixtureAdvice {
    /// A function-scoped fixture that returned the same immutable value every
    /// call, with no per-test teardown or narrower-scoped inputs: a likely
    /// session-scope candidate that saves real time.
    PromoteScope,
    /// A function-scoped fixture that ran often and cost real time, but whose
    /// value we did not verify constant (heuristic only).
    WidenScope,
    /// A session fixture that ran more than once (once per worker).
    SessionPerWorker,
    None,
}

/// Candidates saving less than this are noise (e.g. a cheap constant that
/// ran a handful of times); the JSON still carries them.
const MIN_PROMOTION_SAVING_SECONDS: f64 = 0.01;

fn is_promotion_candidate(f: &FixtureEntry) -> bool {
    f.constant && f.projected_saving_seconds >= MIN_PROMOTION_SAVING_SECONDS
}

fn fixture_advice(f: &FixtureEntry) -> FixtureAdvice {
    if is_promotion_candidate(f) {
        FixtureAdvice::PromoteScope
    } else if f.scope == "function" && f.count >= 20 && f.total_seconds >= 1.0 {
        FixtureAdvice::WidenScope
    } else if f.scope == "session" && f.count > 1 {
        FixtureAdvice::SessionPerWorker
    } else {
        FixtureAdvice::None
    }
}

/// Fixtures worth a hotspot row: at least 0.5s of setup and teardown in
/// total, first 8.
fn hotspot_fixtures(r: &DoctorReport) -> Vec<&FixtureEntry> {
    r.fixtures
        .iter()
        .filter(|f| f.total_seconds + f.teardown_seconds >= 0.5)
        .take(8)
        .collect()
}

/// Verified value-constant fixtures, biggest projected saving first; listed
/// even below the hotspot threshold.
fn promotion_candidates(r: &DoctorReport) -> Vec<&FixtureEntry> {
    let mut candidates: Vec<&FixtureEntry> = r
        .fixtures
        .iter()
        .filter(|f| is_promotion_candidate(f))
        .collect();
    candidates.sort_by(|a, b| {
        b.projected_saving_seconds
            .total_cmp(&a.projected_saving_seconds)
    });
    candidates
}

/// A list cut to the rows a section shows, and how many of `total` it leaves
/// out (`... and N more`). Both surfaces render the same cut.
struct Cut<'a, T> {
    rows: Vec<&'a T>,
    more: usize,
}

fn cut<'a, T: 'a>(
    items: impl IntoIterator<Item = &'a T>,
    limit: usize,
    total: usize,
) -> Cut<'a, T> {
    let rows: Vec<&T> = items.into_iter().take(limit).collect();
    let more = total.saturating_sub(rows.len());
    Cut { rows, more }
}

/// One doctor section with its rows already cut: what to show and in which
/// order is decided once, in [`sections`]; [`render`] and
/// [`render_markdown`] only word it.
enum Section<'a> {
    WaitBound(&'a WaitBound, Cut<'a, WaitTest>),
    ParallelFloor(&'a ParallelFloor, Cut<'a, GateTest>),
    Efficiency(&'a ParallelEfficiency, Cut<'a, WorkerLoad>),
    Hotspots(Vec<&'a FixtureEntry>),
    Promotions(Cut<'a, FixtureEntry>),
    SlowestFiles(Cut<'a, FileEntry>),
    CoverageWaste(&'a CoverageWaste, Cut<'a, WasteTest>),
    Grouping(&'a FixtureGrouping, Cut<'a, GroupEntry>),
    Timeouts(&'a TimeoutAdvice, Cut<'a, TimeoutOverride>),
    Drift(&'a Drift, Cut<'a, DriftTest>, Cut<'a, DriftFixture>),
    AbsorbedWaits(Cut<'a, AbsorbedWait>),
    Network(&'a NetworkAccess, Cut<'a, NetworkTest>),
    Leaks(Cut<'a, Leak>),
    XLeaked(Cut<'a, Leak>),
}

/// Rows a list section shows before its `... and N more` line.
const ROWS: usize = 8;
/// Leak and absorbed-wait rows shown.
const ROWS_LONG: usize = 10;
/// Gate tests and slowest files shown (no count of the rest).
const ROWS_SHORT: usize = 5;

/// The sections a report shows, in order (after the header lines).
fn sections(r: &DoctorReport) -> Vec<Section<'_>> {
    let mut out = Vec::new();
    if let Some(w) = &r.wait_bound {
        out.push(Section::WaitBound(w, cut(&w.tests, ROWS, w.tests.len())));
    }
    if let Some(p) = &r.parallel_floor {
        out.push(Section::ParallelFloor(p, cut(&p.gate_tests, ROWS_SHORT, 0)));
    }
    if let Some(pe) = &r.parallel_efficiency {
        let busy = &pe.workers_busy;
        out.push(Section::Efficiency(pe, cut(busy, ROWS, busy.len())));
    }
    let hotspots = hotspot_fixtures(r);
    if !hotspots.is_empty() {
        out.push(Section::Hotspots(hotspots));
    }
    let candidates = promotion_candidates(r);
    if !candidates.is_empty() {
        out.push(Section::Promotions(cut(candidates, ROWS, 0)));
    }
    out.push(Section::SlowestFiles(cut(&r.slowest_files, ROWS_SHORT, 0)));
    if let Some(cw) = &r.coverage_waste {
        out.push(Section::CoverageWaste(
            cw,
            cut(&cw.tests, ROWS, cw.redundant_tests),
        ));
    }
    if let Some(g) = &r.fixture_grouping {
        out.push(Section::Grouping(g, cut(&g.groups, ROWS, g.groups.len())));
    }
    if let Some(t) = &r.timeouts {
        out.push(Section::Timeouts(
            t,
            cut(&t.overrides, usize::MAX, t.override_count),
        ));
    }
    if let Some(d) = &r.drift {
        out.push(Section::Drift(
            d,
            cut(&d.tests, usize::MAX, d.drifting_tests),
            cut(&d.fixtures, usize::MAX, d.drifting_fixtures),
        ));
    }
    if !r.absorbed_waits.is_empty() {
        let w = &r.absorbed_waits;
        out.push(Section::AbsorbedWaits(cut(w, ROWS_LONG, w.len())));
    }
    if let Some(n) = &r.network {
        out.push(Section::Network(
            n,
            cut(&n.tests, usize::MAX, n.tests_with_network),
        ));
    }
    let (xleaked, leaks) = split_leaks(&r.leaks);
    if !leaks.is_empty() {
        let total = leaks.len();
        out.push(Section::Leaks(cut(leaks, ROWS_LONG, total)));
    }
    if !xleaked.is_empty() {
        let total = xleaked.len();
        out.push(Section::XLeaked(cut(xleaked, ROWS_LONG, total)));
    }
    out
}

/// The doctor analysis as GitHub-flavored markdown, shaped for a job
/// summary: same sections as the terminal report, tables instead of
/// aligned columns.
#[expect(clippy::too_many_lines, reason = "one match arm per report section")]
pub fn render_markdown(r: &DoctorReport) -> String {
    use std::fmt::Write;

    let mut md = String::from("## rstest doctor\n\n");
    if r.tests == 0 {
        md.push_str("No timing data collected.\n");
        return md;
    }
    let _ = writeln!(
        md,
        "**{} tests** — test time {:.1}s (wall {:.1}s, {})\n",
        r.tests,
        r.test_time_seconds,
        r.wall_seconds,
        workers_label(r.workers)
    );
    if let Some(line) = startup_line(r) {
        let _ = writeln!(md, "{line}\n");
    }

    for section in sections(r) {
        match section {
            Section::WaitBound(w, c) => {
                let _ = writeln!(
                    md,
                    "**Wait-bound:** {:.0}% of test time ({:.1}s) is waiting, not \
                     computing (sleeps / IO / timeouts).\n",
                    w.wait_pct, w.wait_seconds
                );
                if !c.rows.is_empty() {
                    md.push_str("| Waiting | Duration | Test |\n|---:|---:|---|\n");
                    for t in c.rows {
                        let _ = writeln!(
                            md,
                            "| {:.2}s | {:.2}s | `{}` |",
                            t.wait, t.duration, t.nodeid
                        );
                    }
                    md_more(&mut md, c.more);
                    md.push('\n');
                }
            }
            Section::ParallelFloor(p, c) => {
                let _ = writeln!(
                    md,
                    "**Parallel floor:** the longest test ({:.1}s) exceeds the ideal \
                     per-worker share ({:.1}s at `-n {}`); no worker count can finish \
                     faster than its longest test.\n",
                    p.longest_seconds, p.ideal_share_seconds, r.workers
                );
                if !c.rows.is_empty() {
                    md.push_str("| Duration | Gate test |\n|---:|---|\n");
                    for t in c.rows {
                        let _ = writeln!(md, "| {:.2}s | `{}` |", t.duration, t.nodeid);
                    }
                    md.push('\n');
                }
            }
            Section::Efficiency(pe, c) => {
                let _ = writeln!(
                    md,
                    "**Parallel efficiency:** {:.1}× realized of {}× possible ({:.0}%). \
                     Long pole {:.1}s; {:.0}% load imbalance between busiest and idlest \
                     worker.\n",
                    pe.realized_speedup,
                    pe.ideal_speedup,
                    pe.efficiency_pct,
                    pe.long_pole_seconds,
                    pe.imbalance_pct
                );
                if !c.rows.is_empty() {
                    md.push_str("| Worker | Busy | Tests |\n|---|---:|---:|\n");
                    for w in c.rows {
                        let _ = writeln!(
                            md,
                            "| `{}` | {:.2}s | {} |",
                            w.worker, w.busy_seconds, w.tests
                        );
                    }
                    md_more(&mut md, c.more);
                    md.push('\n');
                }
            }
            Section::Hotspots(fixtures) => {
                let _ = writeln!(md, "### Fixture hotspots ({})\n", fixture_time_label(r));
                md.push_str(
                    "| Fixture | Scope | Runs | Setup | Teardown | |\n|---|---|---:|---:|---:|---|\n",
                );
                for f in fixtures {
                    let advice = match fixture_advice(f) {
                        FixtureAdvice::PromoteScope => format!(
                            "same value every call; promote to `scope=\"session\"` to save ~{:.2}s",
                            f.projected_saving_seconds
                        ),
                        FixtureAdvice::WidenScope => {
                            "ran many times; widen scope if value is reusable".to_string()
                        }
                        FixtureAdvice::SessionPerWorker => {
                            "session fixture ran once per worker; must be safe to duplicate"
                                .to_string()
                        }
                        FixtureAdvice::None => String::new(),
                    };
                    let _ = writeln!(
                        md,
                        "| `{}` | {} | {} | {:.1}s | {:.1}s | {advice} |",
                        f.name, f.scope, f.count, f.total_seconds, f.teardown_seconds
                    );
                }
                md.push('\n');
            }
            Section::Promotions(c) => {
                md.push_str("### Scope-promotion candidates\n\n");
                md.push_str(
                    "> Function-scoped fixtures that produced the same value on every call. \
                     Promoting to `scope=\"session\"` skips the redundant re-setups \
                     (check the fixture body for side effects first).\n\n",
                );
                md.push_str("| Fixture | Runs | Projected saving |\n|---|---:|---:|\n");
                for f in c.rows {
                    let _ = writeln!(
                        md,
                        "| `{}` | {} | ~{:.2}s |",
                        f.name, f.count, f.projected_saving_seconds
                    );
                }
                md.push('\n');
            }
            Section::SlowestFiles(c) => {
                if c.rows.is_empty() {
                    continue;
                }
                md.push_str("### Slowest files\n\n| File | Time | Share |\n|---|---:|---:|\n");
                for f in c.rows {
                    let _ = writeln!(
                        md,
                        "| `{}` | {:.2}s | {:.0}% |",
                        f.file, f.total_seconds, f.pct
                    );
                }
            }
            Section::CoverageWaste(cw, c) => {
                let _ = writeln!(
                    md,
                    "### Coverage waste\n\n> {:.1}s across {} slow test(s) that cover no \
                     line another test doesn't also cover (delete/merge candidates).\n",
                    cw.wasted_seconds, cw.redundant_tests
                );
                md.push_str("| Duration | Lines | Shared with | Test |\n|---:|---:|---:|---|\n");
                for t in c.rows {
                    let _ = writeln!(
                        md,
                        "| {:.2}s | {} | {} | `{}` |",
                        t.duration, t.covered_lines, t.also_covered_by, t.nodeid
                    );
                }
                md_more(&mut md, c.more);
                md.push('\n');
            }
            Section::Grouping(g, c) => {
                let _ = writeln!(
                    md,
                    "### Fixture grouping\n\n> ~{:.2}s of module/class fixture setup saved: \
                     `--dist load` kept each of these on one worker instead of spreading it \
                     over chunks.\n",
                    g.saved_seconds
                );
                md.push_str(
                    "| Saved | Setups | If chunked | Each | Tests | Scope |\n\
                     |---:|---:|---:|---:|---:|---|\n",
                );
                for e in c.rows {
                    let _ = writeln!(
                        md,
                        "| ~{:.2}s | {} | ~{} | {:.2}s | {} | `{}` |",
                        e.saved_seconds,
                        e.setups,
                        e.chunked_setups,
                        e.setup_seconds,
                        e.tests,
                        e.scope
                    );
                }
                md_more(&mut md, c.more);
                md.push('\n');
            }
            Section::Timeouts(t, c) => {
                let _ = writeln!(
                    md,
                    "### Timeouts\n\n> `--timeout {}` covers {} of the {} test(s) with 5+ \
                     recorded passing runs{} (a test's limit: 3x its slowest run, at least +1s).\n",
                    t.suite_timeout,
                    t.tests_judged - t.override_count - t.marker_covered,
                    t.tests_judged,
                    marker_covered_note(t)
                );
                if !c.rows.is_empty() {
                    md.push_str("| Timeout | Slowest | Runs | Test |\n|---:|---:|---:|---|\n");
                    for o in c.rows {
                        let _ = writeln!(
                            md,
                            "| `@pytest.mark.timeout({})`{} | {:.2}s | {} | `{}` |",
                            o.timeout,
                            current_note(o),
                            o.slowest_seconds,
                            o.runs,
                            o.nodeid
                        );
                    }
                    md_more(&mut md, c.more);
                    md.push('\n');
                }
            }
            Section::Drift(d, tests, fixtures) => {
                let _ = writeln!(
                    md,
                    "### Duration drift\n\n> {} test(s) whose median call time, and {} \
                     fixture(s) whose time per setup, rose across their recorded runs, in \
                     steps too small for `--durations-regress`.\n",
                    d.drifting_tests, d.drifting_fixtures
                );
                if !tests.rows.is_empty() {
                    md.push_str(
                        "| Older | Middle | Newer | Runs | Test |\n|---:|---:|---:|---:|---|\n",
                    );
                    for t in tests.rows {
                        let _ = writeln!(
                            md,
                            "| {:.2}s | {:.2}s | {:.2}s | {} | `{}` |",
                            t.older_median, t.middle_median, t.newer_median, t.runs, t.nodeid
                        );
                    }
                    md_more(&mut md, tests.more);
                    md.push('\n');
                }
                if !fixtures.rows.is_empty() {
                    md.push_str(
                        "| Older | Middle | Newer | Runs | Fixture (per setup) |\n\
                         |---:|---:|---:|---:|---|\n",
                    );
                    for f in fixtures.rows {
                        let _ = writeln!(
                            md,
                            "| {:.2}s | {:.2}s | {:.2}s | {} | `{}` ({}) |",
                            f.older_median,
                            f.middle_median,
                            f.newer_median,
                            f.runs,
                            f.fixture,
                            f.scope
                        );
                    }
                    md_more(&mut md, fixtures.more);
                    md.push('\n');
                }
            }
            Section::AbsorbedWaits(c) => {
                md.push_str(
                    "### Absorbed waits\n\n> A test that leaves work running when it ends (a \
                     request a test server keeps serving, a thread holding a lock) makes a \
                     later test on its worker wait it out, and that wait is recorded as that \
                     test's time.\n\n",
                );
                md.push_str("| Lump | Runs | Test | Absorbed by |\n|---:|---:|---|---|\n");
                for w in c.rows {
                    let by: Vec<String> = w.absorbed_by.iter().map(|v| format!("`{v}`")).collect();
                    let _ = writeln!(
                        md,
                        "| ~{:.2}s | {} of {} | `{}` | {} |",
                        w.lump_seconds,
                        w.runs,
                        w.of_runs,
                        w.culprit,
                        by.join(", ")
                    );
                }
                md_more(&mut md, c.more);
                md.push('\n');
            }
            Section::Network(n, c) => {
                let _ = writeln!(
                    md,
                    "### Network access\n\n> {} test(s) opened outbound connections (outside \
                     loopback and `network-allow`). To fail them, use pytest-socket: \
                     `--allow-hosts=127.0.0.1,...`.\n",
                    n.tests_with_network
                );
                md.push_str("| Test | Destinations |\n|---|---|\n");
                for t in c.rows {
                    let _ = writeln!(md, "| `{}` | {} |", t.nodeid, t.destinations.join(", "));
                }
                md_more(&mut md, c.more);
                md.push('\n');
            }
            Section::Leaks(c) => {
                md.push_str(
                    "### Resource leaks\n\n> Threads/fds a test created that are still open \
                     after its teardown.\n\n",
                );
                md.push_str("| Leaked | Test |\n|---|---|\n");
                for l in c.rows {
                    let _ = writeln!(md, "| {} | `{}` |", leak_delta(l), l.label());
                }
                md_more(&mut md, c.more);
            }
            Section::XLeaked(c) => {
                md.push_str(
                    "\n### Expected leaks (xleaked)\n\n> Leaks an xfail, `@pytest.mark.xleak` \
                     or `xleak` pattern explains; `--fail-on-leak` does not fail on them.\n\n",
                );
                md.push_str("| Leaked | Test | Why |\n|---|---|---|\n");
                for l in c.rows {
                    let why = l.allowed.as_deref().unwrap_or_default();
                    let _ = writeln!(md, "| {} | `{}` | {why} |", leak_delta(l), l.nodeid);
                }
                md_more(&mut md, c.more);
            }
        }
    }
    md
}

/// `(expected, unexpected)` leaks: the doctor lists them apart.
fn split_leaks(leaks: &[Leak]) -> (Vec<&Leak>, Vec<&Leak>) {
    leaks.iter().partition(|l| l.allowed.is_some())
}

/// After a markdown table cut short: count the rows left out, as the
/// terminal report does.
fn md_more(md: &mut String, more: usize) {
    if more > 0 {
        md.push_str(&format!("\n... and {more} more\n"));
    }
}

/// After a terminal list cut short: `{indent}... and N more{what}`.
fn term_more(sink: &mut Sink, indent: &str, more: usize, what: &str) {
    if more > 0 {
        sink.out_line(&format!("{indent}... and {more} more{what}"));
    }
}

pub fn write_markdown(path: &std::path::Path, report: &DoctorReport) -> anyhow::Result<()> {
    crate::reporting::write_output(path, render_markdown(report))
}

/// Publish the markdown report to the CI's job-summary surface, if any:
/// GitHub Actions appends to `$GITHUB_STEP_SUMMARY`, Buildkite pipes to
/// `buildkite-agent annotate`. Others: use `--doctor-md` as an artifact.
pub fn append_ci_summary(sink: &mut Sink, report: &DoctorReport) {
    // GitHub Actions: append to the step-summary file. Best-effort, like the
    // Buildkite branch: the summary is cosmetic, and an unwritable path (act,
    // container jobs that don't mount the runner's file dir) must not turn a
    // green run red or stop the report files that are written after this.
    if let Some(path) = std::env::var("GITHUB_STEP_SUMMARY")
        .ok()
        .filter(|p| !p.is_empty())
    {
        use std::io::Write;
        let res = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&path)
            .and_then(|mut f| f.write_all(render_markdown(report).as_bytes()));
        if let Err(e) = res {
            sink.warn(&format!(
                "rstest: skipping the GitHub job summary (GITHUB_STEP_SUMMARY={path}: {e})"
            ));
        }
        return;
    }
    // Buildkite: pipe the markdown to the agent as an info annotation.
    // Best-effort - a missing/failing agent must not fail the test run.
    if std::env::var("BUILDKITE")
        .ok()
        .filter(|v| !v.is_empty())
        .is_some()
    {
        buildkite_annotate(sink, &render_markdown(report));
    }
}

/// Feed markdown to `buildkite-agent annotate` over stdin. Swallows all
/// errors (logging to stderr) - see `append_ci_summary`.
fn buildkite_annotate(sink: &mut Sink, md: &str) {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let child = Command::new("buildkite-agent")
        .args(["annotate", "--style", "info", "--context", "rstest-doctor"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            sink.warn(&format!(
                "rstest: skipping Buildkite annotation (buildkite-agent: {e})"
            ));
            return;
        }
    };
    if let Some(stdin) = child.stdin.take() {
        let mut stdin = stdin;
        let _ = stdin.write_all(md.as_bytes());
    }
    if let Err(e) = child.wait() {
        sink.warn(&format!("rstest: buildkite-agent annotate failed: {e}"));
    }
}

/// One-line pool-startup summary, or None when there's nothing to say (no pool
/// spawned, i.e. single-worker). When startup is a notable share of wall on a
/// multi-worker run, append the `--fork-pool` hint (Unix): that's exactly the
/// tax the fork-prewarm path cuts.
fn startup_line(r: &DoctorReport) -> Option<String> {
    if r.startup_seconds <= 0.0 {
        return None;
    }
    let pct = 100.0 * r.startup_seconds / r.wall_seconds.max(f64::EPSILON);
    let mut line = format!(
        "startup: {:.2}s spawning {} workers ({:.0}% of wall)",
        r.startup_seconds, r.workers, pct
    );
    // Advisory only when it matters and isn't already on: a real chunk of a
    // short multi-worker run, on Unix, without --fork-pool.
    if cfg!(unix) && !r.fork_prewarm && r.workers > 1 && pct >= 15.0 && r.startup_seconds >= 0.1 {
        line.push_str(" — try --fork-pool to prewarm the pool");
    }
    if let Some(w) = &r.warm {
        line.push_str(&format!(
            "; warm template: {} modules ({} denied, {:.1}s import)",
            w.modules, w.denied, w.seconds
        ));
    }
    Some(line)
}

#[expect(clippy::too_many_lines, reason = "one match arm per report section")]
pub fn render(sink: &mut Sink, r: &DoctorReport) {
    if r.tests == 0 {
        sink.out_line("\n== rstest doctor: no timing data collected ==");
        return;
    }
    sink.out_line("\n================== rstest doctor ==================");
    sink.out_line(&format!(
        "{} tests, {:.1}s test time (wall {:.1}s, {})",
        r.tests,
        r.test_time_seconds,
        r.wall_seconds,
        workers_label(r.workers)
    ));

    if let Some(line) = startup_line(r) {
        sink.out_line(&line);
    }

    for section in sections(r) {
        match section {
            Section::WaitBound(w, c) => {
                sink.out_line(&format!(
                    "\nWAIT-BOUND: {:.0}% of test time ({:.1}s) is waiting, \
                     not computing (sleeps / IO / timeouts).",
                    w.wait_pct, w.wait_seconds
                ));
                for t in c.rows {
                    sink.out_line(&format!(
                        "  {:7.2}s waiting of {:7.2}s  {}",
                        t.wait, t.duration, t.nodeid
                    ));
                }
                term_more(sink, "  ", c.more, "");
            }
            Section::ParallelFloor(p, c) => {
                sink.out_line(&format!(
                    "\nPARALLEL FLOOR: the longest test ({:.1}s) exceeds the ideal \
                     per-worker share ({:.1}s at -n {});\nno worker count can finish \
                     faster than its longest test. Gate tests:",
                    p.longest_seconds, p.ideal_share_seconds, r.workers
                ));
                for t in c.rows {
                    sink.out_line(&format!("  {:7.2}s  {}", t.duration, t.nodeid));
                }
            }
            Section::Efficiency(pe, c) => {
                sink.out_line(&format!(
                    "\nPARALLEL EFFICIENCY: {:.1}x realized of {}x possible ({:.0}%).",
                    pe.realized_speedup, pe.ideal_speedup, pe.efficiency_pct
                ));
                sink.out_line(&format!(
                    "  long pole: {:.1}s (no worker count finishes faster)",
                    pe.long_pole_seconds
                ));
                sink.out_line("  worker load (busy time):");
                for w in c.rows {
                    sink.out_line(&format!(
                        "    {:<8} {:7.2}s ({} tests)",
                        w.worker, w.busy_seconds, w.tests
                    ));
                }
                term_more(sink, "    ", c.more, "");
                sink.out_line(&format!(
                    "  imbalance: {:.0}% between busiest and idlest worker",
                    pe.imbalance_pct
                ));
            }
            Section::Hotspots(fixtures) => {
                sink.out_line(&format!("\nFIXTURE HOTSPOTS ({}):", fixture_time_label(r)));
                for f in fixtures {
                    let advice = match fixture_advice(f) {
                        FixtureAdvice::PromoteScope => format!(
                            "  <- same value every call; promote to scope=\"session\" to save ~{:.2}s",
                            f.projected_saving_seconds
                        ),
                        FixtureAdvice::WidenScope => {
                            "  <- ran many times; widen scope if value is reusable".to_string()
                        }
                        FixtureAdvice::SessionPerWorker => {
                            "  <- session fixture ran once PER WORKER; must be safe to duplicate (DBs, servers, ports)".to_string()
                        }
                        FixtureAdvice::None => String::new(),
                    };
                    let teardown = if f.teardown_seconds >= 0.01 {
                        format!(" (+{:.2}s teardown)", f.teardown_seconds)
                    } else {
                        String::new()
                    };
                    sink.out_line(&format!(
                        "  {:7.2}s {:6}x  scope={:<8} {}{teardown}{advice}",
                        f.total_seconds, f.count, f.scope, f.name
                    ));
                }
            }
            Section::Promotions(c) => {
                sink.out_line(
                    "\nSCOPE-PROMOTION CANDIDATES (same value every call; promote to session scope):",
                );
                for f in c.rows {
                    sink.out_line(&format!(
                        "  ~{:6.2}s saved  {:6}x  {}  <- @pytest.fixture(scope=\"session\")",
                        f.projected_saving_seconds, f.count, f.name
                    ));
                }
                sink.out_line("  (check the fixture body for side effects before promoting)");
            }
            Section::SlowestFiles(c) => {
                sink.out_line("\nSLOWEST FILES:");
                for f in c.rows {
                    sink.out_line(&format!(
                        "  {:7.2}s ({:4.1}%)  {}",
                        f.total_seconds, f.pct, f.file
                    ));
                }
            }
            Section::CoverageWaste(cw, c) => {
                sink.out_line(&format!(
                    "\nCOVERAGE WASTE: {:.1}s across {} slow test(s) that cover no line \
                     another test doesn't also cover (delete/merge candidates):",
                    cw.wasted_seconds, cw.redundant_tests
                ));
                for t in c.rows {
                    sink.out_line(&format!(
                        "  {:7.2}s  {} line(s), all shared with {} other test(s)  {}",
                        t.duration, t.covered_lines, t.also_covered_by, t.nodeid
                    ));
                }
                term_more(sink, "  ", c.more, "");
            }
            Section::Grouping(g, c) => {
                sink.out_line(&format!(
                    "\nFIXTURE GROUPING (~{:.2}s of setup saved by keeping costly modules/classes \
                     on one worker):",
                    g.saved_seconds
                ));
                for e in c.rows {
                    sink.out_line(&format!(
                        "  ~{:6.2}s saved  set up {}x, ~{}x if chunked ({:.2}s each)  {} tests  {}",
                        e.saved_seconds,
                        e.setups,
                        e.chunked_setups,
                        e.setup_seconds,
                        e.tests,
                        e.scope
                    ));
                }
                term_more(sink, "  ", c.more, "");
            }
            Section::Timeouts(t, c) => {
                sink.out_line(&format!(
                    "\nTIMEOUTS (a test's limit: 3x its slowest recorded passing run, at least +1s):\n  \
                     --timeout {} covers {} of the {} test(s) with 5+ recorded runs{}",
                    t.suite_timeout,
                    t.tests_judged - t.override_count - t.marker_covered,
                    t.tests_judged,
                    marker_covered_note(t)
                ));
                if !c.rows.is_empty() {
                    sink.out_line("  these need their own limit:");
                    for o in c.rows {
                        sink.out_line(&format!(
                            "  {:4}s  slowest {:.2}s of {} runs  {}  <- @pytest.mark.timeout({}){}",
                            o.timeout,
                            o.slowest_seconds,
                            o.runs,
                            o.nodeid,
                            o.timeout,
                            current_note(o)
                        ));
                    }
                    term_more(sink, "  ", c.more, "");
                }
            }
            Section::Drift(d, tests, fixtures) => {
                sink.out_line(&format!(
                    "\nDURATION DRIFT ({} test(s) and {} fixture(s) creeping slower across their \
                     recorded runs; median of the older, middle and newer third):",
                    d.drifting_tests, d.drifting_fixtures
                ));
                for t in tests.rows {
                    sink.out_line(&format!(
                        "  {:6.2}s -> {:6.2}s -> {:6.2}s  ({} runs)  {}",
                        t.older_median, t.middle_median, t.newer_median, t.runs, t.nodeid
                    ));
                }
                term_more(sink, "  ", tests.more, "");
                for f in fixtures.rows {
                    sink.out_line(&format!(
                        "  {:6.2}s -> {:6.2}s -> {:6.2}s  ({} runs)  fixture {} ({}, per setup)",
                        f.older_median, f.middle_median, f.newer_median, f.runs, f.fixture, f.scope
                    ));
                }
                term_more(sink, "  ", fixtures.more, " fixture(s)");
                sink.out_line(
                    "  each step is too small for --durations-regress; `rstest explain <nodeid>` \
                     shows the runs",
                );
            }
            Section::AbsorbedWaits(c) => {
                sink.out_line(
                    "\nABSORBED WAITS (a test leaves work running when it ends; a later test on its \
                     worker waits it out, and that wait is recorded as that test's time):",
                );
                for w in c.rows {
                    sink.out_line(&format!(
                        "  ~{:6.2}s  {} of {} runs  {}  -> absorbed by {}",
                        w.lump_seconds,
                        w.runs,
                        w.of_runs,
                        w.culprit,
                        w.absorbed_by.join(", ")
                    ));
                }
                term_more(sink, "  ", c.more, "");
                sink.out_line(
                    "  finish or cancel that work in the test's teardown (or give its server a \
                     short timeout); until then the next test's duration is not its own",
                );
            }
            Section::Network(n, c) => {
                sink.out_line(&format!(
                    "\nNETWORK ACCESS ({} test(s) opened outbound connections, outside loopback \
                     and network-allow):",
                    n.tests_with_network
                ));
                for t in c.rows {
                    sink.out_line(&format!("  {}  -> {}", t.nodeid, t.destinations.join(", ")));
                }
                term_more(sink, "  ", c.more, "");
                sink.out_line(
                    "  hidden network calls flake and hit rate limits: mock them, or allow the host \
                     in [tool.rstest] network-allow; to fail them, use pytest-socket \
                     (-- --allow-hosts=127.0.0.1,...)",
                );
            }
            Section::Leaks(c) => {
                sink.out_line(
                    "\nRESOURCE LEAKS (threads/fds a test created, still open after its teardown):",
                );
                for l in c.rows {
                    sink.out_line(&format!("  {}  {}", leak_delta(l), l.label()));
                }
                term_more(sink, "  ", c.more, "");
                sink.out_line(
                    "  a test opened a thread/fd it never released; leaked state can flake \
                     later tests (reset it, or close in teardown; to contain it meanwhile, \
                     @pytest.mark.isolated runs the test in a forked process).",
                );
            }
            Section::XLeaked(c) => {
                sink.out_line("\nXLEAKED (expected leaks, not failed by --fail-on-leak):");
                for l in c.rows {
                    sink.out_line(&format!("  {}  {}", leak_delta(l), l.label()));
                }
                term_more(sink, "  ", c.more, "");
            }
        }
    }
    sink.out_line("===================================================");
}

/// `+3 threads`, `+5 fds`, or `+3 threads +5 fds` for a leak entry.
/// Shared by the doctor report and the `--fail-on-leak` gate.
pub(crate) fn leak_delta(l: &super::Leak) -> String {
    let mut parts = Vec::new();
    if l.threads > 0 {
        parts.push(format!("+{} thread{}", l.threads, plural(l.threads)));
    }
    if l.fds > 0 {
        parts.push(format!("+{} fd{}", l.fds, plural(l.fds)));
    }
    parts.join(" ")
}

/// "1 worker" for a single-worker run (`-n 0` / `-n 1`), else "N workers".
/// `; N more by their own @pytest.mark.timeout`, when any test is.
fn marker_covered_note(t: &TimeoutAdvice) -> String {
    if t.marker_covered == 0 {
        return String::new();
    }
    format!(
        "; {} more by their own @pytest.mark.timeout",
        t.marker_covered
    )
}

/// ` (now N)` for a test whose current marker is below the suggestion.
fn current_note(o: &TimeoutOverride) -> String {
    o.current.map_or(String::new(), |c| format!(" (now {c})"))
}

fn workers_label(n: usize) -> String {
    if n <= 1 {
        "1 worker".to_string()
    } else {
        format!("{n} workers")
    }
}

/// What the fixture-hotspot totals sum over: one worker's setup time on a
/// single-worker run, every worker's on a pool run.
fn fixture_time_label(r: &DoctorReport) -> &'static str {
    if r.workers > 1 {
        "setup time across all workers"
    } else {
        "setup time"
    }
}

#[cfg(test)]
mod tests;
