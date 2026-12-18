//! Warm-template workers, `--fork-pool=app` (Unix).
//!
//! Workers record which non-test modules they imported; the run stores them in
//! `.rstest_cache/warm/manifest.json`. The next run's fork-pool zygote imports
//! those modules once, under guards (`python/rstest_worker/_internal/warm.py`),
//! before forking, so the workers start with the app already loaded. A module a
//! guard rejects goes on the manifest's deny list and is imported per worker.
//! A warm-template problem never fails a run: the zygote falls back to the
//! plain core (`--fork-pool`) behavior.
//!
//! Under `--cov` the zygote measures its own imports too (their module-level
//! lines never run again in a forked worker) and saves them to
//! [`WarmCoverage::data`], which covtool merges with the workers' data.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::cache;
use crate::reporting::sink::Sink;

pub const FILE: &str = "warm/manifest.json";

/// `--fork-pool[=core|app]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum ForkPool {
    /// Prewarm the vendored pytest core only.
    Core,
    /// Also import the app's modules in the template (Unix).
    App,
}

/// What a manifest is valid for: another interpreter, rstest build,
/// environment or project makes it stale.
#[derive(Serialize, Deserialize, PartialEq, Eq, Debug, Clone, Default)]
pub struct Key {
    pub python: String,
    pub rstest: String,
    pub env_fp: String,
    pub rootdir: String,
}

#[derive(Serialize, Deserialize, Debug, Default, PartialEq)]
pub struct Manifest {
    pub key: Key,
    pub sys_path: Vec<String>,
    pub modules: Vec<String>,
    /// Names pytest marks for assertion rewriting (pytest11 plugin dists,
    /// `register_assert_rewrite`): the template refuses them even when another
    /// module imports them.
    #[serde(default)]
    pub rewrite: std::collections::BTreeSet<String>,
    /// Environment keys a worker's session changed (`DJANGO_SETTINGS_MODULE`
    /// set by pytest-django): the template refuses modules that read them.
    #[serde(default)]
    pub env: std::collections::BTreeSet<String>,
    /// Module -> why it is imported per worker instead of in the template.
    #[serde(default)]
    pub deny: BTreeMap<String, String>,
    /// Set when a worker found coverage tracing that the command line did not
    /// ask for (`--cov` from `addopts`): the zygote can't measure what it
    /// doesn't know about, so template imports would lose their import-time
    /// lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
}

/// The modules every worker of one run imported, merged in first-seen order.
#[derive(Default)]
pub struct Record {
    pub imported: Vec<String>,
    seen: HashSet<String>,
    pub sys_path: Vec<String>,
    pub coverage: bool,
    pub rewrite: std::collections::BTreeSet<String>,
    pub env: std::collections::BTreeSet<String>,
}

impl Record {
    pub fn merge(&mut self, imported: Vec<String>, sys_path: Vec<String>, coverage: bool) {
        for m in imported {
            if self.seen.insert(m.clone()) {
                self.imported.push(m);
            }
        }
        if self.sys_path.is_empty() {
            self.sys_path = sys_path;
        }
        self.coverage |= coverage;
    }
}

/// What the zygote reports back (`RSTEST_WARM_RESULT`).
#[derive(Deserialize, Default)]
struct Outcome {
    #[serde(default)]
    imported: usize,
    #[serde(default)]
    denied: BTreeMap<String, String>,
    hazard: Option<String>,
    error: Option<String>,
    #[serde(default)]
    seconds: f64,
}

/// The worker environment of an `=app` run.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkerWarm {
    /// The manifest the zygote imports; None records only (no usable manifest yet).
    pub manifest: Option<PathBuf>,
    /// Where the zygote writes its [`Outcome`].
    pub result: PathBuf,
    /// `--cov` on the command line: the zygote measures its imports.
    pub coverage: Option<WarmCoverage>,
}

/// What the zygote needs to measure its imports the way pytest-cov measures a
/// worker (`RSTEST_WARM_COV`, JSON).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WarmCoverage {
    /// Where the zygote saves the lines it ran; covtool merges this file.
    pub data: PathBuf,
    /// The `--cov`, `--cov-config` and `--cov-branch` args.
    pub args: Vec<String>,
}

impl WarmCoverage {
    /// Measure the template when the command line asks for coverage (and
    /// doesn't turn it off with `--no-cov`).
    fn of(args: &[String]) -> Option<Self> {
        if !crate::coverage_skip::coverage_requested(args) || args.iter().any(|a| a == "--no-cov") {
            return None;
        }
        let mut cov_args = crate::cov_scope::coverage_args(args);
        if args.iter().any(|a| a == "--cov-branch") {
            cov_args.push("--cov-branch".into());
        }
        Some(Self {
            data: crate::scratch::dir().join("warm.coverage"),
            args: cov_args,
        })
    }
}

/// A prepared `=app` run.
pub struct WarmRun {
    pub env: WorkerWarm,
    key: Key,
    path: PathBuf,
    prior: Option<Manifest>,
}

/// The `--doctor` summary.
#[derive(Clone, Debug, PartialEq)]
pub struct Stats {
    pub modules: usize,
    pub denied: usize,
    pub seconds: f64,
}

/// Why this run can't use `=app` (it then runs as `=core`), or None.
/// `cli_cov`: `--cov` on the command line, which the zygote measures; it also
/// lifts a refusal recorded for `--cov` in `addopts`.
pub fn refusal(
    unix: bool,
    inherited_cov: bool,
    cli_cov: bool,
    prior: Option<&Manifest>,
) -> Option<String> {
    if !unix {
        return Some("--fork-pool=app needs fork (Unix); spawning workers as usual".into());
    }
    if inherited_cov {
        return Some(
            "--fork-pool=app does not support running under an outer pytest-cov (it \
             would measure the template itself); using --fork-pool"
                .into(),
        );
    }
    prior
        .and_then(|m| m.refused.as_ref())
        .filter(|_| !cli_cov)
        .map(|why| format!("--fork-pool=app is off for this project: {why}; using --fork-pool"))
}

/// rstest itself runs under a pytest-cov parent, whose subprocess hook starts
/// coverage in every Python process, the zygote included.
pub fn inherited_coverage() -> bool {
    std::env::var_os("COV_CORE_SOURCE").is_some()
}

pub(crate) fn load(path: &Path) -> Option<Manifest> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Set up an `=app` run, or None (with a note) when it falls back to `=core`.
/// Only pool runs get here: single-worker and passthrough runs spawn no pool.
pub fn prepare(key: Key, args: &[String], sink: &mut Sink) -> Option<WarmRun> {
    let path = cache::file(FILE);
    let prior = load(&path);
    let coverage = WarmCoverage::of(args);
    if let Some(why) = refusal(
        cfg!(unix),
        inherited_coverage(),
        coverage.is_some(),
        prior.as_ref(),
    ) {
        sink.warn(&format!("rstest: note: {why}"));
        return None;
    }
    let usable = prior.as_ref().is_some_and(|m| m.key == key);
    Some(WarmRun {
        env: WorkerWarm {
            manifest: usable.then(|| path.clone()),
            result: crate::scratch::dir().join("warm-result.json"),
            coverage,
        },
        key,
        path,
        prior: prior.filter(|_| usable),
    })
}

/// After the run: fold the zygote's outcome and the workers' record into the
/// manifest, print a note per newly denied module, and return the counts.
pub fn finish(run: WarmRun, record: Record, sink: &mut Sink) -> Option<Stats> {
    let outcome: Option<Outcome> = std::fs::read(&run.env.result)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());
    let _ = std::fs::remove_file(&run.env.result);
    // The template was used and no worker reached its session end: whatever
    // broke the run may be the template itself. Start over from a recording
    // run rather than keep forking from the same manifest.
    if run.env.manifest.is_some() && record.imported.is_empty() {
        let _ = std::fs::remove_file(&run.path);
        sink.warn(
            "rstest: note: --fork-pool=app: no worker finished its session with the warm \
             template; it is reset and the next run records it again",
        );
        return None;
    }
    let had_prior = run.prior.is_some();
    let prior = run.prior.unwrap_or_default();
    let mut deny = prior.deny.clone();
    if let Some(o) = &outcome {
        for line in notes(&prior.deny, o) {
            sink.warn(&line);
        }
        deny.extend(o.denied.clone());
    }
    // Merged into the prior manifest, never replaced: a narrowed run (a
    // `--watch` rerun of one file, `-k`) imports a fraction of the suite and
    // must not shrink what the next template imports.
    let mut modules = prior.modules.clone();
    let mut seen: HashSet<&String> = prior.modules.iter().collect();
    for m in &record.imported {
        if seen.insert(m) {
            modules.push(m.clone());
        }
    }
    let manifest = Manifest {
        rewrite: prior.rewrite.union(&record.rewrite).cloned().collect(),
        env: prior.env.union(&record.env).cloned().collect(),
        key: run.key,
        sys_path: if record.sys_path.is_empty() {
            prior.sys_path.clone()
        } else {
            record.sys_path.clone()
        },
        modules,
        deny,
        // The zygote measured a command-line `--cov`; only coverage it was
        // not told about (`addopts`) loses lines.
        refused: (record.coverage && run.env.coverage.is_none())
            .then(|| "--cov is set only in addopts (pass it on the command line)".to_string()),
    };
    // Written only when it changed: under `--watch` a rewrite would mark the
    // template server stale every cycle.
    if !had_prior || manifest != prior {
        if let Ok(bytes) = serde_json::to_vec(&manifest) {
            let _ = cache::write_atomic(&run.path, &bytes);
        }
    }
    outcome.map(|o| Stats {
        modules: o.imported,
        denied: manifest.deny.len(),
        seconds: o.seconds,
    })
}

/// One note per module a guard newly denied, one summary line for new import
/// errors, and why the template ran cold, if it did.
fn notes(known: &BTreeMap<String, String>, o: &Outcome) -> Vec<String> {
    let mut out = Vec::new();
    let mut errors = 0;
    for (name, why) in o.denied.iter().filter(|(n, _)| !known.contains_key(*n)) {
        if why.starts_with("import error") {
            errors += 1;
        } else {
            out.push(format!(
                "rstest: note: --fork-pool=app: {name} {why}, so it is imported per worker"
            ));
        }
    }
    if errors > 0 {
        out.push(format!(
            "rstest: note: --fork-pool=app: {errors} module(s) failed to import in the \
             template and are imported per worker"
        ));
    }
    if o.hazard.is_some() {
        out.push(
            "rstest: note: --fork-pool=app: the template ran cold this run; the next run \
             skips the modules above"
                .into(),
        );
    }
    if let Some(e) = &o.error {
        out.push(format!(
            "rstest: note: --fork-pool=app: template skipped: {e}"
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(env_fp: &str) -> Key {
        Key {
            python: "/py".into(),
            rstest: "0.11.1".into(),
            env_fp: env_fp.into(),
            rootdir: "/proj".into(),
        }
    }

    #[test]
    fn refused_off_unix_under_outer_coverage_and_when_the_manifest_says_so() {
        assert!(refusal(false, false, false, None)
            .unwrap()
            .contains("needs fork (Unix)"));
        assert!(refusal(true, true, false, None)
            .unwrap()
            .contains("outer pytest-cov"));
        // Command-line coverage is measured by the zygote: no refusal.
        assert_eq!(refusal(true, false, true, None), None);
        let m = Manifest {
            refused: Some("--cov is set only in addopts".into()),
            ..Manifest::default()
        };
        assert!(refusal(true, false, false, Some(&m))
            .unwrap()
            .contains("only in addopts"));
        // Moving `--cov` to the command line lifts it.
        assert_eq!(refusal(true, false, true, Some(&m)), None);
        assert_eq!(
            refusal(true, false, false, Some(&Manifest::default())),
            None
        );
        assert_eq!(refusal(true, false, false, None), None);
    }

    #[test]
    fn command_line_coverage_is_measured_by_the_zygote() {
        let a = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let c = WarmCoverage::of(&a(&[
            "--cov=pkg",
            "--cov-branch",
            "--cov-config",
            "cfg.ini",
            "-q",
            "tests",
        ]))
        .unwrap();
        assert_eq!(
            c.args,
            a(&["--cov=pkg", "--cov-config", "cfg.ini", "--cov-branch"])
        );
        assert!(c.data.ends_with("warm.coverage"));
        assert!(WarmCoverage::of(&a(&["--cov"])).is_some());
        assert_eq!(WarmCoverage::of(&a(&["--cov=pkg", "--no-cov"])), None);
        assert_eq!(WarmCoverage::of(&a(&["tests"])), None);
    }

    #[test]
    fn record_merges_in_first_seen_order() {
        let mut r = Record::default();
        let v = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        r.merge(v(&["a", "b"]), v(&["/p1"]), false);
        r.merge(v(&["b", "c", "a"]), v(&["/p2"]), true);
        assert_eq!(r.imported, v(&["a", "b", "c"]));
        assert_eq!(r.sys_path, v(&["/p1"]));
        assert!(r.coverage);
    }

    /// A fresh per-test temp dir, removed on drop.
    struct TmpDir(PathBuf);
    impl TmpDir {
        fn new() -> Self {
            static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let d = std::env::temp_dir().join(format!("rstest-warm-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&d).unwrap();
            Self(d)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TmpDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn run_in(dir: &Path, prior: Option<Manifest>, key: Key) -> WarmRun {
        let usable = prior.as_ref().is_some_and(|m| m.key == key);
        WarmRun {
            env: WorkerWarm {
                manifest: None,
                result: dir.join("result.json"),
                coverage: None,
            },
            key,
            path: dir.join("manifest.json"),
            prior: prior.filter(|_| usable),
        }
    }

    #[test]
    fn a_stale_key_drops_the_old_manifest() {
        let dir = TmpDir::new();
        let old = Manifest {
            key: key("old"),
            modules: vec!["stale".into()],
            deny: BTreeMap::from([("x".into(), "why".into())]),
            ..Manifest::default()
        };
        let run = run_in(dir.path(), Some(old), key("new"));
        assert!(run.prior.is_none());
        let (mut sink, _cap) = Sink::captured();
        finish(run, Record::default(), &mut sink);
        let m = load(&dir.path().join("manifest.json")).unwrap();
        assert_eq!(m.key, key("new"));
        assert!(m.modules.is_empty() && m.deny.is_empty());
    }

    #[test]
    fn finish_merges_denies_and_notes_only_new_ones() {
        let dir = TmpDir::new();
        let prior = Manifest {
            key: key("k"),
            modules: vec!["old".into()],
            deny: BTreeMap::from([("known".into(), "opens a socket at import".into())]),
            ..Manifest::default()
        };
        std::fs::write(
            dir.path().join("result.json"),
            r#"{"imported": 7, "seconds": 0.5, "hazard": "envapp: reads PYTEST_XDIST_WORKER at import",
                "error": null, "denied": {"envapp": "reads PYTEST_XDIST_WORKER at import",
                "known": "opens a socket at import", "models": "import error (AppRegistryNotReady: x)"}}"#,
        )
        .unwrap();
        let run = run_in(dir.path(), Some(prior), key("k"));
        let (mut sink, cap) = Sink::captured();
        let mut record = Record::default();
        record.merge(vec!["new".into()], vec!["/p".into()], false);
        record.rewrite.insert("_hypothesis_globals".into());
        record.env.insert("DJANGO_SETTINGS_MODULE".into());
        let stats = finish(run, record, &mut sink).unwrap();
        assert_eq!(
            stats,
            Stats {
                modules: 7,
                denied: 3,
                seconds: 0.5
            }
        );
        let err = cap.err();
        assert!(err.contains("envapp reads PYTEST_XDIST_WORKER at import"));
        assert!(!err.contains("known"));
        assert!(err.contains("1 module(s) failed to import"));
        assert!(err.contains("ran cold"));
        let m = load(&dir.path().join("manifest.json")).unwrap();
        // Merged, prior order first: a narrowed run never shrinks the manifest.
        assert_eq!(m.modules, vec!["old".to_string(), "new".to_string()]);
        assert!(m.rewrite.contains("_hypothesis_globals"));
        assert!(m.env.contains("DJANGO_SETTINGS_MODULE"));
        assert_eq!(m.deny.len(), 3);
        assert!(!dir.path().join("result.json").exists());
    }

    #[test]
    fn a_run_no_worker_finished_resets_the_manifest() {
        // Corpus regression: a template that broke every session kept being
        // reused, since no worker lived to record a corrected manifest.
        let dir = TmpDir::new();
        let prior = Manifest {
            key: key("k"),
            modules: vec!["bad".into()],
            ..Manifest::default()
        };
        std::fs::write(
            dir.path().join("manifest.json"),
            serde_json::to_vec(&prior).unwrap(),
        )
        .unwrap();
        let mut run = run_in(dir.path(), Some(prior), key("k"));
        run.env.manifest = Some(dir.path().join("manifest.json"));
        let (mut sink, cap) = Sink::captured();
        assert_eq!(finish(run, Record::default(), &mut sink), None);
        assert!(!dir.path().join("manifest.json").exists());
        assert!(cap.err().contains("reset"));
    }

    #[test]
    fn an_unchanged_manifest_is_not_rewritten() {
        // `--watch` re-stats the manifest to tell when its template server is
        // stale: rewriting identical content every run would rebuild it every
        // cycle.
        let dir = TmpDir::new();
        let prior = Manifest {
            key: key("k"),
            modules: vec!["a".into(), "b".into()],
            ..Manifest::default()
        };
        let path = dir.path().join("manifest.json");
        std::fs::write(&path, serde_json::to_vec(&prior).unwrap()).unwrap();
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let mut record = Record::default();
        record.merge(vec!["b".into()], vec![], false); // a narrowed rerun
        let (mut sink, _cap) = Sink::captured();
        finish(run_in(dir.path(), Some(prior), key("k")), record, &mut sink);
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            before
        );
        assert_eq!(
            load(&path).unwrap().modules,
            vec!["a".to_string(), "b".to_string()]
        );
    }

    #[test]
    fn coverage_in_the_workers_refuses_later_runs_only_from_addopts() {
        let dir = TmpDir::new();
        let mut record = Record::default();
        record.merge(vec!["a".into()], vec![], true);
        let (mut sink, _cap) = Sink::captured();
        finish(run_in(dir.path(), None, key("k")), record, &mut sink);
        let m = load(&dir.path().join("manifest.json")).unwrap();
        assert!(refusal(true, false, false, Some(&m)).is_some());

        // `--cov` on the command line: the zygote measured it, nothing latches.
        let dir = TmpDir::new();
        let mut record = Record::default();
        record.merge(vec!["a".into()], vec![], true);
        let mut run = run_in(dir.path(), None, key("k"));
        run.env.coverage = WarmCoverage::of(&["--cov".to_string()]);
        finish(run, record, &mut sink);
        let m = load(&dir.path().join("manifest.json")).unwrap();
        assert_eq!(m.refused, None);
    }
}
