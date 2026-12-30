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

/// The warnings for `cli` with ini `addopts` and `PYTEST_ADDOPTS = env`, in a
/// pool of `n`. `session` are the pytest args from the command line.
fn addopts_warnings(cli: &[&str], n: usize, ini: &str, env: &str, session: &[&str]) -> Vec<String> {
    use clap::Parser;
    let held = crate::test_env::lock();
    let _env = crate::test_env::set_var(&held, "PYTEST_ADDOPTS", env);
    let dir = tempdir();
    std::fs::write(
        dir.join("pytest.ini"),
        format!("[pytest]\naddopts = {ini}\n"),
    )
    .unwrap();
    let cli = crate::cli::Cli::parse_from([&["rstest"], cli].concat());
    let out = super::ignored_addopts_warnings(&cli, n, true, &dir, &sv(session));
    let _ = std::fs::remove_dir_all(&dir);
    out
}

fn tempdir() -> std::path::PathBuf {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "rstest-addopts-warn-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn ignored_addopts_flags_warn_in_every_spelling() {
    for (addopts, flag, setting) in [
        ("--junitxml=r.xml", "--junitxml=r.xml", None),
        ("--junitxml r.xml", "--junitxml r.xml", None),
        ("--junit-xml=r.xml", "--junit-xml=r.xml", None),
        ("--reruns 2", "--reruns 2", Some("reruns = 2")),
        ("--reruns=2", "--reruns=2", Some("reruns = 2")),
        ("--reruns 0 --reruns 3", "--reruns 3", Some("reruns = 3")),
        ("-n 0", "-n 0", Some("numprocesses = 0")),
        ("-n4", "-n4", Some("numprocesses = 4")),
        ("-n auto -n 4", "-n 4", Some("numprocesses = 4")),
        (
            "--numprocesses=4",
            "--numprocesses=4",
            Some("numprocesses = 4"),
        ),
        (
            "--dist loadfile",
            "--dist loadfile",
            Some("dist = \"loadfile\""),
        ),
        (
            "--dist=loadscope",
            "--dist=loadscope",
            Some("dist = \"loadscope\""),
        ),
        (
            "--dist load --dist loadgroup",
            "--dist loadgroup",
            Some("dist = \"loadgroup\""),
        ),
        ("--dist each", "--dist each", Some("dist = \"each\"")),
    ] {
        let setting = setting.map_or(String::new(), |s| format!(" or set [tool.rstest] {s}"));
        let want = vec![format!(
            "rstest: {flag} in addopts/PYTEST_ADDOPTS has no effect in a parallel run; \
             pass it on the rstest command line{setting}"
        )];
        assert_eq!(addopts_warnings(&[], 2, addopts, "", &[]), want, "ini");
        assert_eq!(addopts_warnings(&[], 2, "-q", addopts, &[]), want, "env");
        let over = format!("addopts={addopts}");
        assert_eq!(
            addopts_warnings(&[], 2, "-q", "", &["-o", &over]),
            want,
            "-o"
        );
    }
    let all = "-n 4 --dist loadgroup --reruns 2 --junitxml=r.xml --cov=pkg";
    assert_eq!(addopts_warnings(&[], 2, all, "", &[]).len(), 5);
    // `-o addopts=` clears them all.
    assert!(addopts_warnings(&[], 2, all, "", &["-o", "addopts="]).is_empty());
}

#[test]
fn ignored_addopts_flags_are_silent_when_nothing_is_lost() {
    for (cli, n, addopts) in [
        // rstest has its own value.
        (&["--junitxml", "own.xml"][..], 2, "--junitxml=r.xml"),
        (&["--reruns", "1"], 2, "--reruns 2"),
        (&["--reruns", "0"], 2, "--reruns 2"),
        (&["-n", "2"], 2, "-n 4"),
        (&["--dist", "load"], 2, "--dist loadgroup"),
        // The value is what rstest does anyway.
        (&[], 2, "--reruns 0"),
        (&[], 2, "--reruns 2 --reruns 0"),
        (&[], 2, "--junitxml="),
        (&[], 2, "-n auto"),
        (&[], 2, "-n logical"),
        (&[], 2, "-n 4 -n auto"),
        (&[], 2, "--dist load"),
        (&[], 2, "--dist worksteal"),
        (&[], 2, "--dist no"),
        (&[], 2, "--dist loadgroup --dist load"),
        // One worker: neither the count nor the grouping matters.
        (&[], 1, "-n 4 --dist loadgroup"),
        (&[], 2, "-q -p no:cacheprovider --reruns-delay 2"),
    ] {
        let got = addopts_warnings(cli, n, addopts, "", &[]);
        assert!(got.is_empty(), "{cli:?} {addopts}: {got:?}");
    }
}

#[test]
fn cov_only_in_addopts_warns_unless_on_the_command_line() {
    let got = addopts_warnings(&[], 2, "--cov=pkg", "", &[]);
    assert_eq!(got.len(), 1);
    assert!(got[0].starts_with("rstest: --cov is set only in addopts/PYTEST_ADDOPTS:"));
    assert!(addopts_warnings(&[], 2, "--cov=pkg", "", &["--cov=pkg"]).is_empty());
}

#[test]
fn ignored_addopts_flags_are_silent_outside_the_pool() {
    use clap::Parser;
    // In-process, pytest and its plugins honor every one of them.
    let cli = crate::cli::Cli::parse_from(["rstest"]);
    let args = sv(&["-o", "addopts=--cov=pkg --junitxml=r.xml --reruns 2 -n 4"]);
    let dir = std::env::temp_dir();
    assert!(super::ignored_addopts_warnings(&cli, 0, false, &dir, &args).is_empty());
    assert_eq!(
        super::ignored_addopts_warnings(&cli, 2, true, &dir, &args).len(),
        4
    );
}
