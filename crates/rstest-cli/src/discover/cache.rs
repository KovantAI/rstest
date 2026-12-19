//! On-disk probe cache: positive probes persisted keyed on interpreter path
//! plus (mtime, size) fingerprint, so repeat discovery skips subprocesses.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};

use super::probe::Probe;

/// (mtime seconds, size bytes) — the pair that gates a cache hit. mtime alone
/// is a 1-second-resolution clock that an in-place rewrite or a mtime-preserving
/// restore (`cp -p`, `touch -r`, tar/rsync `--times`, reinstalling the same
/// version) leaves untouched; a genuinely different interpreter binary almost
/// always differs in size, so the pair catches the swap mtime would miss.
pub(super) fn file_fingerprint(p: &Path) -> Option<(u64, u64)> {
    let md = std::fs::metadata(p).ok()?;
    let mtime = md
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    Some((mtime, md.len()))
}

/// On-disk probe cache. The filename carries a schema version so a format
/// change starts a fresh file rather than mis-parsing an old one.
#[derive(Default, Serialize, Deserialize)]
pub(super) struct DiskCache {
    pub(super) entries: HashMap<String, CacheEntry>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct CacheEntry {
    pub(super) mtime: u64,
    /// Interpreter file size in bytes. `#[serde(default)]` keeps old v1 files
    /// readable: a pre-size entry loads as 0, never matches a real file's size,
    /// so it misses and re-probes rather than serving a stale binary.
    #[serde(default)]
    pub(super) size: u64,
    pub(super) probe: Probe,
}

/// `<cache dir>/rstest/interp-probes-v1.json`, or None if no cache dir is
/// resolvable (probing simply isn't persisted then).
fn cache_path() -> Option<PathBuf> {
    let base = if let Some(d) = std::env::var_os("RSTEST_CACHE_DIR") {
        PathBuf::from(d)
    } else if cfg!(windows) {
        PathBuf::from(std::env::var_os("LOCALAPPDATA")?)
    } else {
        std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?
    };
    Some(base.join("rstest").join("interp-probes-v1.json"))
}

/// The process-wide cache, loaded from disk on first use.
fn disk() -> &'static Mutex<DiskCache> {
    static D: OnceLock<Mutex<DiskCache>> = OnceLock::new();
    D.get_or_init(|| {
        let loaded = cache_path()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| read_cache(&b));
        Mutex::new(loaded.unwrap_or_default())
    })
}

pub(super) fn disk_cache_get(candidate: &Path, mtime: u64, size: u64) -> Option<Probe> {
    let key = candidate.to_string_lossy().into_owned();
    let d = super::lock(disk());
    let e = d.entries.get(&key)?;
    (e.mtime == mtime && e.size == size).then(|| e.probe.clone())
}

pub(super) fn disk_cache_put(candidate: &Path, mtime: u64, size: u64, probe: &Probe) {
    let key = candidate.to_string_lossy().into_owned();
    let entry = CacheEntry {
        mtime,
        size,
        probe: probe.clone(),
    };
    // Hold the lock only for the insert; release before any disk IO.
    super::lock(disk())
        .entries
        .insert(key.clone(), entry.clone());
    let Some(path) = cache_path() else {
        return;
    };
    // Parse the on-disk cache once; reused for the skip-decision and merge base.
    let base = std::fs::read(&path).ok().as_deref().and_then(read_cache);
    // Decide what to persist while holding the lock (so `in_mem` can't shift
    // under us); do the merge + write lock-free afterwards.
    let contribution = put_contribution(base.as_ref(), &super::lock(disk()).entries, &key, &entry);
    let Some(contribution) = contribution else {
        return; // already current on disk — nothing to write
    };
    let merged = merge_entries(base, contribution);
    let _ = write_cache(&path, &merged); // best-effort; never fail the run on cache IO
}

/// Decide what `disk_cache_put` must fold over the parsed on-disk `base`, or
/// `None` to skip the write. Pure so the skip / single-entry / full-recovery
/// policy is testable without globals or IO:
/// - disk already holds this key with the same `(mtime, size)` hit gate -> skip;
/// - disk parsed -> fold just our entry (disk carries our earlier + concurrent
///   writes), keeping the common path off a whole-map clone;
/// - disk absent/corrupt (`base` is `None`) -> re-seed from the full in-memory
///   map so recovery restores all we know, not a single entry.
fn put_contribution(
    base: Option<&DiskCache>,
    in_mem: &HashMap<String, CacheEntry>,
    key: &str,
    entry: &CacheEntry,
) -> Option<HashMap<String, CacheEntry>> {
    if base
        .and_then(|c| c.entries.get(key))
        .is_some_and(|e| e.mtime == entry.mtime && e.size == entry.size)
    {
        return None;
    }
    Some(if base.is_some() {
        HashMap::from([(key.to_string(), entry.clone())])
    } else {
        in_mem.clone()
    })
}

/// Fold `snapshot` (this process's entries) over the parsed on-disk `base`:
/// ours win on key collision, disk-only entries from concurrent writers survive.
/// A `None` base (absent/corrupt disk) degrades to just our snapshot.
fn merge_entries(base: Option<DiskCache>, snapshot: HashMap<String, CacheEntry>) -> DiskCache {
    let mut merged = base.unwrap_or_default();
    merged.entries.extend(snapshot);
    merged
}

pub(super) fn read_cache(bytes: &[u8]) -> Option<DiskCache> {
    serde_json::from_slice(bytes).ok()
}

/// Write the cache via temp-file + rename so a concurrent reader never sees a
/// half-written file.
pub(super) fn write_cache(path: &Path, cache: &DiskCache) -> std::io::Result<()> {
    // Serialize BEFORE touching the filesystem: on a serialize error, return it
    // rather than renaming an empty/default doc over the real cache (that would
    // silently corrupt it to `[]`/`{}`).
    let bytes = serde_json::to_vec(cache).map_err(std::io::Error::other)?;
    // Delegate the tmp+rename to the hardened writer. Its tmp name adds nanos +
    // a process-local sequence on top of the pid, so two writers of this
    // MACHINE-GLOBAL cache that happen to share a pid (containers / a shared
    // mount) can't collide on the tmp path and tear the file — the corruption a
    // bare `.<pid>.tmp` name allowed.
    crate::cache::write_atomic(path, &bytes)
}

#[cfg(test)]
mod tests;
