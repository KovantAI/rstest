//! `.rstest_cache/fixture_uses.json`: the fixtures each test declares (its
//! fixture closure, autouse included, as `baseid::argname`), so `rstest
//! explain` can show a test's fixture times from the run history. Fixture
//! names are stored once and tests point at them by index: a large suite has
//! many tests sharing a few fixtures. Local only, best effort: missing or
//! corrupt reads as empty.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use crate::cache;
use crate::reporting::report::Run;

pub const FILE: &str = "fixture_uses.json";
const SCHEMA: u32 = 1;

#[derive(Default, Serialize, Deserialize)]
struct Stored {
    schema: u32,
    fixtures: Vec<String>,
    tests: BTreeMap<String, Vec<u32>>,
}

/// nodeid -> its declared fixtures.
pub fn load() -> HashMap<String, Vec<String>> {
    load_from(&cache::file(FILE))
}

fn load_from(path: &std::path::Path) -> HashMap<String, Vec<String>> {
    let Some(s) = std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Stored>(&b).ok())
        .filter(|s| s.schema == SCHEMA)
    else {
        return HashMap::new();
    };
    s.tests
        .into_iter()
        .map(|(id, ix)| {
            let names = ix
                .iter()
                .filter_map(|i| s.fixtures.get(*i as usize).cloned())
                .collect();
            (id, names)
        })
        .collect()
}

/// Merge this run's declared fixtures into the file: a test whose worker
/// sent its setup report replaces its entry (one that declares none now
/// loses it); the rest (not run, cached, crashed before setup) keep theirs
/// while their test file exists.
pub fn record(run: &Run) {
    record_in(&cache::file(FILE), run, |rel| cache::resolve(rel).exists());
}

fn record_in(path: &std::path::Path, run: &Run, exists: impl Fn(&str) -> bool) {
    if run.fixture_uses.is_empty() {
        return;
    }
    let mut map = load_from(path);
    for (id, fx) in &run.fixture_uses {
        if fx.is_empty() {
            map.remove(id);
        } else {
            map.insert(id.clone(), fx.clone());
        }
    }
    let mut files: HashMap<String, bool> = HashMap::new();
    map.retain(|id, _| {
        let file = id.split("::").next().unwrap_or(id).to_string();
        *files.entry(file).or_insert_with_key(|f| exists(f))
    });
    let names: Vec<&str> = map
        .values()
        .flatten()
        .map(String::as_str)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let index: HashMap<&str, u32> = names
        .iter()
        .enumerate()
        .map(|(i, n)| (*n, i as u32))
        .collect();
    let tests = map
        .iter()
        .map(|(id, fx)| (id.clone(), fx.iter().map(|f| index[f.as_str()]).collect()))
        .collect();
    let doc = Stored {
        schema: SCHEMA,
        fixtures: names.into_iter().map(str::to_string).collect(),
        tests,
    };
    if let Ok(bytes) = serde_json::to_vec(&doc) {
        let _ = cache::write_atomic(path, &bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(nodeid: &str) -> crate::scheduling::proto::Report {
        crate::scheduling::proto::Report {
            start: None,
            stop: None,
            nodeid: nodeid.into(),
            when: "call".into(),
            outcome: "passed".into(),
            duration: 0.1,
            longrepr: None,
            wasxfail: false,
            skip_reason: None,
            cpu: None,
            wide_setup: None,
            thread_delta: None,
            fd_delta: None,
            sections: Vec::new(),
            lineno: None,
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

    /// A run whose workers sent each `(nodeid, fixtures)` setup report.
    fn run(uses: &[(&str, &[&str])]) -> Run {
        let mut run = Run::default();
        for (id, fx) in uses {
            let mut r = report(id);
            r.when = "setup".into();
            r.fixtures = Some(fx.iter().map(|s| s.to_string()).collect());
            run.record(None, r);
        }
        run
    }

    #[test]
    fn merges_runs_and_drops_tests_whose_file_is_gone() {
        let dir = std::env::temp_dir().join(format!("rstest-fixture-uses-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE);
        let all = |_: &str| true;
        record_in(
            &path,
            &run(&[("t.py::a", &["db", "tmp_path"]), ("u.py::b", &["db"])]),
            all,
        );
        let got = load_from(&path);
        assert_eq!(got["t.py::a"], vec!["db", "tmp_path"]);
        assert_eq!(got["u.py::b"], vec!["db"]);
        // t.py::a ran again with no fixtures: its entry goes; u.py::b, not
        // run, keeps its own; then u.py is deleted.
        record_in(&path, &run(&[("t.py::a", &[])]), all);
        let got = load_from(&path);
        assert!(!got.contains_key("t.py::a"));
        assert_eq!(got["u.py::b"], vec!["db"]);
        record_in(&path, &run(&[("t.py::a", &[])]), |f| f != "u.py");
        assert!(load_from(&path).is_empty());
    }

    #[test]
    fn a_test_whose_worker_crashed_keeps_its_fixtures() {
        let dir = std::env::temp_dir().join(format!("rstest-fixture-crash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE);
        let all = |_: &str| true;
        record_in(&path, &run(&[("t.py::a", &["db"])]), all);
        // Next run: the worker dies in t.py::a, and t.py::b runs fine.
        let mut next = run(&[("t.py::b", &["db"])]);
        let crash = crate::scheduling::orchestrator::fabricate_crash_report(
            "t.py::a".into(),
            None,
            0,
            &anyhow::anyhow!("boom"),
        );
        next.record(Some(0), crash);
        next.record(
            None,
            crate::scheduling::orchestrator::fabricate_lost_report("t.py::a".into(), "no worker"),
        );
        record_in(&path, &next, all);
        let got = load_from(&path);
        assert_eq!(got["t.py::a"], vec!["db"]);
        assert_eq!(got["t.py::b"], vec!["db"]);
    }
}
