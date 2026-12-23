use super::*;
use crate::reporting::history::outcome_code;

/// History of `runs` runs (epoch = 100 * seq); each test gets the given
/// strip (`p` passed, `f` failed, `~` flaky) with call `secs`.
fn history(tests: &[(&str, &str, f32)]) -> History {
    let mut h = History::default();
    let n = tests.iter().map(|t| t.1.len()).max().unwrap_or(0);
    for seq in 0..n as u64 {
        h.runs.push(RunMeta {
            seq,
            id: format!("r{seq}"),
            epoch: 100 * seq,
            // One clean commit: flips only count within a commit.
            commit: Some("caaaaaaaaaaa".into()),
            env: String::new(),
            fixtures: Vec::new(),
            cost: None,
        });
    }
    for (id, strip, secs) in tests {
        let series = strip
            .chars()
            .enumerate()
            .map(|(i, c)| Entry {
                run: i as u64,
                outcome: outcome_code(match c {
                    'p' => "passed",
                    'f' => "failed",
                    _ => "flaky",
                })
                .unwrap(),
                call: Some(*secs),
                setup: 0.0,
            })
            .collect();
        h.tests.insert(id.to_string(), series);
    }
    h
}

#[test]
fn run_stats_count_per_run() {
    let h = history(&[("a", "pf~", 1.0), ("b", "ppf", 0.5)]);
    let s = run_stats(&h, 50);
    assert_eq!(s.len(), 3);
    assert_eq!((s[0].tests, s[0].failed, s[0].flaky), (2, 0, 0));
    assert_eq!((s[1].failed, s[1].flaky), (1, 0));
    assert_eq!((s[2].failed, s[2].flaky), (1, 1));
    assert!((s[2].call_seconds - 1.5).abs() < 1e-6);
}

#[test]
fn runs_a_test_was_trimmed_past_are_hidden() {
    // Cap 3: "a" ran in all 5 runs and kept the newest 3; "b" only in
    // the first 2. Runs 0 and 1 lost a's entries, so they'd show 1 test.
    let mut h = history(&[("a", "ppppp", 1.0), ("b", "pp", 1.0)]);
    h.tests.get_mut("a").unwrap().drain(..2);
    let s = run_stats(&h, 3);
    let epochs: Vec<u64> = s.iter().map(|r| r.epoch).collect();
    assert_eq!(epochs, [200, 300, 400]);
    assert!(s.iter().all(|r| r.tests == 1));
    let doc = render(&h, 3, 3, None, 900);
    assert!(doc.contains("2 older runs not shown"), "{doc}");
    // Nothing trimmed: every run shown, no note.
    assert_eq!(run_stats(&h, 50).len(), 5);
    assert!(!render(&h, 50, 3, None, 900).contains("not shown"));
}

#[test]
fn tick_labels_have_no_float_noise() {
    assert_eq!(fmt_tick(0.6000000001), "0.6");
    assert_eq!(fmt_tick(2.0), "2");
    assert_eq!(fmt_tick(0.25), "0.25");
    let col = |v: f64, class| Column {
        segments: vec![(v, class)],
        tip: vec!["c".into()],
        epoch: 0,
    };
    // Count axes step by whole numbers, never 0.5.
    let svg = columns_svg("x", &[col(2.0, "s-fail")], "", true);
    assert!(!svg.contains(">0.5<") && svg.contains(">2<"), "{svg}");
    // Summing 0.2 three times gives 0.6000000000000001; ticks are k * step.
    let svg = columns_svg("x", &[col(0.57, "s-time")], "s", false);
    assert!(svg.contains(">0.6s<") && !svg.contains("0000"), "{svg}");
}

#[test]
fn nice_steps() {
    assert_eq!(nice_step(0.0), 1.0);
    assert_eq!(nice_step(3.0), 1.0);
    assert_eq!(nice_step(7.0), 2.0);
    assert_eq!(nice_step(18.0), 5.0);
    assert_eq!(nice_step(140.0), 50.0);
    assert_eq!(nice_step(0.3), 0.1);
}

#[test]
fn slowest_ranks_by_median_over_passing_runs() {
    let h = history(&[
        ("slow", "pppf", 2.0),
        ("fast", "ppp", 0.1),
        ("young", "pp", 9.0),
        ("instant", "ppp", 0.0001),
    ]);
    let rows = slowest(&h);
    let ids: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
    // "young" has 2 runs; "instant" is under 1ms: both left out.
    assert_eq!(ids, ["slow", "fast"]);
    assert_eq!(rows[0].3, 3); // the failed run doesn't count
}

#[test]
fn render_has_charts_tables_and_escapes_nodeids() {
    let h = history(&[
        ("t.py::flap", "pfpfpfpfp", 0.2),
        ("t.py::x[<script>]", "ppppppppp", 1.0),
    ]);
    let doc = render(&h, 50, 3, None, 900);
    assert!(doc.contains("<h2>Failing and flaky tests per run</h2>"));
    assert!(doc.contains("<h2>Test call time per run</h2>"));
    assert_eq!(
        doc.matches("class=\"col\"").count(),
        18,
        "9 runs x 2 charts"
    );
    // A failed segment and a legend naming both series.
    assert!(doc.contains("class=\"s-fail\""));
    assert!(doc.contains("<span class=\"key s-flaky\"></span>flaky"));
    // Flaky table: flap with its strip and the auto-quarantine badge.
    assert!(doc.contains("\u{2713}\u{2717}\u{2713}\u{2717}"));
    assert!(doc.contains("auto-quarantined</span>"));
    // Untrusted nodeid escaped, never live markup.
    assert!(doc.contains("t.py::x[&lt;script&gt;]"));
    assert!(!doc.contains("x[<script>]"));
    // Runs table, newest first, and no green snapshot.
    assert!(doc.contains("<h2>Runs</h2>"));
    assert!(doc.contains("none yet"));
    let runs = &doc[doc.find("<h2>Runs</h2>").unwrap()..];
    let newest = runs.find("data-epoch=\"800\"").unwrap();
    let oldest = runs.find("data-epoch=\"0\"").unwrap();
    assert!(newest < oldest);
    // No drift in flat data: section absent.
    assert!(!doc.contains("Duration drift"));
}

#[test]
fn render_lists_drift() {
    let mut h = history(&[("t.py::creep", "pppppppppppp", 0.0)]);
    for (i, e) in h
        .tests
        .get_mut("t.py::creep")
        .unwrap()
        .iter_mut()
        .enumerate()
    {
        e.call = Some(0.4 + 0.05 * i as f32);
    }
    let doc = render(&h, 50, 3, None, 2000);
    assert!(doc.contains("<h2>Duration drift</h2>"));
    assert!(doc.contains("t.py::creep"));
}

#[test]
fn render_lists_slowest_and_drifting_fixtures() {
    use crate::reporting::history::FixtureTiming;
    let mut h = history(&[("t.py::a", "pppppppppppp", 0.0)]);
    assert!(!render(&h, 50, 3, None, 2000).contains("Slowest fixtures"));
    for (i, r) in h.runs.iter_mut().enumerate() {
        // 2 setups a run, each slower than the last run's.
        let each = 0.4 + 0.05 * i as f32;
        r.fixtures.push(FixtureTiming {
            id: "tests::db".into(),
            scope: "session".into(),
            count: 2,
            setup: 2.0 * each,
            teardown: 0.2,
        });
        r.fixtures.push(FixtureTiming {
            id: "tests::<flat>".into(),
            scope: "function".into(),
            count: 1,
            setup: 0.01,
            teardown: 0.0,
        });
    }
    let doc = render(&h, 50, 3, None, 2000);
    let slow = &doc[doc.find("<h2>Slowest fixtures</h2>").unwrap()..];
    let db = slow.find("tests::db").unwrap();
    let flat = slow.find("tests::&lt;flat&gt;").unwrap();
    assert!(db < flat, "{slow}");
    let drift = &doc[doc.find("<h2>Fixture drift</h2>").unwrap()..];
    assert!(drift.contains("tests::db"), "{drift}");
    assert!(!drift.contains("flat"), "{drift}");
}

fn cost(wall: f32, busy: &[f32]) -> Option<crate::reporting::history::RunCost> {
    Some(crate::reporting::history::RunCost {
        wall,
        workers: busy.len() as u16,
        cores: busy.len() as u16,
        busy: busy.to_vec(),
        cpu: None,
    })
}

#[test]
fn run_metrics_derive_doctor_figures_from_schema_4() {
    let mut h = history(&[("t::a", "pp", 1.0), ("t::b", "pp", 3.0)]);
    h.tests.get_mut("t::b").unwrap()[1].setup = 0.5;
    // Run 0: two workers, one idle (the doctor's 100% imbalance case).
    h.runs[0].cost = cost(10.0, &[10.0, 0.0]);
    // Run 1: one worker, so no efficiency or imbalance (as in the doctor).
    h.runs[1].cost = cost(4.0, &[4.0]);
    let m = run_metrics(&h);
    assert_eq!(m[&0].efficiency, Some(0.5));
    assert_eq!(m[&0].imbalance, Some(1.0));
    assert_eq!(m[&0].long_pole, 3.0);
    assert_eq!(m[&1].efficiency, None);
    assert_eq!(m[&1].imbalance, None);
    assert_eq!(m[&1].long_pole, 3.5);
    assert_eq!(m[&1].wall, 4.0);
}

#[test]
fn render_charts_run_metrics_and_notes_older_runs() {
    let mut h = history(&[("t::a", "ppp", 1.0)]);
    assert!(!render(&h, 50, 3, None, 900).contains("Wall time per run"));
    h.runs[1].cost = cost(10.0, &[8.0, 6.0]);
    h.runs[2].cost = cost(12.0, &[8.0, 6.0]);
    let doc = render(&h, 50, 3, None, 900);
    assert!(doc.contains("<h2>Wall time per run</h2>"), "{doc}");
    assert!(doc.contains("<h2>Parallel efficiency per run</h2>"));
    assert!(doc.contains("<h2>Long pole per run</h2>"));
    assert!(doc.contains("1 run predate run metrics"));
    assert!(doc.contains("70% efficiency"), "efficiency tooltip");
    assert!(doc.contains("25% imbalance"), "imbalance tooltip");
    assert!(doc.contains("no run metrics"), "gap column tooltip");
}
