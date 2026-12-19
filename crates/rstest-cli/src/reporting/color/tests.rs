use super::*;

fn v(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
    move |k| {
        pairs
            .iter()
            .find(|(n, _)| *n == k)
            .map(|(_, v)| v.to_string())
    }
}

#[test]
fn forced_color_flags_override() {
    let on = Palette::detect(&v(&["--color=yes"]));
    assert_eq!(on.green("ok"), "\x1b[32mok\x1b[0m");
    let off = Palette::detect(&v(&["--color=no"]));
    assert_eq!(off.green("ok"), "ok");
    // last flag wins (pytest semantics for repeated flags)
    let last = Palette::detect(&v(&["--color=yes", "--color=no"]));
    assert_eq!(last.red("x"), "x");
    // The space-separated form, and a later --color=auto handing the
    // decision back to the environment.
    assert!(decide(&v(&["--color", "yes"]), env(&[]), false).enabled);
    assert!(!decide(&v(&["--color=yes", "--color=auto"]), env(&[]), false).enabled);
}

#[test]
fn outcome_palette() {
    let p = Palette::detect(&v(&["--color=yes"]));
    assert!(p.outcome(".").contains("32"));
    assert!(p.outcome("F").contains("31"));
    assert!(p.outcome("s").contains("33"));
}

#[test]
fn tty_gets_color_and_live_footer() {
    let p = decide(&[], env(&[("TERM", "xterm")]), true);
    assert!(p.enabled && p.live());
    let piped = decide(&[], env(&[]), false);
    assert!(!piped.enabled && !piped.live());
    // --color=yes colors a pipe but never moves its cursor.
    let forced = decide(&v(&["--color=yes"]), env(&[]), false);
    assert!(forced.enabled && !forced.live());
}

#[test]
fn dumb_terminal_gets_no_escapes() {
    let p = decide(&[], env(&[("TERM", "dumb")]), true);
    assert!(!p.enabled && !p.live());
    // Asking for color on a dumb terminal still never moves the cursor.
    let p = decide(&v(&["--color=yes"]), env(&[("TERM", "dumb")]), true);
    assert!(p.enabled && !p.live());
}

#[test]
fn no_color_and_color_no_disable_the_footer_too() {
    let p = decide(&[], env(&[("NO_COLOR", "1")]), true);
    assert!(!p.enabled && !p.live());
    let p = decide(&v(&["--color=no"]), env(&[]), true);
    assert!(!p.enabled && !p.live());
    // An empty NO_COLOR does not count (no-color.org, pytest).
    assert!(decide(&[], env(&[("NO_COLOR", "")]), true).enabled);
}

#[test]
fn force_color_and_py_colors_color_a_pipe() {
    let p = decide(&[], env(&[("FORCE_COLOR", "1")]), false);
    assert!(p.enabled && !p.live());
    assert!(decide(&[], env(&[("PY_COLORS", "1")]), false).enabled);
    assert!(!decide(&[], env(&[("PY_COLORS", "0")]), true).enabled);
    // pytest's order: PY_COLORS beats NO_COLOR, NO_COLOR beats FORCE_COLOR.
    assert!(decide(&[], env(&[("PY_COLORS", "1"), ("NO_COLOR", "1")]), false).enabled);
    assert!(!decide(&[], env(&[("NO_COLOR", "1"), ("FORCE_COLOR", "1")]), true).enabled);
    // The flag beats the environment.
    assert!(!decide(&v(&["--color=no"]), env(&[("FORCE_COLOR", "1")]), true).enabled);
}

#[test]
fn ci_on_a_pty_keeps_color_but_no_live_footer() {
    let p = decide(&[], env(&[("CI", "true")]), true);
    assert!(p.enabled && !p.live());
    assert!(decide(&[], env(&[("CI", "false")]), true).live());
}
