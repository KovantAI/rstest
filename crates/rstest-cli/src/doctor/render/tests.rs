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
    assert!(md.contains("| `db` | session | 4 | 6.1s | 1.2s | session fixture ran once per worker"));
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
    r.warm = Some(crate::reporting::report::WarmStats {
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
        out.contains(
            "~  1.80s saved  set up 1x, ~4x if chunked (0.60s each)  40 tests  tests/test_db.py"
        ),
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
        out.contains("  ~  9.98s  3 of 3 runs  t.py::timeout0  -> absorbed by t.py::a, t.py::b"),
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
        md.contains("| `@pytest.mark.timeout(26)` | 8.40s | 12 | `tests/test_a.py::test_long` |"),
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
        out.contains(
            "    0.30s ->   0.45s ->   0.90s  (12 runs)  fixture tests::db (session, per setup)"
        ),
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
    use super::super::drift::DriftTest;
    use super::super::GroupEntry;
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
    // Markdown cuts the same rows (it used to list every group).
    let md = render_markdown(&r);
    assert!(md.contains("| `tests/g7.py` |"), "{md}");
    assert!(!md.contains("tests/g8.py"), "{md}");
    assert!(md.contains("`tests/g7.py` |\n\n... and 1 more\n"), "{md}");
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
    use super::super::waste::WasteTest;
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
    assert!(
        out.contains("scope=function client  <- ran many times; widen scope if value is reusable")
    );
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
