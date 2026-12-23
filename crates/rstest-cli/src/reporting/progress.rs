//! pytest-style live progress: one status char per test as reports stream
//! in, wrapped with a running percentage when the total is known.

use crate::proto::Report;
use crate::reporting::color::Palette;
use crate::reporting::report::{trim_message, wcswidth, TbStyle};
use crate::reporting::sink::Sink;
use crate::reporting::status::StatusFooter;

/// The pytest outcome a phase report represents, decoupled from how any one
/// renderer draws it. Every renderer (dots, verbose, bar, TAP, TeamCity)
/// classifies through [`outcome_kind`] so xfail/xpass/skip/error stay
/// identical across output formats. `None` from `outcome_kind` means the
/// phase draws nothing (a passed/skipped setup that isn't the decisive
/// phase, or a passed teardown).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutcomeKind {
    Pass,
    XPass,
    Fail,
    /// A failed subtest: pytest's `u` / `SUBFAILED`.
    SubFail,
    /// A passed, skipped or xfailed subtest pytest shows (see
    /// [`Report::subtest_shown`]): `SUBPASSED` / `SUBSKIPPED` / `SUBXFAIL`.
    SubPass,
    SubSkip,
    SubXFail,
    Skip,
    XFail,
    SetupError,
    TeardownError,
}

impl OutcomeKind {
    /// Whether this phase advances the finished-test counter. Every kind does
    /// except a failed teardown - the test already counted at its call phase.
    fn counts_done(self) -> bool {
        self != OutcomeKind::TeardownError
    }

    fn is_subtest(self) -> bool {
        use OutcomeKind::*;
        matches!(self, SubFail | SubPass | SubSkip | SubXFail)
    }

    /// pytest's single status char (dots / Github / Gitlab / Buildkite / Azure
    /// streams): '.' pass, 'X' xpass, 'F' fail, 's' skip, 'x' xfail, 'E' error.
    fn dot(self) -> char {
        use OutcomeKind::*;
        match self {
            Pass => '.',
            XPass => 'X',
            Fail => 'F',
            SubFail | SubPass => 'u',
            SubSkip => '-',
            SubXFail => 'y',
            Skip => 's',
            XFail => 'x',
            // Failed setup/teardown both draw 'E'.
            SetupError | TeardownError => 'E',
        }
    }

    /// The pytest -v outcome word.
    fn word(self) -> &'static str {
        use OutcomeKind::*;
        match self {
            Pass => "PASSED",
            XPass => "XPASS",
            Fail => "FAILED",
            SubFail => "SUBFAILED",
            SubPass => "SUBPASSED",
            SubSkip => "SUBSKIPPED",
            SubXFail => "SUBXFAIL",
            Skip => "SKIPPED",
            XFail => "XFAIL",
            SetupError | TeardownError => "ERROR",
        }
    }

    /// The sugar-style bar symbol plus its palette color (green pass /
    /// red fail+error / yellow skip+xfail+xpass).
    fn symbol(self) -> (&'static str, fn(&Palette, &str) -> String) {
        use OutcomeKind::*;
        match self {
            Pass | SubPass => ("✓", Palette::green),
            XPass => ("X", Palette::yellow),
            Fail | SubFail => ("✗", Palette::red),
            Skip | SubSkip => ("s", Palette::yellow),
            XFail | SubXFail => ("x", Palette::yellow),
            SetupError | TeardownError => ("E", Palette::red),
        }
    }
}

/// Classify a phase report, or `None` when it renders nothing. One char per
/// TEST: the call report, a non-passed setup (no call follows), or a failed
/// teardown (its own marker after the call already printed).
fn outcome_kind(r: &Report) -> Option<OutcomeKind> {
    use OutcomeKind::*;
    // A failed subtest shows as pytest's `u`; passing/skipped ones only
    // when pytest shows them too (`verbosity_subtests`, -v).
    if r.subtest {
        return match (r.outcome.as_str(), r.wasxfail) {
            ("failed", _) => Some(SubFail),
            _ if !r.subtest_shown => None,
            ("skipped", true) => Some(SubXFail),
            ("passed", false) => Some(SubPass),
            ("skipped", false) => Some(SubSkip),
            _ => None,
        };
    }
    // Any phase but setup/teardown is the test itself, as pytest shows it
    // (pytest-forked reports a crashed child as `when="???"`).
    let when = match r.when.as_str() {
        w @ ("setup" | "teardown") => w,
        _ => "call",
    };
    Some(match (when, r.outcome.as_str()) {
        ("call", "passed") => {
            if r.wasxfail {
                XPass
            } else {
                Pass
            }
        }
        ("call", "failed") => Fail,
        ("call" | "setup", "skipped") => {
            if r.wasxfail {
                XFail
            } else {
                Skip
            }
        }
        ("setup", "failed") => SetupError,
        ("teardown", "failed") => TeardownError,
        _ => return None,
    })
}

#[derive(Default, Clone, Copy, PartialEq)]
pub enum Mode {
    #[default]
    Dots,
    /// pytest -v: one `nodeid OUTCOME [ pct%]` line per test.
    Verbose,
    /// pytest-sugar-style: per-test result line inline, plus a live filled
    /// progress bar in the footer. The parallel-safe answer to sugar, which
    /// can't render under a worker pool.
    Bar,
    /// GitHub Actions: dots plus `::error file=,title=,line=::` workflow
    /// annotations per failure (emitted at end-of-run from the aggregate).
    Github,
    /// Newline-delimited JSON: one `testreport` object per phase report,
    /// closed by a `sessionfinish` envelope. stdout is pure NDJSON, no
    /// banner/footer/summary. For editors/tooling.
    Json,
    /// TAP version 13: `ok N - nodeid` per test, failure text as `#`
    /// diagnostics, trailing `1..N` plan. stdout is a pure TAP stream, no
    /// banner or summary. For TAP harnesses (prove, Jenkins TAP plugin).
    Tap,
    /// TeamCity service messages: a `testStarted`/`testFinished` pair per
    /// test (plus `testFailed`/`testIgnored`). Banner and summary stay -
    /// TeamCity ignores non-service lines.
    Teamcity,
    /// GitLab CI: dots plus each failure wrapped in a collapsed
    /// `section_start`/`section_end` block at end-of-run.
    Gitlab,
    /// Buildkite: dots plus each failure under an auto-expanded `+++`
    /// group header at end-of-run.
    Buildkite,
    /// Azure Pipelines: dots plus `##vso[task.logissue ...]` commands per
    /// failure (`type=warning` for flaky-passed), emitted at end-of-run and
    /// surfaced inline on the PR file view.
    Azure,
    /// Byte-exact mode's default: the single pytest session writes its own
    /// terminal output to the inherited stdout, so rstest renders nothing
    /// live and no summary. Only chosen when no `--output` is set.
    Pytest,
}

/// Orchestrator-side rendering of the live test stream: the per-test glyph/
/// line output in the selected [`Mode`], plus (in pool mode on a tty) the
/// per-worker [`StatusFooter`].
#[derive(Default)]
pub struct Progress {
    done: usize,
    /// Tests already counted by a failed subtest, awaiting their own report.
    subtest_counted: std::collections::HashSet<String>,
    col: usize,
    total: Option<usize>,
    mode: Mode,
    footer: Option<StatusFooter>,
}

const WIDTH: usize = 72;

impl Progress {
    /// Set the total test count (drives the percentage and the progress bar).
    pub fn set_total(&mut self, total: usize) {
        self.total = Some(total);
        if let Some(f) = &mut self.footer {
            f.set_total(total);
        }
    }

    /// The total test count, once known.
    pub fn total(&self) -> Option<usize> {
        self.total
    }

    /// Enable the live per-worker status footer (pool mode). `live` is the
    /// palette's interactive-terminal decision; the footer is a no-op
    /// without it.
    pub fn enable_footer(&mut self, workers: usize, live: bool) {
        let mut footer = StatusFooter::new(workers, live);
        footer.set_bar(self.mode == Mode::Bar);
        self.footer = Some(footer);
    }

    /// Note that `worker` began running `nodeid` (updates the footer's
    /// per-worker current-test line).
    pub fn item_started(&mut self, sink: &mut Sink, worker: usize, nodeid: String) {
        if let Some(f) = &mut self.footer {
            f.item_started(sink.out(), worker, nodeid);
        }
    }

    /// Note that `worker` finished its current test (clears its footer line).
    pub fn item_finished(&mut self, sink: &mut Sink, worker: usize) {
        if let Some(f) = &mut self.footer {
            f.item_finished(sink.out(), worker);
        }
    }

    /// Repaint the footer's elapsed timers between reports (tty only), and
    /// flush reports still buffered for `--stream-json`.
    pub fn tick(&mut self, sink: &mut Sink) {
        if let Some(f) = &mut self.footer {
            f.tick(sink.out());
        }
        sink.flush_if_due();
    }

    fn out_inline(&mut self, sink: &mut Sink, text: &str) {
        match &mut self.footer {
            Some(f) => f.print_inline(sink.out(), text),
            None => sink.out_inline(text),
        }
    }

    fn out_line(&mut self, sink: &mut Sink, text: &str) {
        match &mut self.footer {
            Some(f) => f.print_line(sink.out(), text),
            None => sink.out_line(text),
        }
    }

    /// Advance the finished-test counter once per test, as pytest counts
    /// nodeids: a test's first failed subtest counts it, and neither its
    /// later subtests nor its own report count it again.
    fn count(&mut self, kind: OutcomeKind, r: &Report) {
        let first = match kind {
            k if k.is_subtest() => self.subtest_counted.insert(r.nodeid.clone()),
            _ => kind.counts_done() && !self.subtest_counted.remove(&r.nodeid),
        };
        if first {
            self.done += 1;
        }
    }

    /// The running-percentage suffix ` [ NN%]`, clamped to 100 — reruns push
    /// `done` past `total`, so an unclamped `done*100/t` prints `[103%]`. The
    /// ONE clamp site for every renderer's percentage. `None` when the total is
    /// unknown, so each caller supplies its own no-total fallback.
    fn pct_suffix(&self) -> Option<String> {
        match self.total {
            Some(t) if t > 0 => Some(format!(" [{:3}%]", (self.done * 100 / t).min(100))),
            _ => None,
        }
    }

    /// Select the output style (dots/verbose/bar/json/…).
    pub fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
        if let Some(f) = &mut self.footer {
            f.set_bar(mode == Mode::Bar);
        }
    }

    /// pytest's char per outcome: '.' pass, 'F' fail, 's' skip, 'x' xfail,
    /// 'X' xpass, 'E' setup/teardown error. One char per TEST: on the call
    /// report, a non-passed setup (no call follows), or a failed teardown.
    pub fn on_report(&mut self, sink: &mut Sink, worker: Option<usize>, r: &Report) {
        if self.mode == Mode::Pytest {
            return;
        }
        if self.mode == Mode::Json {
            return Self::on_report_json(sink, worker, r);
        }
        if self.mode == Mode::Tap {
            return self.on_report_tap(sink, r);
        }
        if self.mode == Mode::Teamcity {
            return self.on_report_teamcity(sink, r);
        }
        if self.mode == Mode::Verbose {
            return self.on_report_verbose(sink, worker, r);
        }
        if self.mode == Mode::Bar {
            return self.on_report_bar(sink, worker, r);
        }
        let palette = sink.palette();
        // Github/Gitlab/Buildkite share the dots char stream below; their
        // annotations / fold markers are emitted from the aggregate at
        // end-of-run.
        let Some(kind) = outcome_kind(r) else {
            return;
        };
        self.count(kind, r);
        let painted = palette.outcome(&kind.dot().to_string());
        self.out_inline(sink, &painted);
        self.col += 1;
        if self.col >= WIDTH {
            self.col = 0;
            // No total yet: show the raw done count instead of a percentage.
            let tail = self
                .pct_suffix()
                .unwrap_or_else(|| format!(" [{}]", self.done));
            self.out_line(sink, &tail);
        }
    }

    /// pytest -v: `nodeid OUTCOME [ pct%]` per test, ERROR lines for
    /// failed setup/teardown phases.
    fn on_report_verbose(&mut self, sink: &mut Sink, worker: Option<usize>, r: &Report) {
        let Some(kind) = outcome_kind(r) else {
            return;
        };
        self.count(kind, r);
        let pct = self.pct_suffix().unwrap_or_default();
        let prefix = worker.map(|w| format!("[gw{w}] ")).unwrap_or_default();
        // pytest names the subtest: `SUBFAILED(i=1)`.
        let desc = r.subtest_desc.as_deref().unwrap_or_default();
        let word = format!("{}{desc}", kind.word());
        // pytest: ` (reason)` after SKIPPED / XFAIL / XPASS, trimmed at -v to
        // what fits before the ` [100%]` column, whole at -vv. Measured
        // without the `[gwN] ` prefix so the text matches pytest's.
        let plain = format!("{} {word}", r.nodeid);
        let reason = skip_reason(r)
            .filter(|reason| !reason.is_empty())
            .and_then(|reason| {
                if sink.very_verbose() {
                    return Some(reason.to_string());
                }
                let used = wcswidth(&plain).unwrap_or(plain.chars().count());
                let available =
                    sink.columns() as isize - used as isize - " [100%]".len() as isize - 1;
                trim_message(reason, available)
            })
            .map(|reason| format!(" ({reason})"))
            .unwrap_or_default();
        let line = format!(
            "{prefix}{} {}{reason}{pct}",
            r.nodeid,
            sink.palette().outcome(&word)
        );
        self.out_line(sink, &line);
    }

    /// pytest-sugar-style per-test line: `<sym> nodeid  dur [pct%]`, with
    /// the failure repr inlined right under a failing test. Symbol colored
    /// by outcome (green pass / red fail+error / yellow skip+xfail+xpass).
    fn on_report_bar(&mut self, sink: &mut Sink, worker: Option<usize>, r: &Report) {
        let Some(kind) = outcome_kind(r) else {
            return;
        };
        let (sym, color) = kind.symbol();
        self.count(kind, r);
        let pct = self.pct_suffix().unwrap_or_default();
        let dur = if r.duration >= 0.0005 {
            format!("  {:.2}s", r.duration)
        } else {
            String::new()
        };
        let prefix = worker.map(|w| format!("[gw{w}] ")).unwrap_or_default();
        let palette = sink.palette(); // Copy - avoids borrowing sink during out_line
        let painted_sym = color(&palette, sym);
        let meta = format!("{dur}{pct}");
        let tail = if meta.is_empty() {
            String::new()
        } else {
            palette.dim(&meta)
        };
        self.out_line(sink, &format!("{prefix}{painted_sym} {}{tail}", r.nodeid));
        // Sugar shows failures the moment they happen - inline the repr.
        // `--tb=no` shows no failure text at all (as pytest).
        if r.outcome == "failed" && sink.tb_style() != TbStyle::No {
            if let Some(repr) = &r.longrepr {
                let header = palette.bold_red(&format!("  ── {} ──", r.nodeid));
                self.out_line(sink, &header);
                for l in repr.trim_end().lines() {
                    self.out_line(sink, &format!("  {l}"));
                }
            }
        }
    }

    /// One TAP test point per test as it finishes; failure text follows as
    /// `#` diagnostic lines. The trailing plan comes from [`tap_plan`] so
    /// the count always matches the points emitted.
    fn on_report_tap(&mut self, sink: &mut Sink, r: &Report) {
        let Some(line) = tap_result_line(self.done + 1, r) else {
            return;
        };
        self.done += 1;
        sink.out_line(&line);
        if r.outcome == "failed" {
            if let Some(repr) = &r.longrepr {
                for l in repr.trim_end().lines() {
                    sink.out_line(&format!("# {l}"));
                }
            }
        }
    }

    /// Close a TAP stream: a `not ok` point per collection error (its
    /// traceback as `#` diagnostics), then the trailing `1..N` plan (valid TAP
    /// when the plan comes last), N = test points actually emitted. Without
    /// the collect-error points a suite whose only module fails to import
    /// would close as `1..0`, which TAP consumers read as skip-all (green).
    pub fn tap_plan(&mut self, sink: &mut Sink, collect_errors: &[(String, String)]) {
        for (path, longrepr) in collect_errors {
            self.done += 1;
            sink.out_line(&format!(
                "not ok {} - {} # collection error",
                self.done, path
            ));
            for l in longrepr.trim_end().lines() {
                sink.out_line(&format!("# {l}"));
            }
        }
        sink.out_line(&format!("1..{}", self.done));
    }

    /// One TeamCity service-message group per test. Retroactive
    /// `testStarted`/`testFinished` pairs are fine (duration rides on the
    /// attribute); emitting the group at once avoids parallel interleaving.
    fn on_report_teamcity(&mut self, sink: &mut Sink, r: &Report) {
        let Some(messages) = teamcity_messages(r) else {
            return;
        };
        if r.when != "teardown" {
            self.done += 1;
        }
        sink.out_line(&messages);
    }

    /// One NDJSON object per phase report, to stdout (no footer in Json
    /// mode), flushed on the stream timer (see [`Sink::buffer_out`]). `longrepr` rides only on failures (it's large); `worker`
    /// only in pool runs.
    fn on_report_json(sink: &mut Sink, worker: Option<usize>, r: &Report) {
        let line = sink.testreport_line(worker, r);
        sink.out_line(&line);
        sink.flush_if_due();
    }

    /// Stream a `collecterror` line to stdout, but only under `--output json`
    /// (other modes render collection errors in the end-of-run summary, so
    /// emitting mid-stream would corrupt their human output). The `--stream-json`
    /// side channel gets the same event independently via
    /// [`Sink::emit_collect_error`]. No-op in every non-json mode.
    pub fn on_collect_error(&self, sink: &mut Sink, path: &str, longrepr: &str) {
        if self.mode == Mode::Json {
            sink.out_line(&collecterror_json(path, longrepr).to_string());
        }
    }

    /// Close the dot line before failures/summary print.
    pub fn finish(&mut self, sink: &mut Sink) {
        if let Some(f) = &mut self.footer {
            f.finish(sink.out());
        }
        if matches!(
            self.mode,
            Mode::Verbose | Mode::Bar | Mode::Tap | Mode::Teamcity | Mode::Pytest
        ) {
            return;
        }
        if self.col > 0 {
            match self.pct_suffix() {
                Some(tail) => sink.out_line(&tail),
                None => sink.out_line(""),
            }
        }
    }
}

/// One phase [`Report`] as the streaming-JSON `testreport` object: the
/// single source of truth for that shape, shared by `--output json` (stdout)
/// and `--stream-json` (side channel), so both stay byte-identical.
/// `lineno`/`worker` are omitted when absent; `longrepr` rides failures only.
/// Serialized straight from the borrowed report (no `serde_json::Value` tree
/// per report). Fields are in sorted order: the bytes match what a `json!`
/// object (a sorted map) wrote before.
#[derive(serde::Serialize)]
pub(crate) struct TestReportJson<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    cpu: Option<f64>,
    duration: f64,
    event: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    lineno: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    longrepr: Option<&'a str>,
    nodeid: &'a str,
    outcome: &'a str,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    quarantined: bool,
    #[serde(
        skip_serializing_if = "<[_]>::is_empty",
        serialize_with = "sections_json"
    )]
    sections: &'a [(String, String)],
    #[serde(skip_serializing_if = "Option::is_none")]
    start: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop: Option<f64>,
    wasxfail: bool,
    when: &'a str,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "worker_json"
    )]
    worker: Option<usize>,
}

impl<'a> TestReportJson<'a> {
    pub(crate) fn new(worker: Option<usize>, r: &'a Report, quarantined: bool) -> Self {
        // Phase wall-clock bounds (epoch seconds), for a per-worker timeline:
        // both or neither.
        let (start, stop) = match (r.start, r.stop) {
            (Some(a), Some(b)) => (Some(a), Some(b)),
            _ => (None, None),
        };
        Self {
            // Call-phase CPU time (process_time), present when measured
            // (`--doctor` or a stream consumer). wall (`duration`) >> `cpu`
            // means the test waited (sleep/IO) rather than computed: the
            // inline wait-bound signal for editors. Setup / teardown reports
            // also carry CPU for the doctor; the stream keeps its documented
            // call-phase-only shape.
            cpu: r.cpu.filter(|_| r.when == "call"),
            duration: (r.duration * 10_000.0).round() / 10_000.0,
            event: "testreport",
            lineno: r.lineno,
            longrepr: r.longrepr.as_deref().filter(|_| r.outcome == "failed"),
            nodeid: &r.nodeid,
            outcome: &r.outcome,
            quarantined,
            // Captured stdout/stderr/log, present when a stream consumer
            // requested it (RSTEST_STREAM_OUTPUT) or on a failure. Omitted
            // when empty so quiet tests stay one compact line.
            sections: &r.sections,
            start,
            stop,
            wasxfail: r.wasxfail,
            when: &r.when,
            worker,
        }
    }
}

fn sections_json<S: serde::Serializer>(
    sections: &&[(String, String)],
    s: S,
) -> Result<S::Ok, S::Error> {
    #[derive(serde::Serialize)]
    struct Section<'a> {
        name: &'a str,
        text: &'a str,
    }
    s.collect_seq(sections.iter().map(|(name, text)| Section { name, text }))
}

fn worker_json<S: serde::Serializer>(worker: &Option<usize>, s: S) -> Result<S::Ok, S::Error> {
    match worker {
        Some(w) => s.collect_str(&format_args!("gw{w}")),
        None => s.serialize_none(),
    }
}

/// Serialize a collection/import failure as the streaming-JSON `collecterror`
/// object — shared by `--output json` (stdout) and `--stream-json` (side
/// channel) so a Test Explorer can mark a failing file red mid-run instead of
/// waiting for the end-of-run snapshot. `path` is the failing collector
/// (rootdir-relative file / nodeid); `longrepr` is the traceback.
pub(crate) fn collecterror_json(path: &str, longrepr: &str) -> serde_json::Value {
    serde_json::json!({
        "event": "collecterror",
        "path": path,
        "longrepr": longrepr,
    })
}

/// pytest's `_get_raw_skip_reason`: the user's part of a skip/xfail/xpass
/// reason, without the `Skipped: ` / `reason: ` prefixes pytest adds.
fn skip_reason(r: &Report) -> Option<&str> {
    if let Some(reason) = r.xfail_reason.as_deref() {
        return Some(reason.strip_prefix("reason: ").unwrap_or(reason));
    }
    if r.outcome != "skipped" {
        return None;
    }
    let reason = r.skip_reason.as_deref()?;
    Some(match reason.strip_prefix("Skipped: ") {
        Some(rest) => rest,
        None if reason == "Skipped" => "",
        None => reason,
    })
}

/// The TAP test point for a phase report, or None when it emits nothing.
/// xfail = `not ok # TODO`, xpass = `ok # TODO`, skip = `ok # SKIP`. A
/// failed teardown gets its own point so the plan matches points emitted.
fn tap_result_line(n: usize, r: &Report) -> Option<String> {
    use OutcomeKind::*;
    let kind = outcome_kind(r)?;
    let directive = |tag: &str, reason: Option<&str>| match reason {
        Some(why) if !why.is_empty() => format!(" # {tag} {}", why.replace(['\n', '\r'], " ")),
        _ => format!(" # {tag}"),
    };
    let line = match kind {
        Pass => format!("ok {n} - {}", r.nodeid),
        XPass => format!(
            "ok {n} - {}{}",
            r.nodeid,
            directive("TODO", Some("unexpectedly passed"))
        ),
        Fail | SubFail => format!("not ok {n} - {}", r.nodeid),
        SubPass | SubSkip | SubXFail => return None,
        XFail => format!(
            "not ok {n} - {}{}",
            r.nodeid,
            directive("TODO", Some("expected failure"))
        ),
        Skip => format!(
            "ok {n} - {}{}",
            r.nodeid,
            directive("SKIP", r.skip_reason.as_deref())
        ),
        SetupError => format!("not ok {n} - {} # setup error", r.nodeid),
        TeardownError => format!("not ok {n} - {} # teardown error", r.nodeid),
    };
    Some(line)
}

/// The TeamCity service-message group for a phase report, or None when it
/// emits nothing. `testStarted` precedes every result so output attributes
/// correctly; duration rides on `testFinished` in milliseconds.
fn teamcity_messages(r: &Report) -> Option<String> {
    use OutcomeKind::*;
    let kind = outcome_kind(r)?;
    let name = tc_escape(&r.nodeid);
    let started = format!("##teamcity[testStarted name='{name}']");
    let finished = format!(
        "##teamcity[testFinished name='{name}' duration='{}']",
        (r.duration * 1000.0).round() as u64
    );
    let middle = match kind {
        // xpass rides through as a plain pass (TeamCity has no xpass concept).
        Pass | XPass => None,
        Fail | SubFail | SetupError | TeardownError => {
            let details = r.longrepr.as_deref().unwrap_or("");
            Some(format!(
                "##teamcity[testFailed name='{name}' message='{} failed' details='{}']",
                r.when,
                tc_escape(details)
            ))
        }
        // Not a test of its own: the parent's report carries the verdict.
        SubPass | SubSkip | SubXFail => return None,
        Skip | XFail => {
            let why = if r.wasxfail {
                "expected failure (xfail)".to_string()
            } else {
                r.skip_reason.clone().unwrap_or_else(|| "skipped".into())
            };
            Some(format!(
                "##teamcity[testIgnored name='{name}' message='{}']",
                tc_escape(&why)
            ))
        }
    };
    Some(match middle {
        Some(m) => format!("{started}\n{m}\n{finished}"),
        None => format!("{started}\n{finished}"),
    })
}

/// TeamCity messages for collection errors: a failed pseudo-test per broken
/// collector (as the teamcity-messages pytest plugin reports them), so a
/// module that cannot import fails the build's test view instead of only
/// the exit code. Empty when collection was clean.
pub fn teamcity_collect_error_messages(errors: &[(String, String)]) -> String {
    errors
        .iter()
        .map(|(path, longrepr)| {
            let name = tc_escape(path);
            format!(
                "##teamcity[testStarted name='{name}']\n\
                 ##teamcity[testFailed name='{name}' message='collection error' details='{}']\n\
                 ##teamcity[testFinished name='{name}' duration='0']",
                tc_escape(longrepr)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// TeamCity WARNING build messages for tests that passed only after reruns.
/// The run stays green; these surface the flake as build-log warnings.
/// Empty when nothing flaked.
pub fn teamcity_flaky_messages(flaky: &[(String, u32)]) -> String {
    flaky
        .iter()
        .map(|(nodeid, attempts)| {
            format!(
                "##teamcity[message text='flaky: {} passed only after {attempts} rerun{}' status='WARNING']",
                tc_escape(nodeid),
                if *attempts > 1 { "s" } else { "" }
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// TeamCity service-message value escaping.
fn tc_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '|' => out.push_str("||"),
            '\'' => out.push_str("|'"),
            '\n' => out.push_str("|n"),
            '\r' => out.push_str("|r"),
            '[' => out.push_str("|["),
            ']' => out.push_str("|]"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests;
