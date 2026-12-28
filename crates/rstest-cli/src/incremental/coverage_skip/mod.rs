//! Dispatch-level incremental skip: after collection, don't dispatch tests that
//! are provably unaffected AND were green last run — inject them as cached
//! passes instead. Content-addressed via the coverage index (per-file hash +
//! line→nodeids), so it needs no git and skips at per-TEST granularity.
//!
//! Soundness: a test is skipped only when every source file it *executed* last
//! time is byte-identical now. A change to a covered file (its own test file
//! included — the test code is covered) busts it. Changes the coverage can't
//! see are guarded separately: a config-file change (markers/addopts/coverage
//! config) disables skipping wholesale, and an in-place dependency upgrade is
//! the known gap shared with `--changed` (bust by deleting the cache file).
//!
//! Two more coverage-invisible inputs are guarded:
//! - import-time code. A module-level constant runs while the test module is
//!   imported, under coverage's empty context, so no test owns those lines.
//!   Each green test file's transitive import closure (package `__init__`s
//!   included) is recorded with content hashes (`record::test_import_closures`); a
//!   change to any of them re-runs that file's tests.
//! - data files. Every git-tracked non-Python file folds into the config
//!   fingerprint (`fingerprint::tracked_data_ids`), so editing a fixture a test reads
//!   busts skipping wholesale. Untracked/ignored files, and every non-Python
//!   file outside a git checkout, remain a documented gap.
//!
//! One more coverage-invisible gap, now CLOSED: FIRST-PARTY source coverage
//! doesn't MEASURE. A narrowed `--cov=<pkg>` (on the CLI, in `addopts`, or via
//! the coverage config's `source`), an `include`, or an `omit` leaves some
//! first-party files unmeasured (`CovScope`); a test importing one records no
//! coverage for it, so editing it would leave every tracked hash byte-identical
//! and wrongly cache the test (a stale false-green). [`config_state`] closes it:
//! - every unmeasured NON-test `.py` folds into the config fingerprint, so an
//!   edit to any of them busts skipping wholesale — sound, if coarse;
//! - unmeasured TEST-named files (`test_*.py` / `*_test.py`) are tracked in
//!   [`ConfigState::test_named`] instead. A changed one that is a recorded test
//!   module is guarded per-test by [`Baseline::test_file_hashes`]; a changed one
//!   holding no green test is a shared helper (`test_utils.py`, a `TestMixin`
//!   base) and busts skipping wholesale ([`skippable_now`]).
//!
//! Which files count is decided by one pruned tree walk (dot-dirs,
//! `fingerprint::PRUNE_DIRS`, and virtualenvs of any name by `pyvenv.cfg`), identical with
//! or without git: gitignored first-party code (generated `*_pb2.py`),
//! submodules, and nested repos all count, since a test may import any of
//! them. Inside a git checkout, git only makes hashing cheap: clean tracked
//! files reuse their index blob id, the rest go through `git hash-object`
//! (`fingerprint::git_blob_ids`); outside git each is SHA-256 hashed. Residual gap: a
//! real test module that another test also imports. `--cov=.` with no
//! include/omit restores per-file granularity; one full run re-establishes, or
//! delete the cache file.

mod carry;
mod fingerprint;
mod record;
mod skip;

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::cache;

pub use carry::{carry_forward_unrun, write_index};
pub use fingerprint::config_state;
pub use record::record;
pub use skip::skippable_now;

/// Filename of the per-test outcome store within the cache dir.
pub const FILE: &str = "incremental_outcomes.json";

// Schema 7 moves docs and repo files out of `config_fp` into `meta_hashes`
// and adds `inputs`: a schema-6 fingerprint folds them, so it reads as absent
// (one full run).
const SCHEMA: u32 = 7;

#[derive(Default, Serialize, Deserialize)]
struct Outcomes {
    #[serde(default)]
    schema: u32,
    /// Config fingerprint at record time; a change disables skipping next run.
    #[serde(default)]
    config_fp: String,
    /// nodeids that were GREEN (passed, no fail/error) on the recorded run.
    #[serde(default)]
    green: HashSet<String>,
    /// Test-file relpath -> content hash at record time. The coverage index may
    /// not include test files (e.g. `--cov=<pkg>` scopes coverage to the
    /// package), so a test's OWN file is tracked here independently: editing it
    /// must bust the skip even though the index never measured it.
    #[serde(default)]
    test_file_hashes: HashMap<String, String>,
    /// nodeid -> source def line at record time. A cached (not-run) test has no
    /// pytest report, so its report-json/junit line would be blank; restoring it
    /// from here keeps every artifact's line accurate. Its file is unchanged
    /// (that is why it was skipped), so the line is still valid.
    #[serde(default)]
    test_lines: HashMap<String, u64>,
    /// [`ConfigState::test_named`] at the start of the recorded run.
    #[serde(default)]
    test_named_hashes: HashMap<String, String>,
    /// Every file in some green test file's import closure -> its content hash
    /// at record time (see `record::test_import_closures`).
    #[serde(default)]
    import_hashes: HashMap<String, String>,
    /// Test-file relpath -> the files its import closure reached (keys of
    /// `import_hashes`).
    #[serde(default)]
    test_imports: HashMap<String, Vec<String>>,
    /// Import-closure file hashed at module level -> how (see
    /// [`ModuleHash`]). Absent for a file hashed whole (not measured by
    /// coverage, or the helper couldn't parse it).
    #[serde(default)]
    import_keep: HashMap<String, ModuleHash>,
    /// [`ConfigState::index_cov_args`] of the recorded run.
    #[serde(default)]
    index_cov_args: Option<Vec<String>>,
    /// [`ConfigState::index_cov_cwd`] of the recorded run.
    #[serde(default)]
    index_cov_cwd: Option<String>,
    /// What the project's tests were seen to read, list and spawn (see
    /// [`RecordedInputs`]). `None` until a run that ran every green test
    /// recorded it; later runs add to it.
    #[serde(default)]
    inputs: Option<RecordedInputs>,
    /// [`ConfigState::meta`] of the recorded run.
    #[serde(default)]
    meta_hashes: HashMap<String, String>,
}

/// What an `--incremental` run's tests were seen to read that coverage can't
/// measure (`rstest_worker._internal.inputs`), kept across runs: it decides
/// whether a change to a docs or repo file can re-run fewer than all tests
/// ([`RecordedInputs::unread`], [`RecordedInputs::unlisted`]). Paths are relative to the
/// project root, `/`-separated (`""` is the root itself). Only ever grows,
/// since a cached test reads nothing in the run that skipped it.
// ponytail: grows until the store is rebuilt; prune on a full run if a stale
// read keeps a docs file in the fingerprint.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RecordedInputs {
    #[serde(default)]
    reads: std::collections::BTreeSet<String>,
    #[serde(default)]
    dirs: std::collections::BTreeSet<String>,
    /// Green tests that spawned a process in their call phase: they depend on
    /// every file in [`ConfigState::meta`].
    #[serde(default)]
    spawners: std::collections::BTreeSet<String>,
    /// A process was spawned outside a test's call phase (a fixture starting
    /// a server, a plugin): it may read anything for any test.
    #[serde(default)]
    spawned_outside: bool,
}

impl RecordedInputs {
    /// Whether no test could have seen an edit to docs or repo file `rel`,
    /// so it re-runs only [`RecordedInputs::spawners`]: nothing opened it and
    /// no process ran outside a test's call that might have.
    fn unread(&self, rel: &str) -> bool {
        !self.spawned_outside && !self.reads.contains(rel)
    }

    /// [`RecordedInputs::unread`] for a file added or removed: also no test
    /// listed a directory above it (a listing sees names, so a new file in a
    /// new subdirectory shows up as a new name somewhere up the tree).
    fn unlisted(&self, rel: &str) -> bool {
        self.unread(rel)
            && !Path::new(rel)
                .ancestors()
                .skip(1)
                .any(|d| self.dirs.contains(&d.to_string_lossy().replace('\\', "/")))
    }
}

/// The recorded green baseline: which tests passed and the content hashes of
/// their source files, both gated by the config fingerprint.
#[derive(Default)]
pub struct Baseline {
    pub green: HashSet<String>,
    pub test_file_hashes: HashMap<String, String>,
    /// nodeid -> source def line, for restoring a cached entry's line (see
    /// [`Outcomes::test_lines`]).
    pub test_lines: HashMap<String, u64>,
    /// Unmeasured test-named files at record time (see [`ConfigState::test_named`]).
    pub test_named_hashes: HashMap<String, String>,
    /// Import-closure file -> hash at record time (see [`Outcomes::import_hashes`]).
    pub import_hashes: HashMap<String, String>,
    /// Test file -> its import closure (see [`Outcomes::test_imports`]).
    pub test_imports: HashMap<String, Vec<String>>,
    /// How each closure file was hashed (see [`Outcomes::import_keep`]).
    pub import_keep: HashMap<String, ModuleHash>,
    /// [`ConfigState::meta`] at record time.
    pub meta_hashes: HashMap<String, String>,
    /// What the tests were seen to read (see [`RecordedInputs`]).
    pub inputs: Option<RecordedInputs>,
}

/// How an import-closure file's module-level hash was taken (its value is in
/// `import_hashes`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModuleHash {
    /// The functions whose bodies the hash kept.
    pub keep: Vec<String>,
    /// The whole file's hash then: while it still matches, the module-level
    /// hash can't have moved, so a check reuses it without the helper.
    pub file: String,
    /// Digest of the shared lines it was taken from: a record reuses the
    /// entry while both this and `file` are unchanged.
    pub lines: String,
}

/// The skip-gating state computed at the start of an incremental run.
#[derive(Debug, Default, Clone)]
pub struct ConfigState {
    /// Config fingerprint: a change disables skipping wholesale.
    pub fp: String,
    /// Test-NAMED (`test_*.py` / `*_test.py`) first-party files coverage does
    /// not measure, relpath -> content id. Kept OUT of `fp` so a single test-file
    /// edit doesn't bust every test; [`skippable_now`] instead busts only when a
    /// changed one is NOT a recorded test module (i.e. it is a shared helper).
    pub test_named: HashMap<String, String>,
    /// The coverage-shaping args ([`crate::incremental::cov_scope::coverage_args`]) of the
    /// run that WROTE the coverage index skipping trusts: this run's when it
    /// requests coverage, else the ones recorded last time
    /// ([`stored_index_cov_args`]). `None` = unknown (e.g. an index from a
    /// remote cache), so which files it measured is unknown too and
    /// [`skippable_now`] skips nothing.
    pub index_cov_args: Option<Vec<String>>,
    /// The directory (relative to the project root, `/`-separated) the run
    /// that wrote the index started from: coverage resolves path sources
    /// such as `--cov=.` from there. `None` = unknown (an older record): the
    /// current run's cwd stands in.
    pub index_cov_cwd: Option<String>,
    /// Tracked docs and repo files (`fingerprint::is_docs_or_meta`), kept out of `fp`:
    /// relpath -> content id. [`skippable_now`] decides what a change to them
    /// re-runs (see [`RecordedInputs::unread`]).
    pub meta: HashMap<String, String>,
    /// When this state was read, before the run. A file record would vouch
    /// for that changed since was saved mid-run: the run tested the old
    /// content, so its hash must not be stored. `None` = no check.
    pub started: Option<std::time::SystemTime>,
}

/// Whether the pytest args request coverage this run (so covtool will refresh
/// the coverage index). `--incremental` relies on the index advancing each run;
/// without `--cov` the index is never rewritten, so a test whose dependency
/// changed re-runs on every invocation until a coverage run refreshes it.
pub fn coverage_requested(args: &[String]) -> bool {
    args.iter().any(|a| a == "--cov" || a.starts_with("--cov="))
}

/// The recorded baseline, but ONLY if the config fingerprint still matches — a
/// config change disables skipping (returns empty). Absent / corrupt / schema-
/// mismatched store also yields empty (nothing skippable).
pub fn load(scope: &Path, config_fp: &str) -> Baseline {
    read_outcomes(scope)
        .filter(|o| o.config_fp == config_fp)
        .map(|o| Baseline {
            green: o.green,
            test_file_hashes: o.test_file_hashes,
            test_lines: o.test_lines,
            test_named_hashes: o.test_named_hashes,
            import_hashes: o.import_hashes,
            test_imports: o.test_imports,
            import_keep: o.import_keep,
            meta_hashes: o.meta_hashes,
            inputs: o.inputs,
        })
        .unwrap_or_default()
}

/// The coverage-shaping args recorded with the last baseline (see
/// [`ConfigState::index_cov_args`]), ungated by the config fingerprint: a run
/// without `--cov` needs them to know what the index it reuses measured.
#[cfg(test)]
pub fn stored_index_cov_args(scope: &Path) -> Option<Vec<String>> {
    stored_index_cov(scope).map(|(args, _)| args)
}

/// [`stored_index_cov_args`] plus the directory that run started from (see
/// [`ConfigState::index_cov_cwd`]).
pub fn stored_index_cov(scope: &Path) -> Option<(Vec<String>, Option<String>)> {
    let o = read_outcomes(scope)?;
    Some((o.index_cov_args?, o.index_cov_cwd))
}

/// The stored record, when present and of the current schema.
fn read_outcomes(scope: &Path) -> Option<Outcomes> {
    cache::load_versioned(&cache::file_in(scope, FILE))
}

impl cache::Versioned for Outcomes {
    const SCHEMA: u32 = SCHEMA;
    fn schema(&self) -> u32 {
        self.schema
    }
}

/// The last run's green set and per-nodeid def line, ungated by the config
/// fingerprint. `load` returns empty when the config changed (skipping is off);
/// `explain` reports *history* rather than skip-eligibility, so it wants the raw
/// record regardless. Empty on absent / corrupt / schema-mismatched store.
pub fn load_raw(scope: &Path) -> (HashSet<String>, HashMap<String, u64>) {
    read_outcomes(scope)
        .map(|o| (o.green, o.test_lines))
        .unwrap_or_default()
}

/// The test-file portion of a nodeid (`path::Class::test` -> `path`).
fn test_file_of(nodeid: &str) -> &str {
    crate::text::nodeid_file(nodeid)
}

#[cfg(test)]
mod tests;
