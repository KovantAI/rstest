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
    /// import-closure hash ([`crate::coverage_skip`]); deliberately apart from
    /// `files`, so a file listed only here does not look covered.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub shared_lines: HashMap<String, Vec<u32>>,
}

/// Load the coverage index from the cache dir (honors `RSTEST_CACHE`), or `None`
/// when missing, unreadable, corrupt, or an unrecognized schema - every `None`
/// makes the caller fall back to import-graph selection. A v1 (pre-hash) index
/// fails the schema check as cold.
pub fn load_coverage_index() -> Option<CoverageIndex> {
    let bytes = std::fs::read(cache::file(COVERAGE_INDEX_FILE)).ok()?;
    let idx: CoverageIndex = serde_json::from_slice(&bytes).ok()?;
    (idx.schema == COVERAGE_INDEX_SCHEMA).then_some(idx)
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
    let out = std::process::Command::new("git")
        .args(["show", &spec])
        .current_dir(dir)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let mut h = Sha256::new();
    h.update(normalize_newlines(&out.stdout));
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
mod tests {
    use super::{
        affected_with_coverage, diff_old_side, normalize_newlines, old_side_sha256,
        select_from_index, CoverageFile, CoverageIndex, COVERAGE_INDEX_FILE, COVERAGE_INDEX_SCHEMA,
    };
    use super::{ChangedLines, Selection};
    use crate::config::ProjectConfig;
    use crate::select::git::FileChange;
    use crate::test_env::{self, Held};
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};

    /// Line -> nodeids that covered it (test fixture shorthand).
    type LineSpec<'a> = (u32, &'a [&'a str]);
    /// (file path, content hash, lines) for one file in a test index.
    type FileSpec<'a> = (&'a str, &'a str, &'a [LineSpec<'a>]);

    /// A warm (schema-current) index from `file -> (hash, [(line, [nodeids])])`.
    fn cov_index(files: &[FileSpec]) -> CoverageIndex {
        let mut idx = CoverageIndex {
            shared_lines: Default::default(),
            schema: COVERAGE_INDEX_SCHEMA,
            files: HashMap::new(),
        };
        for (path, hash, lines) in files {
            let mut lm = HashMap::new();
            for (ln, ids) in *lines {
                lm.insert(*ln, ids.iter().map(|s| s.to_string()).collect());
            }
            idx.files.insert(
                (*path).to_string(),
                CoverageFile {
                    module: None,
                    hash: (*hash).to_string(),
                    lines: lm,
                },
            );
        }
        idx
    }

    fn file_change(old_ranges: &[(u32, u32)], has_new_code: bool) -> FileChange {
        FileChange {
            old_ranges: old_ranges.to_vec(),
            has_new_code,
        }
    }

    /// A canonical temp fixture dir (used as rootdir; entered as cwd per test).
    fn fixture(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rstest-cov-sel-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.canonicalize().unwrap()
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    /// Takes the held lock: it spawns `git`, which resolves through PATH that
    /// a sibling test may be shimming.
    fn init_repo(_held: &Held, name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rstest-cov-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        git(&d, &["init", "-q"]);
        git(&d, &["config", "user.email", "t@example.com"]);
        git(&d, &["config", "user.name", "t"]);
        git(&d, &["config", "commit.gpgsign", "false"]);
        d
    }

    fn write(dir: &Path, rel: &str, body: &str) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    #[test]
    fn old_side_sha256_hashes_committed_content_and_none_when_absent() {
        let held = test_env::lock();
        let repo = init_repo(&held, "oldside");
        write(&repo, "a.py", "x = 1\n");
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "init"]);
        let _cwd = test_env::set_cwd(&held, &repo);
        // Present at HEAD: a hash matching the working-tree content (unchanged).
        let h = old_side_sha256(Path::new("."), "HEAD", Path::new("a.py"))
            .expect("committed file hashes");
        assert_eq!(h.len(), 64);
        assert_eq!(
            super::current_sha256(Path::new("a.py")).as_deref(),
            Some(&*h)
        );
        // Absent at HEAD: git show fails -> None.
        assert_eq!(
            old_side_sha256(Path::new("."), "HEAD", Path::new("nope.py")),
            None
        );
    }

    #[test]
    fn diff_old_side_resolves_triple_dot_via_merge_base() {
        let held = test_env::lock();
        let repo = init_repo(&held, "tripledot");
        write(&repo, "a.py", "x = 1\n");
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "init"]);
        let _cwd = test_env::set_cwd(&held, &repo);
        let head = {
            let out = std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        // `HEAD...HEAD` reduces to merge-base(HEAD, HEAD) == HEAD.
        assert_eq!(diff_old_side(Some("HEAD...HEAD")), head);
        // merge-base of two bogus refs fails -> fall back to the left side.
        assert_eq!(diff_old_side(Some("bad1...bad2")), "bad1");
        // Empty left side of a `...` range means HEAD before the merge-base call.
        assert_eq!(diff_old_side(Some("...HEAD")), head);
    }

    #[test]
    fn conftest_change_falls_back_to_the_graph_with_a_warm_index() {
        let held = test_env::lock();
        let root = std::env::temp_dir().join(format!("rstest-cov-conftest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        // Canonical rootdir so graph-fallback results come back rootdir-relative.
        let root = root.canonicalize().unwrap();
        write(&root, "pkg/conftest.py", "");
        write(&root, "pkg/test_a.py", "def test_a():\n    pass\n");

        // Warm (schema-current) index in a private cache dir.
        let cache_dir = root.join("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let index = CoverageIndex {
            shared_lines: Default::default(),
            schema: COVERAGE_INDEX_SCHEMA,
            files: Default::default(),
        };
        std::fs::write(
            cache_dir.join(COVERAGE_INDEX_FILE),
            serde_json::to_vec(&index).unwrap(),
        )
        .unwrap();
        let cache_env = test_env::set_var(&held, "RSTEST_CACHE", &cache_dir);

        let mut changes: ChangedLines = ChangedLines::new();
        changes.insert(PathBuf::from("pkg/conftest.py"), FileChange::default());
        let sel = affected_with_coverage(&root, &ProjectConfig::default(), &changes, false, None);
        drop(cache_env);

        // A changed conftest routes to the graph (Rule 2), selecting its subtree.
        match sel.unwrap() {
            Selection::Tests(tests) => {
                assert!(tests.contains(&PathBuf::from("pkg/test_a.py")), "{tests:?}");
            }
            Selection::FullRun(r) => panic!("unexpected full run: {r}"),
        }
        // Keep the `_` binding to prove the warm-index CoverageFile type is wired.
        let _ = CoverageFile::default();
    }

    #[test]
    fn mapped_test_count_dedups_nodeids_across_files_and_lines() {
        let held = test_env::lock();
        let dir = fixture("mapcount");
        // test_a appears on two lines of one file and again in another file:
        // the distinct-nodeid count must be 2 (test_a, test_b), not 3.
        // test_gone's file was deleted since the index was built: not counted.
        let index = cov_index(&[
            (
                "s1.py",
                "H",
                &[
                    (1, &["t.py::test_a"]),
                    (2, &["t.py::test_a", "t.py::test_b", "gone.py::test_gone"]),
                ],
            ),
            ("s2.py", "H", &[(9, &["t.py::test_a"])]),
        ]);
        std::fs::write(dir.join("t.py"), "").unwrap();
        std::fs::write(
            dir.join(COVERAGE_INDEX_FILE),
            serde_json::to_vec(&index).unwrap(),
        )
        .unwrap();
        let cache_env = test_env::set_var(&held, "RSTEST_CACHE", &dir);
        let cwd = test_env::set_cwd(&held, &dir);
        let n = super::mapped_test_count(&dir);
        // A cold cache (no file) reads None.
        std::fs::remove_file(dir.join(COVERAGE_INDEX_FILE)).unwrap();
        let cold = super::mapped_test_count(&dir);
        drop(cwd);
        drop(cache_env);
        assert_eq!(n, Some(2));
        assert_eq!(cold, None);
    }

    #[test]
    fn diff_old_side_reduces_ranges_to_a_single_commit() {
        // Bare ref (and None => HEAD) is already its own old side - no shell-out.
        assert_eq!(diff_old_side(None), "HEAD");
        assert_eq!(diff_old_side(Some("origin/main")), "origin/main");
        assert_eq!(diff_old_side(Some("HEAD~3")), "HEAD~3");
        // `A..B` diffs against A (the left side).
        assert_eq!(diff_old_side(Some("origin/main..HEAD")), "origin/main");
        assert_eq!(diff_old_side(Some("HEAD~2..HEAD")), "HEAD~2");
        // Empty left side of a range means HEAD.
        assert_eq!(diff_old_side(Some("..HEAD")), "HEAD");
        // `...` is matched before `..`, so it is never mis-split into "" / ".B".
        // (The symmetric case resolves via `git merge-base`, exercised in the
        // integration tests; here we only assert `..` doesn't steal it.)
    }

    #[test]
    fn newline_normalization_makes_crlf_and_lf_hash_equal() {
        // The whole point: CRLF working tree and LF blob must normalize equal.
        assert_eq!(normalize_newlines(b"a\r\nb\r\n"), b"a\nb\n");
        assert_eq!(normalize_newlines(b"a\nb\n"), b"a\nb\n");
        // A lone CR (old-Mac, or mid-line) is NOT a line ending git rewrites,
        // so it is preserved - only CR immediately before LF is dropped.
        assert_eq!(normalize_newlines(b"a\rb"), b"a\rb");
        assert_eq!(normalize_newlines(b"trailing\r"), b"trailing\r");
        // Content difference still survives normalization.
        assert_ne!(normalize_newlines(b"x\r\n"), normalize_newlines(b"y\r\n"));
    }

    #[test]
    fn index_hit_selects_the_covered_nodeid_and_skips_the_graph() {
        let held = test_env::lock();
        // Drift hash matches and the changed old-side line is indexed to a live
        // test: the exact coverage nodeid is picked, with no graph fallback.
        let root = fixture("hit");
        write(&root, "src.py", "x = 1\n");
        write(
            &root,
            "test_src.py",
            "import src\ndef test_a():\n    assert src.x\n",
        );
        let _cwd = test_env::set_cwd(&held, &root);
        let index = cov_index(&[("src.py", "H", &[(1, &["test_src.py::test_a"])])]);
        let mut changes = ChangedLines::new();
        changes.insert(PathBuf::from("src.py"), file_change(&[(1, 1)], false));
        let sel = select_from_index(
            &root,
            &ProjectConfig::default(),
            &changes,
            false,
            &index,
            |_| Some("H".to_string()),
        )
        .unwrap();
        match sel {
            Selection::Tests(t) => {
                assert_eq!(t, vec![PathBuf::from("test_src.py::test_a")], "{t:?}");
            }
            Selection::FullRun(r) => panic!("unexpected full run: {r}"),
        }
    }

    #[test]
    fn drift_hash_mismatch_routes_the_file_to_the_graph() {
        let held = test_env::lock();
        // The base content no longer hashes to what the index recorded, so the
        // index entry is treated as absent and the file goes to the import graph -
        // which selects the WHOLE test file, not a (possibly wrong) coverage nodeid.
        let root = fixture("drift");
        write(&root, "src.py", "x = 1\n");
        write(
            &root,
            "test_src.py",
            "import src\ndef test_a():\n    assert src.x\n",
        );
        let _cwd = test_env::set_cwd(&held, &root);
        let index = cov_index(&[("src.py", "H", &[(1, &["test_src.py::test_a"])])]);
        let mut changes = ChangedLines::new();
        changes.insert(PathBuf::from("src.py"), file_change(&[(1, 1)], false));
        let sel = select_from_index(
            &root,
            &ProjectConfig::default(),
            &changes,
            false,
            &index,
            |_| Some("STALE".to_string()),
        )
        .unwrap();
        match sel {
            Selection::Tests(t) => {
                assert!(t.contains(&PathBuf::from("test_src.py")), "{t:?}");
                assert!(
                    !t.iter().any(|p| p.to_string_lossy().contains("::")),
                    "no coverage nodeid: {t:?}"
                );
            }
            Selection::FullRun(r) => panic!("unexpected full run: {r}"),
        }
    }

    #[test]
    fn a_changed_line_absent_from_the_index_falls_back_to_the_graph() {
        let held = test_env::lock();
        // Drift hash matches, but the changed old-side line has no nodeid in the
        // index (a def/decorator/blank line). Selecting from the index would pick
        // ZERO tests, so the file must fall back to the graph instead.
        let root = fixture("uncov");
        write(&root, "src.py", "x = 1\ny = 2\n");
        write(
            &root,
            "test_src.py",
            "import src\ndef test_a():\n    assert src.x\n",
        );
        let _cwd = test_env::set_cwd(&held, &root);
        // The index knows line 1 only; the change touches the uncovered line 2.
        let index = cov_index(&[("src.py", "H", &[(1, &["test_src.py::test_a"])])]);
        let mut changes = ChangedLines::new();
        changes.insert(PathBuf::from("src.py"), file_change(&[(2, 2)], false));
        let sel = select_from_index(
            &root,
            &ProjectConfig::default(),
            &changes,
            false,
            &index,
            |_| Some("H".to_string()),
        )
        .unwrap();
        match sel {
            Selection::Tests(t) => assert!(t.contains(&PathBuf::from("test_src.py")), "{t:?}"),
            Selection::FullRun(r) => panic!("unexpected full run: {r}"),
        }
    }

    #[test]
    fn a_stale_nodeid_demotes_its_file_to_the_graph_and_is_not_selected() {
        let held = test_env::lock();
        // The index points a covered line at a test file that no longer exists
        // (renamed/deleted since the warm run). Handing that stale nodeid to pytest
        // would error or skip real coverage, so the file is demoted to the graph
        // and the stale nodeid is never selected.
        let root = fixture("stale");
        write(&root, "src.py", "x = 1\n");
        write(
            &root,
            "test_src.py",
            "import src\ndef test_a():\n    assert src.x\n",
        );
        let _cwd = test_env::set_cwd(&held, &root);
        let index = cov_index(&[("src.py", "H", &[(1, &["gone_test.py::test_dead"])])]);
        let mut changes = ChangedLines::new();
        changes.insert(PathBuf::from("src.py"), file_change(&[(1, 1)], false));
        let sel = select_from_index(
            &root,
            &ProjectConfig::default(),
            &changes,
            false,
            &index,
            |_| Some("H".to_string()),
        )
        .unwrap();
        match sel {
            Selection::Tests(t) => {
                assert!(
                    !t.iter().any(|p| p.to_string_lossy().contains("gone_test")),
                    "stale nodeid must not be selected: {t:?}"
                );
                // Demoted to the graph, which finds the real importing test.
                assert!(t.contains(&PathBuf::from("test_src.py")), "{t:?}");
            }
            Selection::FullRun(r) => panic!("unexpected full run: {r}"),
        }
    }

    #[test]
    fn new_code_forces_the_graph_and_dedups_the_redundant_nodeid() {
        let held = test_env::lock();
        // A changed file with an indexed line hit AND brand-new code: the index
        // hit yields a `file::test` nodeid, but has_new_code also routes it to the
        // graph, which selects the WHOLE test file. The whole-file result makes the
        // nodeid redundant (pytest would collect it twice), so it is deduped away.
        let root = fixture("newcode");
        write(&root, "src.py", "x = 1\n");
        write(
            &root,
            "test_src.py",
            "import src\ndef test_a():\n    assert src.x\n",
        );
        let _cwd = test_env::set_cwd(&held, &root);
        let index = cov_index(&[("src.py", "H", &[(1, &["test_src.py::test_a"])])]);
        let mut changes = ChangedLines::new();
        changes.insert(PathBuf::from("src.py"), file_change(&[(1, 1)], true));
        let sel = select_from_index(
            &root,
            &ProjectConfig::default(),
            &changes,
            false,
            &index,
            |_| Some("H".to_string()),
        )
        .unwrap();
        match sel {
            Selection::Tests(t) => {
                assert_eq!(t, vec![PathBuf::from("test_src.py")], "{t:?}");
            }
            Selection::FullRun(r) => panic!("unexpected full run: {r}"),
        }
    }

    #[test]
    fn a_changed_test_file_selects_itself_directly() {
        let held = test_env::lock();
        // A changed test file always runs its own tests (fixtures/assertions may
        // have changed) - selected directly, never consulting the index.
        let root = fixture("direct");
        write(&root, "test_src.py", "def test_a():\n    pass\n");
        let _cwd = test_env::set_cwd(&held, &root);
        let index = cov_index(&[]);
        let mut changes = ChangedLines::new();
        changes.insert(PathBuf::from("test_src.py"), file_change(&[(1, 1)], false));
        let sel = select_from_index(
            &root,
            &ProjectConfig::default(),
            &changes,
            false,
            &index,
            |_| None,
        )
        .unwrap();
        match sel {
            Selection::Tests(t) => assert_eq!(t, vec![PathBuf::from("test_src.py")]),
            Selection::FullRun(r) => panic!("unexpected full run: {r}"),
        }
    }

    #[test]
    fn a_deleted_test_file_is_skipped_not_handed_to_pytest() {
        let held = test_env::lock();
        // A changed test file whose name matches but is no longer on disk (git
        // reports deletions) must be skipped rather than dispatched as a missing path.
        let root = fixture("deleted");
        let _cwd = test_env::set_cwd(&held, &root); // test_gone.py is deliberately never written.
        let index = cov_index(&[]);
        let mut changes = ChangedLines::new();
        changes.insert(PathBuf::from("test_gone.py"), file_change(&[(1, 1)], false));
        let sel = select_from_index(
            &root,
            &ProjectConfig::default(),
            &changes,
            false,
            &index,
            |_| None,
        )
        .unwrap();
        match sel {
            Selection::Tests(t) => assert!(t.is_empty(), "deleted test must be skipped: {t:?}"),
            Selection::FullRun(r) => panic!("unexpected full run: {r}"),
        }
    }

    #[test]
    fn a_direct_test_files_existence_is_checked_against_rootdir_not_cwd() {
        let held = test_env::lock();
        // Started from a subdirectory: the changed key is rootdir-relative (git
        // runs in the rootdir). Resolving it against the cwd would misjudge it
        // deleted; it must be selected, still rootdir-relative.
        let root = fixture("cwd-exist");
        write(&root, "sub/test_x.py", "def test_x():\n    pass\n");
        let _cwd = test_env::set_cwd(&held, &root.join("sub"));
        let index = cov_index(&[]);
        let mut changes = ChangedLines::new();
        changes.insert(
            PathBuf::from("sub/test_x.py"),
            file_change(&[(1, 1)], false),
        );
        let sel = select_from_index(
            &root,
            &ProjectConfig::default(),
            &changes,
            false,
            &index,
            |_| None,
        )
        .unwrap();
        match sel {
            Selection::Tests(t) => assert_eq!(t, vec![PathBuf::from("sub/test_x.py")]),
            Selection::FullRun(r) => panic!("unexpected full run: {r}"),
        }
    }

    #[test]
    fn index_keys_and_nodeids_resolve_against_the_rootdir_from_a_subdirectory() {
        let held = test_env::lock();
        // Started in sub/: the index keys, the changes and the nodeids are all
        // rootdir-relative, including a change outside the cwd subtree.
        let root = fixture("cwd-index");
        write(&root, "sub/src.py", "x = 1\n");
        write(&root, "sub/test_src.py", "def test_a():\n    pass\n");
        write(&root, "top.py", "y = 1\n");
        write(&root, "test_top.py", "def test_t():\n    pass\n");
        let _cwd = test_env::set_cwd(&held, &root.join("sub"));
        let index = cov_index(&[
            ("sub/src.py", "H", &[(1, &["sub/test_src.py::test_a"])]),
            ("top.py", "H", &[(1, &["test_top.py::test_t"])]),
        ]);
        let mut changes = ChangedLines::new();
        changes.insert(PathBuf::from("sub/src.py"), file_change(&[(1, 1)], false));
        changes.insert(PathBuf::from("top.py"), file_change(&[(1, 1)], false));
        let sel = select_from_index(
            &root,
            &ProjectConfig::default(),
            &changes,
            false,
            &index,
            |_| Some("H".to_string()),
        )
        .unwrap();
        match sel {
            Selection::Tests(t) => assert_eq!(
                t,
                vec![
                    PathBuf::from("sub/test_src.py::test_a"),
                    PathBuf::from("test_top.py::test_t")
                ]
            ),
            Selection::FullRun(r) => panic!("unexpected full run: {r}"),
        }
    }

    #[test]
    fn a_direct_test_file_outside_the_cwd_is_still_selected() {
        let held = test_env::lock();
        let root = fixture("cwd-outside");
        write(&root, "tests/test_x.py", "def test_x():\n    pass\n");
        std::fs::create_dir_all(root.join("q")).unwrap();
        let _cwd = test_env::set_cwd(&held, &root.join("q"));
        let index = cov_index(&[]);
        let mut changes = ChangedLines::new();
        changes.insert(
            PathBuf::from("tests/test_x.py"),
            file_change(&[(1, 1)], false),
        );
        let sel = select_from_index(
            &root,
            &ProjectConfig::default(),
            &changes,
            false,
            &index,
            |_| None,
        )
        .unwrap();
        match sel {
            Selection::Tests(t) => assert_eq!(t, vec![PathBuf::from("tests/test_x.py")]),
            Selection::FullRun(r) => panic!("unexpected full run: {r}"),
        }
    }

    #[test]
    fn strict_fallback_that_reaches_no_test_propagates_a_full_run() {
        let held = test_env::lock();
        // A source file no test imports, routed to the graph under --strict: the
        // graph can't prove reachability, so its FullRun must propagate out rather
        // than silently selecting nothing (a false skip).
        let root = fixture("strict");
        write(&root, "lonely.py", "x = 1\n");
        write(&root, "test_other.py", "def test_o():\n    pass\n");
        let _cwd = test_env::set_cwd(&held, &root);
        let index = cov_index(&[]); // cold for lonely.py => graph fallback
        let mut changes = ChangedLines::new();
        changes.insert(PathBuf::from("lonely.py"), file_change(&[], true));
        let sel = select_from_index(
            &root,
            &ProjectConfig::default(),
            &changes,
            true,
            &index,
            |_| None,
        )
        .unwrap();
        match sel {
            Selection::FullRun(r) => assert!(r.contains("lonely.py"), "{r}"),
            Selection::Tests(t) => panic!("expected full run, got {t:?}"),
        }
    }
}
