//! Carrying the coverage of tests a run did not execute into the index it
//! wrote ([`carry_forward_unrun`]).

use std::collections::{HashMap, HashSet};

use crate::cache;
use crate::select::{CoverageFile, CoverageIndex, ModuleKey, COVERAGE_INDEX_FILE};

/// Fold the coverage of cached (skipped) tests from the pre-run index (`old`)
/// back into the freshly-written one (`new`). A skipped test produces no
/// coverage, so covtool rewrites the index without it; without this, a
/// cached test would drop out of the index and be forced to re-run next time
/// ("skip once" thrashing). Cached tests' files are unchanged (that is *why*
/// they were skipped), so `old`'s hashes stay valid.
pub fn carry_forward(old: &CoverageIndex, new: &mut CoverageIndex, cached: &HashSet<String>) {
    if new.schema == 0 {
        new.schema = old.schema;
    }
    for (file, ofile) in &old.files {
        for (line, ids) in &ofile.lines {
            for id in ids {
                if !cached.contains(id) {
                    continue;
                }
                let nf = new
                    .files
                    .entry(file.clone())
                    .or_insert_with(|| CoverageFile {
                        hash: ofile.hash.clone(),
                        lines: HashMap::new(),
                        module: ofile.module.clone(),
                    });
                let slot = nf.lines.entry(*line).or_default();
                if !slot.contains(id) {
                    slot.push(id.clone());
                }
            }
        }
    }
}

/// Fold back into the freshly-written index (`new`) the coverage of every test
/// in the pre-run index (`old`) that this run did not execute (`ran`): cached
/// tests, and the rest of the suite when this was a subset run (a path, `-k`, a
/// run from a subdirectory). covtool rewrites the index from only the tests
/// that ran, and the index is shared by every run in the rootdir. A test is
/// carried only when every file it covered is either unmeasured this run or
/// measured with the content the old index recorded, or its lines there can be
/// moved onto the new content ([`line_mover`]): the module level unchanged,
/// and each line in a part of the file (the module level, or a function body)
/// whose hash is unchanged. Otherwise its old line map is stale, so it is
/// dropped (and so re-runs) instead.
pub fn carry_forward_unrun(old: &CoverageIndex, new: &mut CoverageIndex, ran: &HashSet<String>) {
    let mut stale: HashSet<&str> = HashSet::new();
    // Changed file -> nodeid -> its lines moved onto the new content.
    let mut moved: HashMap<&str, HashMap<&str, Vec<u32>>> = HashMap::new();
    for (file, ofile) in &old.files {
        let Some(nfile) = new.files.get(file).filter(|nf| nf.hash != ofile.hash) else {
            continue;
        };
        let mover = match (&ofile.module, &nfile.module) {
            (Some(o), Some(n)) => Some(line_mover(o, n)),
            _ => None,
        };
        let move_line = |line: u32| mover.as_ref().and_then(|m| m(line));
        let per = moved.entry(file.as_str()).or_default();
        for (line, ids) in &ofile.lines {
            let to = move_line(*line);
            for id in ids {
                match to {
                    Some(to) => per.entry(id.as_str()).or_default().push(to),
                    None => {
                        stale.insert(id.as_str());
                    }
                }
            }
        }
    }
    let keep: HashSet<String> = old
        .files
        .values()
        .flat_map(|f| f.lines.values().flatten())
        .filter(|id| !ran.contains(*id) && !stale.contains(id.as_str()))
        .cloned()
        .collect();
    let unchanged = CoverageIndex {
        schema: old.schema,
        shared_lines: HashMap::new(),
        files: old
            .files
            .iter()
            .filter(|(f, _)| !moved.contains_key(f.as_str()))
            .map(|(f, c)| (f.clone(), c.clone()))
            .collect(),
    };
    carry_forward(&unchanged, new, &keep);
    for (file, per) in moved {
        let nfile = new
            .files
            .get_mut(file)
            .expect("moved files are in the new index");
        for (id, lines) in per {
            if !keep.contains(id) {
                continue;
            }
            for line in lines {
                let slot = nfile.lines.entry(line).or_default();
                if !slot.iter().any(|x| x == id) {
                    slot.push(id.to_string());
                }
            }
        }
    }
}

/// Write the coverage index back to the local cache (same path covtool uses),
/// after [`carry_forward`]. Best-effort.
pub fn write_index(index: &CoverageIndex) {
    let _ = cache::store_versioned(&cache::file(COVERAGE_INDEX_FILE), index);
}

/// Moves a line covered in the old content of a changed file (key `o`) onto
/// its new content (key `n`). A moved test counts as run on the new content,
/// so the module level must be unchanged; then a line moves when the part of
/// the file holding it is unchanged too: the module level itself, or a
/// function body with an unchanged hash. Hashes leave out comments and blank
/// lines, so an unchanged part has the same code lines in the same order
/// ([`ModuleKey::code`]) and its k-th code line maps to the k-th, however
/// far it moved and whatever comments were added inside it. `None` for a
/// line in an edited part, or for a key without code lines.
fn line_mover<'a>(o: &'a ModuleKey, n: &'a ModuleKey) -> impl Fn(u32) -> Option<u32> + 'a {
    let (old_def, new_def) = (def_lookup(o), def_lookup(n));
    let module_level = |k: &ModuleKey, def: &dyn Fn(u32) -> Option<(&'a str, u32, &'a str)>| {
        k.code
            .iter()
            .copied()
            .filter(|l| def(*l).is_none())
            .collect::<Vec<u32>>()
    };
    let (module_old, module_new) = (module_level(o, &old_def), module_level(n, &new_def));
    let span = |code: &'a [u32], first: u32, last: u32| {
        let lo = code.partition_point(|l| *l < first);
        let hi = code.partition_point(|l| *l <= last);
        &code[lo..hi]
    };
    move |line| {
        if o.hash != n.hash {
            return None;
        }
        let (from, to): (&[u32], &[u32]) = match old_def(line) {
            None => (&module_old, &module_new),
            Some((q, first, hash)) => {
                let (nfirst, nlast, nhash) = n.defs.get(q)?;
                if nhash != hash {
                    return None;
                }
                let last = o.defs.get(q)?.1;
                (span(&o.code, first, last), span(&n.code, *nfirst, *nlast))
            }
        };
        if from.len() != to.len() {
            return None;
        }
        from.binary_search(&line).ok().map(|k| to[k])
    }
}

/// The function body holding `line`, as (qualified name, first body line, body
/// hash); `None` for a module-level line.
pub(super) fn def_lookup<'a>(
    key: &'a ModuleKey,
) -> impl Fn(u32) -> Option<(&'a str, u32, &'a str)> {
    let mut spans: Vec<(u32, u32, &str, &str)> = key
        .defs
        .iter()
        .map(|(q, (first, last, hash))| (*first, *last, q.as_str(), hash.as_str()))
        .collect();
    spans.sort_unstable();
    move |line| {
        let i = spans.partition_point(|s| s.0 <= line);
        i.checked_sub(1)
            .map(|i| spans[i])
            .filter(|s| line <= s.1)
            .map(|s| (s.2, s.0, s.3))
    }
}

#[cfg(test)]
mod tests;
