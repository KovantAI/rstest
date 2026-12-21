//! Live per-worker status footer (nextest-style): a sticky line per worker
//! plus progress/ETA header. Interactive terminals only (see
//! [`Palette::live`]); a no-op elsewhere. RELATIVE cursor moves survive
//! scroll; all output must flow through print_line/print_inline. Every
//! footer line is cut to the terminal width, so none wraps and the
//! cursor-up count stays exact.

use std::io::Write;
use std::time::Instant;

use crate::reporting::color::Palette;

/// The sticky per-worker footer + progress header. All run output must flow
/// through [`StatusFooter::print_line`]/[`StatusFooter::print_inline`] so the
/// footer is erased and repainted around it. A no-op off a tty.
pub struct StatusFooter {
    enabled: bool,
    /// nodeid + start time per worker slot for in-flight items.
    running: Vec<Option<(String, Instant)>>,
    done: usize,
    total: Option<usize>,
    started: Instant,
    /// Number of footer lines currently painted below the rest cursor (0 when
    /// nothing is on screen). Used to move back up by a RELATIVE amount, which
    /// survives terminal scroll - an absolute saved cursor (DECSC) does not.
    painted_lines: usize,
    /// The current real-output line that has not been terminated with a
    /// newline yet (progress dots). Reprinted after each repaint so the rest
    /// cursor lands at the true end of output, not column 0.
    tail_line: String,
    /// Bar mode: render a filled progress bar as the header instead of the
    /// plain `[done/total]` counter.
    bar: bool,
    /// Off a tty: when output was last flushed (see [`OFF_TTY_FLUSH_EVERY`]).
    last_flush: Instant,
}

const BAR_WIDTH: usize = 30;

/// Off a tty, flush at most this often. Lines already go out at each
/// newline (stdout is line-buffered); this is for the progress dots, which
/// cost a write syscall each when flushed per test (~193k on pandas), yet
/// should still show up live in a CI log. An idle run still flushes: the
/// event loop's idle tick refreshes the footer.
const OFF_TTY_FLUSH_EVERY: std::time::Duration = std::time::Duration::from_millis(100);

impl StatusFooter {
    /// Create a footer for `workers` slots. `live` is the palette's
    /// interactive-terminal decision; without it every call is a no-op.
    pub fn new(workers: usize, live: bool) -> Self {
        Self {
            enabled: live,
            running: vec![None; workers],
            done: 0,
            total: None,
            started: Instant::now(),
            painted_lines: 0,
            tail_line: String::new(),
            bar: false,
            last_flush: Instant::now(),
        }
    }

    /// Set the total test count (drives the header counter / bar).
    pub fn set_total(&mut self, total: usize) {
        self.total = Some(total);
    }

    /// Toggle bar-mode header (filled progress bar vs. `[done/total]`).
    pub fn set_bar(&mut self, on: bool) {
        self.bar = on;
    }

    /// Record that `worker` started `nodeid`; repaints the footer.
    pub fn item_started(&mut self, w: &mut dyn Write, worker: usize, nodeid: String) {
        if let Some(slot) = self.running.get_mut(worker) {
            *slot = Some((nodeid, Instant::now()));
        }
        self.refresh(w);
    }

    /// Record that `worker` finished its test; bumps the done count and
    /// repaints.
    pub fn item_finished(&mut self, w: &mut dyn Write, worker: usize) {
        if let Some(slot) = self.running.get_mut(worker) {
            *slot = None;
        }
        self.done += 1;
        self.refresh(w);
    }

    /// Periodic tick: refresh elapsed times.
    pub fn tick(&mut self, w: &mut dyn Write) {
        self.refresh(w);
    }

    /// Print a full line of run output (failure blocks, verbose lines...).
    pub fn print_line(&mut self, w: &mut dyn Write, text: &str) {
        self.erase(w);
        let _ = writeln!(w, "{text}");
        self.tail_line.clear();
        self.repaint(w);
    }

    /// Print without newline (progress dots). The text accrues onto the
    /// current real-output line so the rest cursor can be restored after the
    /// footer is repainted.
    pub fn print_inline(&mut self, w: &mut dyn Write, text: &str) {
        self.erase(w);
        let _ = write!(w, "{text}");
        if self.enabled {
            self.tail_line.push_str(text);
        }
        self.repaint(w);
    }

    /// Remove the footer for good (before summary/doctor output).
    pub fn finish(&mut self, w: &mut dyn Write) {
        self.erase(w);
        self.enabled = false;
        let _ = w.flush();
    }

    fn refresh(&mut self, w: &mut dyn Write) {
        self.erase(w);
        self.repaint(w);
    }

    /// Clear the footer. Precondition: cursor is at the rest position (end of
    /// real output) with the footer BELOW it, so `CSI 0J` wipes the footer
    /// without touching prior output. Scroll-safe: no absolute cursor used.
    fn erase(&mut self, w: &mut dyn Write) {
        if !self.enabled || self.painted_lines == 0 {
            return;
        }
        let _ = write!(w, "\x1b[0J");
        self.painted_lines = 0;
    }

    fn repaint(&mut self, w: &mut dyn Write) {
        if !self.enabled {
            if self.last_flush.elapsed() >= OFF_TTY_FLUSH_EVERY {
                let _ = w.flush();
                self.last_flush = Instant::now();
            }
            return;
        }
        let width = terminal_width();
        // Footer lines stop one column short of the edge: a line that fills
        // the row leaves some terminals in a pending-wrap state.
        let room = width.saturating_sub(1).max(1);
        // Footer body is built into `out`, each line newline-terminated, with
        // a leading blank line separating it from the run output above.
        let mut out = String::from("\n");
        let elapsed = self.started.elapsed().as_secs_f64();
        let progress = match self.total {
            Some(t) if t > 0 => {
                let eta = if self.done > 0 && self.done < t {
                    let rate = elapsed / self.done as f64;
                    format!(" ~{:.0}s left", rate * (t - self.done) as f64)
                } else {
                    String::new()
                };
                if self.bar {
                    // Narrow terminal: shrink the bar, keep the numbers.
                    let numbers = bar_header(self.done, t, 0).chars().count() + eta.len();
                    let bar = room.saturating_sub(numbers).min(BAR_WIDTH);
                    format!("{}{eta}", bar_header(self.done, t, bar))
                } else {
                    format!("[{}/{t}{eta}]", self.done)
                }
            }
            // total unknown: a bar has no denominator, fall back to a counter
            _ => format!("[{} done]", self.done),
        };
        let progress = head(progress.trim_start(), room);
        out.push_str(&format!("\x1b[2m{progress}\x1b[0m\n"));
        for (i, slot) in self.running.iter().enumerate() {
            let line = match slot {
                Some((nodeid, since)) => {
                    let secs = since.elapsed().as_secs_f64();
                    let label = format!("gw{i:<2} {secs:>5.1}s");
                    let label = head(&label, room);
                    let left = room.saturating_sub(label.chars().count() + 1);
                    if left == 0 {
                        format!("\x1b[2m{label}\x1b[0m")
                    } else {
                        format!("\x1b[2m{label}\x1b[0m {}", tail(nodeid, left))
                    }
                }
                None => format!("\x1b[2m{}\x1b[0m", head(&format!("gw{i:<2}   idle"), room)),
            };
            out.push_str(&line);
            out.push('\n');
        }
        // Lines printed below the rest cursor: the leading blank, the
        // progress header, and one per worker.
        let lines = 1 + 1 + self.running.len();
        // Move the cursor back UP to the rest line (relative - survives any
        // scroll the paint triggered), return to column 0, and reprint the
        // part of the pending real-output line on that row so the cursor
        // lands at its true end.
        out.push_str(&format!(
            "\x1b[{lines}A\r{}",
            last_row(&self.tail_line, width)
        ));
        let _ = write!(w, "{out}");
        self.painted_lines = lines;
        let _ = w.flush();
    }
}

/// A filled bar header: `█████░░░░░  56% (16/29)`. `done` is clamped to
/// `total` so a fabricated over-count can't overflow the bar.
fn bar_header(done: usize, total: usize, width: usize) -> String {
    let done = done.min(total);
    let filled = (width * done).checked_div(total).unwrap_or(0).min(width);
    let pct = (done * 100).checked_div(total).unwrap_or(0);
    format!(
        "{}{} {pct:>3}% ({done}/{total})",
        "█".repeat(filled),
        "░".repeat(width - filled),
    )
}

/// Final summary bar for Bar mode: a fully-filled bar segmented by outcome
/// (green passed / red failed+error / yellow skipped+xfail+xpass). Rounding
/// slack goes to the dominant bucket so no spurious segment appears.
pub fn summary_bar(green: usize, red: usize, yellow: usize, palette: &Palette) -> String {
    let total = green + red + yellow;
    if total == 0 {
        return palette.dim(&"░".repeat(BAR_WIDTH));
    }
    let mut g = BAR_WIDTH * green / total;
    let mut r = BAR_WIDTH * red / total;
    let mut y = BAR_WIDTH * yellow / total;
    let slack = BAR_WIDTH - (g + r + y);
    if green >= red && green >= yellow {
        g += slack;
    } else if red >= yellow {
        r += slack;
    } else {
        y += slack;
    }
    format!(
        "{}{}{}",
        palette.green(&"█".repeat(g)),
        palette.red(&"█".repeat(r)),
        palette.yellow(&"█".repeat(y)),
    )
}

/// The last `max` chars of a nodeid (one column per char), never longer.
fn tail(s: &str, max: usize) -> &str {
    let n = s.chars().count();
    if n <= max {
        return s;
    }
    let cut = s.char_indices().nth(n - max).map_or(s.len(), |(i, _)| i);
    &s[cut..]
}

/// The first `max` chars of `s` (plain text, one column per char).
fn head(s: &str, max: usize) -> &str {
    let cut = s.char_indices().nth(max).map_or(s.len(), |(i, _)| i);
    &s[..cut]
}

/// The part of a pending output line (progress chars, possibly wrapped by
/// the terminal) that sits on its last screen row: what to reprint after a
/// `\r` to put the cursor back at the line's true end. ANSI color escapes
/// take no column and stay attached to the char they precede.
fn last_row(line: &str, width: usize) -> &str {
    // Byte offset where each visible char's unit starts (its leading
    // escapes included).
    let mut starts = Vec::new();
    let mut unit_start = 0;
    let mut chars = line.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c == '\x1b' {
            // CSI: ESC [ params final-byte
            if chars.peek().is_some_and(|&(_, c)| c == '[') {
                chars.next();
                for (_, c) in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            continue;
        }
        starts.push(unit_start);
        unit_start = i + c.len_utf8();
    }
    let n = starts.len();
    if width == 0 || n <= width {
        return line;
    }
    // A row-filling line ends on its last full row (pending wrap).
    let first = (n - 1) / width * width;
    &line[starts[first]..]
}

/// Columns of the terminal on stdout: the tty's own size, else `COLUMNS`,
/// else 80. Re-read on every repaint so a resize takes effect.
pub(crate) fn terminal_width() -> usize {
    #[cfg(unix)]
    {
        let mut ws = libc::winsize {
            ws_row: 0,
            ws_col: 0,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: TIOCGWINSZ only writes into the winsize we own and pass by
        // pointer; on failure it stays zeroed, which falls through below.
        let rc = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) };
        if rc == 0 && ws.ws_col > 0 {
            return ws.ws_col as usize;
        }
    }
    std::env::var("COLUMNS")
        .ok()
        .and_then(|c| c.trim().parse().ok())
        .filter(|&c: &usize| c > 0)
        .unwrap_or(80)
}

#[cfg(test)]
mod tests;
