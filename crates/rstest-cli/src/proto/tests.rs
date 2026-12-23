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

// ---- Cross-language parity (python/tests/test_protocol_parity.py) ---------
//
// Two committed goldens bridge the languages, one written by each side:
// - `protocol.schema.json` (written here): the JSON Schema of `Event` (what
//   Rust accepts) and `Command` (what Rust sends). The Python test checks
//   every payload TypedDict's keys and required-ness against it.
// - `protocol.frames.json` (written by the Python test): one fully populated
//   frame per event kind, built from the TypedDicts. Decoded here strictly.
// Regenerate both with `RSTEST_BLESS_SCHEMAS=1`, Rust first.

const PARITY_DIR: &str = "python/tests/data";

fn parity_path(name: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(PARITY_DIR)
        .join(name)
}

fn proto_schema() -> String {
    use schemars::generate::{Contract, SchemaSettings};
    let gen = |c: Contract| {
        SchemaSettings::draft07()
            .with(|s| s.contract = c)
            .into_generator()
    };
    let doc = serde_json::json!({
        "event": gen(Contract::Deserialize).into_root_schema_for::<Event>(),
        "command": gen(Contract::Serialize).into_root_schema_for::<Command>(),
    });
    let mut s = serde_json::to_string_pretty(&doc).unwrap();
    s.push('\n');
    s
}

#[test]
fn protocol_schema_matches_committed() {
    let path = parity_path("protocol.schema.json");
    let want = proto_schema();
    if std::env::var_os("RSTEST_BLESS_SCHEMAS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &want).unwrap();
        return;
    }
    let have = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        have.replace("\r\n", "\n") == want,
        "{} is stale; regenerate with RSTEST_BLESS_SCHEMAS=1 cargo test -p rstest-cli proto, \
         then RSTEST_BLESS_SCHEMAS=1 pytest python/tests/test_protocol_parity.py",
        path.display()
    );
}

/// Decode `frame` as an `Event` and re-encode it: a key Rust doesn't know is
/// dropped and a field Python doesn't send comes back as its default, so
/// either shows as a difference. Production decoding stays lenient
/// (`#[serde(default)]`, no `deny_unknown_fields`); this is where it's strict.
fn strict_roundtrip(frame: &serde_json::Value) -> Result<(), String> {
    let event: Event = serde_json::from_value(frame.clone()).map_err(|e| e.to_string())?;
    let back = serde_json::to_value(&event).unwrap();
    if &back == frame {
        Ok(())
    } else {
        Err(format!("python sent {frame}\n  rust kept {back}"))
    }
}

#[test]
fn python_frames_decode_strictly() {
    let path = parity_path("protocol.frames.json");
    let text =
        std::fs::read_to_string(&path).expect("protocol.frames.json (see python parity test)");
    let frames: Vec<serde_json::Value> = serde_json::from_str(&text).unwrap();
    let errs: Vec<String> = frames
        .iter()
        .filter_map(|f| {
            strict_roundtrip(f)
                .err()
                .map(|e| format!("{}: {e}", f["kind"]))
        })
        .collect();
    assert!(
        errs.is_empty(),
        "python frames Rust doesn't decode exactly:\n{}",
        errs.join("\n")
    );
}

#[test]
fn strict_roundtrip_catches_unknown_and_missing_keys() {
    let ok = serde_json::json!({"kind": "item_done", "payload": {"index": 3}});
    assert!(strict_roundtrip(&ok).is_ok());
    // A Python-side rename: Rust ignores `idx` and fails on missing `index`.
    let renamed =
        serde_json::json!({"kind": "item_start", "payload": {"index": 3, "timeoutx": 1.5}});
    assert!(strict_roundtrip(&renamed).is_err());
    // A Python-only key that lenient decoding would silently drop.
    let extra = serde_json::json!({"kind": "stopped", "payload": {"unrun": [1], "reason": "x"}});
    assert!(strict_roundtrip(&extra).is_err());
}
