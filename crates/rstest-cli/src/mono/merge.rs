//! Folding per-project report-json files into one root-relative document.

use std::path::Path;

/// Merge per-project report-json files into one document. Test keys become
/// ROOT-relative nodeids (as pytest would name them from the root);
/// `meta.<meta_key>` (`projects`, or `interpreters` for a `--python` list)
/// carries per-part exit/skip status. Additive to schema 2.
pub fn merge_reports(
    parts: &[(String, Option<std::path::PathBuf>, Option<i32>, bool)],
    run_meta: &crate::reporting::report::RunMeta,
    meta_key: &str,
    out: &Path,
) -> anyhow::Result<()> {
    let mut tests = serde_json::Map::new();
    let mut collect_errors: Vec<serde_json::Value> = Vec::new();
    let mut collect_error_reprs = serde_json::Map::new();
    let mut projects = serde_json::Map::new();
    let mut totals: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();
    for (rel, path, status, skipped) in parts {
        let mut entry = serde_json::Map::new();
        if *skipped {
            entry.insert("skipped".into(), true.into());
        } else if let Some(code) = status {
            entry.insert("exitstatus".into(), (*code).into());
        }
        let mut part_doc: Option<serde_json::Value> = None;
        if let Some(path) = path {
            if let Ok(bytes) = std::fs::read(path) {
                part_doc = serde_json::from_slice(&bytes).ok();
            }
        }
        if let Some(doc) = &part_doc {
            if let Some(t) = doc.get("tests").and_then(|t| t.as_object()) {
                for (nodeid, v) in t {
                    tests.insert(format!("{rel}/{nodeid}"), v.clone());
                }
            }
            if let Some(errs) = doc.get("collect_errors").and_then(|e| e.as_array()) {
                for e in errs {
                    let prefixed = e
                        .as_str()
                        .map(|p| serde_json::Value::String(format!("{rel}/{p}")))
                        .unwrap_or_else(|| e.clone());
                    collect_errors.push(prefixed);
                }
            }
            if let Some(reprs) = doc.get("collect_error_reprs").and_then(|e| e.as_object()) {
                for (p, r) in reprs {
                    collect_error_reprs.insert(format!("{rel}/{p}"), r.clone());
                }
            }
            // Per-project counts ride into meta.projects; grand totals
            // aggregate across projects.
            if let Some(counts) = doc
                .get("meta")
                .and_then(|m| m.get("counts"))
                .and_then(|c| c.as_object())
            {
                entry.insert("counts".into(), counts.clone().into());
                for (k, v) in counts {
                    *totals.entry(k.clone()).or_default() += v.as_u64().unwrap_or(0);
                }
            }
        }
        projects.insert(rel.clone(), entry.into());
    }
    let mut doc = serde_json::json!({
        "meta": {
            "runner": "rstest",
            "schema": crate::reporting::report::REPORT_SCHEMA,
            "exitstatus": run_meta.exitstatus,
            "counts": totals,
            "duration_seconds": (run_meta.duration_seconds * 100.0).round() / 100.0,
            "started_at_epoch": run_meta.started_at_epoch,
            "workers": run_meta.workers,
            "argv": run_meta.argv,
        },
        "collect_errors": collect_errors,
        "tests": tests,
    });
    doc["meta"][meta_key] = projects.into();
    // Optional, as in a single-project report: only when a project had one.
    if !collect_error_reprs.is_empty() {
        doc["collect_error_reprs"] = collect_error_reprs.into();
    }
    crate::reporting::write_output(out, serde_json::to_vec_pretty(&doc)?)?;
    Ok(())
}

#[cfg(test)]
mod merge_tests {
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
            r#"{"meta":{"schema":3,"exitstatus":1,"counts":{"passed":0,"failed":1}},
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
}
