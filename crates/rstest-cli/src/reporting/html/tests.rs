use super::*;
use crate::proto;

fn rep(nodeid: &str, when: &str, outcome: &str, longrepr: Option<&str>) -> proto::Report {
    proto::Report {
        start: None,
        stop: None,
        nodeid: nodeid.into(),
        when: when.into(),
        outcome: outcome.into(),
        duration: 0.5,
        longrepr: longrepr.map(|s| s.into()),
        wasxfail: false,
        skip_reason: None,
        cpu: None,
        wide_setup: None,
        wide_teardown: None,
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

fn meta() -> RunMeta {
    RunMeta {
        exitstatus: 1,
        duration_seconds: 1.25,
        started_at_epoch: 0,
        workers: 2,
        argv: vec!["rstest".into()],
        warm: None,
        shard: None,
    }
}

#[test]
fn escapes_all_html_metacharacters() {
    assert_eq!(
        esc("<a> & \"x\" 'y'"),
        "&lt;a&gt; &amp; &quot;x&quot; &#39;y&#39;"
    );
}

#[test]
fn renders_and_escapes_untrusted_output() {
    let mut run = Run::default();
    run.record(None, rep("t.py::ok", "call", "passed", None));
    // A traceback carrying markup must never render as live HTML.
    let evil = "boom <script>alert(1)</script> & <img src=x>";
    run.record(None, rep("t.py::bad", "call", "failed", Some(evil)));

    let out = std::env::temp_dir().join(format!("rstest-html-{}.html", std::process::id()));
    write(&out, &run, &meta(), &History::default()).unwrap();
    let doc = std::fs::read_to_string(&out).unwrap();
    let _ = std::fs::remove_file(&out);

    assert!(doc.contains("rstest report"));
    // The failing nodeid appears; its traceback is escaped, not live.
    assert!(doc.contains("t.py::bad"));
    assert!(doc.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert!(
        !doc.contains("<script>alert(1)"),
        "unescaped payload leaked into the document"
    );
    // Summary counts both tests.
    let head = &doc[..doc.len().min(400)];
    assert!(
        doc.contains("1 passed") && doc.contains("1 failed"),
        "{head}"
    );
    // Embedded data blob present, with its `<` neutralized.
    assert!(doc.contains("id=\"data\""));
    assert!(!doc.contains("</script>alert"));
}

#[test]
fn passing_only_run_is_marked_ok() {
    let mut run = Run::default();
    run.record(None, rep("t.py::a", "call", "passed", None));
    let out = std::env::temp_dir().join(format!("rstest-html-ok-{}.html", std::process::id()));
    write(&out, &run, &meta(), &History::default()).unwrap();
    let doc = std::fs::read_to_string(&out).unwrap();
    let _ = std::fs::remove_file(&out);
    assert!(doc.contains("summary ok"));
    assert!(!doc.contains("<section class=\"failures\">"));
}

#[test]
fn renders_and_escapes_collection_errors() {
    let mut run = Run::default();
    run.record(None, rep("t.py::ok", "call", "passed", None));
    run.collect_error("bad<dir>/t.py".into(), "ImportError: <boom> & bang".into());

    let out = std::env::temp_dir().join(format!("rstest-html-collect-{}.html", std::process::id()));
    write(&out, &run, &meta(), &History::default()).unwrap();
    let doc = std::fs::read_to_string(&out).unwrap();
    let _ = std::fs::remove_file(&out);

    assert!(doc.contains("<section class=\"errors\">"));
    assert!(doc.contains("Collection errors"));
    // Path and longrepr both escaped, not live.
    assert!(doc.contains("bad&lt;dir&gt;/t.py"));
    assert!(doc.contains("ImportError: &lt;boom&gt; &amp; bang"));
}

#[test]
fn renders_flaky_section_and_badge() {
    let mut run = Run::default();
    run.record(None, rep("t.py::a", "call", "passed", None));
    run.record(None, rep("t.py::flap", "call", "passed", None));
    run.mark_flaky("t.py::flap".into(), 2);

    let out = std::env::temp_dir().join(format!("rstest-html-flaky-{}.html", std::process::id()));
    write(&out, &run, &meta(), &History::default()).unwrap();
    let doc = std::fs::read_to_string(&out).unwrap();
    let _ = std::fs::remove_file(&out);

    // Flaky section (html.rs 125-135), with pluralized rerun count.
    assert!(doc.contains("<section class=\"flaky\">"));
    assert!(doc.contains("Flaky (passed after rerun)"));
    assert!(doc.contains("(2 reruns)"));
    // Flaky badge in the grid row (html.rs 197).
    assert!(doc.contains("<span class=\"badge flaky\">flaky</span>"));
}

#[test]
fn renders_history_strip_and_auto_quarantine_badge() {
    use crate::reporting::history::{outcome_code, Entry, RunMeta as HistRun};
    let mut h = History::default();
    for (seq, o) in ["passed", "failed", "flaky", "passed"].iter().enumerate() {
        h.runs.push(HistRun {
            seq: seq as u64,
            id: format!("r{seq}"),
            epoch: seq as u64,
            commit: None,
            env: String::new(),
            fixtures: Vec::new(),
            cost: None,
        });
        for id in ["t.py::flap", "t.py::steady"] {
            let outcome = if id == "t.py::flap" { o } else { "passed" };
            h.tests.entry(id.into()).or_default().push_back(Entry {
                run: seq as u64,
                outcome: outcome_code(outcome).unwrap(),
                call: None,
                setup: 0.0,
            });
        }
    }
    let mut run = Run::default();
    run.record(None, rep("t.py::flap", "call", "failed", Some("boom")));
    run.record(None, rep("t.py::steady", "call", "passed", None));
    run.record(None, rep("t.py::new", "call", "passed", None));
    run.quarantine(|id| id == "t.py::flap");
    run.auto_quarantined = ["t.py::flap".to_string()].into();
    let out = std::env::temp_dir().join(format!("rstest-html-hist-{}.html", std::process::id()));
    write(&out, &run, &meta(), &h).unwrap();
    let doc = std::fs::read_to_string(&out).unwrap();
    let _ = std::fs::remove_file(&out);

    assert!(
        doc.contains("<th title=\"oldest first"),
        "strip column header"
    );
    assert!(doc.contains("1 test auto-quarantined (flipped between pass and fail in recent runs)"));
    // The quarantined row is static: strip and badge in the markup.
    let flap = doc
        .lines()
        .find(|l| l.contains("data-nodeid=\"t.py::flap\""))
        .expect("flap row");
    assert!(
        flap.contains("<td class=\"strip\">\u{2713}\u{2717}~\u{2713}</td>"),
        "{flap}"
    );
    assert!(flap.contains("class=\"badge auto\""), "{flap}");
    // Passing rows ride the embedded data for the JS: strips for tests
    // with history only, and the auto list.
    let hist = doc
        .split("id=\"hist\">")
        .nth(1)
        .and_then(|s| s.split("</script>").next())
        .unwrap();
    let v: serde_json::Value = serde_json::from_str(hist).unwrap();
    assert_eq!(
        v["strips"]["t.py::steady"],
        "\u{2713}\u{2713}\u{2713}\u{2713}"
    );
    assert!(v["strips"].get("t.py::new").is_none());
    assert_eq!(v["auto"], serde_json::json!(["t.py::flap"]));
}

#[test]
fn no_auto_line_when_nothing_was_auto_quarantined() {
    let mut run = Run::default();
    run.record(None, rep("t.py::a", "call", "passed", None));
    let out = std::env::temp_dir().join(format!("rstest-html-noauto-{}.html", std::process::id()));
    write(&out, &run, &meta(), &History::default()).unwrap();
    let doc = std::fs::read_to_string(&out).unwrap();
    let _ = std::fs::remove_file(&out);
    assert!(!doc.contains("auto-quarantined (flipped"));
    assert!(doc.contains("\"auto\":[]"));
}
