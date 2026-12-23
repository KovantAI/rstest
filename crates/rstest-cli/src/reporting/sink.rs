//! The output sink: the single owner of the process's stdout/stderr streams
//! plus the output policy (palette, quiet). Every line of user-facing output
//! flows through here instead of a bare `println!`/`eprintln!`, which (a) lets
//! tests capture output without spawning a process and (b) puts stream choice,
//! flushing, and the live [`StatusFooter`](super::status::StatusFooter)
//! repaint in one place.
//!
//! Convention: **stdout** carries machine-consumable streams (JSON/TAP/…),
//! banners, and result summaries; **stderr** carries diagnostics. Use
//! [`Sink::out_line`]/[`Sink::out_inline`] for the former, [`Sink::warn`] for
//! the latter.
//!
//! Broken-pipe writes are swallowed rather than panicking: a run piped into
//! `head` (or a consumer that exits early) must not abort the test runner the
//! way a bare `println!` would.

use std::io::{self, Write};
#[cfg(test)]
use std::sync::{Arc, Mutex};

use crate::reporting::color::Palette;
use crate::reporting::report::TbStyle;

/// How often buffered reports are flushed to `--stream-json` and, under
/// `--output json`, to stdout (see [`Sink::flush_if_due`]); other events
/// flush at once.
const STREAM_FLUSH_EVERY: std::time::Duration = std::time::Duration::from_millis(100);

/// Owns the two output streams and the output policy. Threaded as
/// `&mut Sink` through the run pipeline.
pub struct Sink {
    out: Box<dyn Write + Send>,
    err: Box<dyn Write + Send>,
    palette: Palette,
    /// pytest's `--tb` style: shapes the failures block and bar mode's
    /// inline failures.
    tb: TbStyle,
    report_chars: String,
    /// `-vv` or more: `-v` lines show skip/xfail reasons untrimmed.
    very_verbose: bool,
    /// Terminal columns, for trimming those reasons at `-v`.
    columns: usize,
    /// Optional `--stream-json` sink: a side channel that receives one NDJSON
    /// object per test-phase report as the run progresses, independent of the
    /// human stdout/stderr. `None` unless `--stream-json` was given.
    stream: Option<Box<dyn Write + Send>>,
    /// When the buffered streams were last flushed (see [`STREAM_FLUSH_EVERY`]).
    flushed: std::time::Instant,
    /// stdout sits behind a `BufWriter` (`--output json`, see
    /// [`Sink::buffer_out`]): flushed on the same timer as the stream.
    out_buffered: bool,
    /// The run's quarantine (`--quarantine` file plus the auto set), known
    /// before dispatch: a failed `testreport` it matches is streamed with
    /// `"quarantined": true`. Provisional: the auto set's cap is applied only
    /// after the run (see [`Sink::set_quarantine`]).
    quarantine: Option<regex::RegexSet>,
}

impl Sink {
    /// The real sink writing to the process stdout/stderr.
    pub fn stdio(palette: Palette) -> Self {
        Self {
            out: Box::new(io::stdout()),
            err: Box::new(io::stderr()),
            palette,
            tb: TbStyle::Full,
            report_chars: "fE".into(),
            very_verbose: false,
            columns: super::status::terminal_width(),
            stream: None,
            flushed: std::time::Instant::now(),
            out_buffered: false,
            quarantine: None,
        }
    }

    /// A sink whose streams are in-memory buffers, for tests. The returned
    /// [`Captured`] shares the buffers, so output written after this call is
    /// visible through it. Palette is colorless by default (plain assertions).
    #[cfg(test)]
    pub fn captured() -> (Self, Captured) {
        let out = SharedBuf::default();
        let err = SharedBuf::default();
        let captured = Captured {
            out: out.0.clone(),
            err: err.0.clone(),
        };
        let sink = Self {
            out: Box::new(out),
            err: Box::new(err),
            palette: Palette::default(),
            tb: TbStyle::Full,
            report_chars: "fE".into(),
            very_verbose: false,
            columns: 80,
            stream: None,
            flushed: std::time::Instant::now(),
            out_buffered: false,
            quarantine: None,
        };
        (sink, captured)
    }

    /// The active palette (Copy). Callers colorize their own strings, then
    /// hand the finished text to [`Sink::out_line`].
    pub fn palette(&self) -> Palette {
        self.palette
    }

    /// The run's `--tb` style (default: a full block per failure).
    pub fn tb_style(&self) -> TbStyle {
        self.tb
    }

    /// Set the run's `--tb` style, resolved once from the session options.
    pub fn set_tb_style(&mut self, tb: TbStyle) {
        self.tb = tb;
    }

    /// The run's resolved `-r` chars (see [`crate::reporting::report::report_chars`]).
    pub fn report_chars(&self) -> &str {
        &self.report_chars
    }

    /// Set the run's `-r` chars, resolved once from the session options.
    pub fn set_report_chars(&mut self, chars: String) {
        self.report_chars = chars;
    }

    /// `-vv` or more (see [`Sink::set_very_verbose`]).
    pub fn very_verbose(&self) -> bool {
        self.very_verbose
    }

    /// Set from the session options' `-v` count, resolved once.
    pub fn set_very_verbose(&mut self, v: bool) {
        self.very_verbose = v;
    }

    /// Terminal columns (the tty, else `COLUMNS`, else 80).
    pub fn columns(&self) -> usize {
        self.columns
    }

    /// A full stdout line (newline appended).
    pub fn out_line(&mut self, text: &str) {
        let _ = writeln!(self.out, "{text}");
    }

    /// stdout without a trailing newline, flushed immediately (progress dots,
    /// prompts). Bare writes to stdout are otherwise line-buffered on a tty.
    pub fn out_inline(&mut self, text: &str) {
        let _ = write!(self.out, "{text}");
        let _ = self.out.flush();
    }

    /// A stderr diagnostic line. Use for degraded modes, ignored flags, and
    /// informational notices — anything that isn't the machine-readable
    /// stdout stream.
    pub fn warn(&mut self, text: &str) {
        // Progress dots may still sit in stdout's buffer off a tty (see
        // `status::OFF_TTY_FLUSH_EVERY`): out first, so a merged log keeps
        // the order they were printed in.
        let _ = self.out.flush();
        let _ = writeln!(self.err, "{text}");
    }

    /// Raw stdout handle, for callers that stream a large pre-formatted blob
    /// (merged child reports, JSON envelopes). The live footer, if any, must
    /// already be finished — this bypasses footer repaint.
    pub fn out(&mut self) -> &mut dyn Write {
        &mut self.out
    }

    /// Raw stderr handle, counterpart to [`Sink::out`].
    pub fn err(&mut self) -> &mut dyn Write {
        let _ = self.out.flush(); // keep stdout first, as in `warn`
        &mut self.err
    }

    /// Put stdout behind a `BufWriter` (`--output json`): one NDJSON line per
    /// report is otherwise one write each, as stdout is line-buffered.
    /// Flushed by [`Sink::flush_if_due`] / [`Sink::flush_now`], before any
    /// stderr write (see [`Sink::warn`]), and when the sink drops.
    pub fn buffer_out(&mut self) {
        let inner = std::mem::replace(&mut self.out, Box::new(io::sink()));
        self.out = Box::new(io::BufWriter::with_capacity(64 * 1024, inner));
        self.out_buffered = true;
    }

    /// Attach a `--stream-json` sink. Every subsequent [`Sink::emit_report`] /
    /// [`Sink::emit_event`] writes one NDJSON line here, flushed immediately so
    /// a fifo/tailing reader (a Test Explorer) sees each event live.
    pub fn attach_stream(&mut self, stream: Box<dyn Write + Send>) {
        self.stream = Some(Box::new(io::BufWriter::new(stream)));
    }

    /// Emit one NDJSON `testreport` object to the stream sink (no-op unless
    /// `--stream-json` is attached). Uses the exact same serializer as
    /// `--output json`, so the side channel and the stdout stream carry a
    /// byte-identical schema — one live mirror of a [`proto::Report`] per phase.
    /// Write/flush errors are swallowed like the rest of `Sink`: a reader that
    /// hung up must not abort the run.
    pub fn emit_report(&mut self, worker: Option<usize>, r: &crate::proto::Report) {
        if self.stream.is_some() {
            let line = self.testreport_line(worker, r);
            if let Some(s) = self.stream.as_mut() {
                let _ = writeln!(s, "{line}");
            }
            self.flush_if_due();
        }
    }

    /// Flush the `--stream-json` side channel and buffered stdout if
    /// [`STREAM_FLUSH_EVERY`] has passed. Reports are flushed this way, so a
    /// busy run costs a write per interval rather than per report; the event
    /// loop's idle tick calls it too, so a reader still sees the last reports
    /// of a burst.
    pub fn flush_if_due(&mut self) {
        if (self.stream.is_some() || self.out_buffered)
            && self.flushed.elapsed() >= STREAM_FLUSH_EVERY
        {
            self.flush_now();
        }
    }

    /// Flush the `--stream-json` side channel and buffered stdout now: for
    /// an event loop about to block with no idle tick (the single-worker
    /// session), so a reader is not left a burst behind during a slow test.
    pub fn flush_now(&mut self) {
        if let Some(s) = self.stream.as_mut() {
            let _ = s.flush();
        }
        if self.out_buffered {
            let _ = self.out.flush();
        }
        self.flushed = std::time::Instant::now();
    }

    /// The run's quarantine matcher, for [`Sink::testreport`]. The flag it
    /// puts on a streamed failure is provisional: when more auto-quarantined
    /// tests fail than `--auto-quarantine-max` allows, the post-run demotion
    /// keeps them failed. `--report-json` is authoritative.
    pub fn set_quarantine(&mut self, matcher: Option<regex::RegexSet>) {
        self.quarantine = matcher;
    }

    /// The streaming-JSON `testreport` line for `r` (shared by `--output
    /// json` and `--stream-json`): [`TestReportJson`] plus
    /// `"quarantined": true` on a failure the run's quarantine matches.
    ///
    /// [`TestReportJson`]: crate::reporting::progress::TestReportJson
    pub fn testreport_line(&self, worker: Option<usize>, r: &crate::proto::Report) -> String {
        let quarantined = r.outcome == "failed"
            && self
                .quarantine
                .as_ref()
                .is_some_and(|q| q.is_match(&r.nodeid));
        let line = crate::reporting::progress::TestReportJson::new(worker, r, quarantined);
        serde_json::to_string(&line).expect("plain data")
    }

    /// Emit one NDJSON `collecterror` object to the stream sink (no-op unless
    /// `--stream-json` is attached). Same serializer and schema as `--output
    /// json`, so an import/collection failure surfaces live on the side channel.
    pub fn emit_collect_error(&mut self, path: &str, longrepr: &str) {
        if self.stream.is_some() {
            let line = crate::reporting::progress::collecterror_json(path, longrepr);
            self.emit_event(line);
        }
    }

    /// Emit an arbitrary NDJSON event to the stream sink (e.g. the closing
    /// `sessionfinish` envelope). No-op unless a `--stream-json` sink is
    /// attached. Flushed per line so a fifo/tailing reader sees it immediately.
    pub fn emit_event(&mut self, value: serde_json::Value) {
        if let Some(s) = self.stream.as_mut() {
            let _ = writeln!(s, "{value}");
            let _ = s.flush();
        }
    }

    /// Test seam: route the `--stream-json` side channel into an in-memory
    /// buffer and return a handle to read it, so cross-module tests (fold /
    /// finalize wiring) can assert what the stream emitted.
    #[cfg(test)]
    pub fn attach_captured_stream(&mut self) -> Arc<Mutex<Vec<u8>>> {
        let buf = SharedBuf::default();
        let handle = buf.0.clone();
        self.stream = Some(Box::new(buf));
        handle
    }
}

/// Shared handle to a [`Sink::captured`] sink's buffers.
#[cfg(test)]
pub struct Captured {
    out: Arc<Mutex<Vec<u8>>>,
    err: Arc<Mutex<Vec<u8>>>,
}

#[cfg(test)]
impl Captured {
    /// Everything written to stdout so far, lossily decoded.
    pub fn out(&self) -> String {
        String::from_utf8_lossy(&self.out.lock().unwrap()).into_owned()
    }

    /// Everything written to stderr so far, lossily decoded.
    pub fn err(&self) -> String {
        String::from_utf8_lossy(&self.err.lock().unwrap()).into_owned()
    }
}

/// A `Write` backed by a shared byte buffer. Clones share one buffer, so the
/// sink can own one clone while [`Captured`] reads another.
#[cfg(test)]
#[derive(Clone, Default)]
struct SharedBuf(Arc<Mutex<Vec<u8>>>);

#[cfg(test)]
impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests;
