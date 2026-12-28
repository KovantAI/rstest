//! Which tests are provably unaffected this run ([`skippable_now`]).

use std::collections::{HashMap, HashSet};
use std::path::Path;

use super::carry::def_lookup;
use super::record::{closure_hashes, module_hashes, Hashing};
use super::{test_file_of, Baseline, ConfigState};
use crate::cache;
use crate::cache::current_sha256;
use crate::select::{CoverageFile, CoverageIndex, ModuleKey};

/// For a covered file with a per-function key: nodeid -> the functions whose
/// bodies hold lines it covered. Covered lines outside every listed body are
/// module-level (guarded by the module-level hash). `None` without a key.
fn covered_defs(file: &CoverageFile) -> Option<HashMap<&str, HashSet<&str>>> {
    let def_at = def_lookup(file.module.as_ref()?);
    let mut out: HashMap<&str, HashSet<&str>> = HashMap::new();
    for (line, ids) in &file.lines {
        if let Some((q, _, _)) = def_at(*line) {
            for id in ids {
                out.entry(id.as_str()).or_default().insert(q);
            }
        }
    }
    Some(out)
}

/// Invert the coverage index: nodeid -> the set of files it covered.
fn covered_files(index: &CoverageIndex) -> HashMap<&str, HashSet<&str>> {
    let mut map: HashMap<&str, HashSet<&str>> = HashMap::new();
    for (file, cov) in &index.files {
        for ids in cov.lines.values() {
            for id in ids {
                map.entry(id.as_str()).or_default().insert(file.as_str());
            }
        }
    }
    map
}

/// The nodeids provably skippable this run: green last time, its own test file
/// unchanged since then, present in the index (covered ≥1 file), and every
/// covered file's CURRENT hash equal to the hash the index recorded, and every
/// file its test file transitively imports ([`Baseline::test_imports`])
/// unchanged since the record. `hash_of(relpath)` returns the live hash
/// (`None` = unreadable/deleted → not skippable). Pure over its inputs, for
/// testing; [`skippable_now`] wires it to the on-disk index + working tree.
///
/// `hash_of` hashes a test or covered file whole; `dep_hash_of` hashes an
/// import-closure file the way it was recorded (see [`closure_hashes`]).
#[cfg(test)]
pub fn skippable(
    index: &CoverageIndex,
    baseline: &Baseline,
    hash_of: impl Fn(&str) -> Option<String>,
    dep_hash_of: impl Fn(&str) -> Option<String>,
) -> HashSet<String> {
    skippable_keyed(index, baseline, hash_of, dep_hash_of, &HashMap::new())
}

/// [`skippable`], with per-function keys: `changed` holds the current
/// [`ModuleKey`] of covered files whose content changed since the index. A
/// test still skips such a file when its module-level hash and the bodies of
/// every function the test covered there are unchanged (only other
/// functions were edited).
pub fn skippable_keyed(
    index: &CoverageIndex,
    baseline: &Baseline,
    hash_of: impl Fn(&str) -> Option<String>,
    dep_hash_of: impl Fn(&str) -> Option<String>,
    changed: &HashMap<String, ModuleKey>,
) -> HashSet<String> {
    if baseline.green.is_empty() {
        return HashSet::new();
    }
    let by_test = covered_files(index);
    // Hash every file we might consult exactly once (many tests share files):
    // each green test's own file plus the files it covered.
    let mut needed: HashSet<&str> = HashSet::new();
    let mut needed_deps: HashSet<&str> = HashSet::new();
    for (id, files) in &by_test {
        if baseline.green.contains(*id) {
            let tf = test_file_of(id);
            needed.insert(tf);
            needed.extend(files.iter().copied());
            if let Some(deps) = baseline.test_imports.get(tf) {
                needed_deps.extend(deps.iter().map(String::as_str));
            }
        }
    }
    let cur: HashMap<&str, Option<String>> = needed.into_iter().map(|f| (f, hash_of(f))).collect();
    let live = |f: &str| cur.get(f).and_then(|o| o.as_deref());
    let cur_deps: HashMap<&str, Option<String>> = needed_deps
        .into_iter()
        .map(|f| (f, dep_hash_of(f)))
        .collect();
    let live_dep = |f: &str| cur_deps.get(f).and_then(|o| o.as_deref());
    // For each changed file with a key: test -> the functions it covered there.
    let covered: HashMap<&str, HashMap<&str, HashSet<&str>>> = changed
        .keys()
        .filter_map(|f| {
            let (k, cf) = index.files.get_key_value(f.as_str())?;
            Some((k.as_str(), covered_defs(cf)?))
        })
        .collect();
    let same_functions = |f: &str, id: &str| -> bool {
        let (Some(rec), Some(now), Some(by_test)) = (
            index.files.get(f).and_then(|c| c.module.as_ref()),
            changed.get(f),
            covered.get(f),
        ) else {
            return false;
        };
        let body = |m: &ModuleKey, q: &str| m.defs.get(q).map(|d| d.2.clone());
        rec.hash == now.hash
            && by_test.get(id).is_none_or(|qs| {
                qs.iter()
                    .all(|q| body(rec, q).is_some() && body(rec, q) == body(now, q))
            })
    };

    let mut skip = HashSet::new();
    'test: for (id, files) in &by_test {
        if !baseline.green.contains(*id) {
            continue;
        }
        // The test's OWN file must be tracked and unchanged (the index may not
        // measure test files under `--cov=<pkg>`). When coverage measured it,
        // a change elsewhere in the file is fine: its module-level code
        // (imports, fixtures, decorators) and the functions this test ran
        // there must be as they were, as for any covered file.
        let tf = test_file_of(id);
        let recorded = baseline.test_file_hashes.get(tf).map(String::as_str);
        if recorded.is_none() || live(tf).is_none() {
            continue;
        }
        if live(tf) != recorded && !same_functions(tf, id) {
            continue;
        }
        // Every file the test file transitively imports must be unchanged too:
        // import-time lines (module constants) belong to no test in the index.
        // No recorded closure -> nothing vouches for them -> must run.
        let Some(deps) = baseline.test_imports.get(tf) else {
            continue;
        };
        for d in deps {
            let stored = baseline.import_hashes.get(d).map(String::as_str);
            if live_dep(d).is_none() || live_dep(d) != stored {
                continue 'test;
            }
        }
        for f in files {
            let stored = index.files.get(*f).map(|c| c.hash.as_str());
            match (live(f), stored) {
                (Some(l), Some(s)) if l == s => {}
                // Changed, but only in functions this test never ran.
                (Some(_), Some(_)) if same_functions(f, id) => {}
                // Changed, deleted, or index missing the hash → must run it.
                _ => continue 'test,
            }
        }
        skip.insert((*id).to_string());
    }
    skip
}

/// [`skippable`] wired to the live working tree: hashes each file's current
/// content (`rel` is rootdir-relative, like the index keys and nodeids). First, two
/// wholesale guards: an index of unknown coverage scope
/// ([`ConfigState::index_cov_args`]) and a changed shared helper
/// ([`helper_changed`]).
pub fn skippable_now(
    index: &CoverageIndex,
    baseline: &Baseline,
    config: &ConfigState,
    python: Option<&Path>,
) -> HashSet<String> {
    if config.index_cov_args.is_none() || helper_changed(baseline, &config.test_named) {
        return HashSet::new();
    }
    let deps = baseline.test_imports.values().flatten().map(String::as_str);
    let now = closure_hashes(python, deps, &baseline.import_keep, &baseline.import_hashes);
    // Covered files with a per-function key that changed since the index: ask
    // the helper for their current key, with the recorded kept bodies.
    let whole: HashMap<&str, Option<String>> = index
        .files
        .iter()
        .filter(|(_, c)| c.module.is_some())
        .map(|(f, _)| (f.as_str(), current_sha256(&cache::resolve(f))))
        .collect();
    let asks: HashMap<String, Hashing> = index
        .files
        .iter()
        .filter_map(|(f, c)| {
            let m = c.module.as_ref()?;
            let now = whole.get(f.as_str())?.as_deref()?;
            (now != c.hash).then(|| (f.clone(), Hashing::Keep(m.keep.clone())))
        })
        .collect();
    let changed = python.map_or_else(HashMap::new, |py| module_hashes(py, &asks));
    let mut skip = skippable_keyed(
        index,
        baseline,
        |rel| match whole.get(rel) {
            Some(h) => h.clone(),
            None => current_sha256(&cache::resolve(rel)),
        },
        |rel| now.get(rel).cloned().flatten(),
        &changed,
    );
    // Docs and repo files changed since the record: an edit no test could
    // have read, or an addition or removal no test could have read or listed,
    // re-runs only the tests that spawned a process; anything else, or a
    // change with nothing recorded, re-runs every test.
    let (now, then) = (&config.meta, &baseline.meta_hashes);
    let edited: Vec<&String> = now
        .iter()
        .filter(|(f, id)| then.get(*f).is_some_and(|old| old != *id))
        .map(|(f, _)| f)
        .collect();
    let added_or_removed: Vec<&String> = now
        .keys()
        .filter(|f| !then.contains_key(*f))
        .chain(then.keys().filter(|f| !now.contains_key(*f)))
        .collect();
    if !edited.is_empty() || !added_or_removed.is_empty() {
        match &baseline.inputs {
            Some(seen)
                if edited.iter().all(|f| seen.unread(f))
                    && added_or_removed.iter().all(|f| seen.unlisted(f)) =>
            {
                skip.retain(|id| !seen.spawners.contains(id));
            }
            _ => skip.clear(),
        }
    }
    skip
}

/// Whether an unmeasured test-NAMED file recorded last run has changed (edited
/// or deleted) and is NOT a recorded test module — no green test lives in it,
/// so no per-test hash guards it: it is a shared helper (`test_utils.py`, a
/// `TestMixin` base), and any test may import it. Such an edit busts skipping
/// wholesale. A changed test module is left to the per-test own-file guard. A
/// file new since the record needs no check: any test importing it had to be
/// edited to do so, and that edit re-runs the importer.
fn helper_changed(baseline: &Baseline, current: &HashMap<String, String>) -> bool {
    baseline.test_named_hashes.iter().any(|(rel, old)| {
        current.get(rel) != Some(old) && !baseline.test_file_hashes.contains_key(rel)
    })
}

#[cfg(test)]
mod tests;
