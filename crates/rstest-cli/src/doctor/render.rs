//! Doctor output surfaces: the terminal report, the GitHub-flavored markdown
//! job summary, and the CI summary sinks (GitHub step summary, Buildkite
//! annotation). All read-only over a `DoctorReport`.

use super::{DoctorReport, FixtureEntry, TimeoutAdvice, TimeoutOverride};
use crate::reporting::sink::Sink;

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

/// The doctor analysis as GitHub-flavored markdown, shaped for a job
/// summary: same signals as the terminal report, tables instead of
/// aligned columns.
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

    if let Some(w) = &r.wait_bound {
        let _ = writeln!(
            md,
            "**Wait-bound:** {:.0}% of test time ({:.1}s) is waiting, not \
             computing (sleeps / IO / timeouts).\n",
            w.wait_pct, w.wait_seconds
        );
        if !w.tests.is_empty() {
            md.push_str("| Waiting | Duration | Test |\n|---:|---:|---|\n");
            for t in w.tests.iter().take(8) {
                let _ = writeln!(
                    md,
                    "| {:.2}s | {:.2}s | `{}` |",
                    t.wait, t.duration, t.nodeid
                );
            }
            md_more(&mut md, 8, w.tests.len());
            md.push('\n');
        }
    }

    if let Some(p) = &r.parallel_floor {
        let _ = writeln!(
            md,
            "**Parallel floor:** the longest test ({:.1}s) exceeds the ideal \
             per-worker share ({:.1}s at `-n {}`); no worker count can finish \
             faster than its longest test.\n",
            p.longest_seconds, p.ideal_share_seconds, r.workers
        );
        if !p.gate_tests.is_empty() {
            md.push_str("| Duration | Gate test |\n|---:|---|\n");
            for t in p.gate_tests.iter().take(5) {
                let _ = writeln!(md, "| {:.2}s | `{}` |", t.duration, t.nodeid);
            }
            md.push('\n');
        }
    }

    if let Some(pe) = &r.parallel_efficiency {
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
        if !pe.workers_busy.is_empty() {
            md.push_str("| Worker | Busy | Tests |\n|---|---:|---:|\n");
            for w in pe.workers_busy.iter().take(8) {
                let _ = writeln!(
                    md,
                    "| `{}` | {:.2}s | {} |",
                    w.worker, w.busy_seconds, w.tests
                );
            }
            md_more(&mut md, 8, pe.workers_busy.len());
            md.push('\n');
        }
    }

    let interesting = hotspot_fixtures(r);
    if !interesting.is_empty() {
        let _ = writeln!(md, "### Fixture hotspots ({})\n", fixture_time_label(r));
        md.push_str(
            "| Fixture | Scope | Runs | Setup | Teardown | |\n|---|---|---:|---:|---:|---|\n",
        );
        for f in interesting {
            let advice = match fixture_advice(f) {
                FixtureAdvice::PromoteScope => format!(
                    "same value every call; promote to `scope=\"session\"` to save ~{:.2}s",
                    f.projected_saving_seconds
                ),
                FixtureAdvice::WidenScope => {
                    "ran many times; widen scope if value is reusable".to_string()
                }
                FixtureAdvice::SessionPerWorker => {
                    "session fixture ran once per worker; must be safe to duplicate".to_string()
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

    let candidates = promotion_candidates(r);
    if !candidates.is_empty() {
        md.push_str("### Scope-promotion candidates\n\n");
        md.push_str(
            "> Function-scoped fixtures that produced the same value on every call. \
             Promoting to `scope=\"session\"` skips the redundant re-setups \
             (check the fixture body for side effects first).\n\n",
        );
        md.push_str("| Fixture | Runs | Projected saving |\n|---|---:|---:|\n");
        for f in candidates.iter().take(8) {
            let _ = writeln!(
                md,
                "| `{}` | {} | ~{:.2}s |",
                f.name, f.count, f.projected_saving_seconds
            );
        }
        md.push('\n');
    }

    if !r.slowest_files.is_empty() {
        md.push_str("### Slowest files\n\n| File | Time | Share |\n|---|---:|---:|\n");
        for f in r.slowest_files.iter().take(5) {
            let _ = writeln!(
                md,
                "| `{}` | {:.2}s | {:.0}% |",
                f.file, f.total_seconds, f.pct
            );
        }
    }
    if let Some(cw) = &r.coverage_waste {
        let _ = writeln!(
            md,
            "### Coverage waste\n\n> {:.1}s across {} slow test(s) that cover no \
             line another test doesn't also cover (delete/merge candidates).\n",
            cw.wasted_seconds, cw.redundant_tests
        );
        md.push_str("| Duration | Lines | Shared with | Test |\n|---:|---:|---:|---|\n");
        for t in cw.tests.iter().take(8) {
            let _ = writeln!(
                md,
                "| {:.2}s | {} | {} | `{}` |",
                t.duration, t.covered_lines, t.also_covered_by, t.nodeid
            );
        }
        md_more(&mut md, cw.tests.len().min(8), cw.redundant_tests);
        md.push('\n');
    }
    if let Some(g) = &r.fixture_grouping {
        let _ = writeln!(
            md,
            "### Fixture grouping\n\n> ~{:.2}s of module/class fixture setup saved: `--dist load` \
             kept each of these on one worker instead of spreading it over chunks.\n",
            g.saved_seconds
        );
        md.push_str(
            "| Saved | Setups | If chunked | Each | Tests | Scope |\n\
             |---:|---:|---:|---:|---:|---|\n",
        );
        for e in &g.groups {
            let _ = writeln!(
                md,
                "| ~{:.2}s | {} | ~{} | {:.2}s | {} | `{}` |",
                e.saved_seconds, e.setups, e.chunked_setups, e.setup_seconds, e.tests, e.scope
            );
        }
        md.push('\n');
    }
    if let Some(t) = &r.timeouts {
        let _ = writeln!(
            md,
            "### Timeouts\n\n> `--timeout {}` covers {} of the {} test(s) with 5+ recorded \
             passing runs{} (a test's limit: 3x its slowest run, at least +1s).\n",
            t.suite_timeout,
            t.tests_judged - t.override_count - t.marker_covered,
            t.tests_judged,
            marker_covered_note(t)
        );
        if !t.overrides.is_empty() {
            md.push_str("| Timeout | Slowest | Runs | Test |\n|---:|---:|---:|---|\n");
            for o in &t.overrides {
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
            md_more(&mut md, t.overrides.len(), t.override_count);
            md.push('\n');
        }
    }
    if let Some(d) = &r.drift {
        let _ = writeln!(
            md,
            "### Duration drift\n\n> {} test(s) whose median call time, and {} fixture(s) \
             whose time per setup, rose across their recorded runs, in steps too small for \
             `--durations-regress`.\n",
            d.drifting_tests, d.drifting_fixtures
        );
        if !d.tests.is_empty() {
            md.push_str("| Older | Middle | Newer | Runs | Test |\n|---:|---:|---:|---:|---|\n");
            for t in &d.tests {
                let _ = writeln!(
                    md,
                    "| {:.2}s | {:.2}s | {:.2}s | {} | `{}` |",
                    t.older_median, t.middle_median, t.newer_median, t.runs, t.nodeid
                );
            }
            md_more(&mut md, d.tests.len(), d.drifting_tests);
            md.push('\n');
        }
        if !d.fixtures.is_empty() {
            md.push_str(
                "| Older | Middle | Newer | Runs | Fixture (per setup) |\n\
                 |---:|---:|---:|---:|---|\n",
            );
            for f in &d.fixtures {
                let _ = writeln!(
                    md,
                    "| {:.2}s | {:.2}s | {:.2}s | {} | `{}` ({}) |",
                    f.older_median, f.middle_median, f.newer_median, f.runs, f.fixture, f.scope
                );
            }
            md_more(&mut md, d.fixtures.len(), d.drifting_fixtures);
            md.push('\n');
        }
    }
    if !r.absorbed_waits.is_empty() {
        md.push_str(
            "### Absorbed waits\n\n> A test that leaves work running when it ends (a request \
             a test server keeps serving, a thread holding a lock) makes the next test on its \
             worker wait it out, and that wait is recorded as the next test's time.\n\n",
        );
        md.push_str("| Lump | Runs | Test | Absorbed by |\n|---:|---:|---|---|\n");
        for w in r.absorbed_waits.iter().take(ABSORBED_SHOWN) {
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
        md_more(&mut md, ABSORBED_SHOWN, r.absorbed_waits.len());
        md.push('\n');
    }
    if let Some(n) = &r.network {
        let _ = writeln!(
            md,
            "### Network access\n\n> {} test(s) opened outbound connections (outside loopback \
             and `network-allow`). To fail them, use pytest-socket: \
             `--allow-hosts=127.0.0.1,...`.\n",
            n.tests_with_network
        );
        md.push_str("| Test | Destinations |\n|---|---|\n");
        for t in &n.tests {
            let _ = writeln!(md, "| `{}` | {} |", t.nodeid, t.destinations.join(", "));
        }
        md_more(&mut md, n.tests.len(), n.tests_with_network);
        md.push('\n');
    }
    let (xleaked, leaks) = split_leaks(&r.leaks);
    if !leaks.is_empty() {
        md.push_str("### Resource leaks\n\n> Threads/fds a test created that are still open after its teardown.\n\n");
        md.push_str("| Leaked | Test |\n|---|---|\n");
        for l in leaks.iter().take(10) {
            let _ = writeln!(md, "| {} | `{}` |", leak_delta(l), l.label());
        }
        md_more(&mut md, 10, leaks.len());
    }
    if !xleaked.is_empty() {
        md.push_str(
            "\n### Expected leaks (xleaked)\n\n> Leaks an xfail, `@pytest.mark.xleak` or `xleak` pattern explains; `--fail-on-leak` does not fail on them.\n\n",
        );
        md.push_str("| Leaked | Test | Why |\n|---|---|---|\n");
        for l in xleaked.iter().take(10) {
            let why = l.allowed.as_deref().unwrap_or_default();
            let _ = writeln!(md, "| {} | `{}` | {why} |", leak_delta(l), l.nodeid);
        }
        md_more(&mut md, 10, xleaked.len());
    }
    md
}

/// `(expected, unexpected)` leaks: the doctor lists them apart.
fn split_leaks(leaks: &[super::Leak]) -> (Vec<&super::Leak>, Vec<&super::Leak>) {
    leaks.iter().partition(|l| l.allowed.is_some())
}

/// After a markdown table cut at `shown` rows: count the `total - shown` left
/// out, as the terminal report does.
/// Absorbed-wait rows shown, in either format.
const ABSORBED_SHOWN: usize = 10;

fn md_more(md: &mut String, shown: usize, total: usize) {
    if total > shown {
        md.push_str(&format!("\n... and {} more\n", total - shown));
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

    if let Some(w) = &r.wait_bound {
        sink.out_line(&format!(
            "\nWAIT-BOUND: {:.0}% of test time ({:.1}s) is waiting, \
             not computing (sleeps / IO / timeouts).",
            w.wait_pct, w.wait_seconds
        ));
        for t in w.tests.iter().take(8) {
            sink.out_line(&format!(
                "  {:7.2}s waiting of {:7.2}s  {}",
                t.wait, t.duration, t.nodeid
            ));
        }
        if w.tests.len() > 8 {
            sink.out_line(&format!("  ... and {} more", w.tests.len() - 8));
        }
    }

    if let Some(p) = &r.parallel_floor {
        sink.out_line(&format!(
            "\nPARALLEL FLOOR: the longest test ({:.1}s) exceeds the ideal \
             per-worker share ({:.1}s at -n {});\nno worker count can finish \
             faster than its longest test. Gate tests:",
            p.longest_seconds, p.ideal_share_seconds, r.workers
        ));
        for t in p.gate_tests.iter().take(5) {
            sink.out_line(&format!("  {:7.2}s  {}", t.duration, t.nodeid));
        }
    }

    if let Some(pe) = &r.parallel_efficiency {
        sink.out_line(&format!(
            "\nPARALLEL EFFICIENCY: {:.1}x realized of {}x possible ({:.0}%).",
            pe.realized_speedup, pe.ideal_speedup, pe.efficiency_pct
        ));
        sink.out_line(&format!(
            "  long pole: {:.1}s (no worker count finishes faster)",
            pe.long_pole_seconds
        ));
        sink.out_line("  worker load (busy time):");
        for w in pe.workers_busy.iter().take(8) {
            sink.out_line(&format!(
                "    {:<8} {:7.2}s ({} tests)",
                w.worker, w.busy_seconds, w.tests
            ));
        }
        if pe.workers_busy.len() > 8 {
            sink.out_line(&format!("    ... and {} more", pe.workers_busy.len() - 8));
        }
        sink.out_line(&format!(
            "  imbalance: {:.0}% between busiest and idlest worker",
            pe.imbalance_pct
        ));
    }

    let interesting = hotspot_fixtures(r);
    if !interesting.is_empty() {
        sink.out_line(&format!("\nFIXTURE HOTSPOTS ({}):", fixture_time_label(r)));
        for f in interesting {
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

    let candidates = promotion_candidates(r);
    if !candidates.is_empty() {
        sink.out_line(
            "\nSCOPE-PROMOTION CANDIDATES (same value every call; promote to session scope):",
        );
        for f in candidates.iter().take(8) {
            sink.out_line(&format!(
                "  ~{:6.2}s saved  {:6}x  {}  <- @pytest.fixture(scope=\"session\")",
                f.projected_saving_seconds, f.count, f.name
            ));
        }
        sink.out_line("  (check the fixture body for side effects before promoting)");
    }

    sink.out_line("\nSLOWEST FILES:");
    for f in r.slowest_files.iter().take(5) {
        sink.out_line(&format!(
            "  {:7.2}s ({:4.1}%)  {}",
            f.total_seconds, f.pct, f.file
        ));
    }

    if let Some(cw) = &r.coverage_waste {
        sink.out_line(&format!(
            "\nCOVERAGE WASTE: {:.1}s across {} slow test(s) that cover no line \
             another test doesn't also cover (delete/merge candidates):",
            cw.wasted_seconds, cw.redundant_tests
        ));
        for t in cw.tests.iter().take(8) {
            sink.out_line(&format!(
                "  {:7.2}s  {} line(s), all shared with {} other test(s)  {}",
                t.duration, t.covered_lines, t.also_covered_by, t.nodeid
            ));
        }
        if cw.redundant_tests > cw.tests.len().min(8) {
            sink.out_line(&format!(
                "  ... and {} more",
                cw.redundant_tests - cw.tests.len().min(8)
            ));
        }
    }

    if let Some(g) = &r.fixture_grouping {
        sink.out_line(&format!(
            "\nFIXTURE GROUPING (~{:.2}s of setup saved by keeping costly modules/classes \
             on one worker):",
            g.saved_seconds
        ));
        for e in g.groups.iter().take(8) {
            sink.out_line(&format!(
                "  ~{:6.2}s saved  set up {}x, ~{}x if chunked ({:.2}s each)  {} tests  {}",
                e.saved_seconds, e.setups, e.chunked_setups, e.setup_seconds, e.tests, e.scope
            ));
        }
        if g.groups.len() > 8 {
            sink.out_line(&format!("  ... and {} more", g.groups.len() - 8));
        }
    }

    if let Some(t) = &r.timeouts {
        sink.out_line(&format!(
            "\nTIMEOUTS (a test's limit: 3x its slowest recorded passing run, at least +1s):\n  \
             --timeout {} covers {} of the {} test(s) with 5+ recorded runs{}",
            t.suite_timeout,
            t.tests_judged - t.override_count - t.marker_covered,
            t.tests_judged,
            marker_covered_note(t)
        ));
        if !t.overrides.is_empty() {
            sink.out_line("  these need their own limit:");
            for o in &t.overrides {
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
            if t.override_count > t.overrides.len() {
                sink.out_line(&format!(
                    "  ... and {} more",
                    t.override_count - t.overrides.len()
                ));
            }
        }
    }

    if let Some(d) = &r.drift {
        sink.out_line(&format!(
            "\nDURATION DRIFT ({} test(s) and {} fixture(s) creeping slower across their \
             recorded runs; median of the older, middle and newer third):",
            d.drifting_tests, d.drifting_fixtures
        ));
        for t in &d.tests {
            sink.out_line(&format!(
                "  {:6.2}s -> {:6.2}s -> {:6.2}s  ({} runs)  {}",
                t.older_median, t.middle_median, t.newer_median, t.runs, t.nodeid
            ));
        }
        if d.drifting_tests > d.tests.len() {
            sink.out_line(&format!(
                "  ... and {} more",
                d.drifting_tests - d.tests.len()
            ));
        }
        for f in &d.fixtures {
            sink.out_line(&format!(
                "  {:6.2}s -> {:6.2}s -> {:6.2}s  ({} runs)  fixture {} ({}, per setup)",
                f.older_median, f.middle_median, f.newer_median, f.runs, f.fixture, f.scope
            ));
        }
        if d.drifting_fixtures > d.fixtures.len() {
            sink.out_line(&format!(
                "  ... and {} more fixture(s)",
                d.drifting_fixtures - d.fixtures.len()
            ));
        }
        sink.out_line(
            "  each step is too small for --durations-regress; `rstest explain <nodeid>` \
             shows the runs",
        );
    }

    if !r.absorbed_waits.is_empty() {
        sink.out_line(
            "\nABSORBED WAITS (a test leaves work running when it ends; the next test on its \
             worker waits it out, and that wait is recorded as the next test's time):",
        );
        for w in r.absorbed_waits.iter().take(ABSORBED_SHOWN) {
            sink.out_line(&format!(
                "  ~{:6.2}s  {} of {} runs  {}  -> absorbed by {}",
                w.lump_seconds,
                w.runs,
                w.of_runs,
                w.culprit,
                w.absorbed_by.join(", ")
            ));
        }
        if r.absorbed_waits.len() > ABSORBED_SHOWN {
            sink.out_line(&format!(
                "  ... and {} more",
                r.absorbed_waits.len() - ABSORBED_SHOWN
            ));
        }
        sink.out_line(
            "  finish or cancel that work in the test's teardown (or give its server a \
             short timeout); until then the next test's duration is not its own",
        );
    }

    if let Some(n) = &r.network {
        sink.out_line(&format!(
            "\nNETWORK ACCESS ({} test(s) opened outbound connections, outside loopback \
             and network-allow):",
            n.tests_with_network
        ));
        for t in &n.tests {
            sink.out_line(&format!("  {}  -> {}", t.nodeid, t.destinations.join(", ")));
        }
        if n.tests_with_network > n.tests.len() {
            sink.out_line(&format!(
                "  ... and {} more",
                n.tests_with_network - n.tests.len()
            ));
        }
        sink.out_line(
            "  hidden network calls flake and hit rate limits: mock them, or allow the host \
             in [tool.rstest] network-allow; to fail them, use pytest-socket \
             (-- --allow-hosts=127.0.0.1,...)",
        );
    }

    let (xleaked, leaks) = split_leaks(&r.leaks);
    if !leaks.is_empty() {
        sink.out_line(
            "\nRESOURCE LEAKS (threads/fds a test created, still open after its teardown):",
        );
        for l in leaks.iter().take(10) {
            sink.out_line(&format!("  {}  {}", leak_delta(l), l.label()));
        }
        if leaks.len() > 10 {
            sink.out_line(&format!("  ... and {} more", leaks.len() - 10));
        }
        sink.out_line(
            "  a test opened a thread/fd it never released; leaked state can flake \
             later tests (reset it, or close in teardown; to contain it meanwhile, \
             @pytest.mark.isolated runs the test in a forked process).",
        );
    }
    if !xleaked.is_empty() {
        sink.out_line("\nXLEAKED (expected leaks, not failed by --fail-on-leak):");
        for l in xleaked.iter().take(10) {
            sink.out_line(&format!("  {}  {}", leak_delta(l), l.label()));
        }
        if xleaked.len() > 10 {
            sink.out_line(&format!("  ... and {} more", xleaked.len() - 10));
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

fn plural(n: i64) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::testutil::report;
    use super::*;

    #[test]
    fn single_worker_wording() {
        let mut r = report(12);
        r.workers = 1;
        r.parallel_efficiency = None;
        let md = render_markdown(&r);
        assert!(md.contains("(wall 9.0s, 1 worker)"), "{md}");
        assert!(md.contains("### Fixture hotspots (setup time)\n"), "{md}");
        assert!(!md.contains("across all workers"));
        let (mut sink, buf) = Sink::captured();
        render(&mut sink, &r);
        let out = buf.out();
        assert!(out.contains("(wall 9.0s, 1 worker)"), "{out}");
        assert!(out.contains("FIXTURE HOTSPOTS (setup time):"), "{out}");
        assert!(!out.contains("across all workers"));
    }

    #[test]
    fn markdown_counts_what_it_leaves_out_like_the_terminal() {
        // Every list longer than what is shown: markdown counts the rest, as
        // the terminal does, so a job summary never hides that it was cut.
        // Distinct overflow per section, so each count is checked on its own.
        let mut r = report(12);
        r.parallel_efficiency.as_mut().unwrap().workers_busy =
            (0..11) // 8 shown
                .map(|i| super::super::WorkerLoad {
                    worker: format!("gw{i}"),
                    busy_seconds: 1.0,
                    tests: 1,
                })
                .collect();
        r.coverage_waste.as_mut().unwrap().redundant_tests = 6; // 1 listed
        r.timeouts.as_mut().unwrap().override_count = 8; // 1 listed
        r.drift.as_mut().unwrap().drifting_tests = 10; // 1 listed
        r.network.as_mut().unwrap().tests_with_network = 12; // 1 listed
        r.leaks = (0..23) // 10 shown
            .map(|i| super::super::Leak {
                nodeid: format!("t.py::leak{i}"),
                scope: None,
                threads: 1,
                fds: 0,
                allowed: None,
            })
            .collect();
        let (mut sink, cap) = Sink::captured();
        render(&mut sink, &r);
        let out = cap.out();
        let md = render_markdown(&r);
        for more in [3, 5, 7, 9, 11, 13] {
            let line = format!("... and {more} more");
            assert!(out.contains(&line), "terminal lacks {line}:\n{out}");
            assert!(md.contains(&line), "markdown lacks {line}:\n{md}");
        }
    }

    #[test]
    fn markdown_renders_all_sections() {
        let md = render_markdown(&report(12));
        assert!(md.starts_with("## rstest doctor\n"));
        assert!(md.contains("**12 tests** — test time 30.0s (wall 9.0s, 4 workers)"));
        assert!(md.contains("**Wait-bound:** 80% of test time (24.0s)"));
        assert!(md.contains("| 5.00s | 5.10s | `tests/test_a.py::test_sleepy` |"));
        assert!(md.contains("**Parallel floor:**"));
        assert!(md.contains("| 8.40s | `tests/test_a.py::test_long` |"));
        assert!(md.contains("**Parallel efficiency:** 3.3× realized of 4× possible (82%)"));
        assert!(md.contains("| `gw0` | 16.00s | 6 |"));
        assert!(md.contains("### Fixture hotspots"));
        assert!(
            md.contains("| `db` | session | 4 | 6.1s | 1.2s | session fixture ran once per worker")
        );
        // The constant function-scoped `settings` fixture surfaces as a
        // promotion candidate with its projected saving, and its hotspot row
        // carries the promote advice.
        assert!(md.contains("### Scope-promotion candidates"));
        assert!(md.contains("| `settings` | 40 | ~0.90s |"));
        assert!(md.contains("promote to `scope=\"session\"` to save ~0.90s"));
        assert!(md.contains("### Fixture grouping"));
        assert!(md.contains("> ~1.80s of module/class fixture setup saved"));
        assert!(md.contains("| ~1.80s | 1 | ~4 | 0.60s | 40 | `tests/test_db.py` |"));
        assert!(md.contains("### Slowest files"));
        assert!(md.contains("| `tests/test_a.py` | 20.00s | 67% |"));
        assert!(md.contains("### Coverage waste"));
        assert!(md.contains("12.0s across 1 slow test(s)"));
        assert!(md.contains("| 12.00s | 40 | 3 | `tests/test_a.py::test_redundant` |"));
    }

    #[test]
    fn startup_line_reports_and_hints_conditionally() {
        // No pool spawned (single-worker): nothing to report.
        let mut r = report(12);
        r.startup_seconds = 0.0;
        assert!(startup_line(&r).is_none());

        // A notable share of a short multi-worker run: line + hint (Unix only).
        let mut r = report(12);
        r.startup_seconds = 0.5;
        r.wall_seconds = 1.0;
        r.workers = 8;
        r.fork_prewarm = false;
        let line = startup_line(&r).expect("startup line present");
        assert!(
            line.contains("0.50s spawning 8 workers (50% of wall)"),
            "{line}"
        );
        assert_eq!(
            line.contains("--fork-pool"),
            cfg!(unix),
            "hint gated on unix"
        );

        // Already forked: report the line, never suggest --fork-pool again.
        r.fork_prewarm = true;
        let line = startup_line(&r).expect("startup line present");
        assert!(
            !line.contains("--fork-pool"),
            "no hint when already forked: {line}"
        );

        // --fork-pool=app: the template's counts ride the same line.
        r.warm = Some(crate::scheduling::warm::Stats {
            modules: 312,
            denied: 4,
            seconds: 1.8,
        });
        let line = startup_line(&r).expect("startup line present");
        assert!(
            line.ends_with("; warm template: 312 modules (4 denied, 1.8s import)"),
            "{line}"
        );

        // Tiny share: line still shown, but no hint (not worth acting on).
        let mut r = report(12);
        r.startup_seconds = 0.02;
        r.wall_seconds = 9.0;
        r.fork_prewarm = false;
        let line = startup_line(&r).expect("startup line present");
        assert!(
            !line.contains("--fork-pool"),
            "no hint for a tiny share: {line}"
        );
    }

    #[test]
    fn markdown_empty_run() {
        let md = render_markdown(&report(0));
        assert!(md.contains("No timing data collected."));
        assert!(!md.contains("Wait-bound"));
    }

    // Terminal `render()` mirrors `render_markdown()` but prints to stdout, so
    // there's nothing to assert on — these drive every branch (the harness
    // captures stdout) to prove the printing paths don't panic and are covered.
    #[test]
    fn render_terminal_populated_and_empty_dont_panic() {
        let (mut sink, cap) = Sink::captured();
        render(&mut sink, &report(12)); // full report: every section printed
        let out = cap.out();
        assert!(
            out.contains("COVERAGE WASTE: 12.0s across 1 slow test(s)"),
            "{out}"
        );
        assert!(
            out.contains(
                "40 line(s), all shared with 3 other test(s)  tests/test_a.py::test_redundant"
            ),
            "{out}"
        );
        assert!(
            out.contains("FIXTURE GROUPING (~1.80s of setup saved"),
            "{out}"
        );
        assert!(
            out.contains("~  1.80s saved  set up 1x, ~4x if chunked (0.60s each)  40 tests  tests/test_db.py"),
            "{out}"
        );
        render(&mut Sink::captured().0, &report(0)); // no timing data: early "no timing" line
    }

    #[test]
    fn absorbed_waits_in_terminal_and_markdown() {
        use crate::reporting::absorbed::AbsorbedWait;
        let mut r = report(12);
        let (mut sink, cap) = Sink::captured();
        render(&mut sink, &r);
        assert!(!cap.out().contains("ABSORBED WAITS"));
        assert!(!render_markdown(&r).contains("Absorbed waits"));
        r.absorbed_waits = (0..12)
            .map(|i| AbsorbedWait {
                culprit: format!("t.py::timeout{i}"),
                lump_seconds: 9.98,
                runs: 3,
                of_runs: 3,
                absorbed_by: vec!["t.py::a".into(), "t.py::b".into()],
            })
            .collect();
        let (mut sink, cap) = Sink::captured();
        render(&mut sink, &r);
        let out = cap.out();
        assert!(out.contains("\nABSORBED WAITS ("), "{out}");
        assert!(
            out.contains(
                "  ~  9.98s  3 of 3 runs  t.py::timeout0  -> absorbed by t.py::a, t.py::b"
            ),
            "{out}"
        );
        assert!(out.contains("  ... and 2 more\n"), "{out}");
        let md = render_markdown(&r);
        assert!(md.contains("### Absorbed waits"), "{md}");
        assert!(
            md.contains("| ~9.98s | 3 of 3 | `t.py::timeout0` | `t.py::a`, `t.py::b` |"),
            "{md}"
        );
        assert!(md.contains("... and 2 more"), "{md}");
    }

    #[test]
    fn network_section_in_terminal_and_markdown() {
        let r = report(12);
        let (mut sink, cap) = Sink::captured();
        render(&mut sink, &r);
        let out = cap.out();
        assert!(
            out.contains("NETWORK ACCESS (1 test(s) opened outbound connections"),
            "{out}"
        );
        assert!(
            out.contains("  tests/test_a.py::test_fetch  -> api.example.com:443 (93.184.215.14)"),
            "{out}"
        );
        let md = render_markdown(&r);
        assert!(
            md.contains("| `tests/test_a.py::test_fetch` | api.example.com:443 (93.184.215.14) |"),
            "{md}"
        );
        assert!(!out.contains("... and"), "{out}");
        // More tests than listed: the rest are counted.
        let mut r = report(12);
        r.network.as_mut().unwrap().tests_with_network = 25;
        let (mut sink, cap) = Sink::captured();
        render(&mut sink, &r);
        assert!(cap.out().contains("  ... and 24 more"), "{}", cap.out());
        let mut r = report(12);
        r.network = None;
        let (mut sink, cap) = Sink::captured();
        render(&mut sink, &r);
        assert!(!cap.out().contains("NETWORK ACCESS"));
        assert!(!render_markdown(&r).contains("Network access"));
    }

    #[test]
    fn timeouts_section_in_terminal_and_markdown() {
        let r = report(12);
        let (mut sink, cap) = Sink::captured();
        render(&mut sink, &r);
        let out = cap.out();
        assert!(
            out.contains("  --timeout 3 covers 39 of the 40 test(s) with 5+ recorded runs"),
            "{out}"
        );
        assert!(
            out.contains(
                "    26s  slowest 8.40s of 12 runs  tests/test_a.py::test_long  \
                 <- @pytest.mark.timeout(26)"
            ),
            "{out}"
        );
        let md = render_markdown(&r);
        assert!(md.contains("### Timeouts"), "{md}");
        // A marker-covered test and a low current marker are both said.
        let mut marked = report(12);
        let t = marked.timeouts.as_mut().unwrap();
        t.marker_covered = 2;
        t.overrides[0].current = Some(10.0);
        let (mut sink, cap) = Sink::captured();
        render(&mut sink, &marked);
        let marked_out = cap.out();
        assert!(
            marked_out.contains(
                "  --timeout 3 covers 37 of the 40 test(s) with 5+ recorded runs; \
                 2 more by their own @pytest.mark.timeout"
            ),
            "{marked_out}"
        );
        assert!(
            marked_out.contains("<- @pytest.mark.timeout(26) (now 10)"),
            "{marked_out}"
        );
        let marked_md = render_markdown(&marked);
        assert!(
            marked_md.contains("| `@pytest.mark.timeout(26)` (now 10) | 8.40s |"),
            "{marked_md}"
        );
        assert!(
            md.contains(
                "| `@pytest.mark.timeout(26)` | 8.40s | 12 | `tests/test_a.py::test_long` |"
            ),
            "{md}"
        );
        assert!(
            out.contains(
                "DURATION DRIFT (1 test(s) and 1 fixture(s) creeping slower across their \
                 recorded runs"
            ),
            "{out}"
        );
        assert!(
            out.contains("    0.30s ->   0.45s ->   0.90s  (12 runs)  fixture tests::db (session, per setup)"),
            "{out}"
        );
        assert!(
            md.contains("| 0.30s | 0.45s | 0.90s | 12 | `tests::db` (session) |"),
            "{md}"
        );
        assert!(
            out.contains("    0.40s ->   0.55s ->   0.70s  (30 runs)  tests/test_a.py::test_creep"),
            "{out}"
        );
        assert!(
            md.contains("| 0.40s | 0.55s | 0.70s | 30 | `tests/test_a.py::test_creep` |"),
            "{md}"
        );
        // No history: no section anywhere.
        let mut r = report(12);
        r.timeouts = None;
        r.drift = None;
        let (mut sink, cap) = Sink::captured();
        render(&mut sink, &r);
        assert!(!cap.out().contains("TIMEOUTS") && !cap.out().contains("DRIFT"));
        assert!(!render_markdown(&r).contains("Timeouts"));
        assert!(!render_markdown(&r).contains("drift"));
    }

    #[test]
    fn render_truncates_long_lists_after_eight() {
        use super::super::{FileEntry, GateTest, WaitTest, WorkerLoad};
        let mut r = report(12);
        // Push each capped list past 8 so the "... and N more" tails fire in
        // BOTH the terminal and markdown renderers.
        if let Some(wb) = r.wait_bound.as_mut() {
            for i in 0..9 {
                wb.tests.push(WaitTest {
                    nodeid: format!("tests/test_a.py::w{i}"),
                    duration: 1.0,
                    wait: 0.5,
                });
            }
        }
        if let Some(pf) = r.parallel_floor.as_mut() {
            for i in 0..9 {
                pf.gate_tests.push(GateTest {
                    nodeid: format!("tests/test_a.py::g{i}"),
                    duration: 1.0,
                });
            }
        }
        if let Some(pe) = r.parallel_efficiency.as_mut() {
            for i in 0..9 {
                pe.workers_busy.push(WorkerLoad {
                    worker: format!("gw{i}"),
                    busy_seconds: 1.0,
                    tests: 1,
                });
            }
        }
        for i in 0..9 {
            r.slowest_files.push(FileEntry {
                file: format!("tests/test_{i}.py"),
                total_seconds: 1.0,
                pct: 1.0,
            });
        }

        let (mut sink, cap) = Sink::captured();
        render(&mut sink, &r);
        let out = cap.out();
        // 10 waiting tests: 8 shown, 2 counted.
        assert!(
            out.contains("tests/test_a.py::w6\n  ... and 2 more\n"),
            "{out}"
        );
        assert!(!out.contains("::w7"), "{out}");
        // Gate tests cap at 5, with no tail.
        assert!(out.contains("tests/test_a.py::g3\n"), "{out}");
        assert!(!out.contains("::g4"), "{out}");
        // 11 workers: 8 shown, 3 counted.
        assert!(out.contains("    ... and 3 more\n"), "{out}");
        assert!(out.contains("    gw5 ") && !out.contains("gw6 "), "{out}");
        // Slowest files cap at 5.
        assert!(out.contains("tests/test_3.py\n"), "{out}");
        assert!(!out.contains("tests/test_4.py"), "{out}");
        let md = render_markdown(&r);
        assert!(
            md.contains("| 0.50s | 1.00s | `tests/test_a.py::w6` |\n\n... and 2 more\n"),
            "{md}"
        );
        assert!(!md.contains("::w7"), "{md}");
        assert!(md.contains("| 1.00s | `tests/test_a.py::g3` |\n\n"), "{md}");
        assert!(!md.contains("::g4"), "{md}");
        assert!(md.contains("| `gw5` | 1.00s | 1 |"), "{md}");
        assert!(!md.contains("| `gw6` |"), "{md}");
        assert!(md.contains("| `tests/test_3.py` |"), "{md}");
        assert!(!md.contains("tests/test_4.py"), "{md}");
    }

    #[test]
    fn terminal_report_frames_and_tails_every_overflowing_section() {
        use super::super::{DriftTest, GroupEntry};
        let mut r = report(12);
        let g = r.fixture_grouping.as_mut().unwrap();
        g.groups = (0..9)
            .map(|i| GroupEntry {
                scope: format!("tests/g{i}.py"),
                tests: 2,
                setups: 1,
                chunked_setups: 2,
                setup_seconds: 0.1,
                saved_seconds: 0.1,
            })
            .collect();
        r.timeouts.as_mut().unwrap().override_count = 4;
        let d = r.drift.as_mut().unwrap();
        d.fixtures.clear();
        d.drifting_fixtures = 0;
        d.drifting_tests = 3;
        d.tests.push(DriftTest {
            nodeid: "tests/test_b.py::creep2".into(),
            older_median: 1.0,
            middle_median: 2.0,
            newer_median: 3.0,
            runs: 9,
        });
        let (mut sink, cap) = Sink::captured();
        render(&mut sink, &r);
        let out = cap.out();
        assert!(
            out.starts_with(
                "\n================== rstest doctor ==================\n\
                 12 tests, 30.0s test time (wall 9.0s, 4 workers)\n\
                 startup: 0.30s spawning 4 workers (3% of wall)\n"
            ),
            "{out}"
        );
        assert!(
            out.ends_with("===================================================\n"),
            "{out}"
        );
        assert!(out.contains("tests/g7.py\n  ... and 1 more\n"), "{out}");
        assert!(!out.contains("tests/g8.py"), "{out}");
        assert!(out.contains("  these need their own limit:\n"), "{out}");
        assert!(
            out.contains("<- @pytest.mark.timeout(26)\n  ... and 3 more\n"),
            "{out}"
        );
        assert!(
            out.contains(
                "    1.00s ->   2.00s ->   3.00s  (9 runs)  tests/test_b.py::creep2\n  ... and 1 more\n  \
                 each step is too small for --durations-regress"
            ),
            "{out}"
        );
        // Markdown has no caps on these: every group row is listed.
        assert!(render_markdown(&r).contains("| `tests/g8.py` |"));
        // Nothing to say: the one-line notice, no frame.
        let (mut sink, cap) = Sink::captured();
        render(&mut sink, &report(0));
        assert_eq!(
            cap.out(),
            "\n== rstest doctor: no timing data collected ==\n"
        );
    }

    #[test]
    fn write_markdown_writes_the_rendered_report() {
        let dir = std::env::temp_dir().join(format!(
            "rstest-doctor-md-{}-{}",
            std::process::id(),
            crate::time::now_epoch_nanos()
        ));
        let path = dir.join("sub/doctor.md");
        write_markdown(&path, &report(12)).unwrap();
        let got = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(got, render_markdown(&report(12)));
    }

    #[cfg(unix)]
    #[test]
    fn ci_summary_appends_to_github_step_summary() {
        use crate::test_env::{remove_var, set_var};
        let held = crate::test_env::lock();
        let dir = std::env::temp_dir().join(format!(
            "rstest-doctor-ci-{}-{}",
            std::process::id(),
            crate::time::now_epoch_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let summary = dir.join("summary.md");
        std::fs::write(&summary, "earlier step\n").unwrap();
        let _bk = remove_var(&held, "BUILDKITE");
        {
            let _gh = set_var(&held, "GITHUB_STEP_SUMMARY", &summary);
            let (mut sink, cap) = Sink::captured();
            append_ci_summary(&mut sink, &report(12));
            assert_eq!(cap.err(), "");
            assert_eq!(
                std::fs::read_to_string(&summary).unwrap(),
                format!("earlier step\n{}", render_markdown(&report(12)))
            );
        }
        {
            // Unwritable (a directory): warn, never fail.
            let _gh = set_var(&held, "GITHUB_STEP_SUMMARY", &dir);
            let (mut sink, cap) = Sink::captured();
            append_ci_summary(&mut sink, &report(12));
            assert!(
                cap.err().starts_with(&format!(
                    "rstest: skipping the GitHub job summary (GITHUB_STEP_SUMMARY={}: ",
                    dir.display()
                )),
                "{}",
                cap.err()
            );
        }
        // Empty / unset GITHUB_STEP_SUMMARY and no Buildkite: nothing happens.
        let _gh = set_var(&held, "GITHUB_STEP_SUMMARY", "");
        let (mut sink, cap) = Sink::captured();
        append_ci_summary(&mut sink, &report(12));
        assert_eq!((cap.out(), cap.err()), (String::new(), String::new()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn ci_summary_pipes_markdown_to_buildkite_agent() {
        use crate::test_env::{remove_var, set_var};
        let held = crate::test_env::lock();
        let dir = std::env::temp_dir().join(format!(
            "rstest-doctor-bk-{}-{}",
            std::process::id(),
            crate::time::now_epoch_nanos()
        ));
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        let (got, args) = (dir.join("stdin.md"), dir.join("args.txt"));
        crate::test_env::write_executable(
            &dir.join("bin/buildkite-agent"),
            &format!(
                "#!/bin/sh\necho \"$@\" > '{}'\n/bin/cat > '{}'\n",
                args.display(),
                got.display()
            ),
        );
        let _gh = remove_var(&held, "GITHUB_STEP_SUMMARY");
        let _bk = set_var(&held, "BUILDKITE", "true");
        {
            let _p = set_var(&held, "PATH", dir.join("bin"));
            let (mut sink, cap) = Sink::captured();
            append_ci_summary(&mut sink, &report(12));
            assert_eq!(cap.err(), "");
        }
        assert_eq!(
            std::fs::read_to_string(&args).unwrap(),
            "annotate --style info --context rstest-doctor\n"
        );
        assert_eq!(
            std::fs::read_to_string(&got).unwrap(),
            render_markdown(&report(12))
        );
        // No agent on PATH: a warning, the run carries on.
        let _p = set_var(&held, "PATH", &dir);
        let (mut sink, cap) = Sink::captured();
        append_ci_summary(&mut sink, &report(12));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            cap.err()
                .starts_with("rstest: skipping Buildkite annotation (buildkite-agent: "),
            "{}",
            cap.err()
        );
    }

    #[test]
    fn coverage_waste_terminal_tail_counts_every_unshown_test() {
        use super::super::WasteTest;
        let mut r = report(12);
        let cw = r.coverage_waste.as_mut().unwrap();
        // 12 redundant tests found, only the 10 slowest kept: the terminal shows
        // 8 and the tail counts the rest against the full total, not the list.
        cw.redundant_tests = 12;
        cw.tests = (0..10)
            .map(|i| WasteTest {
                nodeid: format!("tests/test_a.py::dup{i}"),
                duration: 2.0,
                covered_lines: 5,
                also_covered_by: 1,
            })
            .collect();
        let (mut sink, cap) = Sink::captured();
        render(&mut sink, &r);
        let out = cap.out();
        assert!(out.contains("tests/test_a.py::dup7"), "{out}");
        assert!(!out.contains("tests/test_a.py::dup8"), "{out}");
        assert!(out.contains("  ... and 4 more"), "{out}");
    }

    #[test]
    fn markdown_coverage_waste_without_slowest_files() {
        let mut r = report(12);
        r.slowest_files.clear();
        let md = render_markdown(&r);
        assert!(!md.contains("### Slowest files"));
        assert!(md.contains("### Coverage waste"));
    }

    #[test]
    fn no_coverage_index_omits_coverage_waste_section() {
        let mut r = report(12);
        r.coverage_waste = None;
        assert!(!render_markdown(&r).contains("Coverage waste"));
        let (mut sink, cap) = Sink::captured();
        render(&mut sink, &r);
        assert!(!cap.out().contains("COVERAGE WASTE"));
    }

    #[test]
    fn leak_delta_pluralizes_and_combines() {
        use super::super::Leak;
        let d = |threads, fds| {
            leak_delta(&Leak {
                nodeid: "t".into(),
                scope: None,
                threads,
                fds,
                allowed: None,
            })
        };
        assert_eq!(d(1, 0), "+1 thread"); // singular, threads only
        assert_eq!(d(3, 0), "+3 threads"); // plural
        assert_eq!(d(0, 1), "+1 fd"); // singular, fds only
        assert_eq!(d(0, 5), "+5 fds"); // plural
        assert_eq!(d(3, 2), "+3 threads +2 fds"); // both combined
        assert_eq!(d(0, 0), ""); // nothing positive
    }

    #[test]
    fn leaks_render_in_terminal_and_markdown() {
        use super::super::Leak;
        let mut r = report(12);
        r.leaks = vec![
            Leak {
                nodeid: "tests/test_pool.py::test_executor".into(),
                scope: None,
                threads: 3,
                fds: 0,
                allowed: None,
            },
            Leak {
                nodeid: "tests/test_io.py::test_reader".into(),
                scope: None,
                threads: 0,
                fds: 5,
                allowed: None,
            },
        ];
        render(&mut Sink::captured().0, &r); // exercises the terminal RESOURCE LEAKS branch
        let md = render_markdown(&r);
        assert!(md.contains("### Resource leaks"));
        assert!(md.contains("| +3 threads | `tests/test_pool.py::test_executor` |"));
        assert!(md.contains("| +5 fds | `tests/test_io.py::test_reader` |"));
    }

    #[test]
    fn expected_leaks_render_apart_from_resource_leaks() {
        use super::super::Leak;
        let leak = |nodeid: &str, allowed: Option<&str>| Leak {
            nodeid: nodeid.into(),
            scope: None,
            threads: 1,
            fds: 0,
            allowed: allowed.map(Into::into),
        };
        let mut r = report(12);
        r.leaks = vec![
            leak("t.py::real", None),
            leak("t.py::known", Some("xleak: tqdm")),
        ];
        let (mut sink, cap) = Sink::captured();
        render(&mut sink, &r);
        let out = cap.out();
        let (leaks, xleaked) = out.split_once("XLEAKED").expect(&out);
        assert!(
            leaks.contains("t.py::real") && !leaks.contains("t.py::known"),
            "{out}"
        );
        assert!(
            xleaked.contains("  +1 thread  t.py::known  (xleaked, xleak: tqdm)"),
            "{out}"
        );
        let md = render_markdown(&r);
        assert!(md.contains("| +1 thread | `t.py::real` |"), "{md}");
        assert!(md.contains("### Expected leaks (xleaked)"), "{md}");
        assert!(
            md.contains("| +1 thread | `t.py::known` | xleak: tqdm |"),
            "{md}"
        );

        // Only expected leaks: no RESOURCE LEAKS section at all.
        r.leaks = vec![leak("t.py::known", Some("xfail"))];
        let (mut sink, cap) = Sink::captured();
        render(&mut sink, &r);
        assert!(!cap.out().contains("RESOURCE LEAKS"), "{}", cap.out());
        assert!(!render_markdown(&r).contains("### Resource leaks"));
    }

    #[test]
    fn terminal_leaks_truncate_past_ten() {
        use super::super::Leak;
        let mut r = report(30);
        // 12 leaks: terminal caps at 10 and prints a "... and 2 more" tail.
        r.leaks = (0..12)
            .map(|i| Leak {
                nodeid: format!("t.py::leak{i}"),
                scope: None,
                threads: 1,
                fds: 0,
                allowed: None,
            })
            .collect();
        let (mut sink, cap) = Sink::captured();
        render(&mut sink, &r);
        let out = cap.out();
        assert!(
            out.contains("  +1 thread  t.py::leak9\n  ... and 2 more\n  a test opened"),
            "{out}"
        );
        assert!(!out.contains("leak10"), "{out}");
    }

    /// Covers every `FixtureAdvice` arm plus candidate sorting (needs two or
    /// more candidates) in both the terminal and markdown renderers.
    #[test]
    fn fixture_advice_arms_and_candidate_order() {
        use super::super::FixtureEntry;
        let mut r = report(12);
        let entry = |name: &str, count, total, constant, saving| FixtureEntry {
            name: name.into(),
            scope: "function".into(),
            count,
            total_seconds: total,
            teardown_seconds: 0.0,
            constant,
            projected_saving_seconds: saving,
        };
        r.fixtures.extend([
            // Many runs, real time, value not verified constant => widen.
            entry("client", 25, 2.0, false, 0.0),
            // Hotspot by time but too few runs for any advice.
            entry("tmpdir", 2, 0.6, false, 0.0),
            // Second candidate, smaller saving: must sort after `settings`.
            entry("config", 30, 0.3, true, 0.3),
        ]);

        let md = render_markdown(&r);
        assert!(md.contains("| `client` | function | 25 | 2.0s | 0.0s | ran many times; widen scope if value is reusable |"));
        assert!(md.contains("| `tmpdir` | function | 2 | 0.6s | 0.0s |  |"));
        let (settings, config) = (
            md.find("| `settings` | 40 | ~0.90s |").unwrap(),
            md.find("| `config` | 30 | ~0.30s |").unwrap(),
        );
        assert!(
            settings < config,
            "candidates sorted by saving, largest first"
        );

        let (mut sink, captured) = Sink::captured();
        render(&mut sink, &r);
        let out = captured.out();
        assert!(out.contains(
            "scope=function client  <- ran many times; widen scope if value is reusable"
        ));
        let tmpdir = out.lines().find(|l| l.contains("tmpdir")).unwrap();
        assert!(
            tmpdir.ends_with("scope=function tmpdir"),
            "no advice: {tmpdir:?}"
        );
        let (settings, config) = (
            out.find("40x  settings  <- @pytest.fixture").unwrap(),
            out.find("30x  config  <- @pytest.fixture").unwrap(),
        );
        assert!(
            settings < config,
            "candidates sorted by saving, largest first"
        );
    }
}
