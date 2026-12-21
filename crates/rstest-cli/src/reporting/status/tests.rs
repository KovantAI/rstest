use super::{bar_header, head, last_row, summary_bar, tail, BAR_WIDTH};
use crate::reporting::color::Palette;

#[test]
fn summary_bar_segments_total_width() {
    let p = Palette::default(); // colorless: output is raw block chars
                                // all green, full width
    assert_eq!(summary_bar(4, 0, 0, &p), "█".repeat(BAR_WIDTH));
    // empty run → dim empty bar (no color when palette off)
    assert_eq!(summary_bar(0, 0, 0, &p), "░".repeat(BAR_WIDTH));
    // mixed: segments sum to exactly BAR_WIDTH, no spurious slack
    let mixed = summary_bar(3, 1, 0, &p);
    assert_eq!(mixed.chars().filter(|c| *c == '█').count(), BAR_WIDTH);
}

#[test]
fn summary_bar_slack_skips_empty_buckets() {
    let p = Palette::default();
    // yellow==0: rounding slack must not paint yellow blocks. With the
    // palette off we can't see color, but the count must still be full
    // and the construction must not panic on uneven division.
    let s = summary_bar(2, 1, 0, &p);
    assert_eq!(s.chars().filter(|c| *c == '█').count(), BAR_WIDTH);
}

#[test]
fn bar_header_fills_proportionally() {
    assert_eq!(bar_header(0, 4, 4), "░░░░   0% (0/4)");
    assert_eq!(bar_header(2, 4, 4), "██░░  50% (2/4)");
    assert_eq!(bar_header(4, 4, 4), "████ 100% (4/4)");
}

#[test]
fn bar_header_clamps_overcount() {
    // a crash-fabricated over-count must not overflow the bar / pct
    assert_eq!(bar_header(9, 4, 4), "████ 100% (4/4)");
}

#[test]
fn tail_truncates_long_ids() {
    assert_eq!(tail("short", 90), "short");
    let long = "x".repeat(100);
    assert_eq!(tail(&long, 90).len(), 90);
}

#[test]
fn tail_counts_chars_not_bytes() {
    // A multibyte char near the cut: never longer than asked, never a
    // broken codepoint, never a panic.
    let s = format!("{}é{}", "a".repeat(8), "b".repeat(3));
    assert_eq!(tail(&s, 4), "ébbb");
    assert_eq!(tail(&s, 3), "bbb");
    let t = format!("{}écho", "a".repeat(8));
    assert_eq!(tail(&t, 5), "aécho");
    assert_eq!(tail("ééé", 0), "");
}

#[test]
fn head_cuts_on_chars() {
    assert_eq!(head("████ 50%", 3), "███");
    assert_eq!(head("short", 90), "short");
}

#[test]
fn last_row_reprints_only_the_wrapped_remainder() {
    // Fits: the whole line.
    assert_eq!(last_row("....", 10), "....");
    // 12 chars at width 5: rows of 5, 5, 2; the cursor's row holds 2.
    assert_eq!(last_row("abcdefghijkl", 5), "kl");
    // Exactly two rows: the second full row (pending wrap).
    assert_eq!(last_row("abcdefghij", 5), "fghij");
    // Color escapes take no column and stay with their char.
    let dots = "\x1b[32m.\x1b[0m".repeat(7);
    assert_eq!(
        last_row(&dots, 5),
        "\x1b[0m\x1b[32m.\x1b[0m\x1b[32m.\x1b[0m"
    );
}

use super::StatusFooter;

/// Drive `f` and return what it wrote.
fn written(f: &mut StatusFooter, act: impl FnOnce(&mut StatusFooter, &mut Vec<u8>)) -> String {
    let mut buf = Vec::new();
    act(f, &mut buf);
    String::from_utf8(buf).unwrap()
}

#[test]
fn disabled_footer_passes_output_through_untouched() {
    let mut f = StatusFooter::new(2, false);
    f.set_total(3);
    let out = written(&mut f, |f, w| {
        f.item_started(w, 0, "t::a".into());
        f.print_inline(w, ".");
        f.print_inline(w, "F");
        f.item_finished(w, 0);
        f.tick(w);
        f.print_line(w, " [ 33%]");
        f.finish(w);
    });
    assert_eq!(out, ".F [ 33%]\n");
}

#[test]
fn live_footer_paints_counter_workers_and_returns_cursor() {
    let mut f = StatusFooter::new(2, true);
    // Unknown total: a plain done counter; an idle slot says so.
    let out = written(&mut f, |f, w| f.item_started(w, 0, "t::a".into()));
    assert!(
        out.starts_with("\n\x1b[2m[0 done]\x1b[0m\n\x1b[2mgw0 "),
        "{out:?}"
    );
    assert!(out.contains("s\x1b[0m t::a\n"), "{out:?}");
    assert!(out.contains("\x1b[2mgw1    idle\x1b[0m\n"), "{out:?}");
    // Blank + header + 2 workers: back up exactly 4 rows.
    assert!(out.ends_with("\x1b[4A\r"), "{out:?}");

    // Known total, mid-run: done/total plus an ETA; the old footer is
    // erased first.
    f.set_total(4);
    std::thread::sleep(super::REPAINT_EVERY); // past the repaint throttle
    let out = written(&mut f, |f, w| f.item_finished(w, 0));
    assert!(out.starts_with("\x1b[0J\n\x1b[2m[1/4 ~"), "{out:?}");
    assert!(out.contains("s left]\x1b[0m\n"), "{out:?}");
    assert!(out.contains("gw0    idle"), "{out:?}");

    // Inline output is reprinted after the cursor returns, so the next
    // char lands after it.
    std::thread::sleep(super::REPAINT_EVERY);
    let out = written(&mut f, |f, w| f.print_inline(w, ".."));
    assert!(out.starts_with("\x1b[0J.."), "{out:?}");
    assert!(out.ends_with("\x1b[4A\r.."), "{out:?}");
    // A full line ends the pending one: nothing to reprint after it.
    std::thread::sleep(super::REPAINT_EVERY);
    let out = written(&mut f, |f, w| f.print_line(w, " [ 25%]"));
    assert!(out.starts_with("\x1b[0J [ 25%]\n\n"), "{out:?}");
    assert!(out.ends_with("\x1b[4A\r"), "{out:?}");

    // All done: no ETA. Finishes inside the throttle window paint nothing;
    // the next paint (here a tick) shows the final count.
    let out = written(&mut f, |f, w| {
        for _ in 0..3 {
            f.item_finished(w, 1);
        }
    });
    assert_eq!(out, "", "within the repaint interval");
    std::thread::sleep(super::REPAINT_EVERY);
    let out = written(&mut f, |f, w| f.tick(w));
    assert!(out.contains("[4/4]\x1b[0m"), "{out:?}");

    // finish() wipes the footer for good; later output is bare.
    let out = written(&mut f, |f, w| {
        f.finish(w);
        f.print_line(w, "summary");
        f.tick(w);
    });
    assert_eq!(out, "\x1b[0Jsummary\n");
}

#[test]
fn live_bar_header_fills_with_progress() {
    let mut f = StatusFooter::new(1, true);
    f.set_bar(true);
    f.set_total(4);
    std::thread::sleep(super::REPAINT_EVERY); // past the repaint throttle
    let out = written(&mut f, |f, w| f.item_finished(w, 0));
    assert!(out.contains("█"), "{out:?}");
    assert!(out.contains("░"), "{out:?}");
    assert!(out.contains("  25% (1/4) ~"), "{out:?}");
    // A worker slot past the configured count is ignored, not a panic.
    let out = written(&mut f, |f, w| f.item_started(w, 7, "t::x".into()));
    assert!(!out.contains("t::x"), "{out:?}");
}

#[test]
fn narrow_footer_lines_fit_the_width() {
    use super::StatusFooter;
    let mut f = StatusFooter::new(2, true);
    f.set_total(29);
    f.set_bar(true);
    let mut buf: Vec<u8> = Vec::new();
    f.item_started(&mut buf, 0, format!("tests/{}::test_x", "y".repeat(80)));
    let text = String::from_utf8(buf).unwrap();
    let plain = regex::Regex::new(r"\x1b\[[0-9;]*[A-Za-z]")
        .unwrap()
        .replace_all(&text, "");
    // The width comes from the tty, else COLUMNS, else 80: any of
    // them is at most this generous bound once the 90-col cut is gone.
    let width = super::terminal_width();
    for line in plain.split(['\n', '\r']) {
        assert!(line.chars().count() < width, "{line:?} wider than {width}");
    }
}

/// Off a tty the dots are not flushed one by one (a write syscall per test),
/// but at most every `OFF_TTY_FLUSH_EVERY`, and `finish` always flushes.
#[test]
fn off_a_tty_dots_are_flushed_on_a_timer_not_per_dot() {
    #[derive(Default)]
    struct Counting {
        flushes: usize,
    }
    impl std::io::Write for Counting {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.flushes += 1;
            Ok(())
        }
    }
    let mut w = Counting::default();
    let mut footer = super::StatusFooter::new(2, false);
    for _ in 0..1000 {
        footer.print_inline(&mut w, ".");
        footer.item_finished(&mut w, 0);
    }
    assert_eq!(w.flushes, 0, "flushed within the first interval");
    std::thread::sleep(super::OFF_TTY_FLUSH_EVERY);
    footer.print_inline(&mut w, ".");
    assert_eq!(w.flushes, 1);
    footer.finish(&mut w);
    assert_eq!(w.flushes, 2);
}

/// On a tty, within `REPAINT_EVERY` of a paint: footer-only changes don't
/// repaint, a dot is written in place (footer left on screen), and a dot
/// that would reach the last column, or a full line, still repaints.
#[test]
fn live_footer_repaints_at_most_every_interval() {
    let mut f = StatusFooter::new(1, true);
    f.width = Some((
        10,
        std::time::Instant::now() + std::time::Duration::from_secs(60),
    ));
    written(&mut f, |f, w| f.item_started(w, 0, "t::a".into()));

    assert_eq!(written(&mut f, |f, w| f.item_finished(w, 0)), "");
    assert_eq!(
        written(&mut f, |f, w| f.item_started(w, 0, "t::b".into())),
        ""
    );
    assert_eq!(written(&mut f, |f, w| f.tick(w)), "");
    // Colored dots take one column each: 9 fit in the 9 usable columns.
    let dot = "\x1b[32m.\x1b[0m";
    for _ in 0..9 {
        assert_eq!(written(&mut f, |f, w| f.print_inline(w, dot)), dot);
    }
    // The 10th would fill the last column: erase, write, repaint.
    let out = written(&mut f, |f, w| f.print_inline(w, dot));
    assert!(out.starts_with(&format!("\x1b[0J{dot}")), "{out:?}");
    assert!(out.contains("\x1b[3A\r"), "{out:?}");
    // Full lines are held while the footer is fresh.
    assert_eq!(written(&mut f, |f, w| f.print_line(w, " [ 50%]")), "");
    assert_eq!(written(&mut f, |f, w| f.print_line(w, "next")), "");
    // A dot behind them can't go in place (it belongs after them): it
    // paints at once, held lines first, with one erase.
    let out = written(&mut f, |f, w| f.print_inline(w, dot));
    assert!(
        out.starts_with(&format!("\x1b[0J [ 50%]\nnext\n{dot}\n")),
        "held lines, the dot, then the footer: {out:?}"
    );
    assert!(out.ends_with(&format!("\x1b[3A\r{dot}")), "{out:?}");
    assert_eq!(out.matches("\x1b[0J").count(), 1, "{out:?}");

    // Past the interval a footer-only change paints held lines too.
    std::thread::sleep(super::REPAINT_EVERY);
    written(&mut f, |f, w| f.tick(w));
    assert_eq!(written(&mut f, |f, w| f.print_line(w, "held")), "");
    std::thread::sleep(super::REPAINT_EVERY);
    let out = written(&mut f, |f, w| f.item_finished(w, 0));
    assert!(out.starts_with("\x1b[0Jheld\n\n"), "{out:?}");

    // finish() writes what is still held.
    std::thread::sleep(super::REPAINT_EVERY);
    written(&mut f, |f, w| f.tick(w));
    written(&mut f, |f, w| f.print_line(w, "last"));
    let out = written(&mut f, |f, w| f.finish(w));
    assert_eq!(out, "\x1b[0Jlast\n");
}
