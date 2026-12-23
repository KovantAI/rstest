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

const SCHEMA: u32 = 1;

/// The manifest as stored: a [`Manifest`] with a `schema` key beside its
/// fields (the zygote reads the fields and ignores `schema`).
#[derive(Serialize, Deserialize)]
struct Stored<M> {
    schema: u32,
    #[serde(flatten)]
    manifest: M,
}

impl cache::Versioned for Stored<Manifest> {
    const SCHEMA: u32 = SCHEMA;
    fn schema(&self) -> u32 {
        self.schema
    }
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
        if !crate::incremental::coverage_skip::coverage_requested(args)
            || args.iter().any(|a| a == "--no-cov")
        {
            return None;
        }
        let mut cov_args = crate::incremental::cov_scope::coverage_args(args);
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

/// The manifest at `path`; None when missing, corrupt or of another schema
/// (an unversioned one from an older rstest), so the run records afresh.
pub(crate) fn load(path: &Path) -> Option<Manifest> {
    cache::load_versioned::<Stored<Manifest>>(path).map(|s| s.manifest)
}

/// Write `manifest` stamped with the schema (best effort, atomic).
pub(crate) fn store(path: &Path, manifest: &Manifest) {
    let doc = Stored {
        schema: SCHEMA,
        manifest,
    };
    if let Ok(bytes) = serde_json::to_vec(&doc) {
        let _ = cache::write_atomic(path, &bytes);
    }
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
pub fn finish(
    run: WarmRun,
    record: Record,
    sink: &mut Sink,
) -> Option<crate::reporting::report::WarmStats> {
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
        store(&run.path, &manifest);
    }
    outcome.map(|o| crate::reporting::report::WarmStats {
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
mod tests;
