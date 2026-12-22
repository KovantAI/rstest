use super::*;
use crate::reporting::history::{outcome_code, Entry, RunMeta};

/// History with one run per strip character (`p` pass, `f` fail, `~`
/// flaky, `s` skipped); run `i` has epoch `i`, all on one clean commit.
fn history(tests: &[(&str, &str)]) -> History {
    let mut h = History::default();
    let runs = tests.iter().map(|(_, s)| s.len()).max().unwrap_or(0);
    for seq in 0..runs as u64 {
        h.runs.push(RunMeta {
            seq,
            id: format!("r{seq}"),
            epoch: seq,
            commit: Some("abc".into()),
            env: String::new(),
            fixtures: Vec::new(),
            cost: None,
        });
    }
    for (id, strip) in tests {
        let entries = strip
            .chars()
            .enumerate()
            .map(|(i, c)| Entry {
                run: i as u64,
                outcome: outcome_code(match c {
                    'p' => "passed",
                    'f' => "failed",
                    '~' => "flaky",
                    _ => "skipped",
                })
                .unwrap(),
                call: None,
                setup: 0.0,
            })
            .collect();
        h.tests.insert(id.to_string(), entries);
    }
    h
}

#[test]
fn ranks_by_flips_then_recency_and_marks_auto_quarantine() {
    let h = history(&[
        ("old_flapper", "pfpfpfpppppp"), // 3 flips, all in the older half
        ("new_flapper", "pppppppfpfpf"), // 3 flips, newest last
        ("rescued", "p~pp"),             // 1 flip
        ("broke", "ppppffff"),           // 1 flip
        ("green", "pppp"),               // 0: not listed
        ("born_red", "ffff"),            // 0: not listed
    ]);
    let r = gather(&h, 3, 0);
    assert_eq!(r.tests_in_history, 6);
    assert_eq!(r.flaky_tests, 4);
    let ids: Vec<&str> = r.tests.iter().map(|t| t.nodeid.as_str()).collect();
    assert_eq!(ids, ["new_flapper", "old_flapper", "broke", "rescued"]);
    let new = &r.tests[0];
    assert_eq!((new.flips, new.trend, new.failed), (3, "worse", 3));
    assert_eq!(new.last_flip_epoch, 11);
    assert_eq!(r.tests[2].trend, "failing");
    assert!(new.auto_quarantined);
    assert_eq!(r.tests[1].trend, "better");
    assert_eq!(r.tests[3].flaky, 1);
    assert!(!r.tests[3].auto_quarantined);

    // --top cuts the list but keeps the total; threshold 0 marks nothing.
    let r = gather(&h, 0, 1);
    assert_eq!((r.tests.len(), r.flaky_tests), (1, 4));
    assert!(!r.tests[0].auto_quarantined);
}

#[test]
fn trend_labels() {
    let t = |strip: &str| {
        let h = history(&[("x", strip)]);
        gather(&h, 3, 0).tests[0].trend
    };
    assert_eq!(t("pfpfpfpfpf"), "steady"); // steady flapper: 2 vs 3 flips
    assert_eq!(t("pppppppfpfpf"), "worse");
    assert_eq!(t("pfpfpfpppppp"), "better");
    assert_eq!(t("ppppfpfp"), "worse"); // a flip at the midpoint is newer
    assert_eq!(t("pfpppp"), "steady"); // one flip is noise, either half
    assert_eq!(t("pppppfp"), "steady");
    assert_eq!(t("ppppffff"), "failing"); // broke, not flapping
    assert_eq!(t("pfpfpfsfsff"), "failing"); // skips stepped over
    assert_eq!(t("pfpfpff"), "steady"); // only 2 trailing fails
                                        // A flapper that broke for real is failing, and released.
    let h = history(&[("x", "pfpfpffff")]);
    let r = gather(&h, 3, 0);
    assert_eq!(
        (r.tests[0].trend, r.tests[0].auto_quarantined),
        ("failing", false)
    );
    assert!(h.flippers(3).is_empty());
}

#[test]
fn render_table_and_empty_states() {
    let h = history(&[("t.py::a", "pfpfpf"), ("t.py::b", "pp")]);
    let (mut sink, cap) = Sink::captured();
    render(&mut sink, &gather(&h, 3, 0), 5 + 7200);
    let out = cap.out();
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(
        lines[0],
        "1 flaky test(s) of 2 in the history (auto-quarantine at 3+ flips)"
    );
    assert!(lines[2].contains("flips  trend") && lines[2].ends_with("test"));
    assert!(lines[3].contains("✓✗✓✗✓✗"), "{}", lines[3]);
    assert!(lines[3].contains("2h ago"), "{}", lines[3]);
    assert!(
        lines[3].ends_with("t.py::a  [auto-quarantined]"),
        "{}",
        lines[3]
    );
    assert!(out.contains("1 shown test(s) will be auto-quarantined"));
    assert!(!out.contains("more (--top 0"), "nothing hidden: {out}");

    // Off: no row marked, no quarantine footer.
    let (mut sink, cap) = Sink::captured();
    render(&mut sink, &gather(&h, 0, 0), 0);
    let out = cap.out();
    assert!(out.starts_with("1 flaky test(s) of 2 in the history (auto-quarantine off)"));
    assert!(out.lines().nth(3).unwrap().ends_with("t.py::a"), "{out}");
    assert!(!out.contains("will be auto-quarantined"), "{out}");

    let (mut sink, cap) = Sink::captured();
    render(&mut sink, &gather(&h, 3, 0).with_top_hidden(), 0);
    assert!(cap.out().contains("... 1 more (--top 0 shows all)"));

    let (mut sink, cap) = Sink::captured();
    render(&mut sink, &gather(&history(&[("x", "pp")]), 3, 0), 0);
    assert!(cap.out().starts_with("no flaky tests: none of the 1 tests"));

    let (mut sink, cap) = Sink::captured();
    render(&mut sink, &gather(&History::default(), 3, 0), 0);
    assert!(cap.out().contains("no run history yet"));
}

impl FlakyReport {
    /// Pretend `--top` hid one row.
    fn with_top_hidden(mut self) -> Self {
        self.flaky_tests += 1;
        self
    }
}

#[test]
fn json_is_schema_stamped() {
    let h = history(&[("t.py::a", "p~pf")]);
    let v = serde_json::to_value(gather(&h, 3, 0)).unwrap();
    assert_eq!(v["meta"]["kind"], "flaky");
    assert_eq!(v["meta"]["schema"], SCHEMA);
    assert_eq!(v["auto_quarantine"], 3);
    assert_eq!(v["tests"][0]["flips"], 2);
    assert_eq!(v["tests"][0]["outcomes"][1], "flaky");
    assert_eq!(v["tests"][0]["auto_quarantined"], false);
}
