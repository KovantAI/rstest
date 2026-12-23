//! Per selection (pytest args), the test files its runs reported, so
//! auto-lazy judges the files a run will touch.

use std::collections::HashSet;

use crate::cache;
use crate::reporting::report::Run;

/// Per selection, the files that held a test a run of it reported, so
/// auto-lazy judges the files this run will touch, not every file the cache
/// timed: one `-m` opt-in run of an expensive tier would otherwise keep every
/// default run on full collection. Most recent selection first.
pub(crate) const SELECTED_FILES_FILE: &str = "selected_files.json";
/// Selections kept; an older one falls back to judging the whole cache.
const SELECTIONS_KEPT: usize = 16;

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
    crate::incremental::hex_encode(&h.finalize())
}

type Selections = Vec<(String, Vec<String>)>;

/// Add the files of the tests `run` reported to its selection's set. A union
/// across runs, so a run cut short (Ctrl-C, `-x`) never shrinks the set.
pub(crate) fn save_selected_files(key: &str, run: &Run) {
    let path = cache::file(SELECTED_FILES_FILE);
    cache::with_lock(|| {
        let mut all: Selections = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let mut files: HashSet<String> = match all.iter().position(|(k, _)| k == key) {
            Some(i) => all.remove(i).1.into_iter().collect(),
            None => HashSet::new(),
        };
        files.extend(
            run.tests()
                .keys()
                .map(|id| crate::text::nodeid_file(id).to_string()),
        );
        let mut files: Vec<String> = files.into_iter().collect();
        files.sort_unstable();
        all.insert(0, (key.to_string(), files));
        all.truncate(SELECTIONS_KEPT);
        if let Ok(bytes) = serde_json::to_vec(&all) {
            let _ = cache::write_atomic(&path, &bytes);
        }
    });
}

/// The files earlier runs of this selection reported, `None` when none is
/// recorded.
pub(crate) fn load_selected_files(key: &str) -> Option<HashSet<String>> {
    let all: Selections = std::fs::read(cache::file(SELECTED_FILES_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())?;
    all.into_iter()
        .find(|(k, _)| k == key)
        .map(|(_, f)| f.into_iter().collect())
}
