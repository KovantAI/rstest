use super::{
    finalize_output, merge_fixtures, print_warnings_summary, quarantine_note, results_bar_line,
    stopping_banner, write_teamcity_flaky,
};
use crate::proto::{FixtureStat, WarningEntry};
use crate::reporting::color::Palette;
use crate::reporting::progress;
use crate::reporting::report::Run;
use crate::reporting::sink::Sink;
use crate::scheduling::pool;
use std::time::Instant;

// Color-disabled palette: deterministic strings, no tty/env dependence.
fn plain_palette() -> Palette {
    Palette::detect(&["--color=no".to_string()])
}

fn utf8(buf: Vec<u8>) -> String {
    String::from_utf8(buf).unwrap()
}

#[test]
fn merge_fixtures_sums_by_name_and_scope() {
    let stat = |name: &str, scope: &str, count, total, constant| FixtureStat {
        name: name.into(),
        scope: scope.into(),
        count,
        total,
        constant,
        repeated: false,
        redundant: 0.0,
        fingerprint: constant.then(|| "v".to_string()),
    };
    let merged = merge_fixtures(vec![
        stat("db", "session", 2, 1.0, false),
        stat("db", "session", 3, 0.5, false), // same key => summed
        stat("db", "function", 1, 0.25, true), // different scope => distinct
        stat("cache", "session", 4, 2.0, false),
        // constant in one worker, NOT in another => merged non-constant.
        stat("cfg", "function", 5, 0.5, true),
        stat("cfg", "function", 5, 0.5, false),
        // constant in one worker; another ran it once (reports true) =>
        // still constant, the light worker does not veto.
        stat("key", "function", 5, 0.5, true),
        stat("key", "function", 1, 0.1, true),
    ]);
    assert_eq!(merged.len(), 5);
    let db_session = merged
        .iter()
        .find(|f| f.name == "db" && f.scope == "session")
        .unwrap();
    assert_eq!(db_session.count, 5);
    assert!((db_session.total - 1.5).abs() < 1e-9);
    // One dissenting worker vetoes the promotion candidacy.
    let cfg = merged.iter().find(|f| f.name == "cfg").unwrap();
    assert!(!cfg.constant);
    let key = merged.iter().find(|f| f.name == "key").unwrap();
    assert!(key.constant);
    assert_eq!(key.count, 6);
}

#[test]
fn merge_fixtures_keeps_per_session_promotion_evidence() {
    let stat = |count, total, constant, repeated, redundant| FixtureStat {
        name: "f".into(),
        scope: "function".into(),
        count,
        total,
        constant,
        repeated,
        redundant,
        fingerprint: constant.then(|| "v".to_string()),
    };
    // `--dist loadfile`: one session ran it 12x (11s redundant), others
    // never touched it. The saving is that session's, not diluted by -n.
    let pinned = merge_fixtures(vec![stat(12, 12.0, true, true, 11.0)]);
    assert!(pinned[0].repeated);
    assert!((pinned[0].redundant - 11.0).abs() < 1e-9);

    // Five one-call sessions (a respawned worker): count 5 > 4 workers, but
    // no session compared two values, so there is no evidence.
    let respawn = merge_fixtures((0..5).map(|_| stat(1, 1.0, true, false, 0.0)).collect());
    assert_eq!(respawn[0].count, 5);
    assert!(respawn[0].constant && !respawn[0].repeated);
    assert_eq!(respawn[0].redundant, 0.0);

    // Spread load: the largest per-session saving wins.
    let spread = merge_fixtures(vec![
        stat(10, 1.0, true, true, 0.9),
        stat(6, 0.6, true, true, 0.5),
    ]);
    assert!((spread[0].redundant - 0.9).abs() < 1e-9);

    // Constant within each worker but a different value per worker (e.g.
    // derived from request.module under --dist loadfile): not constant.
    let mut a = stat(3, 0.3, true, true, 0.2);
    let mut b = stat(3, 0.3, true, true, 0.2);
    a.fingerprint = Some("mod_a".into());
    b.fingerprint = Some("mod_b".into());
    let per_worker = merge_fixtures(vec![a, b]);
    assert!(!per_worker[0].constant);
}

#[test]
fn quarantine_note_counts_and_stays_silent_at_zero() {
    assert_eq!(quarantine_note(0), None);
    assert!(quarantine_note(1).unwrap().contains("1 failure above is"));
    assert!(quarantine_note(3).unwrap().contains("3 failures above are"));
}

#[test]
fn stopping_banner_matches_pytest_wording() {
    assert_eq!(
        stopping_banner(1),
        "!!!!!!!!!! stopping after 1 failures !!!!!!!!!!"
    );
    assert!(stopping_banner(3).contains("stopping after 3 failures"));
}

#[test]
fn results_bar_line_tallies_pass_fail_other() {
    let mut counts: std::collections::BTreeMap<&'static str, u64> = [
        ("passed", 3),
        ("failed", 1),
        ("errors", 1),
        ("collect_errors", 0),
        ("skipped", 2),
        ("xfailed", 0),
        ("xpassed", 0),
    ]
    .into();
    // 3 passed, 2 fail (failed+errors), 2 other (skipped) => 7 total.
    let line = results_bar_line(&counts, 1.23, &plain_palette());
    assert!(line.contains("Results (1.23s):"), "got {line}");
    assert!(line.contains("7/7"), "got {line}");
    // Zeroing everything gives 0/0 without panicking on the index lookups.
    for v in counts.values_mut() {
        *v = 0;
    }
    assert!(results_bar_line(&counts, 0.0, &plain_palette()).contains("0/0"));
}

#[test]
fn finalize_output_streams_sessionfinish_in_any_mode() {
    // A --stream-json side channel gets the closing sessionfinish envelope
    // even under a human output mode (here Dots), independent of the
    // stdout-facing --output json path.
    let mut outcome = pool::PoolOutcome {
        fixture_groups: Vec::new(),
        run: Run::default(),
        prog: progress::Progress::default(),
        fixtures: vec![],
        warnings: vec![],
        cache_dir: None,
        exitstatus: 0,
        collection_hash: None,
        collection_size: 0,
        startup_seconds: 0.0,
        fork_prewarmed: false,
        warm_record: Default::default(),
        warm: None,
        peak_rss: None,
        sources: Default::default(),
        collect_seconds: None,
        lazy: false,
        exiting: Vec::new(),
    };
    let (mut sink, _cap) = Sink::captured();
    let stream = sink.attach_captured_stream();
    finalize_output(
        &mut outcome,
        false,
        progress::Mode::Dots,
        None,
        false,
        Instant::now(),
        &mut sink,
    );
    let text = String::from_utf8(stream.lock().unwrap().clone()).unwrap();
    let last: serde_json::Value = serde_json::from_str(text.lines().next_back().unwrap()).unwrap();
    assert_eq!(last["event"], "sessionfinish");
    assert_eq!(last["exitstatus"], 0);
    assert!(last["counts"].is_object());
}

#[test]
fn write_teamcity_flaky_emits_only_for_reruns() {
    // A flaky test => a service message on the stream.
    let mut buf = Vec::new();
    write_teamcity_flaky(&mut buf, &[("t.py::a".to_string(), 2)]);
    let out = utf8(buf);
    assert!(out.contains("##teamcity[message"), "got {out}");
    assert!(out.contains("flaky: t.py::a"), "got {out}");
    // No flaky tests => nothing written.
    let mut buf = Vec::new();
    write_teamcity_flaky(&mut buf, &[]);
    assert!(buf.is_empty());
}

#[test]
fn print_warnings_summary_matches_pytest() {
    let warn = |location: &str, text: &str, count| WarningEntry {
        when: "runtest".into(),
        category: "UserWarning".into(),
        message: "careful".into(),
        filename: "/abs/t.py".into(),
        lineno: 3,
        count,
        location: location.into(),
        text: text.into(),
    };
    let careful = "/abs/t.py:3: UserWarning: careful\n  warnings.warn(\"careful\")\n";
    let mut buf = Vec::new();
    // Two workers reporting the same warning from different tests: one
    // block, each test's nodeid above the indented text and source line.
    print_warnings_summary(
        &mut buf,
        &[
            warn("t.py::test_a", careful, 1),
            warn("t.py::test_b", careful, 1),
        ],
        &plain_palette(),
    );
    assert_eq!(
        utf8(buf),
        "\n=========== warnings summary ===========\n\
             t.py::test_a\n\
             t.py::test_b\n  \
             /abs/t.py:3: UserWarning: careful\n    \
             warnings.warn(\"careful\")\n\
             \n\
             -- Docs: https://docs.pytest.org/en/stable/how-to/capture-warnings.html\n"
    );
    // 10+ locations collapse to per-file counts, as pytest does.
    let mut buf = Vec::new();
    print_warnings_summary(
        &mut buf,
        &[
            warn("t.py::test_a", careful, 9),
            warn("u.py::test_c", careful, 1),
        ],
        &plain_palette(),
    );
    let out = utf8(buf);
    assert!(
        out.contains("t.py: 9 warnings\nu.py: 1 warning\n  /abs/t.py:3"),
        "{out}"
    );
    // A warning with no location prints its text unindented.
    let mut buf = Vec::new();
    print_warnings_summary(&mut buf, &[warn("", careful, 1)], &plain_palette());
    assert!(utf8(buf).contains("summary ===========\n/abs/t.py:3: UserWarning"));

    // Empty input => nothing at all.
    let mut buf = Vec::new();
    print_warnings_summary(&mut buf, &[], &plain_palette());
    assert!(buf.is_empty());
}
