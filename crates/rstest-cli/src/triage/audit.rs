//! `rstest audit`: the one-command parallel-safety check. Runs the suite in
//! parallel on at least two workers (optionally repeated, since parallel
//! flakiness is probabilistic),
//! classifies every test that fails *only* in parallel against the `-n 0`
//! oracle, and emits a ready-to-paste `@pytest.mark.serial` fix-list.
//!
//! The discrimination (serial ×2 + loadfile) and the polluter/verdict logic are
//! reused verbatim from `migrate-check` ([`classify_failures`]); audit adds the
//! repeat loop, the serial-candidate partition, and the paste-able conftest
//! block.

use std::path::Path;

use anyhow::Result;
use serde::Serialize;

use super::bisect::MAXFAIL_LIFT;
use super::{run_session_report, Outcomes, Phase};
use crate::migrate::classify::{classify_failures, Verdict};
use crate::reporting::sink::Sink;

/// Whether a verdict is fixable by pinning the test to `@pytest.mark.serial`.
/// Isolation / wall-clock stop failing once the test runs alone after the
/// parallel phase. Order-dependency does not: the test needs what ran before
/// it in the same process (a sibling in its file), and the serial phase runs
/// it apart from those siblings, so it would keep failing; `--dist loadfile`
/// keeps the file together instead. An intrinsic flake or a pre-existing
/// (`-n 0` too) failure is a different problem serial can't paper over.
fn serial_fixable(v: Verdict) -> bool {
    matches!(v, Verdict::Isolation | Verdict::WallClock | Verdict::Race)
}

/// The classifier verdicts split into the audit buckets.
struct Buckets {
    serial: Vec<(String, Verdict)>,
    /// Pass under `--dist loadfile`; fixed by keeping the file together, not
    /// by serial (see [`serial_fixable`]).
    order: Vec<String>,
    intrinsic: Vec<String>,
    /// Missing from a follow-up run, so unclassified; never put in the
    /// serial fix-list, but still fails the gate (safety is unknown).
    inconclusive: Vec<String>,
    preexisting: usize,
    /// Failures whose error text names a shared resource (fixed port, one
    /// database, one home directory), with the fixture that fixes it.
    resources: std::collections::BTreeMap<String, super::Resource>,
}

impl Buckets {
    fn parallel_safe(&self) -> bool {
        self.serial.is_empty()
            && self.order.is_empty()
            && self.intrinsic.is_empty()
            && self.inconclusive.is_empty()
    }
}

/// Split the classifier verdicts into the audit buckets, each sorted by nodeid
/// for stable output. Pure over the verdict list so it is unit-testable
/// without driving child sessions.
fn partition(verdicts: &[(String, Verdict)]) -> Buckets {
    let mut serial: Vec<(String, Verdict)> = verdicts
        .iter()
        .filter(|(_, v)| serial_fixable(*v))
        .cloned()
        .collect();
    serial.sort_by(|a, b| a.0.cmp(&b.0));
    let ids = |want: Verdict| {
        let mut out: Vec<String> = verdicts
            .iter()
            .filter(|(_, v)| *v == want)
            .map(|(n, _)| n.clone())
            .collect();
        out.sort();
        out
    };
    let preexisting = verdicts
        .iter()
        .filter(|(_, v)| matches!(v, Verdict::NotParallel))
        .count();
    Buckets {
        serial,
        order: ids(Verdict::OrderDependency),
        intrinsic: ids(Verdict::IntrinsicFlake),
        inconclusive: ids(Verdict::Inconclusive),
        preexisting,
        resources: Default::default(),
    }
}

/// The copy-paste conftest snippet that marks `nodeids` serial. Emitting a
/// nodeid-keyed `pytest_collection_modifyitems` hook (rather than asking the
/// user to decorate each test) means the whole fix is one paste, no per-test
/// edits. Flush-left so it is valid Python as-is (the `--audit-json` string is
/// written straight to a file by tooling); the terminal report indents it at
/// print time. Pure so the exact text is asserted in tests.
fn serial_conftest_block(nodeids: &[String]) -> String {
    let mut s = String::from("import pytest\n\n_RSTEST_SERIAL = {\n");
    for id in nodeids {
        // A JSON string literal is also a valid Python one (`\"`, `\\`,
        // `\uXXXX`); Rust's `{:?}` is not (it can emit `\u{301}`).
        let lit = serde_json::to_string(id).expect("a String always serializes");
        s.push_str(&format!("    {lit},\n"));
    }
    s.push_str(
        "}\n\n\ndef pytest_collection_modifyitems(items):\n\
         \x20   for item in items:\n\
         \x20       if item.nodeid in _RSTEST_SERIAL:\n\
         \x20           item.add_marker(pytest.mark.serial)\n",
    );
    s
}

/// Indent every non-empty line of `block` by `pad` for the terminal report.
fn indent(block: &str, pad: &str) -> String {
    block
        .lines()
        .map(|l| {
            if l.is_empty() {
                String::new()
            } else {
                format!("{pad}{l}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Merge one parallel run's outcomes into the running union: a test that failed
/// in ANY run is kept as a failure (with that run's timing, for the wait-bound
/// signal); the union covers tests seen in any run. Probabilistic parallel
/// flakes surface as long as they fail in at least one of the repeats.
fn merge_worst(acc: &mut Outcomes, run: Outcomes) {
    for (nodeid, rec) in run {
        acc.entry(nodeid)
            .and_modify(|e| {
                if rec.phase == Phase::Fail {
                    *e = rec;
                }
            })
            .or_insert(rec);
    }
}

/// Run the parallel-safety audit. Exit code: 0 = clean in parallel, 1 = at
/// least one parallel-only failure (serial-fixable, intrinsic flake or
/// inconclusive), 2 = the
/// parallel run produced no snapshot to diff.
pub fn run_audit(
    python: &Path,
    args: &[String],
    repeat: u32,
    json_path: Option<&Path>,
    sink: &mut Sink,
) -> Result<i32> {
    let runs = repeat.max(1);
    // Written up front and overwritten on success, so every early exit (a
    // refused run, an error from a child session) leaves `ran: false` behind
    // instead of a stale result from an earlier run for a CI gate to read.
    if let Some(path) = json_path {
        crate::reporting::write_output(path, serde_json::to_string_pretty(&not_run_doc())?)?;
    }
    let n = super::parallel_n();
    sink.warn(&format!(
        "rstest audit: running -n {n} {runs}× to surface parallel-only failures…"
    ));
    // Lift -x/--maxfail (last wins, so after the user's args and addopts): a
    // parallel pass cut short at the first failure would audit only part of
    // the suite and could still report it parallel-safe.
    let par_args: Vec<String> = args
        .iter()
        .cloned()
        .chain([MAXFAIL_LIFT.to_string()])
        .collect();
    let mut par = Outcomes::new();
    for _ in 0..runs {
        // No report at all means the child refused to dispatch; a report with
        // zero tests (e.g. a `-m` that matches nothing) is handled below.
        let Some(o) = run_session_report(python, &["-n", &n], &par_args)? else {
            sink.out_line(
                "rstest audit: rstest produced no run (it may have refused to dispatch — \
                 often an unstable parametrize id). Run `rstest migrate-check` to see why.",
            );
            return Ok(2);
        };
        merge_worst(&mut par, o);
    }
    if par.is_empty() {
        // Nothing selected means nothing unsafe: not a refused run (exit 2)
        // and not a failure, but say so, since it is usually a selection typo.
        if let Some(path) = json_path {
            let doc = audit_doc(0, &partition(&[]));
            crate::reporting::write_output(path, serde_json::to_string_pretty(&doc)?)?;
        }
        sink.out_line(
            "rstest audit: no tests were selected (check your -k/-m/path args); \
             nothing to audit.",
        );
        return Ok(0);
    }

    // classify_failures runs the -n 0 oracle and a loadfile discriminator, so a
    // test that also fails serially is caught as NOT PARALLEL-SPECIFIC. Both
    // repeat as many times as the parallel pass: union-of-N parallel failures
    // against fixed single-shot discriminators would misclassify intermittent
    // failures more often the higher N goes.
    let verdicts = classify_failures(python, args, &par, runs, sink)?;
    let mut b = partition(&verdicts);
    b.resources = super::resources(&par);

    if let Some(path) = json_path {
        let doc = audit_doc(par.len(), &b);
        crate::reporting::write_output(path, serde_json::to_string_pretty(&doc)?)?;
    }
    Ok(report(par.len(), &b, sink))
}

/// Print the audit report for `tests` audited tests and return the exit code
/// (0 = parallel-safe, 1 = at least one parallel-only failure). Pure over the
/// buckets so every section is unit-testable without driving child sessions.
fn report(tests: usize, b: &Buckets, sink: &mut Sink) -> i32 {
    let Buckets {
        serial,
        order,
        intrinsic,
        inconclusive,
        preexisting,
        resources,
    } = b;
    let preexisting = *preexisting;

    sink.out_line("\n================= rstest audit =================");
    if b.parallel_safe() {
        sink.out_line(&format!(
            "  ✓ parallel-safe: all {} tests that pass at -n 0 also pass in parallel.",
            tests - preexisting
        ));
        if preexisting > 0 {
            sink.out_line(&format!(
                "  ({preexisting} test(s) already fail at -n 0 — pre-existing, not a \
                 parallelism issue.)"
            ));
        }
        sink.out_line("================================================");
        return 0;
    }

    if !serial.is_empty() {
        sink.out_line(&format!(
            "  ⚠ {} test(s) pass serially but fail in parallel — mark them serial:\n",
            serial.len()
        ));
        for (nodeid, v) in serial {
            sink.out_line(&format!("    {nodeid}   [{}]", v.title()));
            if let Some(r) = resources.get(nodeid) {
                sink.out_line(&format!("      CAUSE: {}", r.hint()));
            }
        }
        let ids: Vec<String> = serial.iter().map(|(n, _)| n.clone()).collect();
        sink.out_line(
            "\n  Fix-list — paste into conftest.py to run these last, alone \
             (@pytest.mark.serial):\n",
        );
        sink.out_line(&indent(&serial_conftest_block(&ids), "    "));
        // A second module-level def silently rebinds the name, so an existing
        // hook of the same name would stop running.
        sink.out_line(
            "\n  If conftest.py already defines pytest_collection_modifyitems, paste only \
             _RSTEST_SERIAL and add the loop to that hook instead: a second definition \
             replaces the first.\n",
        );
        // The real, non-stopgap fix per verdict present.
        let mut seen: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
        sink.out_line("  Serial is a STOPGAP; the underlying fixes:");
        for (_, v) in serial {
            if seen.insert(v.title()) {
                sink.out_line(&format!("    {}: {}", v.title(), v.advice().1));
            }
        }
        for r in serial.iter().filter_map(|(n, _)| resources.get(n)) {
            if seen.insert(r.hint()) {
                sink.out_line(&format!("    {}", r.hint()));
            }
        }
    }

    if !order.is_empty() {
        sink.out_line(&format!(
            "\n  {} test(s) have an {}: they pass at -n 0 and under --dist loadfile \
             but fail when their file is split across workers. Serial won't fix these (it \
             runs them apart from the tests they depend on):",
            order.len(),
            Verdict::OrderDependency.title()
        ));
        for nodeid in order.iter().take(8) {
            sink.out_line(&format!("    {nodeid}"));
            // A same-file collision on a shared resource looks order-dependent
            // (loadfile keeps the file on one worker); name the real fix.
            if let Some(r) = resources.get(nodeid) {
                sink.out_line(&format!("      CAUSE: {}", r.hint()));
            }
        }
        if order.len() > 8 {
            sink.out_line(&format!("    … and {} more", order.len() - 8));
        }
        sink.out_line(&format!("  Fix: {}", Verdict::OrderDependency.advice().1));
    }

    if !intrinsic.is_empty() {
        sink.out_line(&format!(
            "\n  {} test(s) are INTRINSIC FLAKES (serial repeats disagree) — parallelism \
             only exposed them; serial won't fix these:",
            intrinsic.len()
        ));
        for nodeid in intrinsic.iter().take(8) {
            sink.out_line(&format!("    {nodeid}"));
        }
        if intrinsic.len() > 8 {
            sink.out_line(&format!("    … and {} more", intrinsic.len() - 8));
        }
    }

    if !inconclusive.is_empty() {
        sink.out_line(&format!(
            "\n  {} test(s) are INCONCLUSIVE: they failed in parallel but did not run in \
             the -n 0 / loadfile follow-up runs, so they can't be classified:",
            inconclusive.len()
        ));
        for nodeid in inconclusive.iter().take(8) {
            sink.out_line(&format!("    {nodeid}"));
        }
        if inconclusive.len() > 8 {
            sink.out_line(&format!("    … and {} more", inconclusive.len() - 8));
        }
        sink.out_line(&format!("  Fix: {}", Verdict::Inconclusive.advice().1));
    }

    if preexisting > 0 {
        sink.out_line(&format!(
            "\n  ({preexisting} test(s) already fail at -n 0 — pre-existing, not a \
             parallelism issue; not listed.)"
        ));
    }
    sink.out_line("================================================");
    // Any parallel-only failure (serial-fixable, order-dependent, intrinsic or
    // inconclusive) fails the gate; pre-existing -n 0 failures do not (they are
    // not a parallel-safety issue).
    1
}

// Field order is alphabetical to match the historical `serde_json` map output
// (no `preserve_order`), so the emitted bytes are unchanged by the move to
// typed structs.
/// The `--audit-json` document (schema 1). Every field but `meta`, `ran` and
/// `parallel_safe` is absent when the audit did not run.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct AuditDoc {
    /// Tests that failed in the parallel pass but did not run in the follow-up
    /// runs, so could not be classified. They still fail the gate.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(with = "Vec<String>"))]
    pub inconclusive: Option<Vec<String>>,
    /// Tests that fail intermittently whatever the scheduling (intrinsic flakes).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(with = "Vec<String>"))]
    pub intrinsic_flakes: Option<Vec<String>>,
    /// Envelope: producer, document kind and schema version.
    pub meta: AuditMeta,
    /// Tests that pass under `--dist loadfile`: they depend on a sibling in
    /// their file running first, so keep the file together rather than serial.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(with = "Vec<String>"))]
    pub order_dependent: Option<Vec<String>>,
    /// Whether the suite is parallel-safe (no parallel-only failures). Always
    /// `false` when the audit did not run.
    pub parallel_safe: bool,
    /// Tests that already fail at `-n 0`: pre-existing, not a parallelism
    /// issue, and not counted against the gate.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(with = "usize"))]
    pub preexisting_failures: Option<usize>,
    /// Whether the parallel pass produced a run to audit.
    pub ran: bool,
    /// Tests fixable by pinning them to `@pytest.mark.serial`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(with = "Vec<SerialCandidate>"))]
    pub serial_candidates: Option<Vec<SerialCandidate>>,
    /// A paste-able `conftest.py` block that marks every serial candidate.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(with = "String"))]
    pub serial_conftest: Option<String>,
    /// Tests audited (0 when the selection matched nothing).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(with = "usize"))]
    pub tests: Option<usize>,
}

/// Envelope metadata for the audit document.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct AuditMeta {
    /// Constant discriminator: always `"audit"`.
    pub kind: &'static str,
    /// Constant producer tag: always `"rstest"`.
    pub runner: &'static str,
    /// Document schema version.
    pub schema: u32,
}

const AUDIT_META: AuditMeta = AuditMeta {
    kind: "audit",
    runner: "rstest",
    schema: 1,
};

/// One test fixable by `@pytest.mark.serial`.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct SerialCandidate {
    /// The underlying (non-stopgap) fix for this verdict.
    pub fix: &'static str,
    /// The failing test's node id.
    pub nodeid: String,
    /// The classification verdict title.
    pub verdict: &'static str,
}

/// The `--audit-json` envelope.
fn audit_doc(tests: usize, b: &Buckets) -> AuditDoc {
    let serial_candidates = b
        .serial
        .iter()
        .map(|(nodeid, v)| SerialCandidate {
            fix: b.resources.get(nodeid).map_or(v.advice().1, |r| r.hint()),
            nodeid: nodeid.clone(),
            verdict: v.title(),
        })
        .collect();
    let serial_ids: Vec<String> = b.serial.iter().map(|(n, _)| n.clone()).collect();
    AuditDoc {
        inconclusive: Some(b.inconclusive.clone()),
        intrinsic_flakes: Some(b.intrinsic.clone()),
        meta: AUDIT_META,
        order_dependent: Some(b.order.clone()),
        parallel_safe: b.parallel_safe(),
        preexisting_failures: Some(b.preexisting),
        ran: true,
        serial_candidates: Some(serial_candidates),
        serial_conftest: Some(serial_conftest_block(&serial_ids)),
        tests: Some(tests),
    }
}

/// The `--audit-json` envelope when the parallel pass produced no run.
pub fn not_run_doc() -> AuditDoc {
    AuditDoc {
        inconclusive: None,
        intrinsic_flakes: None,
        meta: AUDIT_META,
        order_dependent: None,
        parallel_safe: false,
        preexisting_failures: None,
        ran: false,
        serial_candidates: None,
        serial_conftest: None,
        tests: None,
    }
}

#[cfg(test)]
mod tests;
