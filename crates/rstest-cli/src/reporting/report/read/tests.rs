use std::collections::BTreeSet;

use schemars::generate::{Contract, SchemaSettings};
use schemars::JsonSchema;

use super::*;
use crate::reporting::report::{RunMeta, ShardJson, ShardMeta, Snapshot, SnapshotMeta, TestEntry};

/// The property names `T` reads (Deserialize) or writes (Serialize).
fn props<T: JsonSchema>(contract: Contract) -> BTreeSet<String> {
    let schema = SchemaSettings::draft07()
        .with(|s| s.contract = contract)
        .into_generator()
        .into_root_schema_for::<T>();
    schema
        .get("properties")
        .and_then(|p| p.as_object())
        .map(|p| p.keys().cloned().collect())
        .unwrap_or_default()
}

fn unwritten<R: JsonSchema, W: JsonSchema>() -> BTreeSet<String> {
    let written = props::<W>(Contract::Serialize);
    props::<R>(Contract::Deserialize)
        .into_iter()
        .filter(|k| !written.contains(k))
        .collect()
}

/// A field the reader names but the writer no longer writes would read as its
/// default (`serde(default)`) with no error: renaming one side must fail here.
#[test]
fn every_field_the_reader_reads_is_one_the_writer_writes() {
    assert_eq!(unwritten::<ReportDoc, Snapshot>(), BTreeSet::new());
    assert_eq!(unwritten::<TestDoc, TestEntry>(), BTreeSet::new());
    assert_eq!(unwritten::<ShardDoc, ShardJson>(), BTreeSet::new());
    // `python` / `pytest` come from the pytest recorder, not rstest's writer.
    let meta: BTreeSet<_> = ["pytest", "python"].map(String::from).into();
    assert_eq!(unwritten::<DocMeta, SnapshotMeta>(), meta);
    // The scan is not vacuous.
    assert!(props::<TestDoc>(Contract::Deserialize).contains("longrepr"));
}

#[test]
fn reads_back_what_the_writer_wrote() {
    let mut run = crate::reporting::report::Run::default();
    super::super::tests::full(&mut run, "t/a.py::ok", "passed");
    super::super::tests::full(&mut run, "t/a.py::bad", "failed");
    super::super::tests::full(&mut run, "t/a.py::skip", "skipped");
    run.budget_skipped = vec!["t/b.py::later".into()];
    run.plugins.insert("pytest-foo 1.0".into());
    let meta = RunMeta {
        exitstatus: 1,
        duration_seconds: 1.0,
        started_at_epoch: 0,
        workers: 3,
        argv: Vec::new(),
        warm: None,
        shard: Some(ShardMeta {
            k: 2,
            n: 4,
            collection_hash: "abc".into(),
            collection_size: 9,
        }),
    };
    let bytes = serde_json::to_vec(&run.snapshot_value(&meta)).unwrap();
    let doc: ReportDoc = ReportDoc::parse(&bytes).unwrap();
    assert_eq!(doc.meta.schema, Some(REPORT_SCHEMA));
    assert_eq!(doc.meta.exitstatus, Some(1));
    assert_eq!(doc.meta.workers, Some(3));
    assert_eq!(doc.meta.counts["failed"], 1);
    assert_eq!(doc.meta.plugins, ["pytest-foo 1.0"]);
    let shard = doc.meta.shard.unwrap();
    assert_eq!((shard.k, shard.n, shard.collection_size), (2, 4, 9));
    assert_eq!(shard.collection_hash, "abc");
    assert_eq!(shard.budget_skipped, ["t/b.py::later"]);
    let bad = &doc.tests["t/a.py::bad"];
    assert!(bad.is_fail() && !bad.is_skip());
    assert_eq!(bad.failed_phases(), ["call"]);
    assert_eq!(bad.longrepr.as_deref(), Some("boom"));
    assert!(bad.duration.is_some());
    assert!(doc.tests["t/a.py::skip"].is_skip());
    assert!(!doc.tests["t/a.py::ok"].is_fail());
}

#[test]
fn refuses_a_newer_schema_and_reads_a_schemaless_recorder_doc() {
    let newer = format!(r#"{{"meta": {{"schema": {}}}}}"#, REPORT_SCHEMA + 1);
    let err = ReportDoc::<TestDoc>::parse(newer.as_bytes())
        .unwrap_err()
        .to_string();
    assert!(err.contains("newer than this rstest reads"), "{err}");
    // An older one reads with defaults; the pytest recorder writes no schema.
    assert!(ReportDoc::<TestDoc>::parse(br#"{"meta": {"schema": 3}}"#).is_ok());
    let rec: ReportDoc = ReportDoc::parse(
        br#"{"meta": {"python": "3.13.1", "pytest": "9.2.0"},
            "tests": {"t.py::a": {"setup": "error"}}}"#,
    )
    .unwrap();
    assert_eq!(rec.meta.pytest.as_deref(), Some("9.2.0"));
    assert!(rec.tests["t.py::a"].is_fail());
}

#[test]
fn is_fail_matches_any_failed_or_errored_phase() {
    let t = |v: serde_json::Value| serde_json::from_value::<TestDoc>(v).unwrap();
    use serde_json::json;
    assert!(t(json!({"call": "failed"})).is_fail());
    assert!(t(json!({"setup": "error"})).is_fail());
    assert!(t(json!({"teardown": "failed"})).is_fail());
    assert_eq!(
        t(json!({"setup": "failed", "call": "passed", "teardown": "failed"})).failed_phases(),
        ["setup", "teardown"]
    );
    assert!(!t(json!({"setup": "passed", "call": "passed", "teardown": "passed"})).is_fail());
    assert!(!t(json!({"call": "skipped"})).is_fail());
    assert!(!t(json!({})).is_fail());
}
