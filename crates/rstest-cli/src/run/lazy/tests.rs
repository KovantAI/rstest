use super::{
    auto_lazy, collect_lazy, full_needs_measuring, lazy_layout_fits, lazy_measured_slower,
    lazy_steal, requests_doctests, DurationCache, AUTO_LAZY_MIN_TESTS,
};
use crate::cli::Cli;
use crate::config::RstestSettings;
use crate::reporting::sink::Sink;
use crate::scheduling::pool;
use crate::scheduling::pool::lazy::Steal;
use crate::test_env;
use clap::Parser;

fn cli() -> Cli {
    Cli::parse_from(["rstest"])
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
        selection: String::new(),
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
fn full_is_measured_once_when_no_full_run_matches_the_lazy_one() {
    use crate::scheduling::walls::{ModeWall, ModeWalls};
    let w = |workers: usize, tests: usize, epoch: u64| {
        Some(ModeWall {
            secs: 10.0,
            workers,
            tests,
            epoch,
            selection: "all".into(),
        })
    };
    let needs = |full, lazy| full_needs_measuring(&ModeWalls { full, lazy }, 8, "all");
    // No full run (never recorded, or aged out), or one from another worker
    // count or suite size: measure.
    assert!(needs(None, w(8, 4000, 20)));
    assert!(needs(w(4, 4000, 10), w(8, 4000, 20)));
    assert!(needs(w(8, 3000, 10), w(8, 4000, 20)));
    // A comparable one: the verdict stands on it.
    assert!(!needs(w(8, 4000, 10), w(8, 4000, 20)));
    // The full run just had its turn and still doesn't match: lazy goes next.
    assert!(!needs(w(8, 50, 30), w(8, 4000, 20)));
    // No lazy run at this worker count yet, or only a narrow one.
    assert!(!needs(None, None));
    assert!(!needs(None, w(4, 4000, 20)));
    assert!(!needs(None, w(8, 15, 20)));
    // Another selection than the recorded lazy run's.
    let walls = ModeWalls {
        full: None,
        lazy: w(8, 4000, 20),
    };
    assert!(!full_needs_measuring(&walls, 8, "-k one"));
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
    // Reads the CWD, which sibling tests change.
    let _held = crate::test_env::lock();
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
