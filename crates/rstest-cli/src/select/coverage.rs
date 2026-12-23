//! Coverage-aware selection: a line->test index (built during a warm run) lets
//! `--changed` pick the exact tests whose coverage hit the changed lines,
//! falling back to the import graph for anything the index can't vouch for.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use anyhow::Result;

use super::git::{git_stdout, ChangedLines};
use super::graph::affected_tests;
use super::{rule1_full_run, Selection};
use crate::cache;
use crate::config::ProjectConfig;

pub const COVERAGE_INDEX_SCHEMA: u32 = 2;
/// Filename of the coverage index within the cache dir (`cache::file`).
pub const COVERAGE_INDEX_FILE: &str = "coverage_index.json";

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Default, PartialEq)]
pub struct CoverageFile {
    /// SHA-256 of the file's content when the index was built. The line map is
    /// only valid for a base whose content still hashes to this - see
    /// `old_side_sha256` and the drift check in `affected_with_coverage`.
    #[serde(default)]
    pub hash: String,
    /// line number -> nodeids that covered it
    #[serde(default)]
    pub lines: HashMap<u32, Vec<String>>,
    /// Per-function key for `--incremental` (see [`ModuleKey`]); absent when
    /// coverage never saw the file imported or it couldn't be parsed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module: Option<ModuleKey>,
}

/// A covered file split into its module-level part and its function bodies
/// (`rstest_worker.modhash`). A test that covered lines in some bodies depends
/// on those bodies and the module-level hash, not on the rest of the file.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Default, PartialEq)]
pub struct ModuleKey {
    /// Hash of everything outside the listed bodies.
    pub hash: String,
    /// Functions whose bodies stayed in `hash` (they ran outside a test's
    /// call phase).
    pub keep: Vec<String>,
    /// Qualified name -> (first body line, last line, body hash).
    pub defs: HashMap<String, (u32, u32, String)>,
    /// The file's code lines (comments and blank lines left out), ascending:
    /// a part of the file whose hash is unchanged across an edit has the same
    /// code lines in the same order, so its coverage lines can be moved.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub code: Vec<u32>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Default, PartialEq)]
pub struct CoverageIndex {
    #[serde(default)]
    pub schema: u32,
    /// relative file path -> per-file coverage entry (hash + line map)
    #[serde(default)]
    pub files: HashMap<String, CoverageFile>,
    /// relative file path -> lines that ran outside every test's own call
    /// phase (import time, fixture setup/teardown). Read by `--incremental`'s
    /// import-closure hash ([`crate::incremental::coverage_skip`]); deliberately apart from
    /// `files`, so a file listed only here does not look covered.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub shared_lines: HashMap<String, Vec<u32>>,
}

/// Load the coverage index from the cache dir (honors `RSTEST_CACHE`), or `None`
/// when missing, unreadable, corrupt, or an unrecognized schema - every `None`
/// makes the caller fall back to import-graph selection. A v1 (pre-hash) index
/// fails the schema check as cold.
pub fn load_coverage_index() -> Option<CoverageIndex> {
    cache::load_versioned(&cache::file(COVERAGE_INDEX_FILE))
}

impl cache::Versioned for CoverageIndex {
    const SCHEMA: u32 = COVERAGE_INDEX_SCHEMA;
    fn schema(&self) -> u32 {
        self.schema
    }
}

/// The coverage map's health for the TIA banner: `Some(distinct nodeid count)`
/// when a schema-current index is on disk (the denominator "X of N mapped tests
/// impacted"), `None` when the map is cold (missing / unreadable / old schema),
/// which is the signal that `--impacted` degraded to import-graph selection.
/// Nodeids (rootdir-relative) whose test file no longer exists (deleted since
/// the index was built) are not counted - the same stale check selection applies.
pub fn mapped_test_count(rootdir: &Path) -> Option<usize> {
    let idx = load_coverage_index()?;
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for f in idx.files.values() {
        for ids in f.lines.values() {
            for id in ids {
                seen.insert(id.as_str());
            }
        }
    }
    Some(
        seen.into_iter()
            .filter(|id| rootdir.join(crate::text::nodeid_file(id)).exists())
            .count(),
    )
}

/// Strip the CR from every CRLF so a CRLF working tree and its LF blob hash equal
/// under git's autocrlf/text filters (the drift hashes must agree, but a real
/// content edit still changes the hash). Exotic clean/smudge filters just fall back.
fn normalize_newlines(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
            i += 1; // drop the CR, keep the following LF
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

/// Hex SHA-256 of `rel`'s content at the diff `base` (`git show base:./rel`), or
/// `None` if absent. Git runs in `dir` and the `./` prefix resolves `rel`
/// relative to it (monorepo safety); newlines are normalized so it matches the
/// indexer's hash for the drift check.
fn old_side_sha256(dir: &Path, base: &str, rel: &Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    let spec = format!("{base}:./{}", rel.to_string_lossy().replace('\\', "/"));
    let out = super::git::git_bytes_in(dir, &["show", &spec]).ok()?;
    let mut h = Sha256::new();
    h.update(normalize_newlines(&out));
    Some(crate::incremental::hex_encode(&h.finalize()))
}

/// Hex SHA-256 of `rel`'s CURRENT working-tree content, normalized the same way
/// as the indexer's stored hash, or `None` if the file is unreadable/absent. Lets
/// the incremental skip cache compare a covered file's live content against the
/// hash the coverage index recorded, with no git dependency.
pub(crate) fn current_sha256(rel: &Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    let bytes = std::fs::read(rel).ok()?;
    let mut h = Sha256::new();
    h.update(normalize_newlines(&bytes));
    Some(crate::incremental::hex_encode(&h.finalize()))
}

/// The single commit `git diff <rev>` uses as its OLD side, which the drift hash
/// is keyed to. `git show` needs one commit but `--changed` accepts ranges: `A..B`
/// reduces to `A`, `A...B` to `merge-base(A, B)`; a bare ref is its own old side.
fn diff_old_side(rev: Option<&str>) -> String {
    let rev = rev.unwrap_or("HEAD");
    // `...` must be checked before `..` (the latter is a prefix of the former).
    if let Some((left, right)) = rev.split_once("...") {
        let left = if left.is_empty() { "HEAD" } else { left };
        let right = if right.is_empty() { "HEAD" } else { right };
        if let Ok(out) = git_stdout(&["merge-base", left, right]) {
            let mb = out.trim().to_string();
            if !mb.is_empty() {
                return mb;
            }
        }
        // merge-base unavailable - fall back to the left side; a mismatched
        // drift hash just routes the file to the import graph (safe).
        return left.to_string();
    }
    if let Some((left, _right)) = rev.split_once("..") {
        return if left.is_empty() { "HEAD" } else { left }.to_string();
    }
    rev.to_string()
}

/// Coverage-aware selection: consult the line->test index to pick the exact tests
/// whose coverage hit the changed lines, falling back to the import graph for what
/// it can't vouch for (new code, unmeasured/drifted files) and full run for config.
pub fn affected_with_coverage(
    rootdir: &Path,
    project: &ProjectConfig,
    changes: &ChangedLines,
    strict: bool,
    rev: Option<&str>,
) -> Result<Selection> {
    let files: Vec<PathBuf> = changes.keys().cloned().collect();
    if let Some(full) = rule1_full_run(&files) {
        return Ok(full);
    }
    let Some(index) = load_coverage_index() else {
        // Cold cache: identical to the import-graph selector.
        return affected_tests(rootdir, project, &files, strict);
    };
    // Only reached with a warm index. The index's line numbers are keyed to the
    // warmed source, the diff old-side to this base; they align only when the file's
    // base content still matches (per-file drift check), so a range rev is reduced.
    let base = diff_old_side(rev);
    select_from_index(rootdir, project, changes, strict, &index, |file| {
        old_side_sha256(rootdir, &base, file)
    })
}

/// Orchestrate coverage-aware selection against a warm `index`. `hash_of(rel)`
/// returns the OLD-side content hash of a changed file (`None` = absent/unreadable
/// base) for the per-file drift guard — matching what the index recorded. Pure
/// over that closure (no git), for testing; [`affected_with_coverage`] wires it to
/// `git show`. Everything else (`is_test_file`, existence checks, the graph
/// fallback) reads the working tree at `rootdir` as production does.
fn select_from_index(
    rootdir: &Path,
    project: &ProjectConfig,
    changes: &ChangedLines,
    strict: bool,
    index: &CoverageIndex,
    hash_of: impl Fn(&Path) -> Option<String>,
) -> Result<Selection> {
    // Changed-file keys (git runs in the rootdir), index file keys (covtool
    // writes them that way, so runs from any subdirectory share the index),
    // nodeids and graph results are all ROOTDIR-relative, whichever
    // subdirectory rstest was started from.

    let mut nodeids: BTreeSet<String> = BTreeSet::new();
    let mut fallback: Vec<PathBuf> = Vec::new();
    let mut direct_tests: BTreeSet<PathBuf> = BTreeSet::new();

    for (file, change) in changes {
        // A changed test file always runs its own tests (its assertions/fixtures
        // may have changed). A DELETED test file (name matches, no file on disk)
        // is skipped rather than handed to pytest as a missing path.
        if crate::collect::is_test_file(&rootdir.join(file), project) {
            if rootdir.join(file).exists() {
                direct_tests.insert(file.clone());
            }
            continue;
        }
        // conftest.py subtree semantics live in the graph path (its Rule 2).
        if file.file_name().and_then(|n| n.to_str()) == Some("conftest.py") {
            fallback.push(file.clone());
            continue;
        }
        // Look up the OLD-side changed lines (index is keyed pre-change).
        let key = file.to_string_lossy().replace('\\', "/");
        // Drift guard: the index's line numbers are valid only if the base
        // content still hashes to what the index was built from; on mismatch (or
        // unreadable base) treat the entry as absent and fall back to the graph.
        let indexed = index
            .files
            .get(&key)
            .filter(|e| hash_of(file).as_deref() == Some(e.hash.as_str()));
        // A changed old-side line the index has no nodeid for (import-time
        // def/decorator line dropped from the empty context, or a blank/comment)
        // would select ZERO tests: route such a file to the graph instead.
        let mut uncovered_line = false;
        if let Some(entry) = indexed {
            for &(start, end) in &change.old_ranges {
                for line in start..=end {
                    match entry.lines.get(&line) {
                        Some(ids) => {
                            for id in ids {
                                // A stale nodeid (test renamed/deleted since warm)
                                // would error pytest or skip real coverage, so treat
                                // it as uncovered and fall the file back to the graph.
                                let file_part = crate::text::nodeid_file(id);
                                if rootdir.join(file_part).exists() {
                                    nodeids.insert(id.clone());
                                } else {
                                    uncovered_line = true;
                                }
                            }
                        }
                        None => uncovered_line = true,
                    }
                }
            }
        }
        // Brand-new code, a file the index never measured, or a changed line
        // the index can't account for needs the conservative graph.
        if change.has_new_code || indexed.is_none() || uncovered_line {
            fallback.push(file.clone());
        }
    }

    let graph_tests = if fallback.is_empty() {
        Vec::new()
    } else {
        match affected_tests(rootdir, project, &fallback, strict)? {
            Selection::Tests(t) => t,
            // A strict fallback that can't prove reachability => full run.
            full @ Selection::FullRun(_) => return Ok(full),
        }
    };

    // Whole-file selections run every test in a file, so a `file::test` nodeid for
    // the same file is redundant (pytest would collect it twice).
    let whole_files: BTreeSet<&Path> = graph_tests
        .iter()
        .chain(direct_tests.iter())
        .map(PathBuf::as_path)
        .collect();
    let mut selected: BTreeSet<PathBuf> = BTreeSet::new();
    // nodeids were already checked for existence as they were collected; any
    // stale entry demoted its file to the graph fallback above.
    for id in nodeids {
        let file_part = crate::text::nodeid_file(&id);
        if !whole_files.contains(Path::new(file_part)) {
            selected.insert(PathBuf::from(id));
        }
    }
    selected.extend(graph_tests);
    selected.extend(direct_tests);
    Ok(Selection::Tests(selected.into_iter().collect()))
}

#[cfg(test)]
mod tests;
