//! `--collect-only --report-json`: a single collect-only session written out as
//! a structured discovery doc (nodeid + abs file + line + markers), the
//! machine-readable surface editors/CI consume.

use anyhow::Result;
use serde::Serialize;

use crate::config;
use crate::proto;
use crate::scheduling::worker;
use crate::text::strip_verbatim;

/// The `--collect-only --report-json` discovery document (schema 1). Field
/// order is alphabetical to match the historical `serde_json::Map` output
/// (serde_json has no `preserve_order` here), so the emitted bytes are
/// unchanged by the move to a typed struct.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct DiscoveryDoc {
    /// Per-collector import/collection errors (empty on a clean collection).
    pub collect_errors: Vec<CollectError>,
    /// Envelope: producer, document kind, schema version, rootdir and test
    /// count.
    pub meta: DiscoveryMeta,
    /// One entry per collected test item, in collection order.
    pub tests: Vec<DiscoveredTest>,
}

/// Envelope metadata for the discovery document.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct DiscoveryMeta {
    /// Number of collected test items (`tests.len()`).
    pub count: usize,
    /// Constant discriminator: always `"discovery"`.
    pub kind: String,
    /// Absolute project root; `file` paths are resolved against it.
    pub rootdir: String,
    /// Constant producer tag: always `"rstest"`.
    pub runner: String,
    /// Document schema version.
    pub schema: u32,
}

/// One discovered test item.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct DiscoveredTest {
    /// Absolute source file, or empty when pytest reported no location.
    pub file: String,
    /// 0-based definition line, or null when pytest reported none.
    pub lineno: Option<u64>,
    /// All pytest marker names on the item (own + inherited).
    pub markers: Vec<String>,
    /// The pytest node id.
    pub nodeid: String,
}

/// A collection-time error (one collector that failed to import/collect).
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct CollectError {
    /// The failure text (traceback / repr).
    pub longrepr: String,
    /// The path pytest was collecting when it failed.
    pub path: String,
}

/// Run a single collect-only session and write a structured discovery doc
/// (meta, tests, collect_errors). Bypasses passthrough so collection rides
/// the wire (RSTEST_SEND_IDS), not pytest's text tree. Returns exit status.
pub(super) fn run_collect_discovery(
    python: &std::path::Path,
    args: &[String],
    out: &std::path::Path,
    run_uid: &str,
) -> Result<i32> {
    // The lone worker ships the full id+location payload from
    // `pytest_collection_finish` (single session, so no per-worker designate).
    let env = worker::WorkerEnv {
        run_uid: run_uid.to_string(),
        doctor: false,
        timeout: None,
        leakcheck: false,
        warm: None,
        dead_master_scan: false,
        track_inputs: false,
        send_ids: true,
        debug_port: None,
        stream_output: false,
        junitxml: None,
        reruns: false,
        quarantine: None,
        network: None,
        shared_fixtures: Vec::new(),
        report_spool: None,
        controller_input: None,
    };
    let mut w = worker::Worker::spawn_with_io(python, None, worker::Stdio::Null, &env)?;
    // Item-dispatch session: its `pytest_collection_finish` emits the
    // id+location payload (runtestloop returns early on --collect-only). The
    // plain run_tests session has no collection_finish, so can't feed discovery.
    w.send(&proto::Command::RunItemsSession {
        args: args.to_vec(),
    })?;

    let mut acc = Collected::default();
    let exitstatus = loop {
        if let Some(code) = fold_collect_event(w.recv()?, &mut acc) {
            break code;
        }
    };
    w.shutdown()?;

    let rootdir = discovery_rootdir(acc.rootdir.as_deref(), &std::env::current_dir()?);
    let tests = build_tests(&acc.ids, &acc.locations, &acc.marks, &rootdir);
    let doc = discovery_doc(tests, &acc.collect_errors, &rootdir);
    crate::cache::write_atomic(out, &serde_json::to_vec_pretty(&doc)?)?;
    Ok(exitstatus)
}

/// Assemble the discovery envelope from the built tests and the
/// `(path, longrepr)` collect errors.
fn discovery_doc(
    tests: Vec<DiscoveredTest>,
    collect_errors: &[(String, String)],
    rootdir: &std::path::Path,
) -> DiscoveryDoc {
    DiscoveryDoc {
        collect_errors: collect_errors
            .iter()
            .map(|(p, l)| CollectError {
                longrepr: l.clone(),
                path: p.clone(),
            })
            .collect(),
        meta: DiscoveryMeta {
            count: tests.len(),
            kind: "discovery".to_string(),
            rootdir: rootdir.to_string_lossy().into_owned(),
            runner: "rstest".to_string(),
            schema: 1,
        },
        tests,
    }
}

/// What a collect-only session reported, accumulated by [`fold_collect_event`].
#[derive(Default)]
struct Collected {
    ids: Vec<String>,
    /// (rootdir-relative file, 0-based lineno), aligned to `ids`.
    locations: Vec<(String, Option<u64>)>,
    marks: Vec<Vec<String>>,
    collect_errors: Vec<(String, String)>,
    /// pytest's `config.rootpath`: what `locations` are relative to.
    rootdir: Option<String>,
}

/// Fold one collect-session event into the discovery accumulator. Returns
/// `Some(exitstatus)` on `Done` (loop terminator); `None` otherwise. The
/// designated worker's `CollectionDone` carries the id+location+marker payload
/// and pytest's rootdir; per-collector `CollectError`s accumulate; every other
/// event is a no-op here (the collect-only session emits no run events).
fn fold_collect_event(event: proto::Event, acc: &mut Collected) -> Option<i32> {
    match event {
        proto::Event::CollectionDone {
            ids,
            locations,
            marks,
            rootdir,
            ..
        } => {
            if let Some(i) = ids {
                acc.ids = i;
            }
            if let Some(l) = locations {
                acc.locations = l;
            }
            if let Some(m) = marks {
                acc.marks = m;
            }
            if rootdir.is_some() {
                acc.rootdir = rootdir;
            }
            None
        }
        proto::Event::CollectError { path, longrepr } => {
            acc.collect_errors.push((path, longrepr));
            None
        }
        proto::Event::Done { exitstatus, .. } => Some(exitstatus),
        _ => None,
    }
}

/// The absolute, canonical rootdir `file` paths are joined onto, so each one is
/// an editor-usable URI. pytest's own rootdir (`reported`) is what item
/// locations are relative to; it can differ from what rstest's config discovery
/// finds from `cwd` (a project marked only by `setup.py`, run from `tests/`).
/// The discovered one is only a fallback for a session that never reported.
fn discovery_rootdir(reported: Option<&str>, cwd: &std::path::Path) -> std::path::PathBuf {
    let rootdir = match reported {
        Some(r) => std::path::PathBuf::from(r),
        None => config::discover(cwd, &mut std::io::stderr()).rootdir,
    };
    let rootdir = if rootdir.is_absolute() {
        rootdir
    } else {
        cwd.join(rootdir)
    };
    strip_verbatim(std::fs::canonicalize(&rootdir).unwrap_or(rootdir))
}

/// Build the per-test discovery docs (nodeid + absolute file + lineno + markers)
/// aligned to `ids`. An empty `file_rel` means pytest reported no location, so
/// `file` stays empty; otherwise the rootdir-relative path (with a leading `./`
/// stripped) is joined onto the absolute rootdir for an editor-usable URI.
fn build_tests(
    ids: &[String],
    locations: &[(String, Option<u64>)],
    marks: &[Vec<String>],
    rootdir: &std::path::Path,
) -> Vec<DiscoveredTest> {
    ids.iter()
        .enumerate()
        .map(|(i, nodeid)| {
            let (file_rel, lineno) = locations.get(i).cloned().unwrap_or_default();
            // Absolute path for editor URIs; empty rel means pytest gave none.
            let file = if file_rel.is_empty() {
                String::new()
            } else {
                let rel = file_rel.strip_prefix("./").unwrap_or(&file_rel);
                rootdir.join(rel).to_string_lossy().into_owned()
            };
            // All pytest marker names on the item (own + inherited); empty
            // when the worker is older / sent none.
            let markers = marks.get(i).cloned().unwrap_or_default();
            DiscoveredTest {
                file,
                lineno,
                markers,
                nodeid: nodeid.clone(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests;
