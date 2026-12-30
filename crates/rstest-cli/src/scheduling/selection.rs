//! Per selection (pytest args), what the tests of each file it ran cost, so
//! lazy collection weighs the tests a run will touch, not every cached one.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::cache;
use crate::reporting::report::Run;
use crate::scheduling::durations::{content_hash, recorded_setup};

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

/// What a selection's last whole run left of one file.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct FileRecord {
    #[serde(flatten)]
    cost: FileCost,
    /// The file's content hash, so an edit that changed its tests is not taken
    /// for a loss.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hash: Option<String>,
    /// Lazy collection found only this many of the file's tests: it dropped
    /// some that a run before it reported, with the file unchanged. Stays until
    /// a full run finds no more than that either, or the file is edited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lazy_short: Option<usize>,
}

/// `selected_files.json` as stored.
#[derive(Serialize, Deserialize)]
struct Stored {
    schema: u32,
    selections: Vec<(String, BTreeMap<String, FileRecord>)>,
}

impl cache::Versioned for Stored {
    const SCHEMA: u32 = 1;
    fn schema(&self) -> u32 {
        self.schema
    }
}

/// A file lazy collection found fewer tests in than the run before it.
#[derive(Debug, PartialEq)]
pub(crate) struct Loss {
    pub file: String,
    pub before: usize,
    pub now: usize,
}

/// Record what each file of a whole run of the selection `key` cost, and
/// return the files that newly lost tests to `lazy` collection. The caller
/// leaves out a run that covered only part of its selection (a shard, `-x`,
/// Ctrl-C): it would make the files it skipped look deselected.
pub(crate) fn save_selected_files(key: &str, run: &Run, lazy: bool) -> Vec<Loss> {
    let path = cache::file(SELECTED_FILES_FILE);
    let root = cache::base_dir();
    let hash = |file: &str| content_hash(&root.join(file));
    cache::with_lock(|| save_to(&path, key, run_costs(run), lazy, &hash))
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

fn save_to(
    path: &Path,
    key: &str,
    files: BTreeMap<String, FileCost>,
    lazy: bool,
    hash: &dyn Fn(&str) -> Option<String>,
) -> Vec<Loss> {
    let mut selections = load_stored(path);
    let prev = match selections.iter().position(|(k, _)| k == key) {
        Some(i) => selections.remove(i).1,
        None => BTreeMap::new(),
    };
    let mut records: BTreeMap<String, FileRecord> = files
        .into_iter()
        .map(|(file, cost)| {
            let record = FileRecord {
                cost,
                hash: hash(&file),
                lazy_short: None,
            };
            (file, record)
        })
        .collect();
    let losses = carry_losses(&prev, &mut records, lazy, hash);
    selections.insert(0, (key.to_string(), records));
    selections.truncate(SELECTIONS_KEPT);
    let _ = cache::store_versioned(
        path,
        &Stored {
            schema: <Stored as cache::Versioned>::SCHEMA,
            selections,
        },
    );
    losses
}

/// Compare a run's `now` with the selection's `prev` record, file by file where
/// the file is unchanged, and mark in `now` what lazy collection loses. A test
/// whose parameters come from what other test files registered at import exists
/// only when those were imported first, as full collection always does.
fn carry_losses(
    prev: &BTreeMap<String, FileRecord>,
    now: &mut BTreeMap<String, FileRecord>,
    lazy: bool,
    hash: &dyn Fn(&str) -> Option<String>,
) -> Vec<Loss> {
    let mut losses = Vec::new();
    for (file, before) in prev {
        let Some(record) = now.get(file).cloned().or_else(|| {
            // Reported nothing at all: a loss too, unless the file is gone.
            Some(FileRecord {
                hash: Some(hash(file)?),
                ..Default::default()
            })
        }) else {
            continue;
        };
        if record.hash.is_none() || record.hash != before.hash {
            continue;
        }
        let found = record.cost.tests;
        let short = match before.lazy_short {
            // Lazy may find them again by luck (the same worker imported the
            // other file first); only a full run settles it.
            Some(short) if lazy => Some(short.min(found)),
            Some(short) => (found > short).then_some(short),
            None if lazy && found < before.cost.tests => {
                losses.push(Loss {
                    file: file.clone(),
                    before: before.cost.tests,
                    now: found,
                });
                Some(found)
            }
            None => None,
        };
        if short.is_some() {
            now.entry(file.clone()).or_insert(record).lazy_short = short;
        }
    }
    losses
}

fn load_stored(path: &Path) -> Vec<(String, BTreeMap<String, FileRecord>)> {
    cache::load_versioned::<Stored>(path)
        .map(|s| s.selections)
        .unwrap_or_default()
}

fn load_records(path: &Path, key: &str) -> Option<BTreeMap<String, FileRecord>> {
    load_stored(path)
        .into_iter()
        .find(|(k, _)| k == key)
        .map(|(_, files)| files)
}

/// What the last whole run of this selection recorded, `None` when there is
/// none.
pub(crate) fn load_selected_files(key: &str) -> Option<FileCosts> {
    let records = load_records(&cache::file(SELECTED_FILES_FILE), key)?;
    Some(records.into_iter().map(|(f, r)| (f, r.cost)).collect())
}

/// Whether lazy collection is known to lose tests of this selection, in a file
/// that has not been edited since.
pub(crate) fn lazy_loses_tests(key: &str) -> bool {
    let root = cache::base_dir();
    load_records(&cache::file(SELECTED_FILES_FILE), key)
        .is_some_and(|records| any_loss(&records, &|file| content_hash(&root.join(file))))
}

fn any_loss(records: &BTreeMap<String, FileRecord>, hash: &dyn Fn(&str) -> Option<String>) -> bool {
    records
        .iter()
        .any(|(file, r)| r.lazy_short.is_some() && r.hash == hash(file))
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
