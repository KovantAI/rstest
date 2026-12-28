use super::{pool_plugin_warnings, warn_windows_timeout};
use crate::reporting::sink::Sink;

fn sv(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

fn timeout_warning(is_windows: bool, timeout: Option<f64>, worker_timeout: Option<u64>) -> String {
    let mut buf = Vec::new();
    warn_windows_timeout(&mut buf, is_windows, timeout, worker_timeout);
    String::from_utf8(buf).unwrap()
}

#[test]
fn report_plugin_flags_no_longer_warn_under_the_pool() {
    // Their reports are replayed into one controller-side session after the
    // run, so the files are whole: no "produces no usable report" warning.
    for flag in [
        "--report-log=out.jsonl",
        "--json-report",
        "--ctrf=c.json",
        "--nunit-xml=n.xml",
        "--md=r.md",
        "--csv=r.csv",
    ] {
        assert!(pool_plugin_warnings(4, &sv(&[flag])).is_empty(), "{flag}");
    }
}

#[test]
fn pool_plugin_warnings_cover_force_sugar_not_benchmark() {
    // pytest-benchmark measures under the pool: no warning for measuring flags.
    assert!(pool_plugin_warnings(2, &sv(&["--benchmark-only"])).is_empty());
    assert!(pool_plugin_warnings(2, &sv(&["--benchmark-json=b.json"])).is_empty());
    // --benchmark-compare-fail fails a pool run too (session error): no warning.
    assert!(pool_plugin_warnings(2, &sv(&["--benchmark-compare-fail=min:5%"])).is_empty());
    // --force-sugar can't paint from a pool worker: one hint, none at -n 0/1.
    let s = pool_plugin_warnings(2, &sv(&["--force-sugar"]));
    assert_eq!(s.len(), 1);
    assert!(s[0].contains("--output bar"));
    assert!(pool_plugin_warnings(1, &sv(&["--force-sugar"])).is_empty());
}

#[test]
fn warn_windows_timeout_fires_only_when_unbacked_on_windows() {
    // Windows + --timeout + no --worker-timeout: the one case that warns.
    let msg = timeout_warning(true, Some(1.0), None);
    assert!(msg.contains("can't interrupt a blocked test in-process on Windows"));
    assert!(msg.contains("--worker-timeout"));
    // Same platform, but an explicit --worker-timeout backstop => silent.
    assert_eq!(timeout_warning(true, Some(1.0), Some(5)), "");
    // No --timeout requested => nothing to warn about.
    assert_eq!(timeout_warning(true, None, None), "");
    // Off Windows: SIGALRM works, so no warning regardless of flags.
    assert_eq!(timeout_warning(false, Some(1.0), None), "");
}

#[test]
fn passthrough_n_warning_only_for_explicit_parallel_n() {
    // Explicit -n 4 with -s: warn, naming the flag and the ignored count.
    let msg = super::passthrough_n_warning(true, 4, Some("-s"), false).unwrap();
    assert!(
        msg.contains("-s") && msg.contains("-n 4 is ignored"),
        "{msg}"
    );
    // --debug is named too.
    assert!(
        super::passthrough_n_warning(true, 2, Some("--debug"), false)
            .unwrap()
            .contains("--debug")
    );
    // No passthrough flag, default -n auto, -n 0/1, or --co: quiet.
    assert_eq!(super::passthrough_n_warning(true, 4, None, false), None);
    assert_eq!(
        super::passthrough_n_warning(false, 8, Some("-s"), false),
        None
    );
    assert_eq!(
        super::passthrough_n_warning(true, 1, Some("-s"), false),
        None
    );
    assert_eq!(
        super::passthrough_n_warning(true, 4, Some("--co"), true),
        None
    );
}

#[test]
fn one_worker_pool_note_only_for_reruns() {
    let note = |reruns| {
        let (mut sink, cap) = Sink::captured();
        super::warn_run_modes(reruns, false, true, "auto", &mut sink);
        cap.err()
    };
    assert!(note(2).contains("--reruns at -n auto runs a one-worker rerun pool"));
    // `--watch --incremental` uses the same pool with no --reruns: no note.
    assert_eq!(note(0), "");
}
