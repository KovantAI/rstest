//! What a finished run leaves for the next one ([`record`]): the green set, the
//! test files' hashes and import closures, and the inputs its tests read.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::{
    read_outcomes, test_file_of, ConfigState, ModuleHash, Outcomes, RecordedInputs, FILE, SCHEMA,
};
use crate::cache;
use crate::cache::current_sha256;
use crate::select::ModuleKey;

/// Persist the green set + per-test-file hashes + per-nodeid def lines + config
/// fingerprint after a run. Best-effort: a cache-write failure never fails the
/// run. `lines` maps green nodeids to their source def line (restores a cached
/// entry's line next run); nodeids without a known line are simply absent.
///
/// `ran` holds the nodeids this run executed. A green test from the previous
/// record that this run did not execute (a subset run: a path, `-k`, a run
/// from a subdirectory) stays recorded, with the hash its test file was
/// recorded under, provided the config fingerprint is unchanged and that file
/// was not seen with different content this run. The store is shared by every
/// run in the rootdir, so a subset run must not erase the rest of the suite.
///
/// `python` runs the module-level hashing helper; `None` hashes every
/// import-closure file whole.
pub fn record(
    scope: &Path,
    config: &ConfigState,
    green: HashSet<String>,
    lines: HashMap<String, u64>,
    ran: &HashSet<String>,
    python: Option<&Path>,
    seen: &crate::reporting::report::SeenInputs,
) {
    let index = crate::select::load_coverage_index().unwrap_or_default();
    record_with_index(scope, config, green, lines, ran, python, seen, &index);
}

/// [`record`] against a given coverage index.
#[allow(clippy::too_many_arguments)]
fn record_with_index(
    scope: &Path,
    config: &ConfigState,
    mut green: HashSet<String>,
    mut lines: HashMap<String, u64>,
    ran: &HashSet<String>,
    python: Option<&Path>,
    seen: &crate::reporting::report::SeenInputs,
    index: &crate::select::CoverageIndex,
) {
    let mut test_file_hashes = test_file_hashes(&green);
    let prev_store = read_outcomes(scope);
    if let Some(prev) = prev_store.as_ref().filter(|o| o.config_fp == config.fp) {
        let prev_deps = prev.test_imports.values().flatten().map(String::as_str);
        let prev_now = closure_hashes(python, prev_deps, &prev.import_keep, &prev.import_hashes);
        for id in prev.green.iter().cloned() {
            if ran.contains(&id) || green.contains(&id) {
                continue;
            }
            let tf = test_file_of(&id);
            let Some(old) = prev.test_file_hashes.get(tf) else {
                continue;
            };
            if !cache::resolve(tf).exists() {
                continue; // the test file is gone
            }
            match test_file_hashes.get(tf) {
                Some(now) if now != old => continue, // its file changed
                Some(_) => {}
                None => {
                    test_file_hashes.insert(tf.to_string(), old.clone());
                }
            }
            // Its import closure must be unchanged too: the closure is
            // re-hashed below, so carrying a test whose import changed while
            // it didn't run would vouch for code it never ran against.
            let closure_unchanged = prev.test_imports.get(tf).is_some_and(|deps| {
                deps.iter().all(|d| {
                    let now = prev_now.get(d.as_str()).cloned().flatten();
                    now.is_some() && now.as_ref() == prev.import_hashes.get(d)
                })
            });
            if !closure_unchanged {
                continue;
            }
            if let Some(l) = prev.test_lines.get(&id) {
                lines.entry(id.clone()).or_insert(*l);
            }
            green.insert(id);
        }
    }
    let Closures {
        hashes: import_hashes,
        imports: test_imports,
        keep: import_keep,
    } = test_import_closures(
        test_file_hashes.keys(),
        python,
        &index.shared_lines,
        prev_store.as_ref(),
    );
    let inputs = next_inputs(
        prev_store.as_ref().and_then(|o| o.inputs.as_ref()),
        seen,
        &green,
        ran,
    );
    let mut doc = Outcomes {
        inputs,
        meta_hashes: config.meta.clone(),
        schema: SCHEMA,
        config_fp: config.fp.clone(),
        green,
        test_file_hashes,
        test_lines: lines,
        test_named_hashes: config.test_named.clone(),
        import_hashes,
        test_imports,
        import_keep,
        index_cov_args: config.index_cov_args.clone(),
        index_cov_cwd: config.index_cov_cwd.clone(),
    };
    let path = cache::file_in(scope, FILE);
    // A save that landed mid-run (common under --watch): the run tested the
    // old content, but the hashes above, and covtool's index, are of the new
    // one, so storing them would skip the edited test next run with a stale
    // green. Drop the record instead; the next run skips nothing and records
    // afresh.
    //
    // A non-Python file (a template coverage measures) can't be imported, so
    // only the tests that executed it are in doubt: forget those and keep the
    // rest. A suite that touches its own template on every run would otherwise
    // never have a record. An edit that lands in the file also changes the
    // tracked-file hashes, which were taken at the start of the run.
    if let Some(start) = config.started {
        let saved = |f: &String| saved_since(&cache::resolve(f), start);
        let (python_files, others): (Vec<_>, Vec<_>) =
            index.files.iter().partition(|(f, _)| f.ends_with(".py"));
        let mut vouched = doc
            .test_file_hashes
            .keys()
            .chain(doc.import_hashes.keys())
            .chain(python_files.into_iter().map(|(f, _)| f));
        if vouched.any(saved) {
            let _ = std::fs::remove_file(&path);
            return;
        }
        for (_, entry) in others.into_iter().filter(|(f, _)| saved(f)) {
            for id in entry.lines.values().flatten() {
                doc.green.remove(id);
            }
        }
    }
    let _ = cache::store_versioned(&path, &doc);
}

/// Whether `path` exists and was written at or after `since`: the inode
/// change time on Unix (which `mv` and `cp -p` move forward too), the NTFS
/// ChangeTime on Windows, else mtime. Not mtime where avoidable: `touch -d`,
/// `os.utime` or an unpacked archive can date it into the future, which would
/// drop every record until the clock caught up. The change time can't be set
/// that way: any such touch moves it to now.
pub(crate) fn saved_since(path: &Path, since: std::time::SystemTime) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    let stamp = {
        use std::os::unix::fs::MetadataExt;
        u64::try_from(meta.ctime()).ok().and_then(|s| {
            std::time::UNIX_EPOCH.checked_add(std::time::Duration::new(
                s,
                u32::try_from(meta.ctime_nsec()).unwrap_or(0),
            ))
        })
    };
    #[cfg(windows)]
    let stamp = ntfs_change_time(path).or_else(|| meta.modified().ok());
    #[cfg(not(any(unix, windows)))]
    let stamp = meta.modified().ok();
    stamp.is_some_and(|t| t >= since)
}

/// The file's ChangeTime (last data or metadata change), as a `SystemTime`.
#[cfg(windows)]
fn ntfs_change_time(path: &Path) -> Option<std::time::SystemTime> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileBasicInfo, GetFileInformationByHandleEx, FILE_BASIC_INFO,
    };
    let f = std::fs::File::open(path).ok()?;
    // SAFETY: a zeroed FILE_BASIC_INFO is valid; the handle is open for the
    // call and the buffer size matches the struct.
    let mut info: FILE_BASIC_INFO = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        GetFileInformationByHandleEx(
            f.as_raw_handle() as _,
            FileBasicInfo,
            (&raw mut info).cast(),
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        )
    };
    (ok != 0).then_some(())?;
    filetime_to_system(info.ChangeTime)
}

/// A FILETIME (100ns ticks since 1601-01-01 UTC) as a `SystemTime`.
#[cfg(any(windows, test))]
fn filetime_to_system(ticks: i64) -> Option<std::time::SystemTime> {
    const UNIX_EPOCH_TICKS: i64 = 116_444_736_000_000_000;
    let since_epoch = u64::try_from(ticks.checked_sub(UNIX_EPOCH_TICKS)?).ok()?;
    std::time::UNIX_EPOCH.checked_add(std::time::Duration::from_nanos(
        since_epoch.checked_mul(100)?,
    ))
}

/// The [`RecordedInputs`] to store: this run's observations (`seen`, absolute
/// paths, placed against the project root) added to the previous record's.
/// With no previous record, this run's alone are trusted only when every
/// green test ran in it: a cached test read nothing this run. Spawners are
/// kept while green (a failing one re-runs anyway, and records itself again
/// when it passes).
fn next_inputs(
    prev: Option<&RecordedInputs>,
    seen: &crate::reporting::report::SeenInputs,
    green: &HashSet<String>,
    ran: &HashSet<String>,
) -> Option<RecordedInputs> {
    let mut out = match prev {
        Some(p) => p.clone(),
        None if green.iter().all(|id| ran.contains(id)) => RecordedInputs::default(),
        None => return None,
    };
    // The worker reports `os.path.realpath` paths (`D:\a`): drop the `\\?\`
    // prefix Windows' canonicalize adds, or no read strips the root.
    let root = cache::base_dir();
    let root = crate::text::strip_verbatim(root.canonicalize().unwrap_or(root));
    let rel = |abs: &String| {
        Path::new(abs)
            .strip_prefix(&root)
            .ok()
            .map(|r| r.to_string_lossy().replace('\\', "/"))
    };
    out.reads.extend(seen.reads.iter().filter_map(rel));
    out.dirs.extend(seen.dirs.iter().filter_map(rel));
    out.spawners.extend(seen.spawners.iter().cloned());
    out.spawners.retain(|id| green.contains(id));
    out.spawned_outside |= seen.spawned_outside;
    Some(out)
}

/// Each test file's import closure ([`crate::select::import_closures`] over
/// the rootdir), keyed and listed as rootdir-relative paths like the test file
/// hashes, plus one content hash per distinct file. This is what catches
/// import-time code: a module-level constant runs while the test module is
/// imported, under coverage's empty context, so no test owns those lines in
/// the index and editing them moves no hash the index ties to a test. A
/// closure file that can't be hashed gets no entry, so its importers are not
/// skippable next run.
///
/// A file coverage measured (it has `shared` lines) is hashed at module level
/// through the `modhash` helper, keeping the bodies that ran outside a test's
/// call phase; the third map names them. Others are hashed whole.
fn test_import_closures<'a>(
    test_files: impl Iterator<Item = &'a String>,
    python: Option<&Path>,
    shared: &HashMap<String, Vec<u32>>,
    prev: Option<&Outcomes>,
) -> Closures {
    let by_path: HashMap<PathBuf, String> = test_files
        .map(|tf| (cache::resolve(tf), tf.clone()))
        .collect();
    if by_path.is_empty() {
        return Closures::default();
    }
    let root = cache::base_dir();
    let root_canon = root.canonicalize().unwrap_or_else(|_| root.clone());
    let rel = |p: &Path| {
        p.strip_prefix(&root_canon)
            .unwrap_or(p)
            .to_string_lossy()
            .replace('\\', "/")
    };
    // A conftest's fixtures serve every test below it and may call into any
    // module the conftest imports, while coverage credits a shared fixture's
    // lines to the first test only: each test file's closure takes in the
    // closures of the conftests above it. (The conftests themselves fold into
    // the config fingerprint.)
    let conftests_of = |abs: &Path| -> Vec<PathBuf> {
        abs.ancestors()
            .skip(1)
            .take_while(|d| d.starts_with(&root))
            .map(|d| d.join("conftest.py"))
            .filter(|p| p.is_file())
            .collect()
    };
    let conftests: HashMap<PathBuf, Vec<PathBuf>> = by_path
        .keys()
        .map(|abs| (abs.clone(), conftests_of(abs)))
        .collect();
    let roots: Vec<PathBuf> = by_path
        .keys()
        .cloned()
        .chain(conftests.values().flatten().cloned())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let graph = crate::select::import_closures(&root, &roots);
    let mut closures: HashMap<String, Vec<String>> = HashMap::new();
    for (abs, tf) in &by_path {
        let mut deps: Vec<String> = std::iter::once(abs)
            .chain(&conftests[abs])
            .filter_map(|r| graph.get(r))
            .flatten()
            .map(|d| rel(d))
            .collect();
        deps.sort();
        deps.dedup();
        if graph.contains_key(abs) {
            closures.insert(tf.clone(), deps);
        }
    }
    let all: HashSet<&String> = closures.values().flatten().collect();
    let mut hashes: HashMap<String, String> = HashMap::new();
    let mut keep: HashMap<String, ModuleHash> = HashMap::new();
    // Measured files: reuse the previous record's module-level hash while the
    // file and its shared lines are unchanged; ask the helper for the rest.
    let mut asks: HashMap<String, Hashing> = HashMap::new();
    let mut fresh: HashMap<String, (String, String)> = HashMap::new();
    for d in &all {
        let (Some(lines), Some(file)) = (shared.get(*d), current_sha256(&cache::resolve(d))) else {
            continue;
        };
        let digest = lines_digest(lines);
        let reused = prev.and_then(|p| reusable(p, d, &file, &digest));
        match reused {
            Some((h, m)) => {
                hashes.insert((*d).clone(), h);
                keep.insert((*d).clone(), m);
            }
            None => {
                // Keep what the last record kept too: a run that set up fewer
                // fixtures (most tests cached) sees fewer shared lines, and a
                // fixture body dropped from the hash would stop guarding the
                // tests that share what it built without covering it.
                // ponytail: kept names only grow (until renamed or deleted);
                // reset on a full run if the coarser hash costs hits.
                let was = prev
                    .and_then(|p| p.import_keep.get(*d))
                    .map(|m| m.keep.clone())
                    .unwrap_or_default();
                asks.insert((*d).clone(), Hashing::Lines(lines.clone(), was));
                fresh.insert((*d).clone(), (file, digest));
            }
        }
    }
    let module = python.map_or_else(HashMap::new, |py| module_hashes(py, &asks));
    for (d, m) in module {
        if let Some((file, lines)) = fresh.remove(&d) {
            hashes.insert(d.clone(), m.hash);
            keep.insert(
                d,
                ModuleHash {
                    keep: m.keep,
                    file,
                    lines,
                },
            );
        }
    }
    for d in all {
        if !hashes.contains_key(d) {
            if let Some(h) = current_sha256(&cache::resolve(d)) {
                hashes.insert(d.clone(), h);
            }
        }
    }
    Closures {
        hashes,
        imports: closures,
        keep,
    }
}

/// What [`test_import_closures`] records (the `import_*` / `test_imports`
/// fields of [`Outcomes`]).
#[derive(Default)]
struct Closures {
    /// Closure file -> its hash (module-level, or whole when not in `keep`).
    hashes: HashMap<String, String>,
    /// Test file -> its import closure.
    imports: HashMap<String, Vec<String>>,
    /// Closure file hashed at module level -> how (see [`ModuleHash`]).
    keep: HashMap<String, ModuleHash>,
}

/// The previous record's module-level hash of `file` and how it was taken,
/// when the file (`whole`, its whole-file hash) and its shared lines
/// (`digest`) are both what they were then.
fn reusable(
    prev: &Outcomes,
    file: &str,
    whole: &str,
    digest: &str,
) -> Option<(String, ModuleHash)> {
    let m = prev.import_keep.get(file)?;
    (m.file == whole && m.lines == digest).then_some(())?;
    Some((prev.import_hashes.get(file)?.clone(), m.clone()))
}

/// A short, order-stable digest of a file's shared lines.
fn lines_digest(lines: &[u32]) -> String {
    let mut sorted = lines.to_vec();
    sorted.sort_unstable();
    let joined: Vec<String> = sorted.iter().map(u32::to_string).collect();
    crate::text::hex_encode(&Sha256::digest(joined.join(",").as_bytes()))
}

/// What the `modhash` helper is asked for one file.
pub(super) enum Hashing {
    /// Recording: keep the bodies of functions holding these lines, and of
    /// these previously kept functions.
    Lines(Vec<u32>, Vec<String>),
    /// Checking: keep the bodies of these recorded functions.
    Keep(Vec<String>),
}

/// Module-level hashes of `files` (rootdir-relative) from the `modhash` helper
/// run under `python`: file -> its [`ModuleKey`] (the hash, the functions whose
/// bodies it kept, and every other body's span and hash). A file
/// the helper could not hash is absent; any failure of the helper itself
/// leaves the whole map empty.
pub(super) fn module_hashes(
    python: &Path,
    files: &HashMap<String, Hashing>,
) -> HashMap<String, ModuleKey> {
    if files.is_empty() {
        return HashMap::new();
    }
    let files: serde_json::Map<String, serde_json::Value> = files
        .iter()
        .map(|(f, h)| {
            let spec = match h {
                Hashing::Lines(l, k) => serde_json::json!({ "lines": l, "keep": k }),
                Hashing::Keep(k) => serde_json::json!({ "keep": k }),
            };
            (f.clone(), spec)
        })
        .collect();
    let request = serde_json::json!({ "root": cache::base_dir(), "files": files });
    ask_modhash(python, &request).unwrap_or_default()
}

/// One request to the `modhash` helper (`rstest_worker/modhash.py`) run under
/// `python`; `None` when it can't run or its answer doesn't parse.
pub(crate) fn ask_modhash<T: serde::de::DeserializeOwned>(
    python: &Path,
    request: &serde_json::Value,
) -> Option<T> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut cmd = Command::new(python);
    cmd.args(["-m", "rstest_worker.modhash"])
        .env("PYTHONPATH", crate::scheduling::worker::worker_pythonpath())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    crate::scheduling::worker::scrub_secrets(&mut cmd);
    let mut child = cmd.spawn().ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(request.to_string().as_bytes());
    }
    let out = child.wait_with_output().ok()?;
    serde_json::from_slice(&out.stdout).ok()
}

/// The current hash of each closure file in `deps`, taken the way it was
/// recorded: at module level for a file in `keep`, whole otherwise. A file
/// whose whole-file hash still matches the record keeps its recorded
/// module-level hash (`recorded`); only changed ones go to the helper, with
/// the recorded kept bodies. `None`: it can't be hashed now (deleted,
/// unparseable, or no helper), so its importers must run.
pub(super) fn closure_hashes<'a>(
    python: Option<&Path>,
    deps: impl Iterator<Item = &'a str>,
    keep: &HashMap<String, ModuleHash>,
    recorded: &HashMap<String, String>,
) -> HashMap<&'a str, Option<String>> {
    let deps: HashSet<&str> = deps.collect();
    let mut now: HashMap<&'a str, Option<String>> = HashMap::new();
    let mut asks: HashMap<String, Hashing> = HashMap::new();
    for d in deps {
        let whole = current_sha256(&cache::resolve(d));
        match keep.get(d) {
            None => {
                now.insert(d, whole);
            }
            Some(m) if whole.as_deref() == Some(m.file.as_str()) => {
                now.insert(d, recorded.get(d).cloned());
            }
            Some(_) if whole.is_none() => {
                now.insert(d, None);
            }
            Some(m) => {
                asks.insert(d.to_string(), Hashing::Keep(m.keep.clone()));
                now.insert(d, None);
            }
        }
    }
    let module = python.map_or_else(HashMap::new, |py| module_hashes(py, &asks));
    for (d, slot) in now.iter_mut() {
        if let Some(m) = module.get(*d) {
            *slot = Some(m.hash.clone());
        }
    }
    now
}

/// Hash the source file of every green nodeid's test file, once per distinct
/// file. The nodeid's path is relative to the rootdir (as pytest makes it), so
/// it resolves there, not against the cwd. Unreadable files are simply omitted
/// (a test whose file can't be hashed won't be skippable next run).
fn test_file_hashes(green: &HashSet<String>) -> HashMap<String, String> {
    let mut files: HashMap<String, String> = HashMap::new();
    for id in green {
        let tf = test_file_of(id);
        if !files.contains_key(tf) {
            if let Some(h) = current_sha256(&cache::resolve(tf)) {
                files.insert(tf.to_string(), h);
            }
        }
    }
    files
}

#[cfg(test)]
mod tests;
