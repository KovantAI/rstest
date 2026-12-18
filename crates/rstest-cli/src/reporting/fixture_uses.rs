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
        let file = crate::text::nodeid_file(id).to_string();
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
mod tests;
