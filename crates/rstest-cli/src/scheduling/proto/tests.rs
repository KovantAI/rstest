use super::*;

/// Commands are sent with to_vec_named (worker.rs); the worker matches
/// on the literal "kind" string. These names ARE the wire protocol -
/// renaming a variant breaks every worker silently.
fn kind_of(cmd: &Command) -> String {
    let bytes = rmp_serde::encode::to_vec_named(cmd).unwrap();
    let value: serde_json::Value = rmp_serde::from_slice(&bytes).unwrap();
    value["kind"].as_str().unwrap().to_string()
}

#[test]
fn command_kind_strings_are_stable() {
    assert_eq!(kind_of(&Command::RunTests { args: vec![] }), "run_tests");
    assert_eq!(
        kind_of(&Command::RunItemsSession { args: vec![] }),
        "run_items_session"
    );
    assert_eq!(
        kind_of(&Command::RunItems { indices: vec![1] }),
        "run_items"
    );
    assert_eq!(kind_of(&Command::NoMoreItems), "no_more_items");
    assert_eq!(kind_of(&Command::StopRun), "stop_run");
    assert_eq!(kind_of(&Command::EndSession), "end_session");
    assert_eq!(kind_of(&Command::Shutdown), "shutdown");
}

/// Events arrive as Python msgpack maps {"kind": ..., "payload": ...}.
/// Build byte-identical frames and decode them like the reader does.
fn from_python(value: serde_json::Value) -> Event {
    let bytes = rmp_serde::encode::to_vec_named(&value).unwrap();
    rmp_serde::from_slice(&bytes).unwrap()
}

#[test]
fn event_report_decodes_with_defaults() {
    let e = from_python(serde_json::json!({
        "kind": "report",
        "payload": {
            "nodeid": "a.py::t",
            "when": "call",
            "outcome": "passed",
            "duration": 0.5,
            "longrepr": null,
        }
    }));
    match e {
        Event::Report(r) => {
            assert_eq!(r.nodeid, "a.py::t");
            assert!(!r.wasxfail); // optional fields default
            assert!(r.sections.is_empty());
            assert!(r.network.is_empty());
        }
        other => panic!("wrong event: {other:?}"),
    }
}

#[test]
fn event_report_carries_network_destinations() {
    let e = from_python(serde_json::json!({
        "kind": "report",
        "payload": {
            "nodeid": "a.py::t", "when": "teardown", "outcome": "passed",
            "duration": 0.0, "longrepr": null,
            "network": ["api.example.com:443 (93.184.215.14)"],
        }
    }));
    let Event::Report(r) = e else {
        panic!("wrong event: {e:?}")
    };
    assert_eq!(r.network, ["api.example.com:443 (93.184.215.14)"]);
    // Replay journals stay lean: an empty list isn't written.
    let json = serde_json::to_value(Report {
        network: Vec::new(),
        inputs: None,
        marker_timeout: None,
        no_rerun: false,
        subtest_desc: None,
        subtest_shown: false,
        xleak: None,
        ..r
    })
    .unwrap();
    assert!(json.get("network").is_none(), "{json}");
}

#[test]
fn event_collection_done_minimal_and_full() {
    // Non-designate workers send only count+hash.
    let e = from_python(serde_json::json!({
        "kind": "collection_done",
        "payload": {"count": 3, "hash": "abc"}
    }));
    match e {
        Event::CollectionDone {
            count,
            ids,
            serial,
            flaky,
            groups,
            ..
        } => {
            assert_eq!(count, 3);
            assert!(ids.is_none() && serial.is_none());
            assert!(flaky.is_none() && groups.is_none());
        }
        other => panic!("wrong event: {other:?}"),
    }
    // The designate ships the full payload.
    let e = from_python(serde_json::json!({
        "kind": "collection_done",
        "payload": {
            "count": 2, "hash": "h", "ids": ["a", "b"], "serial": [1],
            "cache_dir": "/tmp/c", "flaky": {"0": 2}, "groups": {"1": "g"},
        }
    }));
    match e {
        Event::CollectionDone {
            ids, serial, flaky, ..
        } => {
            assert_eq!(ids.unwrap().len(), 2);
            assert_eq!(serial.unwrap(), vec![1]);
            assert_eq!(flaky.unwrap()["0"], 2);
        }
        other => panic!("wrong event: {other:?}"),
    }
}

#[test]
fn event_lifecycle_kinds() {
    assert!(matches!(
        from_python(serde_json::json!({"kind": "item_start", "payload": {"index": 7}})),
        Event::ItemStart {
            index: 7,
            timeout: None
        }
    ));
    assert!(matches!(
        from_python(serde_json::json!({"kind": "item_done", "payload": {"index": 7}})),
        Event::ItemDone { index: 7 }
    ));
    assert!(matches!(
        from_python(serde_json::json!({"kind": "done", "payload": {"exitstatus": 5}})),
        Event::Done {
            exitstatus: 5,
            peak_rss: None,
            ..
        }
    ));
    assert!(matches!(
        from_python(
            serde_json::json!({"kind": "done", "payload": {"exitstatus": 0, "peak_rss": 1024}})
        ),
        Event::Done {
            exitstatus: 0,
            peak_rss: Some(1024),
            ..
        }
    ));
    assert!(matches!(
        from_python(serde_json::json!({"kind": "stopped", "payload": {"unrun": [1, 2]}})),
        Event::Stopped { .. }
    ));
    assert_eq!(
        from_python(serde_json::json!({
            "kind": "session_exit",
            "payload": {"reason": "bye", "returncode": 2}
        })),
        Event::SessionExit {
            reason: "bye".into(),
            returncode: 2
        }
    );
}
