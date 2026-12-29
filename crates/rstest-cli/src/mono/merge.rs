//! Folding per-project report-json files into one root-relative document.

use std::path::Path;

use crate::reporting::report::ReportDoc;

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
        // A part that wrote no report (or one this rstest can't read) adds
        // only its exit status.
        let part_doc = path
            .as_deref()
            .and_then(|p| ReportDoc::<serde_json::Value>::read(p).ok());
        if let Some(doc) = part_doc {
            for (nodeid, v) in doc.tests {
                tests.insert(format!("{rel}/{nodeid}"), v);
            }
            for p in doc.collect_errors {
                collect_errors.push(format!("{rel}/{p}").into());
            }
            for (p, r) in doc.collect_error_reprs {
                collect_error_reprs.insert(format!("{rel}/{p}"), r.into());
            }
            // Per-project counts ride into meta.projects; grand totals
            // aggregate across projects. A part with no counts (an older
            // report) records none rather than an empty map.
            if !doc.meta.counts.is_empty() {
                for (k, v) in &doc.meta.counts {
                    *totals.entry(k.clone()).or_default() += v;
                }
                entry.insert("counts".into(), serde_json::json!(doc.meta.counts));
            }
            if !doc.meta.plugins.is_empty() {
                entry.insert("plugins".into(), doc.meta.plugins.into());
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
mod tests;
