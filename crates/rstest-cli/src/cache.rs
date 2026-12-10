//! The per-project `.rstest_cache/` directory: durations, flake history, replay
//! journals, and the coverage index all live here. It sits at pytest's rootdir
//! (the directory `.pytest_cache` goes to), resolved once per process from the
//! invocation dir and the session args by [`init`], so a run from a
//! subdirectory shares the project's cache. `RSTEST_CACHE` overrides the full
//! path for the current process (tests, sandboxed runs, and the shared-cache
//! backend's staging dir). Distinct from `RSTEST_CACHE_DIR`, which steers the
//! machine-global interpreter-probe cache in `discover.rs`.
//!
//! One helper so the path isn't duplicated across the artifact modules, and one
//! atomic writer so a reader (or a concurrent CI writer) never sees a
//! half-written file — the same tmp+rename discipline covtool already uses for
//! the coverage index.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

/// Name of the per-project cache directory (durations, flake history, and the
/// `--changed` coverage index live here). Created at the pytest rootdir.
pub const DIR_NAME: &str = ".rstest_cache";

/// The invocation dir and the pytest rootdir this process anchors its cache
/// at, set once by [`init`] before anything reads the cache. Unset (unit
/// tests, library use), the cache stays cwd-relative.
static ROOT: OnceLock<(PathBuf, PathBuf)> = OnceLock::new();

/// Anchor this process's cache at `rootdir` (pytest's rootdir for the run
/// started from `invocation_dir`). First call wins.
pub fn init(invocation_dir: PathBuf, rootdir: PathBuf) {
    let _ = ROOT.set((invocation_dir, rootdir));
}

/// The project directory the cache belongs to: the resolved rootdir, else the
/// cwd. Relative source paths recorded in the cache hang off it.
pub fn base_dir() -> PathBuf {
    match ROOT.get() {
        Some((_, root)) => root.clone(),
        None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    }
}

/// `dir`'s path below `root` (empty when they are the same directory), or
/// `None` when `dir` lies outside `root`. Both sides are canonicalized when
/// they exist, so a symlinked temp dir (`/var` vs `/private/var`) or a
/// Windows short name still matches.
pub fn relative_to(dir: &Path, root: &Path) -> Option<PathBuf> {
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    if let Ok(rel) = dir.strip_prefix(root) {
        return Some(rel.to_path_buf());
    }
    canon(dir)
        .strip_prefix(canon(root))
        .ok()
        .map(Path::to_path_buf)
}

/// A path recorded in the cache, relative to [`base_dir`], resolved to the
/// file it names (independent of the cwd).
pub fn resolve(rel: &str) -> PathBuf {
    base_dir().join(rel)
}

/// The resolved rootdir, when [`init`] ran.
pub fn rootdir() -> Option<&'static Path> {
    ROOT.get().map(|(_, root)| root.as_path())
}

/// The private scratch dir this process uses instead of `.rstest_cache` when
/// the run disabled pytest's cacheprovider (see [`disable_for_run`]).
static SCRATCH: OnceLock<PathBuf> = OnceLock::new();

/// Whether pytest's cacheprovider ends up disabled for a session started with
/// `args` (ini `addopts`, then `PYTEST_ADDOPTS`, then argv, as pytest reads
/// them): the last `-p no:cacheprovider` / `-p cacheprovider` wins, as in
/// pytest's own plugin-arg handling.
pub fn cacheprovider_disabled(args: &[String]) -> bool {
    let mut disabled = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let value = if a == "-p" {
            match it.next() {
                Some(v) => v.as_str(),
                None => break,
            }
        } else if let Some(v) = a.strip_prefix("-p") {
            v
        } else {
            continue;
        };
        match value {
            "no:cacheprovider" => disabled = true,
            "cacheprovider" => disabled = false,
            _ => {}
        }
    }
    disabled
}

/// Keeps the run's cache out of the project, as `-p no:cacheprovider` keeps
/// `.pytest_cache` out: `.rstest_cache` is never created and an existing one
/// is neither read nor written. The run uses a private, empty scratch dir in
/// the run's temp folder (deleted with it, see [`crate::scratch`]), so
/// everything that needs the cache degrades to a cold run (durations
/// scheduling, flake history) instead of failing, and nothing is left for
/// `rstest replay`/`explain` afterwards. An explicit `RSTEST_CACHE` still
/// wins: that is a request for a cache at that path. No effect either when the
/// cache was already redirected.
pub fn disable_for_run() {
    if std::env::var_os("RSTEST_CACHE").is_some() {
        return;
    }
    let _ = SCRATCH.set(crate::scratch::dir().join("nocache"));
}

/// The cache directory for this run.
pub fn dir() -> PathBuf {
    match std::env::var_os("RSTEST_CACHE") {
        Some(p) => PathBuf::from(p),
        None => match (SCRATCH.get(), ROOT.get()) {
            (Some(scratch), _) => scratch.clone(),
            (None, Some((_, root))) => root.join(DIR_NAME),
            (None, None) => PathBuf::from(DIR_NAME),
        },
    }
}

/// A named file inside the run's cache dir (e.g. `"durations.json"`).
pub fn file(name: &str) -> PathBuf {
    dir().join(name)
}

/// A named cache file inside a specific project dir's `.rstest_cache`,
/// independent of `RSTEST_CACHE`. `project` is a run's invocation dir (its
/// scope); for this process's own invocation dir that is the rootdir's
/// cache, the same directory [`dir`] names.
pub fn file_in(project: &Path, name: &str) -> PathBuf {
    if let (Some(scratch), Some((inv, _))) = (SCRATCH.get(), ROOT.get()) {
        if inv == project {
            return scratch.join(name);
        }
    }
    let root = match ROOT.get() {
        Some((inv, root)) if inv == project => root.as_path(),
        _ => project,
    };
    root.join(DIR_NAME).join(name)
}

/// The `RSTEST_CACHE` a monorepo root hands the child for project `slug`:
/// `<RSTEST_CACHE>/<slug>` (a relative value anchors at `root`), so projects
/// never share one dir and their ids never collide. `None` when RSTEST_CACHE
/// is unset: each child keeps its own `.rstest_cache`.
pub fn mono_override(root: &Path, slug: &str) -> Option<PathBuf> {
    let base = std::env::var_os("RSTEST_CACHE")?;
    Some(root.join(base).join(slug))
}

/// The ignore file pytest writes into `.pytest_cache`: the cache dir ignores
/// itself, so a run never dirties a git tree.
const IGNORE_FILE: (&str, &str) = (".gitignore", "# Created by rstest automatically.\n*\n");

/// A Cache Directory Tagging Specification tag (bford.info/cachedir), as
/// pytest writes one, so backup tools skip the cache.
const CACHEDIR_TAG: (&str, &str) = (
    "CACHEDIR.TAG",
    "Signature: 8a477f597d28d172789f06886806bc55\n\
     # This file is a cache directory tag created by rstest.\n\
     # For information about cache directory tags, see:\n\
     #\thttps://bford.info/cachedir/spec.html\n",
);

/// Write the self-ignore file and `CACHEDIR.TAG` into a cache dir that lacks
/// them, the way pytest sets up `.pytest_cache`. Best-effort; existing files
/// are left alone.
pub fn write_supporting_files(dir: &Path) {
    if dir.join(IGNORE_FILE.0).exists() {
        return;
    }
    let _ = std::fs::write(dir.join(CACHEDIR_TAG.0), CACHEDIR_TAG.1);
    let _ = std::fs::write(dir.join(IGNORE_FILE.0), IGNORE_FILE.1);
}

/// Mark the cache dir `path` lives in (the nearest ancestor named
/// `.rstest_cache`, or this run's [`dir`]) with its supporting files.
fn mark_cache_dir(path: &Path) {
    let own = dir();
    if let Some(d) = path
        .ancestors()
        .find(|a| a.file_name().is_some_and(|n| n == DIR_NAME) || *a == own)
    {
        write_supporting_files(d);
    }
}

/// Atomic, crash-durable write: fully write + `fsync` a uniquely-named tmp file
/// in the same directory, rename it over the target, then best-effort `fsync`
/// the directory so the rename itself survives a crash. Returns the IO result so
/// callers writing AUTHORITATIVE state (the shared-cache remote) can react to a
/// failure; the best-effort local caches ignore it with `let _ =`.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path has no parent directory",
        )
    })?;
    std::fs::create_dir_all(parent)?;
    mark_cache_dir(parent);
    let fname = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "cache".to_string());
    // Unique tmp name: pid + nanos + a process-local sequence, so two writers of
    // the SAME target (e.g. two hosts compacting base.json on a shared mount,
    // which can share a pid) never land on the same tmp path and tear the file.
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = crate::time::now_epoch_nanos();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".{fname}.{}.{nanos:x}.{seq:x}.tmp",
        std::process::id()
    ));
    // Any early return past this point must not leak the tmp file.
    if let Err(e) = write_synced(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    // The data is durable (tmp was fsync'd before the rename); this makes the
    // rename entry itself durable too. Best-effort: the write already succeeded,
    // and only a crash in the window before the next dir flush could lose it.
    sync_dir(parent);
    Ok(())
}

/// Sentinel file whose OS advisory lock serializes a load→modify→write across
/// processes/shards sharing one cache dir. Never read or written — only locked.
pub const LOCK_FILE: &str = ".lock";

/// Run `f` while holding an exclusive advisory lock over the cwd cache dir.
/// `write_atomic` stops torn files but not *lost updates*: two processes (or two
/// shards sharing one cwd cache) each load→modify→write and the last rename wins,
/// silently dropping the other's merge. Wrapping the whole read-modify-write in
/// this lock serializes them so each sees the other's committed state.
pub fn with_lock<T>(f: impl FnOnce() -> T) -> T {
    with_lock_in(&dir(), f)
}

/// `with_lock` against a specific cache dir. Best-effort: if the lock can't be
/// taken (dir uncreatable, unsupported filesystem, permission), `f` still runs
/// unlocked — degrading to the pre-lock last-writer-wins rather than blocking or
/// dropping a run's data. The lock releases when the guard's file handle drops.
pub fn with_lock_in<T>(dir: &Path, f: impl FnOnce() -> T) -> T {
    let _guard = CacheLock::acquire(dir);
    f()
}

/// A held cache-dir lock, released when its file handle drops (both `flock` and
/// `LockFileEx` unlock on close). `file == None` means unlocked (acquire failed);
/// the caller still proceeds, so correctness only degrades to the old behavior.
struct CacheLock {
    #[allow(dead_code)]
    file: Option<std::fs::File>,
}

impl CacheLock {
    fn acquire(dir: &Path) -> Self {
        if std::fs::create_dir_all(dir).is_err() {
            return Self { file: None };
        }
        mark_cache_dir(dir);
        let file = match std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(dir.join(LOCK_FILE))
        {
            Ok(f) if lock_exclusive(&f).is_ok() => Some(f),
            _ => None,
        };
        Self { file }
    }
}

/// Take a blocking exclusive advisory lock on `f`. The lock is per open-file
/// handle, so a second `with_lock` on the same dir — even in this process —
/// blocks until the first releases; callers must not nest it (they don't:
/// `save`/`record`/`write_local` each lock a self-contained read-modify-write).
#[cfg(unix)]
fn lock_exclusive(f: &std::fs::File) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    // SAFETY: `f` owns a valid fd for the duration of the call.
    let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) };
    rc_to_result(rc)
}

/// [`lock_exclusive`] that fails at once instead of waiting when the lock is held.
#[cfg(unix)]
pub(crate) fn try_lock_exclusive(f: &std::fs::File) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    // SAFETY: `f` owns a valid fd for the duration of the call.
    let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    rc_to_result(rc)
}

/// Map a libc-style return code (0 = success) to `io::Result`, reading errno
/// on failure. Split out so the error arm is testable without a failing flock.
#[cfg(unix)]
fn rc_to_result(rc: libc::c_int) -> std::io::Result<()> {
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn lock_exclusive(f: &std::fs::File) -> std::io::Result<()> {
    lock_file_ex(f, 0)
}

/// [`lock_exclusive`] that fails at once instead of waiting when the lock is held.
#[cfg(windows)]
pub(crate) fn try_lock_exclusive(f: &std::fs::File) -> std::io::Result<()> {
    lock_file_ex(
        f,
        windows_sys::Win32::Storage::FileSystem::LOCKFILE_FAIL_IMMEDIATELY,
    )
}

#[cfg(windows)]
fn lock_file_ex(f: &std::fs::File, extra_flags: u32) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{LockFileEx, LOCKFILE_EXCLUSIVE_LOCK};
    use windows_sys::Win32::System::IO::OVERLAPPED;
    // SAFETY: a zeroed OVERLAPPED means "lock from offset 0"; the handle is valid
    // for the call. Lock the whole range so it behaves like Unix's flock.
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        LockFileEx(
            f.as_raw_handle() as _,
            LOCKFILE_EXCLUSIVE_LOCK | extra_flags,
            0,
            u32::MAX,
            u32::MAX,
            &mut ov,
        )
    };
    if ok != 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(any(unix, windows)))]
fn lock_exclusive(_f: &std::fs::File) -> std::io::Result<()> {
    // No advisory-lock primitive on this platform: run unlocked (best-effort).
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "file locking unsupported on this platform",
    ))
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn try_lock_exclusive(f: &std::fs::File) -> std::io::Result<()> {
    lock_exclusive(f)
}

/// Write `bytes` to `path` and flush data+metadata to disk before returning, so
/// a following rename can't expose a name pointing at unflushed (zero/torn)
/// blocks after a crash.
fn write_synced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::File::create(path)?;
    f.write_all(bytes)?;
    fsync(&f)
}

/// `fsync` without the drive-cache flush. On macOS std's `sync_all` issues
/// `F_FULLFSYNC` (~4ms each, ~50ms per run across the cache writes); plain
/// `fsync` still orders data before the rename, only power loss inside the
/// drive's write-cache window can lose it. Elsewhere `sync_all` is plain fsync.
fn fsync(f: &std::fs::File) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::io::AsRawFd;
        // SAFETY: `f` owns a valid fd for the duration of the call.
        rc_to_result(unsafe { libc::fsync(f.as_raw_fd()) })
    }
    #[cfg(not(target_os = "macos"))]
    f.sync_all()
}

/// Best-effort `fsync` of a directory so a rename into it is durable. Unix only:
/// Windows has no directory-handle fsync (opening a dir as a file fails), and
/// NTFS journals the rename, so this is a no-op there.
fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = fsync(&d);
    }
    #[cfg(not(unix))]
    let _ = dir;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cacheprovider_disabled_follows_pytest_plugin_args_last_wins() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(cacheprovider_disabled(&args(&["-p", "no:cacheprovider"])));
        assert!(cacheprovider_disabled(&args(&[
            "-q",
            "-pno:cacheprovider",
            "tests"
        ])));
        assert!(!cacheprovider_disabled(&args(&[
            "-p",
            "no:randomly",
            "tests"
        ])));
        assert!(!cacheprovider_disabled(&args(&[
            "-p",
            "no:cacheprovider",
            "-p",
            "cacheprovider"
        ])));
        assert!(!cacheprovider_disabled(&args(&["tests/no:cacheprovider"])));
        assert!(!cacheprovider_disabled(&args(&["-p"])));
    }

    #[test]
    fn a_new_cache_dir_ignores_itself_and_carries_a_cachedir_tag() {
        let root = std::env::temp_dir().join(format!("rstest-cache-mark-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let cache = root.join(DIR_NAME);
        write_atomic(&cache.join("replay").join("latest.json"), b"{}").unwrap();
        let ignore = std::fs::read_to_string(cache.join(IGNORE_FILE.0)).unwrap();
        assert!(ignore.lines().any(|l| l == "*"), "{ignore}");
        let tag = std::fs::read_to_string(cache.join(CACHEDIR_TAG.0)).unwrap();
        assert!(tag.starts_with("Signature: 8a477f597d28d172789f06886806bc55"));
        // Nested dirs are not marked, and an existing ignore file is kept.
        assert!(!cache.join("replay").join(IGNORE_FILE.0).exists());
        std::fs::write(cache.join(IGNORE_FILE.0), "custom\n").unwrap();
        write_supporting_files(&cache);
        assert_eq!(
            std::fs::read_to_string(cache.join(IGNORE_FILE.0)).unwrap(),
            "custom\n"
        );
        // A dir outside any cache is left alone.
        write_atomic(&root.join("other").join("f.json"), b"{}").unwrap();
        assert!(!root.join("other").join(IGNORE_FILE.0).exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mono_override_namespaces_rstest_cache_per_project() {
        let held = crate::test_env::lock();
        let root = Path::new("/repo");
        {
            let _unset = crate::test_env::remove_var(&held, "RSTEST_CACHE");
            // Unset: children keep their own .rstest_cache.
            assert_eq!(mono_override(root, "libs-a"), None);
        }
        {
            let abs = if cfg!(windows) {
                r"C:\ci\cache"
            } else {
                "/ci/cache"
            };
            let _abs = crate::test_env::set_var(&held, "RSTEST_CACHE", abs);
            assert_eq!(
                mono_override(root, "libs-a"),
                Some(Path::new(abs).join("libs-a"))
            );
        }
        let _rel = crate::test_env::set_var(&held, "RSTEST_CACHE", "cache");
        // A relative value anchors at the monorepo root, not each child's cwd.
        assert_eq!(
            mono_override(root, "libs-a"),
            Some(PathBuf::from("/repo/cache/libs-a"))
        );
    }

    #[test]
    fn file_in_uses_project_dir_and_name() {
        let p = file_in(Path::new("/repo/libs/a"), "durations.json");
        assert_eq!(p, Path::new("/repo/libs/a/.rstest_cache/durations.json"));
    }

    #[test]
    fn write_atomic_creates_dirs_writes_and_leaves_no_tmp() {
        let base = std::env::temp_dir().join(format!("rstest-cache-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let target = base.join("nested").join("durations.json");
        write_atomic(&target, b"{\"x\":1.0}").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"{\"x\":1.0}");
        // No leftover per-pid tmp sidecar next to the target.
        let leftovers: Vec<_> = std::fs::read_dir(target.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "tmp sidecar leaked: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn write_atomic_skips_full_fsync_on_macos() {
        // `F_FULLFSYNC` (std's `sync_all` on macOS) cost ~50ms per 1-test run.
        // Compare against it on the same filesystem; if it's no slower than plain
        // fsync here (CI VMs, ramdisks ignore the drive-cache flush) there's no
        // signal, so skip rather than flake.
        use std::os::unix::io::AsRawFd;
        let base = std::env::temp_dir().join(format!("rstest-cache-fsync-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        const N: u32 = 20;
        // Best of several rounds: a single sample on a shared CI VM can stall
        // either side (run 48333617446: ours 24ms vs full 39ms).
        let best = |f: &dyn Fn(u32)| {
            (0..5)
                .map(|_| {
                    let t = std::time::Instant::now();
                    (0..N).for_each(f);
                    t.elapsed()
                })
                .min()
                .unwrap()
        };
        // Both baselines do write_atomic's work (create, write, sync, rename,
        // dir sync) so only the sync call differs; a cheaper baseline left
        // `ours` ~8x `plain` on CI VMs and flaked (runs 48333617446..48372637950).
        let mirror = |name: &str, sync: &dyn Fn(&std::fs::File)| {
            use std::io::Write;
            let tmp = base.join(format!("{name}.tmp"));
            let mut f = std::fs::File::create(&tmp).unwrap();
            f.write_all(b"{}").unwrap();
            sync(&f);
            std::fs::rename(&tmp, base.join(format!("{name}.json"))).unwrap();
            sync(&std::fs::File::open(&base).unwrap());
        };
        let full = best(&|i| mirror(&format!("full{i}"), &|f| f.sync_all().unwrap()));
        // Baseline calls libc directly, not `fsync` above, so regressing that
        // helper to `sync_all` can't also turn the skip on.
        let plain = best(&|i| {
            mirror(&format!("plain{i}"), &|f| {
                // SAFETY: `f` owns a valid fd for the duration of the call.
                assert_eq!(unsafe { libc::fsync(f.as_raw_fd()) }, 0);
            })
        });
        // Real disks: F_FULLFSYNC ~4.5ms/iter, 50x+ plain fsync. CI VMs measured
        // ~3ms/iter for both (run 43826207281), no gap to test.
        if full < plain * 4 {
            let _ = std::fs::remove_dir_all(&base);
            return;
        }
        let ours = best(&|i| write_atomic(&base.join(format!("w{i}.json")), b"{}").unwrap());
        let _ = std::fs::remove_dir_all(&base);
        // Same work as both baselines, so `ours` lands next to whichever sync it
        // really issues: assert it sits nearer `plain` than `full`.
        assert!(
            ours * 2 < full + plain,
            "write_atomic {ours:?} vs F_FULLFSYNC {full:?}, plain fsync {plain:?}"
        );
    }

    #[test]
    fn with_lock_serializes_concurrent_read_modify_write() {
        // Model the lost-update race: N threads each load a counter, +1, store it
        // back. Without the lock, interleaved load→store lose increments and the
        // final value is < N; the lock must serialize them so it lands exactly N.
        let dir = std::env::temp_dir().join(format!("rstest-lock-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let counter = dir.join("counter");
        std::fs::write(&counter, b"0").unwrap();

        const N: usize = 16;
        std::thread::scope(|s| {
            for _ in 0..N {
                let dir = dir.clone();
                let counter = counter.clone();
                s.spawn(move || {
                    with_lock_in(&dir, || {
                        let cur: u64 = std::fs::read_to_string(&counter)
                            .unwrap()
                            .trim()
                            .parse()
                            .unwrap();
                        // Widen the window the racy version would lose in.
                        std::thread::yield_now();
                        std::fs::write(&counter, (cur + 1).to_string()).unwrap();
                    });
                });
            }
        });

        let final_val: u64 = std::fs::read_to_string(&counter)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(final_val, N as u64, "lock must serialize every increment");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn with_lock_returns_closure_value_and_creates_dir() {
        let dir = std::env::temp_dir().join(format!("rstest-lock-ret-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let got = with_lock_in(&dir, || 42);
        assert_eq!(got, 42);
        assert!(
            dir.join(LOCK_FILE).exists(),
            "lock sentinel must be created"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_atomic_reports_error_on_unwritable_path() {
        // A write that can't succeed must return Err (so remote writers can react)
        // rather than silently swallowing it.
        let base = std::env::temp_dir().join(format!("rstest-cache-err-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let file = base.join("afile");
        std::fs::write(&file, b"x").unwrap();
        // Parent component `afile` is a regular file, so create_dir_all fails.
        let target = file.join("nested").join("durations.json");
        assert!(write_atomic(&target, b"{}").is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn with_lock_runs_unlocked_when_dir_uncreatable() {
        // Cache dir under a regular file can't be created: acquire degrades to
        // unlocked and the closure still runs.
        let base = std::env::temp_dir().join(format!("rstest-lock-nodir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let file = base.join("afile");
        std::fs::write(&file, b"x").unwrap();
        let dir = file.join("cache");
        let lock = CacheLock::acquire(&dir);
        assert!(lock.file.is_none(), "uncreatable dir must yield no lock");
        assert_eq!(with_lock_in(&dir, || 7), 7);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn with_lock_runs_unlocked_when_lock_file_unopenable() {
        // Lock sentinel path is a directory, so opening it as a file fails:
        // acquire degrades to unlocked and the closure still runs.
        let dir = std::env::temp_dir().join(format!("rstest-lock-noopen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(LOCK_FILE)).unwrap();
        let lock = CacheLock::acquire(&dir);
        assert!(
            lock.file.is_none(),
            "unopenable lock file must yield no lock"
        );
        assert_eq!(with_lock_in(&dir, || "ran"), "ran");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn rc_to_result_maps_nonzero_to_err() {
        assert!(rc_to_result(0).is_ok());
        assert!(rc_to_result(-1).is_err());
    }

    /// Every file a run persists under `.rstest_cache/` must be in the docs'
    /// file list and the CI "cache only the files that matter" list, or users
    /// who copy that list silently drop it.
    #[test]
    fn docs_name_every_persisted_cache_file() {
        let files = [
            crate::scheduling::durations::FILE,
            crate::scheduling::durations::WALL_FILE,
            crate::scheduling::durations::COLLECT_FILE,
            crate::scheduling::durations::MODE_WALL_FILE,
            crate::reporting::flakes::FILE,
            crate::reporting::history::FILE,
            crate::reporting::fixture_uses::FILE,
            crate::since_green::FILE,
            crate::incremental::FILE,
            crate::coverage_skip::FILE,
            crate::select::COVERAGE_INDEX_FILE,
        ];
        let docs = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs");
        for page in ["concepts/caching.md", "guides/ci-shared-cache.md"] {
            let text = std::fs::read_to_string(docs.join(page)).unwrap();
            for f in files {
                assert!(
                    text.contains(&format!("`{f}`")),
                    "{page} does not mention `{f}`"
                );
            }
        }
    }
}
