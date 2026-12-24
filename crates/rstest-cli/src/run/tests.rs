use super::cache::{
    parse_duration_secs, resolve_retention_policy, run_cache_compact, validate_cache_flags,
};
use super::dispatch::{
    check_order_shuffle, order_ignored_warning, resolve_order, resolve_shard, resolve_shuffle_seed,
    RunPath,
};
use super::incremental::{incremental_config, resolve_budget, warn_incremental_conflicts};
use super::lazy::{
    auto_lazy, collect_lazy, lazy_layout_fits, lazy_measured_slower, lazy_steal, requests_doctests,
    DurationCache, AUTO_LAZY_MIN_TESTS,
};
use super::workers::{
    cap_workers_by_files, cap_workers_by_time, names_existing_path, parse_numprocesses,
    size_by_cache, Timed,
};
use super::{
    attach_stream_json, check_require_baseline, custom_exit_status, dispatch_command, emit_rundone,
    head_to_none, names_a_selection, pool_plugin_warnings, print_run_banner, reject_looponfail,
    resolve_changed_base, warn_windows_timeout,
};
use crate::cli::Cli;
use crate::config::RstestSettings;
use crate::proto;
use crate::remote;
use crate::reporting::sink::Sink;
use crate::reporting::{progress, report};
use crate::scheduling::lazy::Steal;
use crate::scheduling::pool;
use crate::scheduling::session::{fold_run_event, mark_session_flaky};
use clap::Parser;

#[test]
fn run_uid_is_uuid4_hex() {
    let a = super::new_run_uid();
    let b = super::new_run_uid();
    assert_ne!(a, b, "each run gets its own uid");
    for u in [&a, &b] {
        // No `{u}` in the messages: CodeQL flags printing a `*uid*` as
        // cleartext logging of sensitive data.
        assert!(u.len() == 32);
        assert!(u.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
        assert!(u.as_bytes()[12] == b'4', "uuid4 version nibble");
        assert!(b"89ab".contains(&u.as_bytes()[16]), "RFC 4122 variant");
    }
    assert_eq!(super::format_uuid4(0), "00000000000040008000000000000000");
    assert_eq!(
        super::format_uuid4(u128::MAX),
        "ffffffffffff4fffbfffffffffffffff"
    );
}

#[test]
fn an_argsfile_counts_as_an_explicit_selection() {
    let dir = std::env::temp_dir();
    let file = dir.join(format!("rstest-sel-{}.txt", std::process::id()));
    std::fs::write(&file, "t.py::a\n").unwrap();
    let at = |p: &std::path::Path| vec![format!("@{}", p.display())];
    let has_file = names_a_selection(&at(&file));
    let missing = names_a_selection(&at(&dir.join("rstest-no-such-argsfile.txt")));
    let _ = std::fs::remove_file(&file);
    assert!(has_file, "an existing @argsfile names tests");
    assert!(!missing, "a missing @argsfile names nothing");
    assert!(names_a_selection(&[dir.display().to_string()]));
    assert!(!names_a_selection(&["-k".into(), "smoke".into()]));
}

#[cfg(unix)]
#[test]
fn single_worker_interrupts_drop_does_not_wait_out_the_poll_tick() {
    // A 1-test session reports Done a few ms after spawn; dropping the guard
    // used to join a forwarder mid-`sleep(50ms)`, stalling every short run.
    let mut child = std::process::Command::new("sleep")
        .arg("5")
        .spawn()
        .unwrap();
    let guard = crate::scheduling::session::SingleWorkerInterrupts::install(Some(child.id()));
    std::thread::sleep(std::time::Duration::from_millis(5));
    let t = std::time::Instant::now();
    drop(guard);
    let took = t.elapsed();
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        took < std::time::Duration::from_millis(25),
        "drop took {took:?}"
    );
}

fn cli() -> Cli {
    Cli::parse_from(["rstest"])
}

use crate::test_env;

#[test]
fn head_to_none_maps_head_to_working_tree() {
    // HEAD is the "diff the working tree" sentinel => None for the git helpers.
    assert_eq!(head_to_none("HEAD"), None);
    assert_eq!(head_to_none("origin/main"), Some("origin/main"));
    assert_eq!(head_to_none("HEAD~3"), Some("HEAD~3"));
}

fn timeout_warning(is_windows: bool, timeout: Option<f64>, worker_timeout: Option<u64>) -> String {
    let mut buf = Vec::new();
    warn_windows_timeout(&mut buf, is_windows, timeout, worker_timeout);
    String::from_utf8(buf).unwrap()
}

fn sv(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

#[test]
fn incremental_config_threads_cov_scope() {
    // Wiring guard for resolve_incremental's config seam: under a narrowed
    // --cov — on the CLI or only in the ini addopts — the fingerprint MUST
    // fold unmeasured first-party source. If the scope is ever dropped,
    // editing coverage-invisible code would not move the fp -> a silent
    // false-green.
    let scope = std::env::temp_dir().join(format!("rstest-wiring-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scope);
    std::fs::create_dir_all(scope.join("pkg")).unwrap();
    std::fs::create_dir_all(scope.join("other")).unwrap();
    std::fs::write(scope.join("pkg/mod.py"), b"x = 1\n").unwrap();
    std::fs::write(scope.join("other/mod.py"), b"y = 1\n").unwrap();
    let fp = |args: &[&str]| incremental_config(&scope, &scope, &sv(args)).1.fp;

    // Under --cov=pkg, editing out-of-scope other/mod.py MUST move the fp.
    let before = fp(&["--cov=pkg"]);
    std::fs::write(scope.join("other/mod.py"), b"y = 2\n").unwrap();
    assert_ne!(
        before,
        fp(&["--cov=pkg"]),
        "out-of-scope edit must bust under --cov=pkg"
    );

    // Sanity: no --cov does NOT fold out-of-scope source, so the same edit
    // leaves the fp stable — proving the difference above is scoping.
    let wt = fp(&[]);
    std::fs::write(scope.join("other/mod.py"), b"y = 3\n").unwrap();
    assert_eq!(wt, fp(&[]), "no --cov: out-of-scope source is not folded");

    // --cov=pkg only in the ini addopts narrows just the same.
    std::fs::write(scope.join("pytest.ini"), b"[pytest]\naddopts = --cov=pkg\n").unwrap();
    let (cov, _) = incremental_config(&scope, &scope, &sv(&[]));
    assert_eq!(cov.sources, vec!["pkg"], "addopts --cov must be seen");
    let before = fp(&[]);
    std::fs::write(scope.join("other/mod.py"), b"y = 4\n").unwrap();
    assert_ne!(before, fp(&[]), "addopts-only --cov=pkg must fold other/");

    // A later run WITHOUT --cov reuses the recorded scope of the run that
    // wrote the index: other/ still folds. With nothing recorded, the
    // index's scope is unknown and the state says so.
    std::fs::remove_file(scope.join("pytest.ini")).unwrap();
    let (_, state) = incremental_config(&scope, &scope, &sv(&[]));
    assert_eq!(state.index_cov_args, None, "nothing recorded yet");
    let (_, cov_run) = incremental_config(&scope, &scope, &sv(&["--cov=pkg"]));
    crate::incremental::coverage_skip::record(
        &scope,
        &cov_run,
        Default::default(),
        Default::default(),
        &Default::default(),
        None,
        &Default::default(),
    );
    let (cov, plain) = incremental_config(&scope, &scope, &sv(&[]));
    assert_eq!(plain.index_cov_args, Some(sv(&["--cov=pkg"])));
    assert_eq!(cov.sources, vec!["pkg"]);
    std::fs::write(scope.join("other/mod.py"), b"y = 5\n").unwrap();
    assert_ne!(plain.fp, fp(&[]), "no-cov run still folds other/");
    let _ = std::fs::remove_dir_all(&scope);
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
fn custom_exit_status_applies_pytest_custom_exit_code_flags() {
    let failed = sv(&["--suppress-tests-failed-exit-code"]);
    let none = sv(&["--suppress-no-test-exit-code"]);
    assert_eq!(custom_exit_status(1, &failed), 0);
    assert_eq!(custom_exit_status(5, &none), 0);
    // Each flag rewrites only its own status.
    assert_eq!(custom_exit_status(5, &failed), 5);
    assert_eq!(custom_exit_status(1, &none), 1);
    // Usage, internal and interrupt statuses are never touched.
    for code in [2, 3, 4] {
        assert_eq!(
            custom_exit_status(
                code,
                &sv(&[
                    "--suppress-tests-failed-exit-code",
                    "--suppress-no-test-exit-code",
                ])
            ),
            code
        );
    }
    assert_eq!(custom_exit_status(1, &sv(&["-v"])), 1);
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
fn parse_numprocesses_parses_and_rejects() {
    assert_eq!(parse_numprocesses("4", &[]).unwrap(), 4);
    assert_eq!(parse_numprocesses("0", &[]).unwrap(), 0);
    assert!(parse_numprocesses("-1", &[]).is_err());
    // Regression: the error names the bad value and where it comes from,
    // not just a bare `invalid digit found in string`.
    let err = format!("{:#}", parse_numprocesses("abc", &[]).unwrap_err());
    assert!(err.contains("\"abc\""), "{err}");
    assert!(err.contains("--numprocesses"), "{err}");
    assert!(err.contains("non-negative integer or \"auto\""), "{err}");
}

#[test]
fn resolve_changed_base_is_none_without_request() {
    // No --changed and no --changed-strict => no changed-selection, and
    // crucially no git shell-out (kept hermetic).
    assert!(resolve_changed_base(&cli(), &mut Sink::captured().0)
        .unwrap()
        .is_none());
}

/// `cli()` with `[tool.rstest] collect` merged in.
fn cli_collect(mode: Option<&str>) -> Cli {
    let mut c = cli();
    c.apply_settings(&RstestSettings {
        collect: mode.map(Into::into),
        ..Default::default()
    });
    c
}

#[test]
fn collect_lazy_cold_cache_stays_full() {
    // No CLI flag, no setting, and (in the test cwd) no warm duration
    // cache => auto sees ~0 known tests => full.
    assert!(!collect_lazy(
        &cli(),
        "load",
        std::path::Path::new("/nonexistent/python"),
        &[],
        8,
        &DurationCache::default(),
        &mut Sink::captured().0
    )
    .unwrap());
}

#[test]
fn collect_lazy_enabled_for_file_affine_dist() {
    let s = cli_collect(Some("lazy"));
    assert!(collect_lazy(
        &s,
        "load",
        std::path::Path::new("/nonexistent/python"),
        &[],
        8,
        &DurationCache::default(),
        &mut Sink::captured().0
    )
    .unwrap());
    assert!(collect_lazy(
        &s,
        "loadfile",
        std::path::Path::new("/nonexistent/python"),
        &[],
        8,
        &DurationCache::default(),
        &mut Sink::captured().0
    )
    .unwrap());
}

#[test]
fn collect_lazy_warns_when_a_chain_spans_files() {
    // The last full collection saw a pytest-dependency / pytest-order chain
    // across files: an explicit --collect lazy still runs lazy, but warns
    // that the chain may split.
    let held = test_env::lock();
    let dir = std::env::temp_dir().join(format!("rstest-lazy-chains-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _env = test_env::set_var(&held, "RSTEST_CACHE", &dir);
    let run = |verdict: &str| {
        std::fs::write(dir.join(pool::CROSS_FILE_CHAINS), verdict).unwrap();
        let (mut sink, cap) = Sink::captured();
        let lazy = collect_lazy(
            &cli_collect(Some("lazy")),
            "load",
            std::path::Path::new("/nonexistent/python"),
            &[],
            8,
            &DurationCache::default(),
            &mut sink,
        )
        .unwrap();
        assert!(lazy);
        cap.err()
    };
    let err = run("cross");
    assert!(err.contains("pytest-order chain spans files"), "got: {err}");
    assert_eq!(run("none"), "");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn collect_lazy_rejects_incompatible_dist() {
    let s = cli_collect(Some("lazy"));
    // loadscope/loadgroup need a global id list; lazy is file-affine.
    assert!(collect_lazy(
        &s,
        "loadscope",
        std::path::Path::new("/nonexistent/python"),
        &[],
        8,
        &DurationCache::default(),
        &mut Sink::captured().0
    )
    .is_err());
    assert!(collect_lazy(
        &s,
        "loadgroup",
        std::path::Path::new("/nonexistent/python"),
        &[],
        8,
        &DurationCache::default(),
        &mut Sink::captured().0
    )
    .is_err());
    // each runs the whole suite per worker: no file-level dispatch either.
    let err = collect_lazy(
        &s,
        "each",
        std::path::Path::new("/nonexistent/python"),
        &[],
        8,
        &DurationCache::default(),
        &mut Sink::captured().0,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("each runs the full suite"),
        "{err}"
    );
}

#[test]
fn collect_lazy_falls_back_on_nodeid_or_pyargs() {
    let s = cli_collect(Some("lazy"));
    // Explicit nodeid selection can't ride the file walk => full.
    assert!(!collect_lazy(
        &s,
        "load",
        std::path::Path::new("/nonexistent/python"),
        &["test_x.py::test_a".to_string()],
        8,
        &DurationCache::default(),
        &mut Sink::captured().0
    )
    .unwrap());
    // A --pyargs name the interpreter can't resolve => full.
    assert!(!collect_lazy(
        &s,
        "load",
        std::path::Path::new("/nonexistent/python"),
        &["--pyargs".to_string(), "no_such_pkg_xyz".to_string()],
        8,
        &DurationCache::default(),
        &mut Sink::captured().0
    )
    .unwrap());
}

#[test]
fn collect_lazy_rejects_unknown_mode() {
    assert!(collect_lazy(
        &cli_collect(Some("sometimes")),
        "load",
        std::path::Path::new("/nonexistent/python"),
        &[],
        8,
        &DurationCache::default(),
        &mut Sink::captured().0
    )
    .is_err());
}

/// `cli()` with `[tool.rstest] order` merged in.
fn cli_order(mode: Option<&str>) -> Cli {
    let mut c = cli();
    c.apply_settings(&RstestSettings {
        order: mode.map(Into::into),
        ..Default::default()
    });
    c
}

#[test]
fn resolve_order_defaults_throughput_and_watch_auto_failfast() {
    // No flag, no watch => throughput.
    assert_eq!(resolve_order(&cli()).unwrap(), pool::Order::Throughput);
    // --watch auto-selects fail-fast.
    let mut w = cli();
    w.watch = true;
    assert_eq!(resolve_order(&w).unwrap(), pool::Order::FailFast);
}

#[test]
fn resolve_order_explicit_beats_watch_and_config() {
    // Explicit --order throughput overrides the watch auto-pick.
    let mut w = cli();
    w.watch = true;
    w.order = Some("throughput".into());
    assert_eq!(resolve_order(&w).unwrap(), pool::Order::Throughput);
    // Config supplies it when the flag is absent.
    assert_eq!(
        resolve_order(&cli_order(Some("fail-fast"))).unwrap(),
        pool::Order::FailFast
    );
}

#[test]
fn resolve_order_budget_auto_failfast_explicit_wins() {
    let mut b = cli();
    b.budget = Some("90s".into());
    assert_eq!(resolve_order(&b).unwrap(), pool::Order::FailFast);
    b.order = Some("throughput".into());
    assert_eq!(resolve_order(&b).unwrap(), pool::Order::Throughput);
}

#[test]
fn resolve_budget_parses_and_refuses_what_it_cannot_pick_from() {
    let ok = |spec| resolve_budget(Some(spec), true, false, "load");
    assert_eq!(resolve_budget(None, false, true, "each").unwrap(), None);
    assert_eq!(ok("90s").unwrap(), Some(90));
    assert_eq!(ok("5m").unwrap(), Some(300));
    assert_eq!(ok("45").unwrap(), Some(45));
    let err = |r: anyhow::Result<Option<u64>>| r.unwrap_err().to_string();
    assert!(err(ok("soon")).starts_with("--budget: invalid duration"));
    assert!(err(ok("0s")).contains("more than 0s"));
    let r = resolve_budget(Some("90s"), false, false, "load");
    assert!(err(r).contains("needs the parallel pool"));
    assert!(err(resolve_budget(Some("90s"), true, true, "load")).contains("--collect lazy"));
    assert!(err(resolve_budget(Some("90s"), true, false, "each")).contains("--dist each"));
    // Affinity modes still dispatch tests: allowed.
    assert!(resolve_budget(Some("90s"), true, false, "loadfile").is_ok());
}

#[test]
fn resolve_order_rejects_unknown() {
    assert!(resolve_order(&cli_order(Some("sideways"))).is_err());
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
fn passthrough_trigger_names_the_first_forcing_flag() {
    let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(
        crate::cli::passthrough_trigger(&args(&["-k", "x", "-s"])),
        Some("-s")
    );
    assert_eq!(
        crate::cli::passthrough_trigger(&args(&["--capture=no", "--pdb"])),
        Some("--capture=no")
    );
    assert_eq!(crate::cli::passthrough_trigger(&args(&["-q", "-x"])), None);
}

#[test]
fn order_ignored_warning_emits_one_actionable_message() {
    use pool::Order::{FailFast, Throughput};
    use RunPath::{Lazy, Passthrough, Pool, SingleWorker};
    let w = |dist, path| order_ignored_warning(FailFast, true, true, dist, path);
    // Passthrough names -s/--pdb, not -n (which may already be >= 2).
    let pt = w("load", Passthrough).unwrap();
    assert!(
        pt.contains("-s/--pdb") && !pt.contains("-n >= 2"),
        "got {pt}"
    );
    assert!(w("loadfile", SingleWorker)
        .unwrap()
        .contains("needs the parallel pool"));
    // --dist each: no dispatch queue, not "affinity order".
    let each = w("each", Pool).unwrap();
    assert!(each.contains("no dispatch queue"), "got {each}");
    // Lazy + affinity dist: ONE message naming both changes.
    let lazy_file = w("loadfile", Lazy).unwrap();
    assert!(
        lazy_file.contains("--collect full --dist load"),
        "got {lazy_file}"
    );
    assert!(!lazy_file.contains("affinity"));
    // Lazy + load: only the collect hint.
    assert!(w("load", Lazy).unwrap().ends_with("use --collect full"));
    // Full collection, affinity dist.
    assert!(w("loadscope", Pool)
        .unwrap()
        .contains("only reorders --dist load"));
    // Pool path on load, auto-pick, or throughput: silent.
    assert!(w("load", Pool).is_none());
    assert!(order_ignored_warning(FailFast, false, false, "load", Lazy).is_none());
    assert!(order_ignored_warning(Throughput, true, true, "load", Lazy).is_none());
}

#[test]
fn order_ignored_warning_single_worker_quiet_for_config_order() {
    use pool::Order::FailFast;
    use RunPath::{Lazy, Passthrough, SingleWorker};
    // [tool.rstest] order (explicit, not from CLI): -n auto capping to 1 or
    // a -s run must not warn every time.
    assert!(order_ignored_warning(FailFast, true, false, "load", SingleWorker).is_none());
    assert!(order_ignored_warning(FailFast, true, false, "load", Passthrough).is_none());
    // A config-level misconfiguration on the pool path still warns.
    assert!(order_ignored_warning(FailFast, true, false, "load", Lazy).is_some());
}

#[test]
fn check_order_shuffle_refuses_explicit_failfast_only() {
    use pool::Order::{FailFast, Throughput};
    assert!(check_order_shuffle(FailFast, true, true)
        .unwrap_err()
        .to_string()
        .contains("--shuffle cannot be combined"));
    // --watch auto-pick yields to --shuffle; no shuffle => no conflict.
    assert!(check_order_shuffle(FailFast, false, true).is_ok());
    assert!(check_order_shuffle(FailFast, true, false).is_ok());
    assert!(check_order_shuffle(Throughput, true, true).is_ok());
}

#[test]
fn auto_lazy_picks_lazy_for_big_parallel_suite() {
    // 4000 tests * 8 workers well past the work floor => lazy.
    assert!(auto_lazy("load", &[], 8, 4000));
    assert!(auto_lazy("loadfile", &[], 8, 4000));
}

#[test]
fn auto_lazy_stays_full_below_thresholds() {
    // Under the test floor, regardless of worker count.
    assert!(!auto_lazy("load", &[], 64, AUTO_LAZY_MIN_TESTS - 1));
    // Over the test floor but under the work floor (too few workers).
    assert!(!auto_lazy("load", &[], 2, AUTO_LAZY_MIN_TESTS + 1));
    // Serial run never goes lazy.
    assert!(!auto_lazy("load", &[], 1, 100_000));
}

#[test]
fn collect_lazy_auto_vetoed_by_shuffle_or_incremental() {
    // Auto must not silently disable --incremental or turn --shuffle (which
    // errors under lazy) into a hard failure, even for a huge suite. No warm
    // cache in the test cwd, so the baseline is already full anyway; assert
    // the veto path returns full without touching the cache count.
    let mut c = cli();
    c.shuffle = Some("random".into());
    assert!(!collect_lazy(
        &c,
        "load",
        std::path::Path::new("/nonexistent/python"),
        &[],
        64,
        &DurationCache::default(),
        &mut Sink::captured().0
    )
    .unwrap());
    let mut c = cli();
    c.shard = Some("1/2".into());
    assert!(!collect_lazy(
        &c,
        "load",
        std::path::Path::new("/nonexistent/python"),
        &[],
        64,
        &DurationCache::default(),
        &mut Sink::captured().0
    )
    .unwrap());
    let mut c = cli();
    c.order = Some("fail-fast".into());
    assert!(!collect_lazy(
        &c,
        "load",
        std::path::Path::new("/nonexistent/python"),
        &[],
        64,
        &DurationCache::default(),
        &mut Sink::captured().0
    )
    .unwrap());
    let mut c = cli();
    c.incremental = true;
    assert!(!collect_lazy(
        &c,
        "load",
        std::path::Path::new("/nonexistent/python"),
        &[],
        64,
        &DurationCache::default(),
        &mut Sink::captured().0
    )
    .unwrap());
}

#[test]
fn auto_lazy_declines_when_file_affinity_breaks() {
    // Big suite, but nodeid/--pyargs selection and non-file-affine dists
    // can't ride the file walk => stay full.
    assert!(!auto_lazy("load", &["a.py::t".to_string()], 8, 100_000));
    assert!(!auto_lazy(
        "load",
        &["pkg.mod::t".to_string(), "--pyargs".to_string()],
        8,
        100_000
    ));
    assert!(!auto_lazy("loadscope", &[], 8, 100_000));
    assert!(!auto_lazy("loadgroup", &[], 8, 100_000));
}

#[test]
fn auto_lazy_ignores_double_colons_in_option_values() {
    // R54: a `-W` filter or a `--deselect` nodeid is not a selection.
    let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    for a in [
        args(&["-W", "default::pytest.PytestRemovedIn10Warning"]),
        args(&["--pythonwarnings", "error::DeprecationWarning"]),
        args(&["--deselect", "tests/a.py::t"]),
    ] {
        assert!(auto_lazy("load", &a, 8, 100_000), "{a:?}");
    }
    assert!(!auto_lazy(
        "load",
        &args(&["-W", "x::Y", "tests/a.py::t"]),
        8,
        100_000
    ));
}

fn timings(entries: &[(&str, f64)]) -> std::collections::HashMap<String, f64> {
    entries.iter().map(|&(id, s)| (id.to_string(), s)).collect()
}

fn walked(files: &[&str]) -> Vec<String> {
    files.iter().map(|f| f.to_string()).collect()
}

#[test]
fn lazy_layout_fits_an_even_suite_the_walk_reproduces() {
    let cache = timings(&[
        ("tests/test_a.py::t1", 1.0),
        ("tests/test_a.py::t2", 1.0),
        ("tests/test_b.py::t", 2.0),
    ]);
    assert!(lazy_layout_fits(
        &cache,
        None,
        &walked(&["tests/test_a.py", "tests/test_b.py"]),
        2,
        None
    ));
}

#[test]
fn lazy_layout_rejects_items_the_walk_cannot_see() {
    // A doctest in a non-test module (or a --doctest-glob text file) was
    // collected eagerly but is not a python_files match: lazy would drop it.
    let cache = timings(&[("tests/test_a.py::t", 1.0), ("pkg/mod.py::pkg.mod.f", 1.0)]);
    assert!(!lazy_layout_fits(
        &cache,
        None,
        &walked(&["tests/test_a.py"]),
        1,
        None
    ));
}

#[test]
fn lazy_layout_accepts_walked_files_without_timings() {
    // All-skipped, test-free or new files never get a call timing; the
    // lazy worker reports norecursedirs-pruned ones empty on its own.
    let cache = timings(&[("tests/test_a.py::t", 1.0)]);
    assert!(lazy_layout_fits(
        &cache,
        None,
        &walked(&["tests/test_a.py", "tests/test_skipped_on_linux.py"]),
        1,
        None
    ));
}

#[test]
fn lazy_layout_rejects_a_file_longer_than_a_worker_share() {
    // 2 files, 8 workers: strict affinity leaves 6 workers idle.
    let cache = timings(&[("test_a.py::t", 10.0), ("test_b.py::t", 10.0)]);
    assert!(!lazy_layout_fits(
        &cache,
        None,
        &walked(&["test_a.py", "test_b.py"]),
        8,
        None
    ));
    // A fast suite's noisy millisecond skew is below the slack: fine.
    let cache = timings(&[("test_a.py::t", 0.03), ("test_b.py::t", 0.001)]);
    assert!(lazy_layout_fits(
        &cache,
        None,
        &walked(&["test_a.py", "test_b.py"]),
        8,
        None
    ));
    // One dominant file among many: the long pole serialises the run.
    let cache = timings(&[
        ("test_big.py::t", 50.0),
        ("test_c.py::t", 1.0),
        ("test_d.py::t", 1.0),
    ]);
    assert!(!lazy_layout_fits(
        &cache,
        None,
        &walked(&["test_big.py", "test_c.py", "test_d.py"]),
        2,
        None
    ));
}

#[test]
fn lazy_measured_slower_only_on_a_comparable_slower_lazy_run() {
    use crate::scheduling::walls::{ModeWall, ModeWalls};
    let w = |secs: f64, workers: usize, tests: usize| ModeWall {
        secs,
        workers,
        tests,
        epoch: 0,
    };
    let walls = |full, lazy| ModeWalls {
        full: Some(full),
        lazy: Some(lazy),
    };
    // agent-platform-backend at 14 workers: lazy 52s against full 47s.
    assert!(lazy_measured_slower(
        &walls(w(47.0, 14, 10_133), w(52.0, 14, 10_133)),
        14
    ));
    // Within the noise margin, or lazy faster: keep picking lazy.
    assert!(!lazy_measured_slower(
        &walls(w(47.0, 14, 10_133), w(49.0, 14, 10_133)),
        14
    ));
    assert!(!lazy_measured_slower(
        &walls(w(44.0, 8, 193_843), w(34.0, 8, 193_841)),
        8
    ));
    // Another worker count, or a narrowed run: not comparable.
    assert!(!lazy_measured_slower(
        &walls(w(47.0, 14, 10_133), w(52.0, 14, 10_133)),
        8
    ));
    assert!(!lazy_measured_slower(
        &walls(w(47.0, 14, 10_133), w(52.0, 14, 412)),
        14
    ));
    // Nothing recorded for one mode yet: no verdict.
    let only_full = ModeWalls {
        full: Some(w(47.0, 14, 10_133)),
        lazy: None,
    };
    assert!(!lazy_measured_slower(&only_full, 14));
}

#[test]
fn lazy_layout_weighs_files_by_test_count_too() {
    // packaging (corpus, 2026-11-17): 51,517 of 61,573 tests sit in one
    // file and their call times round to ~0. By call time alone the suite
    // looked balanced (0.4s over a share) and auto-lazy pinned 84% of the
    // tests on one worker: 18.1s against 10.4s under full collection.
    let mut cache: std::collections::HashMap<String, f64> = (0..51_517)
        .map(|i| (format!("tests/test_version.py::t[{i}]"), 0.0))
        .collect();
    for f in ["test_requirements", "test_markers", "test_specifiers"] {
        cache.extend((0..3_000).map(|i| (format!("tests/{f}.py::t[{i}]"), 0.0)));
    }
    let files = walked(&[
        "tests/test_version.py",
        "tests/test_requirements.py",
        "tests/test_markers.py",
        "tests/test_specifiers.py",
    ]);
    assert!(!lazy_layout_fits(&cache, None, &files, 14, None));
}

#[test]
fn lazy_layout_lets_the_long_pole_use_the_collection_lazy_saves() {
    // pandas -n 14: the heaviest file runs 7.8s past its share, yet lazy
    // finished in 28s against 55s full, since each eager worker re-collects
    // the whole suite. With ~10s of per-worker collection recorded, the
    // pole fits the ~9.3s saved; without a record the 1s floor holds.
    let mut ids = vec![("test_big.py::t".to_string(), 17.4)];
    ids.extend((0..13).map(|i| (format!("test_{i}.py::t"), 9.0)));
    let cache: std::collections::HashMap<String, f64> = ids.into_iter().collect();
    let files: Vec<String> = cache
        .keys()
        .map(|id| id.split("::").next().unwrap().to_string())
        .collect();
    assert!(!lazy_layout_fits(&cache, None, &files, 14, None));
    assert!(lazy_layout_fits(&cache, None, &files, 14, Some(10.0)));
    // A cheap-to-collect suite saves too little to cover the same pole.
    assert!(!lazy_layout_fits(&cache, None, &files, 14, Some(2.0)));
}

#[test]
fn lazy_layout_judges_only_the_files_this_selection_ran() {
    // agent-library -n 14 (2026-11-17): one `-m agentdojo` run cached a
    // 1,662s benchmark file that default runs deselect, and its long pole
    // kept every default run on full collection.
    let mut cache: std::collections::HashMap<String, f64> = (0..28)
        .map(|i| (format!("tests/test_{i}.py::t"), 1.0))
        .collect();
    cache.insert("tests/agent_dojo/bench_test.py::t".into(), 1_662.7);
    let mut files: Vec<String> = cache
        .keys()
        .map(|id| id.split("::").next().unwrap().to_string())
        .collect();
    assert!(!lazy_layout_fits(&cache, None, &files, 14, None));
    let default_run: std::collections::HashSet<String> =
        (0..28).map(|i| format!("tests/test_{i}.py")).collect();
    assert!(lazy_layout_fits(
        &cache,
        Some(&default_run),
        &files,
        14,
        None
    ));
    // A deselected tier the walk can't see no longer fails the walk check,
    // but a selected file it can't see still does.
    files.retain(|f| !f.contains("agent_dojo"));
    assert!(lazy_layout_fits(
        &cache,
        Some(&default_run),
        &files,
        14,
        None
    ));
    files.retain(|f| f != "tests/test_0.py");
    assert!(!lazy_layout_fits(
        &cache,
        Some(&default_run),
        &files,
        14,
        None
    ));
}

#[test]
fn requests_doctests_spots_both_doctest_flags() {
    assert!(requests_doctests(["-q", "--doctest-modules"].into_iter()));
    assert!(requests_doctests(["--doctest-glob=*.txt"].into_iter()));
    assert!(requests_doctests(["--doctest-glob", "*.rst"].into_iter()));
    assert!(!requests_doctests(
        ["-q", "--doctest-continue-on-failure"].into_iter()
    ));
}

#[test]
fn auto_lazy_declines_on_path_selection() {
    // The cached count is suite-wide; a path selection (explicit or
    // --changed narrowing) may be one file, which strict affinity would
    // run on a single worker. `src` exists (cwd is the crate dir).
    assert!(!auto_lazy("load", &["src".to_string()], 8, 100_000));
    // Flags with on-disk values are not a selection.
    assert!(auto_lazy(
        "load",
        &["-k".to_string(), "src".to_string()],
        8,
        100_000
    ));
}

#[test]
fn looponfail_is_refused_in_every_spelling() {
    let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    for bad in [
        &["--looponfail"][..],
        &["-f"],
        &["-fv"],
        &["-vf"],
        &["tests/", "-f"],
    ] {
        let err = reject_looponfail(&args(bad)).unwrap_err().to_string();
        assert!(err.contains("--watch"), "{bad:?}: {err}");
    }
    // `f` as a value (-kf, -k f), a long flag, or after `--` is not the flag.
    for ok in [
        &["-kf"][..],
        &["-k", "f"],
        &["--ff"],
        &["--", "-f"],
        &["-v"],
    ] {
        assert!(reject_looponfail(&args(ok)).is_ok(), "{ok:?}");
    }
}

#[test]
fn validate_cache_flags_requires_remote() {
    // No cache flags => always fine, remote or not.
    assert!(validate_cache_flags(false, false, false).is_ok());
    // A cache action with a resolved remote => fine.
    assert!(validate_cache_flags(true, false, true).is_ok());
    // A cache action with no remote => hard error.
    let err = validate_cache_flags(false, true, false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("need --cache-remote"), "got {err}");
}

#[test]
fn deadline_secs_parses_and_refuses_watch_and_zero() {
    assert_eq!(super::deadline_secs("25m", false).unwrap(), 1500);
    assert_eq!(super::deadline_secs("90", false).unwrap(), 90);
    let err = |spec, watch| format!("{:#}", super::deadline_secs(spec, watch).unwrap_err());
    assert!(err("25m", true).contains("--watch"));
    assert!(err("0s", false).contains("more than 0"));
    assert!(err("soon", false).starts_with("--deadline: invalid duration"));
}

#[test]
fn parse_duration_secs_units_and_errors() {
    assert_eq!(parse_duration_secs("45").unwrap(), 45); // bare = seconds
    assert_eq!(parse_duration_secs("30s").unwrap(), 30);
    assert_eq!(parse_duration_secs("5m").unwrap(), 300);
    assert_eq!(parse_duration_secs("2h").unwrap(), 7200);
    assert_eq!(parse_duration_secs("30d").unwrap(), 30 * 86400);
    assert_eq!(parse_duration_secs("1w").unwrap(), 7 * 86400);
    assert!(parse_duration_secs("10y").is_err()); // unknown unit
    assert!(parse_duration_secs("abc").is_err()); // no number
}

fn compact_segment(id: &str, generated_at: u64) -> remote::Segment {
    remote::Segment {
        scope_costs: Default::default(),
        setups: Default::default(),
        schema: 1,
        id: id.into(),
        generated_at,
        durations: [(format!("{id}::t"), 0.1)].into_iter().collect(),
        flake_events: Vec::new(),
        cov_index: Default::default(),
        history: None,
        green: None,
    }
}

#[test]
fn run_cache_compact_errors_without_a_remote() {
    // No --cache-remote flag and no RSTEST_CACHE_REMOTE => hard error, never
    // a silent no-op.
    let held = test_env::lock();
    let _env = test_env::remove_var(&held, "RSTEST_CACHE_REMOTE");
    let mut c = cli();
    c.cache_remote = None;
    let (mut sink, _cap) = Sink::captured();
    let err = run_cache_compact(&c, &mut sink, None, None).unwrap_err();
    assert!(
        err.to_string().contains("needs --cache-remote"),
        "got: {err}"
    );
}

#[test]
fn run_cache_compact_folds_a_dir_remote_and_reports() {
    // A bare directory path resolves to a DirTransport; over-threshold loose
    // segments fold into a fresh base and are pruned, and the count is
    // reported. No retention window => fold all.
    use crate::remote::transport_for;
    let held = test_env::lock();
    let root = std::env::temp_dir().join(format!("rstest-run-compact-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let remote_str = root.to_str().unwrap().to_string();
    let t = transport_for(&remote_str).unwrap();
    remote::push(t.as_ref(), &compact_segment("a", 1)).unwrap();
    remote::push(t.as_ref(), &compact_segment("b", 2)).unwrap();

    let _env = test_env::remove_var(&held, "RSTEST_CACHE_KEEP_LAST");
    let mut c = cli();
    c.cache_remote = Some(remote_str.clone());
    let (mut sink, cap) = Sink::captured();
    let code = run_cache_compact(&c, &mut sink, None, None).unwrap();
    assert_eq!(code, 0);
    assert!(cap.err().contains("compacted"), "got: {}", cap.err());

    let after = transport_for(&remote_str).unwrap();
    assert!(after.read_base().unwrap().is_some(), "base written");
    assert!(
        after.list_segment_ids().unwrap().is_empty(),
        "all folded (no retention window)"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn resolve_retention_policy_flags_win_and_parse() {
    let _held = test_env::lock();
    let p = resolve_retention_policy(Some(5), Some("30d")).unwrap();
    assert_eq!(p.keep_last, Some(5));
    assert_eq!(p.max_age, Some(30 * 86400));
    // No flags, no env => fold-all (both None).
    assert_eq!(
        resolve_retention_policy(None, None).unwrap(),
        remote::RetentionPolicy::default()
    );
    // A bad duration flag is a hard error, never a silent fold-all.
    assert!(resolve_retention_policy(None, Some("nope")).is_err());
}

#[test]
fn require_baseline_accepts_the_baseline_the_regress_gate_uses() {
    // B11: an edited test file stales its scheduling timing (`load` prunes
    // it), but `--durations-regress` still compares against it, so
    // `--require-baseline` must not call that a cold cache.
    let held = test_env::lock();
    let dir = std::env::temp_dir().join(format!("rstest-require-baseline-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _env = test_env::set_var(&held, "RSTEST_CACHE", &dir);
    let cli = Cli::parse_from(["rstest", "--durations-regress", "2", "--require-baseline"]);
    // Cold: no durations.json at all.
    assert!(check_require_baseline(&cli, false).is_err());
    // Passthrough runs no gate, so there is nothing to require.
    assert!(check_require_baseline(&cli, true).is_ok());
    std::fs::write(
        dir.join("durations.json"),
        br#"{"schema":1,"tests":{"gone.py::t":{"secs":1.0,"src":"rstest-no-such-dir/gone.py","hash":"00"}}}"#,
    )
    .unwrap();
    assert!(crate::scheduling::durations::load().is_empty());
    assert!(check_require_baseline(&cli, false).is_ok());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resolve_retention_policy_reads_keep_last_env() {
    // No `keep_last` flag => fall through to RSTEST_CACHE_KEEP_LAST.
    let held = test_env::lock();
    let _env = test_env::set_var(&held, "RSTEST_CACHE_KEEP_LAST", "7");
    let p = resolve_retention_policy(None, None).unwrap();
    // A non-numeric env is a hard error, never a silent fold-all.
    let _env = test_env::set_var(&held, "RSTEST_CACHE_KEEP_LAST", "notnum");
    let err = resolve_retention_policy(None, None).unwrap_err();
    assert_eq!(p.keep_last, Some(7));
    assert!(err.to_string().contains("invalid RSTEST_CACHE_KEEP_LAST"));
}

#[test]
fn dispatch_shard_verify_surfaces_an_unreadable_report() {
    // shard-verify is interpreter-free: a missing report errors straight
    // through dispatch, no Python resolved.
    let cli = Cli::parse_from(["rstest", "shard-verify", "/nonexistent/rstest-report.json"]);
    let err = dispatch_command(&cli, &[]).expect_err("missing report => error");
    assert!(err.to_string().contains("reading"), "{err}");
}

#[test]
fn dispatch_resolves_python_only_for_the_modes_that_need_it() {
    // verify-vendor needs an interpreter: an unusable --python fails it in
    // dispatch, before the mode runs.
    let cli = Cli::parse_from(["rstest", "verify-vendor", "--python", "/nonexistent/python"]);
    let err = dispatch_command(&cli, &[]).expect_err("no interpreter => error");
    assert!(err.to_string().contains("no usable Python"), "{err}");
}

#[test]
fn dispatch_cache_compact_without_remote_errors() {
    // cache-compact resolves the remote from the flag or RSTEST_CACHE_REMOTE;
    // with neither set it fails before touching Python or any transport.
    let held = test_env::lock();
    let _env = test_env::remove_var(&held, "RSTEST_CACHE_REMOTE");
    let cli = Cli::parse_from(["rstest", "cache-compact"]);
    let err = dispatch_command(&cli, &["rstest".into(), "cache-compact".into()])
        .expect_err("no remote => error");
    assert!(err
        .to_string()
        .contains("cache-compact needs --cache-remote"));
}

#[test]
fn resolve_shuffle_seed_none_and_happy_path() {
    // No flag => no seed, no error.
    assert_eq!(
        resolve_shuffle_seed(None, true, false, false, "load", &mut Sink::captured().0).unwrap(),
        None
    );
    // A numeric seed parses through on the parallel pool.
    assert_eq!(
        resolve_shuffle_seed(
            Some("42"),
            true,
            false,
            false,
            "load",
            &mut Sink::captured().0
        )
        .unwrap(),
        Some(42)
    );
    // `random` yields *some* seed (nondeterministic value).
    assert!(resolve_shuffle_seed(
        Some("random"),
        true,
        false,
        false,
        "load",
        &mut Sink::captured().0
    )
    .unwrap()
    .is_some());
}

#[test]
fn resolve_shuffle_seed_rejects_incompatible_modes() {
    // One-worker pool: its own tailored message.
    assert!(resolve_shuffle_seed(
        Some("1"),
        false,
        true,
        false,
        "load",
        &mut Sink::captured().0
    )
    .unwrap_err()
    .to_string()
    .contains("one-worker pool"));
    // Plain single-worker / passthrough.
    assert!(resolve_shuffle_seed(
        Some("1"),
        false,
        false,
        false,
        "load",
        &mut Sink::captured().0
    )
    .unwrap_err()
    .to_string()
    .contains("needs the parallel pool"));
    assert!(resolve_shuffle_seed(
        Some("1"),
        false,
        false,
        false,
        "load",
        &mut Sink::captured().0
    )
    .is_err());
    // Lazy collection and --dist each are unsupported.
    assert!(resolve_shuffle_seed(
        Some("1"),
        true,
        false,
        true,
        "load",
        &mut Sink::captured().0
    )
    .unwrap_err()
    .to_string()
    .contains("--collect lazy"));
    assert!(resolve_shuffle_seed(
        Some("1"),
        true,
        false,
        false,
        "each",
        &mut Sink::captured().0
    )
    .unwrap_err()
    .to_string()
    .contains("--dist each"));
    // A non-numeric seed is rejected.
    assert!(resolve_shuffle_seed(
        Some("abc"),
        true,
        false,
        false,
        "load",
        &mut Sink::captured().0
    )
    .unwrap_err()
    .to_string()
    .contains("must be an unsigned integer"));
}

#[test]
fn resolve_shard_none_noop_and_happy_path() {
    assert_eq!(
        resolve_shard(None, true, false, false, "load").unwrap(),
        None
    );
    // 1/1 is the whole suite => no filter.
    assert_eq!(
        resolve_shard(Some("1/1"), true, false, false, "load").unwrap(),
        None
    );
    assert_eq!(
        resolve_shard(Some("2/3"), true, false, false, "load").unwrap(),
        Some((2, 3))
    );
}

#[test]
fn resolve_shard_rejects_incompatible_modes() {
    assert!(resolve_shard(Some("2/3"), false, true, false, "load")
        .unwrap_err()
        .to_string()
        .contains("one-worker pool"));
    assert!(resolve_shard(Some("2/3"), false, false, false, "load")
        .unwrap_err()
        .to_string()
        .contains("needs the parallel pool"));
    // --shuffle active: shards must be machine-stable.
    assert!(resolve_shard(Some("2/3"), true, false, true, "load")
        .unwrap_err()
        .to_string()
        .contains("not supported with --shuffle"));
    assert!(resolve_shard(Some("2/3"), true, false, false, "each")
        .unwrap_err()
        .to_string()
        .contains("--dist each"));
}

#[test]
fn warn_incremental_conflicts_picks_the_first_applicable_note() {
    let note = |inc, sg, ch, active| {
        let mut buf = Vec::new();
        warn_incremental_conflicts(&mut buf, inc, sg, ch, active);
        String::from_utf8(buf).unwrap()
    };
    // --since-green wins first.
    assert!(note(true, true, true, false).contains("--since-green takes precedence"));
    // Then --changed.
    assert!(note(true, false, true, false).contains("--changed owns selection"));
    // Then the not-active fallback.
    assert!(note(true, false, false, false).contains("needs the parallel pool"));
    // Active + no conflict => silent; --incremental off => silent.
    assert!(note(true, false, false, true).is_empty());
    assert!(note(false, true, true, false).is_empty());
}

#[test]
fn network_guard_only_records_under_doctor() {
    assert_eq!(super::network_guard(&[], false), None);
    let configured = vec!["redis".to_string()];
    // The allowlist alone turns nothing on: there is no blocking mode.
    assert_eq!(super::network_guard(&configured, false), None);
    assert_eq!(
        super::network_guard(&configured, true),
        Some(crate::scheduling::worker::NetworkGuard {
            allow: vec!["redis".into()]
        })
    );
}

#[test]
fn lazy_steal_all_on_load_none_on_loadfile_else_over_share() {
    // `dist` is the merged one: --dist, else [tool.rstest] dist.
    assert_eq!(lazy_steal(Some("load")), Steal::All);
    assert_eq!(lazy_steal(Some("loadfile")), Steal::None);
    // Default (no --dist): split only a file over the fair share.
    assert_eq!(lazy_steal(None), Steal::OverShare);
    assert_eq!(lazy_steal(Some("loadscope")), Steal::OverShare);
    // A CLI loadfile beats a config load: the run is loadfile, so it keeps
    // file affinity (it used to steal anyway).
    let mut c = cli();
    c.dist = Some("loadfile".into());
    c.apply_settings(&RstestSettings {
        dist: Some("load".into()),
        ..Default::default()
    });
    assert_eq!(lazy_steal(c.dist.as_deref()), Steal::None);
}

#[test]
fn names_existing_path_counts_paths_and_nodeids_not_flags() {
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    // Cargo runs unit tests from the crate root, where Cargo.toml exists.
    assert!(names_existing_path(&s(&["Cargo.toml"])));
    assert!(names_existing_path(&s(&["Cargo.toml::test_x"])));
    assert!(names_existing_path(&s(&["--pyargs", "some.pkg"])));
    assert!(!names_existing_path(&s(&["-q", "--maxfail=1"])));
    assert!(!names_existing_path(&s(&[
        "nope.py::test_x",
        "missing_dir"
    ])));
}

#[test]
fn foreign_cache_does_not_size_workers() {
    // A rootdir walk that climbs out of the project (a monorepo root with no
    // pytest config) lands on another repo's cache: 8 tiny tests, none in the
    // selection. It must not shrink -n auto (langgraph ran every project -n1).
    let cache: std::collections::HashMap<String, f64> = (0..8)
        .map(|i| (format!("other/tests/test_x.py::t{i}"), 0.02))
        .collect();
    let none_timed = Timed {
        tests: 0,
        secs: 0.0,
        cold: 168,
    };
    assert_eq!(size_by_cache(14, &none_timed, false, &cache), 14);
    // A partly timed whole suite still trusts the cache it matched.
    let partly = Timed {
        tests: 8,
        secs: 0.16,
        cold: 3,
    };
    assert_eq!(size_by_cache(14, &partly, false, &cache), 1);
}

#[test]
fn cap_workers_helpers_shrink_but_never_below_one() {
    // Files: never more workers than files; an empty walk is a no-op.
    assert_eq!(cap_workers_by_files(8, 3), 3);
    assert_eq!(cap_workers_by_files(8, 0), 8);
    assert_eq!(cap_workers_by_files(2, 5), 2);
    // Time: ~0.25s of work per worker, floored at 1.
    assert_eq!(cap_workers_by_time(8, 1.0, 0), 4); // ceil(1/0.25)=4
    assert_eq!(cap_workers_by_time(8, 0.1, 0), 1); // ceil(0.4)=1
    assert_eq!(cap_workers_by_time(8, 0.0, 0), 1); // never below 1

    // 50 trivial tests: 10ms of overhead, 1 worker.
    assert_eq!(cap_workers_by_time(8, 0.0, 50), 1);
    // 10,000 trivial tests record 0.0s each but cost ~2s of framework
    // overhead: they need workers, not 1 (-n auto ran 3x slower than -n 8).
    assert_eq!(cap_workers_by_time(14, 0.0, 10_000), 8);
}

#[test]
fn auto_selection_counts_timed_tests_not_files() {
    use super::workers::{Selection, Timed};
    let root = std::env::temp_dir().join(format!("rstest-auto-sel-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("tests")).unwrap();
    for f in ["test_a.py", "test_b.py"] {
        std::fs::write(root.join("tests").join(f), "").unwrap();
    }
    let a = root.join("tests/test_a.py");
    let b = root.join("tests/test_b.py");
    let cache: std::collections::HashMap<String, f64> = (0..20)
        .map(|i| (format!("tests/test_a.py::test_io[{i}]"), 0.25))
        .collect();

    // One timed file: its 20 tests are the units, not 1 file.
    let sel = Selection::from_args(&root, &sv(&["tests/test_a.py"]));
    let t = sel.timed(std::slice::from_ref(&a), &cache, &root);
    assert_eq!((t.tests, t.cold, t.units()), (20, 0, 20));
    assert!((t.secs - 5.0).abs() < 1e-9);

    // An untimed file is one cold unit.
    let t = sel.timed(&[a.clone(), b.clone()], &cache, &root);
    assert_eq!((t.tests, t.cold), (20, 1));

    // A nodeid matches itself and its parametrizations only.
    let sel = Selection::from_args(&root, &sv(&["-k", "x", "tests/test_a.py::test_io"]));
    assert!(sel.paths.is_empty() && sel.nodeids.len() == 1);
    assert_eq!(sel.timed(&[], &cache, &root).units(), 20);
    let sel = Selection::from_args(&root, &sv(&["tests/test_a.py::test_io[3]"]));
    assert_eq!(sel.timed(&[], &cache, &root).units(), 1);
    let sel = Selection::from_args(&root, &sv(&["tests/test_b.py::test_x"]));
    assert_eq!(
        sel.timed(&[], &cache, &root),
        Timed {
            tests: 0,
            secs: 0.0,
            cold: 1
        }
    );
    let _ = std::fs::remove_dir_all(&root);
}

fn report(nodeid: &str, outcome: &str) -> proto::Report {
    proto::Report {
        start: None,
        stop: None,
        nodeid: nodeid.into(),
        when: "call".into(),
        outcome: outcome.into(),
        duration: 0.1,
        longrepr: None,
        wasxfail: false,
        skip_reason: None,
        cpu: None,
        wide_setup: None,
        sections: Vec::new(),
        lineno: None,
        thread_delta: None,
        fd_delta: None,
        subtest: false,
        crash: None,
        cause: None,
        xfail_reason: None,
        skip_location: None,
        network: Vec::new(),
        inputs: None,
        fixtures: None,
        marker_timeout: None,
        no_rerun: false,
        subtest_desc: None,
        subtest_shown: false,
        xleak: None,
    }
}

#[test]
fn mark_session_flaky_marks_only_tests_that_recovered() {
    let mut run = report::Run::default();
    run.record(None, report("t.py::recovered", "passed"));
    run.record(None, report("t.py::exhausted", "failed"));
    mark_session_flaky(
        &mut run,
        vec![
            "t.py::recovered".into(),
            "t.py::exhausted".into(),
            "t.py::recovered".into(),
        ],
    );
    assert_eq!(run.flaky, vec![("t.py::recovered".to_string(), 2)]);
    let counts = run.counts();
    assert_eq!(counts["flaky"], 1);
    assert_eq!(counts["failed"], 1);
    assert_eq!(counts.get("passed").copied().unwrap_or(0), 0);
}

#[test]
fn fold_run_event_records_reports_errors_and_terminates_on_done() {
    let mut run = report::Run::default();
    let mut prog = progress::Progress::default();
    let mut fixtures = Vec::new();
    let mut warnings = Vec::new();
    let (mut sink, _cap) = Sink::captured();
    let mut fold = |ev| {
        fold_run_event(
            ev,
            false,
            &mut run,
            &mut prog,
            &mut fixtures,
            &mut warnings,
            &mut sink,
        )
    };

    assert_eq!(
        fold(proto::Event::Report(report("t.py::a", "passed"))),
        None
    );
    assert_eq!(
        fold(proto::Event::CollectError {
            path: "bad.py".into(),
            longrepr: "boom".into(),
        }),
        None
    );
    assert_eq!(
        fold(proto::Event::CollectSkip {
            path: "m.py".into()
        }),
        None
    );
    assert_eq!(
        fold(proto::Event::DoctorFixtures {
            fixtures: vec![proto::FixtureStat {
                name: "db".into(),
                scope: "session".into(),
                count: 1,
                total: 0.5,
                constant: false,
                repeated: false,
                redundant: 0.0,
                fingerprint: None,
            }]
        }),
        None
    );
    assert_eq!(
        fold(proto::Event::Warnings {
            entries: vec![proto::WarningEntry {
                when: "runtest".into(),
                category: "DeprecationWarning".into(),
                message: "old".into(),
                filename: "t.py".into(),
                lineno: 1,
                count: 1,
                location: String::new(),
                text: String::new(),
            }]
        }),
        None
    );
    // A scheduling-only event is a no-op in a single session.
    assert_eq!(
        fold(proto::Event::ItemStart {
            index: 0,
            timeout: None
        }),
        None
    );
    // Done terminates with the exit status.
    assert_eq!(
        fold(proto::Event::Done {
            exitstatus: 1,
            peak_rss: None,
            imported: vec![],
            sys_path: vec![],
            coverage: false,
            rewrite: vec![],
            env: vec![],
        }),
        Some(1)
    );

    assert_eq!(run.collect_skips, 1);
    assert_eq!(warnings.len(), 1);
    assert_eq!(fixtures.len(), 1);
}

#[test]
fn fold_run_event_collection_count_drives_the_percentage() {
    // The single session reports its collected count, so -v lines carry
    // pytest's `[ NN%]` column just like `pytest -v`.
    let mut run = report::Run::default();
    let mut prog = progress::Progress::default();
    prog.set_mode(progress::Mode::Verbose);
    let mut fixtures = Vec::new();
    let mut warnings = Vec::new();
    let (mut sink, cap) = Sink::captured();
    let collected: proto::Event = serde_json::from_value(serde_json::json!({
        "kind": "collection_done",
        "payload": {"count": 2, "hash": ""},
    }))
    .unwrap();
    for ev in [
        collected,
        proto::Event::Report(report("t.py::a", "passed")),
        proto::Event::Report(report("t.py::b", "passed")),
    ] {
        fold_run_event(
            ev,
            false,
            &mut run,
            &mut prog,
            &mut fixtures,
            &mut warnings,
            &mut sink,
        );
    }
    let out = cap.out();
    assert!(out.contains("t.py::a PASSED [ 50%]"), "{out}");
    assert!(out.contains("t.py::b PASSED [100%]"), "{out}");
}

#[test]
fn fold_run_event_suppresses_progress_under_passthrough() {
    // Passthrough owns the tty; a Report must still be recorded but not
    // drive the progress renderer.
    let mut run = report::Run::default();
    let mut prog = progress::Progress::default();
    let mut fixtures = Vec::new();
    let mut warnings = Vec::new();
    let code = fold_run_event(
        proto::Event::Report(report("t.py::a", "passed")),
        true,
        &mut run,
        &mut prog,
        &mut fixtures,
        &mut warnings,
        &mut Sink::captured().0,
    );
    assert_eq!(code, None);
    assert_eq!(run.counts()["passed"], 1);
}

#[test]
fn fold_run_event_streams_reports_and_collect_errors() {
    // With a --stream-json sink attached, a Report and a CollectError each
    // emit one NDJSON line on the side channel (the wiring behind the live
    // Test Explorer feed for the single/passthrough path).
    let mut run = report::Run::default();
    let mut prog = progress::Progress::default();
    let mut fixtures = Vec::new();
    let mut warnings = Vec::new();
    let (mut sink, _cap) = Sink::captured();
    let stream = sink.attach_captured_stream();
    let mut fold = |ev, sink: &mut Sink| {
        fold_run_event(
            ev,
            false,
            &mut run,
            &mut prog,
            &mut fixtures,
            &mut warnings,
            sink,
        )
    };
    fold(proto::Event::Report(report("t.py::a", "passed")), &mut sink);
    fold(
        proto::Event::CollectError {
            path: "bad.py".into(),
            longrepr: "boom".into(),
        },
        &mut sink,
    );

    let text = String::from_utf8(stream.lock().unwrap().clone()).unwrap();
    let events: Vec<serde_json::Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["event"], "testreport");
    assert_eq!(events[0]["nodeid"], "t.py::a");
    assert_eq!(events[1]["event"], "collecterror");
    assert_eq!(events[1]["path"], "bad.py");
    assert_eq!(events[1]["longrepr"], "boom");
}

#[test]
fn attach_stream_json_opens_file_and_streams_events() {
    // Happy path: the file opens, gets attached, and emitted NDJSON lands in
    // it (truncating whatever was there before).
    let path =
        std::env::temp_dir().join(format!("rstest-streamjson-{}.ndjson", std::process::id()));
    std::fs::write(&path, b"stale contents that must be truncated\n").unwrap();

    let (mut sink, captured) = Sink::captured();
    attach_stream_json(&mut sink, &path, false);
    // Open failure would warn to stderr; success must not.
    assert_eq!(captured.err(), "");
    sink.emit_event(serde_json::json!({"event": "sessionfinish"}));

    let written = std::fs::read_to_string(&path).unwrap();
    assert_eq!(written, "{\"event\":\"sessionfinish\"}\n");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn attach_stream_json_appends_for_later_watch_cycles() {
    let path = std::env::temp_dir().join(format!(
        "rstest-streamjson-append-{}.ndjson",
        std::process::id()
    ));
    std::fs::write(&path, b"{\"event\":\"rundone\",\"exitstatus\":0}\n").unwrap();
    let (mut sink, _captured) = Sink::captured();
    attach_stream_json(&mut sink, &path, true);
    sink.emit_event(serde_json::json!({"event": "sessionfinish"}));
    let written = std::fs::read_to_string(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    assert_eq!(
        written,
        "{\"event\":\"rundone\",\"exitstatus\":0}\n{\"event\":\"sessionfinish\"}\n"
    );
}

#[test]
fn rundone_goes_to_the_stream_and_to_stdout_only_under_output_json() {
    let rundone = "{\"event\":\"rundone\",\"exitstatus\":3}";
    let (mut sink, captured) = Sink::captured();
    let stream = sink.attach_captured_stream();
    emit_rundone(
        &Cli::parse_from(["rstest", "--output", "json"]),
        3,
        &mut sink,
    );
    assert_eq!(captured.out().trim(), rundone);
    assert_eq!(
        String::from_utf8(stream.lock().unwrap().clone())
            .unwrap()
            .trim(),
        rundone
    );

    let (mut sink, captured) = Sink::captured();
    let stream = sink.attach_captured_stream();
    emit_rundone(
        &Cli::parse_from(["rstest", "--output", "dots"]),
        3,
        &mut sink,
    );
    assert_eq!(captured.out(), "", "human stdout stays free of NDJSON");
    assert_eq!(
        String::from_utf8(stream.lock().unwrap().clone())
            .unwrap()
            .trim(),
        rundone
    );
}

#[test]
fn attach_stream_json_warns_when_open_fails() {
    // A path under a regular file can't be created => warn, no panic.
    let blocker =
        std::env::temp_dir().join(format!("rstest-streamjson-file-{}", std::process::id()));
    std::fs::write(&blocker, b"").unwrap();
    let path = blocker.join("out.ndjson");

    let (mut sink, captured) = Sink::captured();
    attach_stream_json(&mut sink, &path, false);

    let err = captured.err();
    assert!(err.contains("rstest: --stream-json"), "got: {err}");
    assert!(err.contains(&path.display().to_string()), "got: {err}");
    // Nothing was attached, so emitting is a no-op (no panic writing to a
    // closed/absent stream).
    sink.emit_event(serde_json::json!({"event": "sessionfinish"}));
}

#[test]
fn banner_names_single_worker_mode() {
    let (mut sink, cap) = Sink::captured();
    print_run_banner(progress::Mode::Dots, false, false, 0, &mut sink);
    let line = cap.out();
    assert!(line.contains("— single-worker mode"), "got {line}");
    assert!(!line.contains("pytest-exact"), "got {line}");
}

#[test]
fn one_worker_pool_also_serves_watch_incremental() {
    // --reruns at -n 0/1 already used it.
    assert!(super::one_worker_pool(2, false, 1, false));
    // --watch --incremental at -n 0/1 now does too, so a narrowed watch cycle
    // (-n auto sized to 1) keeps the skip set instead of turning it off.
    assert!(super::one_worker_pool(0, true, 1, false));
    assert!(super::one_worker_pool(0, true, 0, false));
    // Plain -n 0/1 stays the in-process session; -n >= 2 is the real pool;
    // passthrough can't be pooled.
    assert!(!super::one_worker_pool(0, false, 1, false));
    assert!(!super::one_worker_pool(0, true, 4, false));
    assert!(!super::one_worker_pool(0, true, 1, true));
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

#[test]
fn run_path_resolves_once_and_turns_lazy_only_from_the_pool() {
    use RunPath::{Lazy, Passthrough, Pool, SingleWorker};
    // (passthrough, n, single_worker_reruns) -> path
    for (pt, n, swr, want) in [
        (true, 8, false, Passthrough),
        (true, 1, false, Passthrough),
        (false, 1, false, SingleWorker),
        (false, 0, false, SingleWorker),
        (false, 1, true, Pool),
        (false, 4, false, Pool),
    ] {
        assert_eq!(RunPath::resolve(pt, n, swr), want, "{pt} {n} {swr}");
    }
    assert_eq!(Pool.with_lazy(true), Lazy);
    assert_eq!(Pool.with_lazy(false), Pool);
    // `--collect lazy` never moves a single session onto a pool.
    assert_eq!(SingleWorker.with_lazy(true), SingleWorker);
    assert_eq!(Passthrough.with_lazy(true), Passthrough);
    assert!(Lazy.is_pool() && Pool.is_pool() && !SingleWorker.is_pool());
}

#[test]
fn dist_name_round_trips() {
    for name in ["load", "loadfile", "loadscope", "loadgroup", "each"] {
        assert_eq!(name.parse::<pool::Dist>().unwrap().name(), name);
    }
}
