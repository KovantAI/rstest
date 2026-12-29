use super::*;

#[test]
fn merges_with_root_relative_keys() {
    let dir = std::env::temp_dir().join(format!("rstest-merge-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let a = dir.join("a.json");
    std::fs::write(
        &a,
        r#"{"meta":{"schema":3,"exitstatus":0,"counts":{"passed":1,"failed":0}},
               "collect_errors":[],
               "tests":{"tests/test_x.py::t1":{"call":"passed"}}}"#,
    )
    .unwrap();
    let b = dir.join("b.json");
    std::fs::write(
        &b,
        r#"{"meta":{"schema":3,"exitstatus":1,"counts":{"passed":0,"failed":1},"plugins":["pytest-foo 1.0"]},
               "collect_errors":["broken.py"],
               "collect_error_reprs":{"broken.py":"ImportError: nope"},
               "tests":{"tests/test_y.py::t2":{"call":"failed"}}}"#,
    )
    .unwrap();
    let out = dir.join("merged.json");
    merge_reports(
        &[
            ("libs/a".into(), Some(a), Some(0), false),
            ("libs/b".into(), Some(b), Some(1), false),
            ("libs/c".into(), None, None, true), // skipped by --changed
        ],
        &crate::reporting::report::RunMeta {
            exitstatus: 1,
            duration_seconds: 12.345,
            started_at_epoch: 1_750_000_000,
            workers: 4,
            argv: vec!["rstest".into()],
            warm: None,
            shard: None,
        },
        "projects",
        &out,
    )
    .unwrap();
    let doc: serde_json::Value = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
    assert_eq!(doc["meta"]["exitstatus"], 1);
    assert_eq!(
        doc["meta"]["schema"],
        crate::reporting::report::REPORT_SCHEMA
    );
    assert_eq!(doc["meta"]["counts"]["passed"], 1);
    assert_eq!(doc["meta"]["counts"]["failed"], 1);
    assert_eq!(doc["meta"]["projects"]["libs/b"]["counts"]["failed"], 1);
    assert_eq!(
        doc["meta"]["projects"]["libs/b"]["plugins"],
        serde_json::json!(["pytest-foo 1.0"])
    );
    assert!(doc["meta"]["projects"]["libs/a"].get("plugins").is_none());
    assert_eq!(doc["meta"]["duration_seconds"], 12.35);
    assert_eq!(doc["meta"]["projects"]["libs/c"]["skipped"], true);
    assert_eq!(doc["meta"]["projects"]["libs/b"]["exitstatus"], 1);
    assert_eq!(doc["tests"]["libs/a/tests/test_x.py::t1"]["call"], "passed");
    assert_eq!(doc["tests"]["libs/b/tests/test_y.py::t2"]["call"], "failed");
    assert_eq!(doc["collect_errors"][0], "libs/b/broken.py");
    assert_eq!(
        doc["collect_error_reprs"]["libs/b/broken.py"],
        "ImportError: nope"
    );
}

#[test]
fn interpreter_parts_land_under_meta_interpreters() {
    let dir = std::env::temp_dir().join(format!("rstest-merge-py-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let a = dir.join("a.json");
    std::fs::write(
        &a,
        r#"{"meta":{"counts":{"failed":1}},"tests":{"tests/test_x.py::t":{"call":"failed"}}}"#,
    )
    .unwrap();
    let out = dir.join("merged.json");
    merge_reports(
        &[("py3.12".into(), Some(a), Some(1), false)],
        &crate::reporting::report::RunMeta {
            exitstatus: 1,
            duration_seconds: 1.0,
            started_at_epoch: 0,
            workers: 2,
            argv: vec![],
            warm: None,
            shard: None,
        },
        "interpreters",
        &out,
    )
    .unwrap();
    let doc: serde_json::Value = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
    assert_eq!(doc["meta"]["interpreters"]["py3.12"]["exitstatus"], 1);
    assert!(doc["meta"].get("projects").is_none());
    assert_eq!(doc["tests"]["py3.12/tests/test_x.py::t"]["call"], "failed");
    let _ = std::fs::remove_dir_all(&dir);
}
