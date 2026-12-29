//! Per selection (pytest args), what the tests of each file it ran cost, so
//! lazy collection weighs the tests a run will touch, not every cached one.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::cache;
use crate::reporting::report::Run;
use crate::scheduling::durations::recorded_setup;

/// Per selection, the files its last whole run reported tests from, with what
/// those tests cost. The duration cache holds every test ever timed, so
/// without this one `-m` run of an expensive tier weighs on every default run:
/// it keeps auto on full collection, and it inflates the fair share lazy
/// dispatch splits heavy files by. Per file is not enough on its own: a
/// deselected tier often shares its files with tests the run does select.
/// Most recent selection first.
pub(crate) const SELECTED_FILES_FILE: &str = "selected_files.json";
/// Selections kept; an older one falls back to weighing the whole cache.
pub(crate) const SELECTIONS_KEPT: usize = 16;

/// What one file's tests cost: call plus own fixture setup and teardown, as
/// `durations::load_costs` counts it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct FileCost {
    pub secs: f64,
    /// The longest single test, which no scheduler can split.
    pub longest: f64,
    pub tests: usize,
}

impl FileCost {
    fn add(&mut self, secs: f64) {
        self.secs += secs;
        self.longest = self.longest.max(secs);
        self.tests += 1;
    }
}

/// Costs by nodeid file part (rootdir-relative).
pub(crate) type FileCosts = HashMap<String, FileCost>;

/// A run's selection: its pytest args and `PYTEST_ADDOPTS`, hashed (args can
/// carry secrets). Ini `addopts` are left out: they rarely change, and a
/// change there that alters the selection is a conftest-level edit either way.
pub(crate) fn selection_key(args: &[String]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for a in args {
        h.update(a.as_bytes());
        h.update([0]);
    }
    h.update([1]);
    h.update(
        std::env::var("PYTEST_ADDOPTS")
            .unwrap_or_default()
            .as_bytes(),
    );
    crate::text::hex_encode(&h.finalize())
}

/// `selected_files.json` as stored.
#[derive(Serialize, Deserialize)]
struct Stored {
    schema: u32,
    selections: Vec<(String, BTreeMap<String, FileCost>)>,
}

impl cache::Versioned for Stored {
    const SCHEMA: u32 = 1;
    fn schema(&self) -> u32 {
        self.schema
    }
}

/// Record what each file of a whole run of the selection `key` cost. The
/// caller leaves out a run that covered only part of its selection (a shard,
/// `-x`, Ctrl-C): it would make the files it skipped look deselected.
pub(crate) fn save_selected_files(key: &str, run: &Run) {
    let path = cache::file(SELECTED_FILES_FILE);
    cache::with_lock(|| save_to(&path, key, run_costs(run)));
}

/// ponytail: a failed test counts for the time it took to fail, which can be
/// under its usual cost; the next green run corrects it.
fn run_costs(run: &Run) -> BTreeMap<String, FileCost> {
    let mut files: BTreeMap<String, FileCost> = BTreeMap::new();
    for (id, e) in run.tests() {
        let call = match &e.absorbed {
            Some((_, fast)) => *fast,
            None => e.duration.unwrap_or(0.0),
        };
        files
            .entry(crate::text::nodeid_file(id).to_string())
            .or_default()
            .add(
                call + recorded_setup(e.own_setup_seconds())
                    + recorded_setup(e.own_teardown_seconds()),
            );
    }
    files
}

fn save_to(path: &Path, key: &str, files: BTreeMap<String, FileCost>) {
    let mut selections = cache::load_versioned::<Stored>(path)
        .map(|s| s.selections)
        .unwrap_or_default();
    selections.retain(|(k, _)| k != key);
    selections.insert(0, (key.to_string(), files));
    selections.truncate(SELECTIONS_KEPT);
    let _ = cache::store_versioned(
        path,
        &Stored {
            schema: <Stored as cache::Versioned>::SCHEMA,
            selections,
        },
    );
}

/// What the last whole run of this selection recorded, `None` when there is
/// none.
pub(crate) fn load_selected_files(key: &str) -> Option<FileCosts> {
    load_from(&cache::file(SELECTED_FILES_FILE), key)
}

fn load_from(path: &Path, key: &str) -> Option<FileCosts> {
    cache::load_versioned::<Stored>(path)?
        .selections
        .into_iter()
        .find(|(k, _)| k == key)
        .map(|(_, files)| files.into_iter().collect())
}

/// The cost of each file the duration cache (`durations`) times, narrowed to
/// the tests this selection runs when a run of it was recorded (`selected`).
/// A file only `selected` knows was edited or deleted since: untimed.
pub(crate) fn file_costs(
    durations: &HashMap<String, f64>,
    selected: Option<&FileCosts>,
) -> FileCosts {
    let mut files = FileCosts::new();
    for (id, &secs) in durations {
        let file = crate::text::nodeid_file(id);
        match files.get_mut(file) {
            Some(c) => c.add(secs),
            None => files.entry(file.to_string()).or_default().add(secs),
        }
    }
    if let Some(selected) = selected {
        files.retain(|file, cost| match selected.get(file) {
            Some(recorded) => {
                *cost = *recorded;
                true
            }
            None => false,
        });
    }
    files
}

#[cfg(test)]
mod tests;
