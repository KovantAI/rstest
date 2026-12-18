//! Import-graph selection: build a reverse-import index of the project's
//! `.py` files, then BFS from the changed files to the test files that reach
//! them. Conservative by construction (over-selection is always safe).

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use anyhow::Result;

use super::{rule1_full_run, Selection};
use crate::config::ProjectConfig;

/// Map changed files to the affected test files. `strict`: any changed source
/// file whose reverse import reach contains NO test file falls back to a full run
/// instead of silently selecting nothing (dynamic-import target, unused module).
pub fn affected_tests(
    rootdir: &Path,
    project: &ProjectConfig,
    changed: &[PathBuf],
    strict: bool,
) -> Result<Selection> {
    // Rule 1: anything that isn't a Python file defeats the graph.
    if let Some(full) = rule1_full_run(changed) {
        return Ok(full);
    }
    let index = ProjectIndex::build(rootdir)?;
    select_from_index(rootdir, project, changed, strict, &index)
}

/// [`affected_tests`], but reusing `cache` for the per-file import scan so a
/// repeated call (a `--watch` reselection) re-reads only the files whose mtime
/// changed. The result is identical to a fresh build; only the cost differs.
pub fn affected_tests_cached(
    rootdir: &Path,
    project: &ProjectConfig,
    changed: &[PathBuf],
    strict: bool,
    cache: &mut CollectionCache,
) -> Result<Selection> {
    if let Some(full) = rule1_full_run(changed) {
        // The graph isn't consulted, but a .py created in this batch must still
        // reach it before the next reselection.
        cache.note_changed(rootdir, changed);
        return Ok(full);
    }
    let index = cache.index(rootdir, changed);
    select_from_index(rootdir, project, changed, strict, &index)
}

/// The reverse-BFS selection over a built index: changed files -> the test files
/// that reach them. Split out so the fresh and cached index paths share it.
fn select_from_index(
    rootdir: &Path,
    project: &ProjectConfig,
    changed: &[PathBuf],
    strict: bool,
    index: &ProjectIndex,
) -> Result<Selection> {
    let rootdir_canon = rootdir
        .canonicalize()
        .unwrap_or_else(|_| rootdir.to_path_buf());
    let mut affected: HashSet<PathBuf> = HashSet::new();
    let mut queue: VecDeque<PathBuf> = VecDeque::new();
    // A changed file that is gone (deleted, or the old side of a rename) is in
    // no reverse edge: those come from files on disk. Its importers still name
    // its dotted module, now unresolved, so link them by name instead.
    let mut ghosts: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    for c in changed {
        let canon = canonical_lossy(&rootdir.join(c));
        // Rule 2: conftest.py affects every test below its directory.
        if is_conftest(&canon) {
            add_conftest_subtree(&canon, index, &mut affected);
            continue;
        }
        if !canon.exists() {
            let importers = index.importers_of_missing(&dotted_of(&rootdir_canon, &canon));
            ghosts.insert(canon.clone(), importers);
        }
        queue.push_back(canon);
    }
    let importers_of = |f: &PathBuf| {
        index
            .reverse
            .get(f)
            .into_iter()
            .chain(ghosts.get(f))
            .flatten()
    };

    // Strict: every changed SOURCE file must provably reach a test.
    // (Tests select themselves; conftest covers its subtree by rule 2.)
    if strict {
        for file in &queue {
            if crate::collect::is_test_file(file, project) {
                continue;
            }
            let mut reach: VecDeque<&PathBuf> = VecDeque::from([file]);
            let mut seen: HashSet<&PathBuf> = HashSet::from([file]);
            let mut covered = false;
            while let Some(f) = reach.pop_front() {
                // A conftest.py importer covers the tests below it (rule 2).
                if crate::collect::is_test_file(f, project)
                    || (is_conftest(f) && conftest_subtree_has_tests(f, index, project))
                {
                    covered = true;
                    break;
                }
                for imp in importers_of(f) {
                    if seen.insert(imp) {
                        reach.push_back(imp);
                    }
                }
            }
            if !covered {
                return Ok(Selection::FullRun(format!(
                    "--changed-strict: {} reaches no tests via the import \
                     graph (dynamic import target, unused module, or deleted \
                     file) — running everything instead of risking a false skip",
                    file.strip_prefix(rootdir).unwrap_or(file).display()
                )));
            }
        }
    }

    // Reverse BFS over the import graph.
    let mut seen: HashSet<PathBuf> = queue.iter().cloned().collect();
    while let Some(file) = queue.pop_front() {
        // A conftest.py that (transitively) imports a changed module runs for
        // every test below its directory, so rule 2 applies to it too.
        if is_conftest(&file) {
            add_conftest_subtree(&file, index, &mut affected);
        }
        affected.insert(file.clone());
        for imp in importers_of(&file) {
            if seen.insert(imp.clone()) {
                queue.push_back(imp.clone());
            }
        }
    }

    let tests: Vec<PathBuf> = affected
        .into_iter()
        // is_test_file is a name-pattern match, so a DELETED test file still
        // matches; drop anything no longer on disk so pytest is never handed a
        // missing path (importers of a deleted source still exist and remain).
        .filter(|f| crate::collect::is_test_file(f, project) && f.exists())
        .collect();
    let mut tests: Vec<PathBuf> = tests
        .into_iter()
        .map(|f| f.strip_prefix(rootdir).map(PathBuf::from).unwrap_or(f))
        .collect();
    tests.sort();
    Ok(Selection::Tests(tests))
}

fn is_conftest(file: &Path) -> bool {
    file.file_name().and_then(|n| n.to_str()) == Some("conftest.py")
}

/// Rule 2: every project file below `conftest`'s directory is affected (the
/// test-file filter at the end keeps just the tests).
fn add_conftest_subtree(conftest: &Path, index: &ProjectIndex, affected: &mut HashSet<PathBuf>) {
    if let Some(dir) = conftest.parent() {
        for f in &index.files {
            if f.starts_with(dir) {
                affected.insert(f.clone());
            }
        }
    }
}

fn conftest_subtree_has_tests(
    conftest: &Path,
    index: &ProjectIndex,
    project: &ProjectConfig,
) -> bool {
    conftest.parent().is_some_and(|dir| {
        index
            .files
            .iter()
            .any(|f| f.starts_with(dir) && crate::collect::is_test_file(f, project))
    })
}

struct ProjectIndex {
    files: Vec<PathBuf>,
    /// imported file -> files importing it
    reverse: HashMap<PathBuf, Vec<PathBuf>>,
    /// imported module name that resolves to no project file -> files
    /// importing it (a deleted module's importers are only reachable here)
    unresolved: HashMap<String, Vec<PathBuf>>,
}

impl ProjectIndex {
    /// The files importing `dotted`, a module no longer on disk: every
    /// unresolved name that would have resolved to it, i.e. `dotted` itself or
    /// any dotted suffix of it (the [`Resolver`]'s suffix rule, inverted).
    fn importers_of_missing(&self, dotted: &str) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut name = dotted;
        loop {
            if let Some(importers) = self.unresolved.get(name) {
                out.extend(importers.iter().cloned());
            }
            match name.split_once('.') {
                Some((_, rest)) => name = rest,
                None => break,
            }
        }
        out
    }
}

/// All project `.py` files (canonical), pruning the same dirs as the test-file
/// walker. This is the whole-tree traversal a `--watch` reselection repeats; the
/// incremental cache below avoids re-reading their contents.
fn walk_py_files(rootdir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let walker = ignore::WalkBuilder::new(rootdir)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .filter_entry(|e| {
            let n = e.file_name().to_str().unwrap_or("");
            n != "__pycache__" && n != ".git" && !e.path().join("pyvenv.cfg").exists()
        })
        .build();
    for entry in walker.flatten() {
        if entry.file_type().is_some_and(|t| t.is_file())
            && entry.path().extension().and_then(|e| e.to_str()) == Some("py")
        {
            files.push(
                entry
                    .path()
                    .canonicalize()
                    .unwrap_or_else(|_| entry.into_path()),
            );
        }
    }
    files
}

/// The dotted module name of `file` relative to `rootdir` (canonical), e.g.
/// `pkg/sub/mod.py` -> `pkg.sub.mod`, `pkg/__init__.py` -> `pkg`.
fn dotted_of(rootdir_canon: &Path, file: &Path) -> String {
    let rel = file.strip_prefix(rootdir_canon).unwrap_or(file);
    let mut parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    if let Some(last) = parts.last_mut() {
        *last = last.trim_end_matches(".py").to_string();
    }
    if parts.last().map(String::as_str) == Some("__init__") {
        parts.pop();
    }
    parts.join(".")
}

/// Resolves an imported module name to the project files it could refer to.
/// Lookup is by suffix, so `src/` layouts and ambiguous short names resolve to
/// every candidate (over-selection is safe). Indexed by the module's LAST dotted
/// segment so a lookup scans only files sharing that leaf, not the whole project
/// — the old linear scan was O(files x imports) and dominated large reselections.
struct Resolver {
    by_leaf: HashMap<String, Vec<(String, PathBuf)>>,
}

impl Resolver {
    fn build<'a>(dotted: impl Iterator<Item = (&'a String, &'a PathBuf)>) -> Self {
        let mut by_leaf: HashMap<String, Vec<(String, PathBuf)>> = HashMap::new();
        for (d, f) in dotted {
            let leaf = d.rsplit('.').next().unwrap_or(d.as_str()).to_string();
            by_leaf
                .entry(leaf)
                .or_default()
                .push((d.clone(), f.clone()));
        }
        Self { by_leaf }
    }

    fn resolve(&self, module: &str) -> Vec<PathBuf> {
        let leaf = module.rsplit('.').next().unwrap_or(module);
        let suffix = format!(".{module}");
        self.by_leaf
            .get(leaf)
            .into_iter()
            .flatten()
            .filter(|(d, _)| d == module || d.ends_with(&suffix))
            .map(|(_, f)| f.clone())
            .collect()
    }
}

/// Read + scan `file`'s imports. `None` when unreadable (no edges, as before).
fn parse_imports(file: &Path, dotted: &str) -> Option<Vec<String>> {
    let src = std::fs::read_to_string(file).ok()?;
    let is_package = file.file_name().and_then(|n| n.to_str()) == Some("__init__.py");
    Some(imports_of(&src, dotted, is_package))
}

impl ProjectIndex {
    /// Build the reverse-import index fresh (one-shot runs: `--changed`,
    /// `since-green`, non-watch selection). Reads and parses every project `.py`.
    fn build(rootdir: &Path) -> Result<Self> {
        let files = walk_py_files(rootdir);
        let rootdir = rootdir
            .canonicalize()
            .unwrap_or_else(|_| rootdir.to_path_buf());
        let dotted: Vec<(String, PathBuf)> = files
            .iter()
            .map(|f| (dotted_of(&rootdir, f), f.clone()))
            .collect();
        let resolver = Resolver::build(dotted.iter().map(|(d, f)| (d, f)));
        let mut reverse: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
        let mut unresolved: HashMap<String, Vec<PathBuf>> = HashMap::new();
        for (importer_dotted, f) in &dotted {
            let Some(modules) = parse_imports(f, importer_dotted) else {
                continue;
            };
            let (out, missing) = resolve_out(&resolver, &modules, f);
            for target in out {
                reverse.entry(target).or_default().push(f.clone());
            }
            for module in missing {
                unresolved.entry(module).or_default().push(f.clone());
            }
        }
        Ok(Self {
            files,
            reverse,
            unresolved,
        })
    }
}

/// What a cached parse is keyed on: mtime AND size. Size catches most rewrites
/// that leave the mtime unchanged: a second save inside a coarse filesystem's
/// timestamp tick (HFS+ 1s, FAT 2s), or a tool that preserves mtimes
/// (`cp -p`, `rsync -t`).
#[derive(Clone, Copy, PartialEq, Debug)]
struct Stamp {
    mtime: Option<std::time::SystemTime>,
    len: u64,
}

/// `file`'s current [`Stamp`], or `None` if it is gone or unreadable.
fn stamp_of(file: &Path) -> Option<Stamp> {
    let meta = std::fs::metadata(file).ok()?;
    Some(Stamp {
        mtime: meta.modified().ok(),
        len: meta.len(),
    })
}

/// One cached file: its stamp, the module names it imports (the costly read +
/// scan), those names resolved to target files (the forward edges), and the
/// names that resolved to nothing (a deleted module's importers). The raw
/// names are what a rebuild reuses: resolution depends on the current file set,
/// so it is redone whenever that set moves. The resolved targets let an edit
/// patch the reverse index by removing the file's old out-edges and adding its
/// new ones, no full rebuild.
#[derive(Clone, Default)]
struct CachedFile {
    stamp: Option<Stamp>,
    modules: Vec<String>,
    out: Vec<PathBuf>,
    unresolved: Vec<String>,
}

/// A stateful import-graph index that survives across `--watch` reselections.
///
/// Cold, or when the file set moves (a file created or deleted), it does a full
/// walk + rebuild, reusing the cached parse (not the resolution) of every file
/// whose stamp is unchanged. Otherwise (the common case: content edits) it
/// skips the walk, re-reads only the files whose stamp moved, and patches their
/// forward/reverse edges in place.
///
/// It does not trust any one change set to name every edit. Each reselection
/// re-stats every cached file, so an edit the caller never reported (a
/// test-only rerun that bypassed the graph, an event dropped while a run was
/// executing) is still picked up. A stat cannot reveal a *new* file, so paths
/// seen outside a reselection are queued with [`CollectionCache::note_changed`];
/// an unknown `.py` or an existing directory among them (or in the change
/// set) forces the full rebuild. Known `.py` files that are reported are always
/// re-read: the stamp is only trusted for files nobody named.
#[derive(Default)]
pub struct CollectionCache {
    rootdir: Option<PathBuf>,
    /// canonical file -> (stamp, imported modules, resolved out-edges)
    files: HashMap<PathBuf, CachedFile>,
    /// canonical file -> dotted module name
    dotted: HashMap<PathBuf, String>,
    /// imported file -> importers (the reverse graph, maintained incrementally)
    reverse: HashMap<PathBuf, HashSet<PathBuf>>,
    /// paths reported between reselections, folded into the next one
    pending: Vec<PathBuf>,
}

impl CollectionCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue paths that changed outside a graph reselection (e.g. a test-only
    /// rerun, or events drained while a run executed) so the next
    /// [`affected_tests_cached`] call accounts for them. `paths` may be
    /// root-relative or absolute.
    pub fn note_changed(&mut self, rootdir: &Path, paths: &[PathBuf]) {
        self.pending.extend(paths.iter().map(|p| rootdir.join(p)));
    }

    /// Produce the current [`ProjectIndex`], reusing cached work. `changed` is
    /// the watcher's change set (root-relative or absolute). A full walk +
    /// rebuild runs when the file set may have moved: a cached file is gone, or
    /// `changed` / the pending queue names a `.py` file the graph doesn't know
    /// (a new import target could now be reached by an unchanged importer).
    /// Otherwise only the files whose stamp moved are re-read.
    fn index(&mut self, rootdir: &Path, changed: &[PathBuf]) -> ProjectIndex {
        let rootdir_canon = rootdir
            .canonicalize()
            .unwrap_or_else(|_| rootdir.to_path_buf());
        // A different root (or first call) invalidates everything.
        if self.rootdir.as_deref() != Some(rootdir_canon.as_path()) {
            self.rootdir = Some(rootdir_canon.clone());
            self.files.clear();
            self.dotted.clear();
            self.reverse.clear();
        }
        let reported: Vec<PathBuf> = std::mem::take(&mut self.pending)
            .into_iter()
            .chain(changed.iter().map(|c| rootdir.join(c)))
            .collect();

        // Cold start: no cache yet, so a full walk+build is unavoidable.
        if self.files.is_empty() {
            let present = walk_py_files(rootdir);
            self.rebuild(&rootdir_canon, &present);
            return self.materialize();
        }

        // Known .py files the caller named are re-read even if their stamp
        // matches: a same-size rewrite inside one timestamp tick (or under
        // `cp -p` / `rsync -t`) is invisible to the stamp, not to the watcher.
        let mut forced: HashSet<PathBuf> = HashSet::new();
        // A reported .py the graph doesn't know is a create (or a delete of a
        // file it never indexed). A reported directory may have brought in .py
        // files that never got events of their own (a `mv` or `cp -r` of a
        // package reports only the directory). Either moves the file set, but
        // only for paths the walk would index: a hidden path (`.tox/`, an Emacs
        // `.#lock.py`), a virtualenv, or a directory with no unknown .py
        // (`htmlcov/`, an existing package) can't change the graph, and
        // rebuilding for them would cost those setups the fast path.
        let mut structural = false;
        for p in &reported {
            let c = canonical_lossy(p);
            if !walk_would_index(&rootdir_canon, &c) {
                continue;
            }
            if c.is_dir() {
                structural |= walk_py_files(&c)
                    .iter()
                    .any(|f| !self.files.contains_key(f));
            } else if c.extension().and_then(|e| e.to_str()) == Some("py") {
                if self.files.contains_key(&c) {
                    // Known: re-read it. If it was deleted, the sweep below
                    // finds it gone and rebuilds.
                    forced.insert(c);
                } else {
                    structural = true;
                }
            }
        }
        // Re-stat every cached file: a vanished one is a delete, a moved stamp
        // an edit, whether or not anyone reported it.
        let mut edits: HashSet<PathBuf> = forced.clone();
        if !structural {
            for (f, cached) in &self.files {
                match stamp_of(f) {
                    None => {
                        structural = true;
                        break;
                    }
                    Some(now) if cached.stamp != Some(now) => {
                        edits.insert(f.clone());
                    }
                    Some(_) => {}
                }
            }
        }

        if structural {
            // File set moved: rebuild the whole graph, reusing the cached parse
            // of every unforced file whose stamp is unchanged.
            let present = walk_py_files(rootdir);
            self.rebuild_forcing(&rootdir_canon, &present, &forced);
        } else {
            // Edit-only cycle: re-read and re-edge just the changed files, no walk.
            // The file set is unchanged, so one resolver serves the whole batch
            // (building it per file made a mass rewrite O(edits x files)).
            if !edits.is_empty() {
                let resolver = self.resolver();
                for f in &edits {
                    self.repatch_file(&rootdir_canon, f, &resolver);
                }
            }
        }
        self.materialize()
    }

    /// Full rebuild over `files`, reusing each unchanged file's cached import
    /// scan but re-resolving every file against the new file set: a created file
    /// can be the target of an unchanged importer, a deleted one no longer is.
    fn rebuild(&mut self, rootdir_canon: &Path, files: &[PathBuf]) {
        self.rebuild_forcing(rootdir_canon, files, &HashSet::new());
    }

    /// [`Self::rebuild`], but re-reading every file in `forced` regardless of
    /// its stamp.
    fn rebuild_forcing(
        &mut self,
        rootdir_canon: &Path,
        files: &[PathBuf],
        forced: &HashSet<PathBuf>,
    ) {
        // Refresh dotted names for the current file set.
        self.dotted = files
            .iter()
            .map(|f| (f.clone(), dotted_of(rootdir_canon, f)))
            .collect();
        let resolver = Resolver::build(self.dotted.iter().map(|(f, d)| (d, f)));
        let mut fresh: HashMap<PathBuf, CachedFile> = HashMap::with_capacity(files.len());
        for f in files {
            let now = stamp_of(f);
            // Reuse the cached import scan when the stamp is unchanged.
            let modules = match self.files.remove(f) {
                Some(prev) if prev.stamp == now && now.is_some() && !forced.contains(f) => {
                    prev.modules
                }
                _ => {
                    let dotted = self.dotted.get(f).cloned().unwrap_or_default();
                    parse_imports(f, &dotted).unwrap_or_default()
                }
            };
            let (out, unresolved) = resolve_out(&resolver, &modules, f);
            fresh.insert(
                f.clone(),
                CachedFile {
                    stamp: now,
                    modules,
                    out,
                    unresolved,
                },
            );
        }
        self.files = fresh;
        self.rebuild_reverse();
    }

    /// A [`Resolver`] over the cache's current file set.
    fn resolver(&self) -> Resolver {
        Resolver::build(self.dotted.iter().map(|(f, d)| (d, f)))
    }

    /// Re-read one file and patch its forward/reverse edges in place, resolving
    /// against `resolver` (built for the current file set). Used on the
    /// edit-only fast path (file set unchanged), so no other file is touched.
    fn repatch_file(&mut self, rootdir_canon: &Path, file: &Path, resolver: &Resolver) {
        // Stamp BEFORE reading: a save racing the read then leaves the stored
        // stamp older than the file, so the next sweep re-reads it. Stamping
        // after would pair the new stamp with the old imports for good.
        let stamp = stamp_of(file);
        // Remove the file's old out-edges from the reverse graph.
        if let Some(prev) = self.files.get(file) {
            for target in &prev.out {
                if let Some(importers) = self.reverse.get_mut(target) {
                    importers.remove(file);
                }
            }
        }
        // Recompute its out-edges against the current file set.
        let dotted = self
            .dotted
            .entry(file.to_path_buf())
            .or_insert_with(|| dotted_of(rootdir_canon, file))
            .clone();
        let modules = parse_imports(file, &dotted).unwrap_or_default();
        let (out, unresolved) = resolve_out(resolver, &modules, file);
        for target in &out {
            self.reverse
                .entry(target.clone())
                .or_default()
                .insert(file.to_path_buf());
        }
        self.files.insert(
            file.to_path_buf(),
            CachedFile {
                stamp,
                modules,
                out,
                unresolved,
            },
        );
    }

    /// Rebuild the reverse graph from every file's cached out-edges.
    fn rebuild_reverse(&mut self) {
        let mut reverse: HashMap<PathBuf, HashSet<PathBuf>> = HashMap::new();
        for (f, cached) in &self.files {
            for target in &cached.out {
                reverse.entry(target.clone()).or_default().insert(f.clone());
            }
        }
        self.reverse = reverse;
    }

    /// Snapshot the cache as a plain [`ProjectIndex`] for the BFS.
    fn materialize(&self) -> ProjectIndex {
        let reverse = self
            .reverse
            .iter()
            .map(|(t, importers)| (t.clone(), importers.iter().cloned().collect()))
            .collect();
        let mut unresolved: HashMap<String, Vec<PathBuf>> = HashMap::new();
        for (f, cached) in &self.files {
            for module in &cached.unresolved {
                unresolved
                    .entry(module.clone())
                    .or_default()
                    .push(f.clone());
            }
        }
        ProjectIndex {
            files: self.files.keys().cloned().collect(),
            reverse,
            unresolved,
        }
    }
}

/// `path` canonicalized; for a path that no longer exists, its parent
/// canonicalized plus its file name (so a delete still compares equal to the
/// canonical key it was cached under), else `path` as given.
fn canonical_lossy(path: &Path) -> PathBuf {
    if let Ok(c) = path.canonicalize() {
        return c;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => parent
            .canonicalize()
            .map(|p| p.join(name))
            .unwrap_or_else(|_| path.to_path_buf()),
        _ => path.to_path_buf(),
    }
}

/// Whether [`walk_py_files`] from `rootdir_canon` could reach `path`
/// (canonical): inside the root, no hidden or `__pycache__` component (the
/// walker skips hidden entries by default), and not in or under a virtualenv
/// (a directory holding `pyvenv.cfg`).
fn walk_would_index(rootdir_canon: &Path, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(rootdir_canon) else {
        return false;
    };
    let hidden = rel.components().any(|c| {
        let n = c.as_os_str().to_string_lossy();
        n.starts_with('.') || n == "__pycache__"
    });
    if hidden {
        return false;
    }
    // Every directory from just below the root down to `path` itself (when it
    // is a directory) must not be a virtualenv.
    let mut dir = if path.is_dir() {
        Some(path)
    } else {
        path.parent()
    };
    while let Some(d) = dir {
        if d == rootdir_canon || !d.starts_with(rootdir_canon) {
            break;
        }
        if d.join("pyvenv.cfg").exists() {
            return false;
        }
        dir = d.parent();
    }
    true
}

/// The forward import closure of each of `roots` (test files, paths relative to
/// the CWD or absolute): every project `.py` under `rootdir` it transitively
/// imports, plus the `__init__.py` of every package on the way (Python runs a
/// package's `__init__` before any submodule, so `import pkg.sub` executes
/// `pkg/__init__.py` with no edge naming it). Keyed by the root as given;
/// values are canonical paths, sorted, the root itself excluded. Suffix
/// resolution over-approximates, which only ever adds files: callers use the
/// closure to decide what can invalidate a cached result.
pub fn import_closures(rootdir: &Path, roots: &[PathBuf]) -> HashMap<PathBuf, Vec<PathBuf>> {
    let Ok(index) = ProjectIndex::build(rootdir) else {
        return HashMap::new();
    };
    let mut forward: HashMap<&Path, Vec<&Path>> = HashMap::new();
    for (target, importers) in &index.reverse {
        for imp in importers {
            forward
                .entry(imp.as_path())
                .or_default()
                .push(target.as_path());
        }
    }
    let root_canon = canonical_lossy(rootdir);
    roots
        .iter()
        .map(|root| {
            let start = canonical_lossy(root);
            let mut seen: HashSet<PathBuf> = HashSet::from([start.clone()]);
            let mut queue: VecDeque<PathBuf> = VecDeque::from([start.clone()]);
            while let Some(file) = queue.pop_front() {
                let edges = forward.get(file.as_path()).into_iter().flatten();
                let inits = file
                    .ancestors()
                    .skip(1)
                    .take_while(|d| d.starts_with(&root_canon))
                    .map(|d| d.join("__init__.py"))
                    .filter(|p| p.is_file());
                let next: Vec<PathBuf> = edges.map(|p| p.to_path_buf()).chain(inits).collect();
                for n in next {
                    if seen.insert(n.clone()) {
                        queue.push_back(n);
                    }
                }
            }
            seen.remove(&start);
            let mut deps: Vec<PathBuf> = seen.into_iter().collect();
            deps.sort();
            (root.clone(), deps)
        })
        .collect()
}

/// `file`'s imported `modules` resolved to project files, minus self-edges,
/// plus the modules that resolved to no file at all (stdlib, third-party, or
/// a project module that has since been deleted).
fn resolve_out(
    resolver: &Resolver,
    modules: &[String],
    file: &Path,
) -> (Vec<PathBuf>, Vec<String>) {
    let mut out = Vec::new();
    let mut unresolved = Vec::new();
    for m in modules {
        let targets = resolver.resolve(m);
        if targets.is_empty() {
            unresolved.push(m.clone());
        }
        out.extend(targets.into_iter().filter(|t| t != file));
    }
    (out, unresolved)
}

/// Modules imported by `src`. Includes indented (function-local /
/// conditional) imports - extra edges only ever widen the selection.
/// `importer_dotted` is the importing file's module name and `is_package`
/// whether it is a package `__init__.py` (its dotted name is the package
/// itself, so a relative import resolves one level lower than a module's).
/// Every parent package of an imported module is a candidate too:
/// `import q.mod` also executes `q/__init__.py`.
pub(crate) fn imports_of(src: &str, importer_dotted: &str, is_package: bool) -> Vec<String> {
    let mut modules = Vec::new();
    let mut lines = src.lines();
    while let Some(line) = lines.next() {
        let t = line.trim_start();
        if !(t.starts_with("import ") || t.starts_with("from ")) {
            continue;
        }
        let stmt = logical_import(t, &mut lines);
        if let Some(rest) = stmt.strip_prefix("import ") {
            for part in rest.split(',') {
                let m = part.split_whitespace().next().unwrap_or("");
                if !m.is_empty() {
                    push_with_parents(&mut modules, m);
                }
            }
        } else if let Some(rest) = stmt.strip_prefix("from ") {
            let Some((module_part, names)) = rest.split_once(" import ") else {
                continue;
            };
            let module_part = module_part.trim();
            let level = module_part.chars().take_while(|&c| c == '.').count();
            let named = &module_part[level..];
            let base = if level > 0 {
                // Relative: resolve against the importer's package, which for
                // an `__init__.py` is its own dotted name.
                let mut pkg: Vec<&str> = importer_dotted.split('.').collect();
                for _ in 0..level - usize::from(is_package) {
                    pkg.pop();
                }
                let mut base = pkg.join(".");
                if !named.is_empty() {
                    if !base.is_empty() {
                        base.push('.');
                    }
                    base.push_str(named);
                }
                base
            } else {
                named.to_string()
            };
            if base.is_empty() {
                continue;
            }
            push_with_parents(&mut modules, &base);
            // `from pkg import x` may import the submodule pkg.x: add a
            // candidate per imported name (misses just don't resolve).
            for name in names.trim().trim_start_matches('(').split(',') {
                let n = name
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_end_matches(')');
                if !n.is_empty() && n != "*" {
                    modules.push(format!("{base}.{n}"));
                }
            }
        }
    }
    let mut seen = HashSet::new();
    modules.retain(|m| seen.insert(m.clone()));
    modules
}

/// The import statement starting at `first`, with its comment dropped and any
/// continuation joined on: backslash-continued lines, and a parenthesized
/// `from x import (` name list up to its closing paren. Import statements
/// hold no string literals, so `#` always starts a comment.
fn logical_import<'a>(first: &str, rest: &mut impl Iterator<Item = &'a str>) -> String {
    fn code(line: &str) -> &str {
        line.split('#').next().unwrap_or("").trim_end()
    }
    let mut stmt = code(first).to_string();
    loop {
        if let Some(head) = stmt.strip_suffix('\\') {
            stmt = head.to_string();
        } else if !(stmt.starts_with("from ") && stmt.contains('(') && !stmt.contains(')')) {
            return stmt;
        }
        let Some(next) = rest.next() else {
            return stmt;
        };
        stmt.push(' ');
        stmt.push_str(code(next).trim_start());
    }
}

/// Push `module` and each of its parent packages (`a.b.c` -> `a`, `a.b`,
/// `a.b.c`): importing a submodule runs every enclosing `__init__.py`.
fn push_with_parents(modules: &mut Vec<String>, module: &str) {
    for (i, _) in module.match_indices('.') {
        modules.push(module[..i].to_string());
    }
    modules.push(module.to_string());
}

#[cfg(test)]
mod tests;
