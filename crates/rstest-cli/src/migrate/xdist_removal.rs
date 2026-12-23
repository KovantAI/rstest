//! `xdist-removal-check`: is it safe to uninstall pytest-xdist?
//!
//! rstest never needs pytest-xdist, but removing the package has sharp edges
//! that only show up once it is gone: xdist-only flags in `addopts` become a
//! pytest usage error, `-n` / `--dist` there were never read by rstest, code
//! importing `xdist` raises `ImportError`, xdist hook implementations fail
//! plugin validation, and plugins gating on `hasplugin("xdist")` change
//! behavior. This is a static scan over the pytest config, `PYTEST_ADDOPTS`,
//! the project's Python sources, and the installed pytest plugins, with the fix
//! per finding. `--xdist-trial` adds a run with xdist hidden from the plugin
//! manager (`-p no:xdist`). That drops its options and hook specs like an
//! uninstall, but the `xdist` module stays importable, so `import xdist`
//! sites are only caught by the static scan.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::Serialize;

use super::check::MigrateMeta;
use super::xdist_scan::{hook_specs, scan_plugin_source, scan_source};
use crate::config;
use crate::reporting::sink::Sink;
use crate::triage::bisect::{child_pins, run_selection, MAXFAIL_LIFT};
use crate::triage::{collect_session, run_session_capture, Outcomes, Phase};

/// The `--xdist-removal-json` document (schema 1). Fields are alphabetical, as
/// in the other migrate documents.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct XdistRemovalDoc {
    /// Every finding, blocking ones first.
    pub findings: Vec<RemovalFinding>,
    /// Envelope: `kind` is `"xdist-removal-check"`.
    pub meta: MigrateMeta,
    /// Whether pytest-xdist can be uninstalled now (no non-allowed blocking
    /// finding, and the trial passed when it ran).
    pub ready: bool,
    /// The `--xdist-trial` result: `null` when the trial was not requested.
    pub trial: Option<TrialReport>,
    /// The installed pytest-xdist version: `null` when it is not installed or
    /// the interpreter could not be probed.
    pub xdist_version: Option<String>,
}

/// One thing that breaks or changes when pytest-xdist is removed.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct RemovalFinding {
    /// Whether this location is on the `--migrate-allow` list.
    pub allowed: bool,
    /// Whether it breaks the run once xdist is gone (`false`: a behavior
    /// change or a warning).
    pub blocking: bool,
    /// The suggested fix.
    pub fix: String,
    /// Whether `--fix` rewrote the config to fix it (always `false` without
    /// `--fix`). A fixed finding no longer counts against `ready`.
    pub fixed: bool,
    /// Finding kind: `addopts_flag`, `addopts_ignored`, `required_plugin`,
    /// `ini_key`, `import`, `hook`, `hasplugin_gate`, `importorskip` (also a
    /// skip under a guarded `import xdist`), `plugin_import`, or `plugin_gate`.
    pub kind: String,
    /// Where it is: a config source (`pytest.ini addopts`, `PYTEST_ADDOPTS`)
    /// or `path:line`.
    pub location: String,
    /// The offending flag, key, or source line.
    pub text: String,
    /// What happens once pytest-xdist is gone.
    pub why: String,
}

/// Result of the `--xdist-trial` run with `-p no:xdist`.
#[derive(Serialize, Debug, Default)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct TrialReport {
    /// The tail of the child's stderr when the session never started.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The tail of the child's stderr when pytest-xdist is installed but the
    /// run with it loaded never started, so nothing could be compared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_error: Option<String>,
    /// Whether a run with pytest-xdist loaded was compared against (`false`
    /// when it isn't installed, so nothing can be called a regression).
    pub compared: bool,
    /// Tests that failed with xdist hidden.
    pub failed: usize,
    /// Tests that pass with pytest-xdist loaded but fail, skip, or are no
    /// longer collected with it hidden, every time they were re-run.
    pub regressions: Vec<String>,
    /// Tests that failed without pytest-xdist in the trial but passed when
    /// re-run without it: flaky, not a dependency on it. Not blocking.
    pub flaky: Vec<String>,
    /// Whether the session with xdist hidden started and reported outcomes.
    pub started: bool,
    /// Tests that ran with xdist hidden.
    pub tests: usize,
}

impl TrialReport {
    /// A trial blocks the removal when either session didn't start or a test
    /// regressed.
    fn passed(&self) -> bool {
        self.started && self.baseline_error.is_none() && self.regressions.is_empty()
    }
}

/// What the interpreter probe reports: the pytest-xdist version and the
/// source roots of every other installed `pytest11` plugin.
#[derive(serde::Deserialize, Default)]
struct Probe {
    xdist: Option<String>,
    plugins: Vec<ProbedPlugin>,
}

#[derive(serde::Deserialize)]
struct ProbedPlugin {
    dist: String,
    /// The top-level package dir (or module file) the entry point lives in.
    root: PathBuf,
    /// The entry point's own module file, the one pytest imports at startup.
    entry: Option<PathBuf>,
}

/// Lists pytest-xdist's version and each `pytest11` entry point's top-level
/// package (dir) or module (file). Imports nothing but `find_spec`'s parents.
const PROBE: &str = r#"
import importlib.metadata as md, importlib.util as u, json, os
out = {"xdist": None, "plugins": []}
try:
    out["xdist"] = md.version("pytest-xdist")
except Exception:
    pass
seen = set()
for dist in md.distributions():
    # One broken dist (stale dist-info, missing Name) must not sink the probe.
    try:
        name = dist.metadata.get("Name") or ""
        if name.lower().replace("_", "-") in ("pytest-xdist", "rstest"):
            continue
        eps = [ep for ep in dist.entry_points if ep.group == "pytest11"]
    except Exception:
        continue
    for ep in eps:
        try:
            mod = ep.value.split(":")[0].strip()
            top = u.find_spec(mod.split(".")[0])
            if top is None or not top.origin:
                continue
            spec = u.find_spec(mod) if "." in mod else top
            entry = spec.origin if spec is not None and spec.origin else None
        except Exception:
            continue
        root = os.path.dirname(top.origin) if top.submodule_search_locations else top.origin
        if (root, entry) in seen:
            continue
        seen.add((root, entry))
        out["plugins"].append({"dist": name, "root": root, "entry": entry})
print(json.dumps(out))
"#;

/// The probed plugins grouped by package root, each scanned once: a dist can
/// list several `pytest11` entry points in one package.
fn plugin_roots<'a>(
    plugins: impl Iterator<Item = &'a ProbedPlugin>,
) -> BTreeMap<PathBuf, (String, Vec<PathBuf>)> {
    let mut roots: BTreeMap<PathBuf, (String, Vec<PathBuf>)> = BTreeMap::new();
    for p in plugins {
        let (_, entries) = roots
            .entry(p.root.clone())
            .or_insert_with(|| (p.dist.clone(), Vec::new()));
        entries.extend(p.entry.clone());
    }
    roots
}

/// Whether importing the entry module `entry` runs `file`: the module itself,
/// or the `__init__.py` of any package on its import path.
fn imported_at_startup(file: &Path, entry: &Path) -> bool {
    file == entry
        || (file.file_name().is_some_and(|n| n == "__init__.py")
            && file.parent().is_some_and(|dir| entry.starts_with(dir)))
}

/// The plugin probe child, built without spawning it. It imports installed
/// plugins, so it gets the same secret scrubbing as a test worker.
fn probe_command(python: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new(python);
    cmd.args(["-c", PROBE])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    crate::scheduling::worker::scrub_secrets(&mut cmd);
    cmd
}

fn probe(python: &Path) -> Option<Probe> {
    let out = probe_command(python).output().ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

/// Run the check. Exit code: 0 = pytest-xdist can go, 1 = at least one
/// blocking finding (or a failed trial). An `Err` is an rstest error, which
/// the dispatcher turns into exit 2 like the other verdict commands. `allow`
/// holds location substrings that are reported but don't fail the gate.
/// `fix` rewrites the config findings in place first (see `xdist_fix`).
pub fn run_xdist_removal_check(
    python: &Path,
    args: &[String],
    json_path: Option<&Path>,
    allow: &[String],
    trial: bool,
    fix: bool,
    sink: &mut Sink,
) -> Result<i32> {
    let cwd = std::env::current_dir()?;
    let project = config::discover(&cwd, sink.err());
    let settings = config::rstest_settings(&cwd, sink.err());
    let root = project.rootdir.clone();
    let probed = probe(python);

    let mut findings = Vec::new();
    let ini_name = project
        .inifile
        .as_deref()
        .map(|p| rel(&root, p))
        .unwrap_or_else(|| "config".to_string());
    let is_allowed = |loc: &str| allow.iter().any(|p| loc.contains(p.as_str()));
    let mut hits = scan_addopts_hits(
        &project.addopts,
        &format!("{ini_name} addopts"),
        settings.dist.as_deref(),
    );
    let mut ini_findings = scan_ini_keys(&project.extra, &ini_name);
    let fixed = if fix {
        Some(super::xdist_fix::fix_config(
            &cwd,
            &project,
            &settings,
            &mut hits,
            &mut ini_findings,
            &is_allowed,
            &ini_name,
        )?)
    } else {
        None
    };
    findings.extend(hits.into_iter().map(|h| h.finding));
    if let Ok(env) = std::env::var("PYTEST_ADDOPTS") {
        findings.extend(scan_addopts(
            &config::shell_split(&env),
            "PYTEST_ADDOPTS",
            settings.dist.as_deref(),
        ));
    }
    findings.extend(ini_findings);
    let sources: Vec<(PathBuf, String)> = project_py_files(&root)
        .into_iter()
        .filter_map(|f| std::fs::read_to_string(&f).ok().map(|t| (f, t)))
        .collect();
    // Hook names the project declares itself (`pytest_addhooks` +
    // `@pytest.hookspec`): implementing those doesn't need pytest-xdist.
    let own_specs: BTreeSet<String> = sources.iter().flat_map(|(_, t)| hook_specs(t)).collect();
    for (file, text) in &sources {
        let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("");
        // pytest registers conftests and plugin modules, never test modules,
        // so a hook-named def in a test module is inert.
        let test_module = name != "conftest.py"
            && project
                .python_files
                .iter()
                .any(|pat| crate::collect::glob_match(pat, name));
        findings.extend(scan_source(
            text,
            &rel(&root, file),
            &own_specs,
            test_module,
        ));
    }
    let xdist_version = probed.as_ref().and_then(|p| p.xdist.clone());
    for (root, (dist, entries)) in plugin_roots(probed.iter().flat_map(|p| &p.plugins)) {
        for file in plugin_py_files(&root) {
            if let Ok(text) = std::fs::read_to_string(&file) {
                let is_entry = entries.iter().any(|e| imported_at_startup(&file, e));
                findings.extend(scan_plugin_source(
                    &text,
                    &dist,
                    &file.display().to_string(),
                    is_entry,
                ));
            }
        }
    }
    for f in &mut findings {
        f.allowed = is_allowed(&f.location);
    }
    // Blocking first, then in scan order (config, sources, plugins).
    findings.sort_by_key(|f| !f.blocking);

    sink.out_line(&match (&probed, &xdist_version) {
        (None, _) => {
            "pytest-xdist: could not probe the interpreter; scanning config and sources only"
                .to_string()
        }
        (Some(_), Some(v)) => format!("pytest-xdist: {v} installed"),
        (Some(_), None) => {
            "pytest-xdist: not installed (the findings below still break or change a run)"
                .to_string()
        }
    });
    if let Some(report) = &fixed {
        render_fix(report, sink);
    }
    let left: Vec<RemovalFinding> = findings.iter().filter(|f| !f.fixed).cloned().collect();
    render(&left, sink);

    let trial_report = if trial {
        // An unprobed interpreter may well have xdist: run the baseline then too.
        Some(run_trial(
            python,
            args,
            xdist_version.is_some() || probed.is_none(),
            sink,
        )?)
    } else {
        None
    };

    let blocking = left.iter().filter(|f| f.blocking && !f.allowed).count();
    let ready = blocking == 0 && trial_report.as_ref().is_none_or(TrialReport::passed);
    if ready {
        sink.out_line(match (&probed, &xdist_version) {
            (None, _) => {
                "==> ready: no blocking findings in config and sources (installed plugins \
                 were not checked: the interpreter probe failed)."
            }
            (Some(_), Some(_)) => {
                "==> ready: uninstall pytest-xdist and drop it from your dependency lists."
            }
            (Some(_), None) => "==> ready: nothing depends on pytest-xdist.",
        });
    } else {
        sink.out_line(&format!(
            "==> not ready: {blocking} blocking finding(s){}. Fix them before uninstalling \
             pytest-xdist.",
            if trial_report.as_ref().is_some_and(|t| !t.passed()) {
                " and a failing trial"
            } else {
                ""
            }
        ));
    }
    if !trial && ready && xdist_version.is_some() {
        sink.out_line("    Prove it first: `rstest xdist-removal-check --xdist-trial` runs the suite with xdist hidden.");
    }

    if let Some(path) = json_path {
        let doc = XdistRemovalDoc {
            findings,
            meta: MigrateMeta {
                kind: "xdist-removal-check".to_string(),
                runner: "rstest".to_string(),
                schema: 1,
            },
            ready,
            trial: trial_report,
            xdist_version,
        };
        crate::reporting::write_output(path, serde_json::to_string_pretty(&doc)?)?;
    }
    Ok(if ready { 0 } else { 1 })
}

/// What `--fix` changed and what it left, before the remaining findings.
fn render_fix(report: &super::xdist_fix::FixReport, sink: &mut Sink) {
    if report.changes.is_empty() {
        sink.out_line("--fix: nothing to change in the config.");
    } else {
        sink.out_line("--fix: rewrote the config (review it with `git diff`):");
        for c in &report.changes {
            sink.out_line(&format!("    {c}"));
        }
    }
    for n in &report.notes {
        sink.out_line(&format!("    note: {n}"));
    }
    sink.out_line("");
}

/// The human report: findings grouped by kind, one fix line each.
fn render(findings: &[RemovalFinding], sink: &mut Sink) {
    if findings.is_empty() {
        sink.out_line("  no findings: config, sources and plugins don't depend on pytest-xdist.\n");
        return;
    }
    let blocking = findings.iter().filter(|f| f.blocking && !f.allowed).count();
    let allowed = findings.iter().filter(|f| f.allowed).count();
    let allowed_note = if allowed > 0 {
        format!(", {allowed} allowed")
    } else {
        String::new()
    };
    sink.out_line(&format!(
        "  {} finding(s), {blocking} blocking{allowed_note}:\n",
        findings.len()
    ));
    for f in findings {
        let tag = match (f.blocking, f.allowed) {
            (_, true) => "ALLOWED",
            (true, false) => "BLOCKS",
            (false, false) => "CHANGES",
        };
        let mut text = f.text.clone();
        crate::text::truncate_on_boundary(&mut text, 90);
        sink.out_line(&format!("  [{tag}] {}: {text}", f.location));
        sink.out_line(&format!("    {}", f.why));
        sink.out_line(&format!("    FIX: {}\n", f.fix));
    }
}

/// Run the suite with xdist hidden (`-p no:xdist`, which drops its options and
/// hook specs as an uninstall does, though `import xdist` still succeeds) and,
/// when xdist is (or may be) installed, once
/// more with it loaded, to name the tests that only pass with it.
fn run_trial(
    python: &Path,
    args: &[String],
    xdist_installed: bool,
    sink: &mut Sink,
) -> Result<TrialReport> {
    let base: Vec<String> = args
        .iter()
        .cloned()
        .chain([MAXFAIL_LIFT.to_string()])
        .collect();
    let (mut baseline, baseline_stderr) = if xdist_installed {
        sink.warn("rstest xdist-removal-check: running the suite with pytest-xdist loaded…");
        run_session_capture(python, &[], &base)?
    } else {
        (None, String::new())
    };
    let baseline_error = baseline_failure(xdist_installed, baseline.as_ref(), &baseline_stderr);
    if baseline_error.is_some() {
        // Nothing to compare against: don't treat an empty report as a baseline.
        baseline = None;
    }
    sink.warn(
        "rstest xdist-removal-check: running the suite with pytest-xdist hidden (-p no:xdist)…",
    );
    let hidden_args: Vec<String> = base
        .iter()
        .cloned()
        .chain(["-p".to_string(), "no:xdist".to_string()])
        .collect();
    let (hidden, stderr) = run_session_capture(python, &[], &hidden_args)?;
    let mut report = trial_report(baseline.as_ref(), hidden.as_ref(), &stderr);
    report.baseline_error = baseline_error;
    if !report.regressions.is_empty() {
        sink.warn(&format!(
            "rstest xdist-removal-check: re-running {} test(s) that regressed, pytest-xdist hidden…",
            report.regressions.len()
        ));
        let candidates = std::mem::take(&mut report.regressions);
        report.regressions = confirm_regressions(python, &hidden_args, &candidates)?;
        report.flaky = candidates
            .into_iter()
            .filter(|id| !report.regressions.contains(id))
            .collect();
        // `failed` is reported as "fail with pytest-xdist loaded too": the
        // flaky ones passed with it, so they don't belong in that count.
        let flaky_failed = report
            .flaky
            .iter()
            .filter(|id| {
                hidden
                    .as_ref()
                    .and_then(|h| h.get(*id))
                    .is_some_and(|r| r.phase == Phase::Fail)
            })
            .count();
        report.failed -= flaky_failed;
    }
    render_trial(&report, sink);
    Ok(report)
}

/// Re-runs of a test that regressed in the trial before it counts against the
/// uninstall: one full run can't tell a flaky test from one that needs
/// pytest-xdist.
const CONFIRM_RUNS: usize = 2;

/// The `candidates` that still fail, skip or go missing with pytest-xdist
/// hidden in every one of [`CONFIRM_RUNS`] re-runs of just them (serial, the
/// trial's options, paths dropped). One that passes in any re-run is flaky:
/// it failed in the trial for some other reason (an order or a parallel
/// race), while a real dependency on pytest-xdist fails every time.
fn confirm_regressions(
    python: &Path,
    hidden_args: &[String],
    candidates: &[String],
) -> Result<Vec<String>> {
    let options: Vec<String> = hidden_args
        .iter()
        .zip(crate::cli::positional_mask(hidden_args))
        .filter(|(_, positional)| !positional)
        .map(|(a, _)| a.clone())
        .collect();
    // Pin the re-runs to the collection's rootdir and config, as bisect does:
    // they select by absolute path, which can resolve another config.
    let collected = collect_session(python, &options)?;
    let Some(rootdir) = collected.rootdir.map(PathBuf::from) else {
        return Ok(candidates.to_vec());
    };
    let mut args = match &collected.inifile {
        Some(ini) => {
            let cut = collected.confcutdir.map_or(rootdir.clone(), PathBuf::from);
            child_pins(&rootdir, Path::new(ini), &cut)
        }
        None => vec!["--rootdir".into(), rootdir.display().to_string()],
    };
    args.extend(options);
    let mut failing = candidates.to_vec();
    for _ in 0..CONFIRM_RUNS {
        if failing.is_empty() {
            break;
        }
        let out = run_selection(python, &rootdir, &args, &failing)?;
        failing = still_failing(&failing, &out);
    }
    Ok(failing)
}

/// The `ids` that didn't pass in `out` (failed, skipped or not collected).
fn still_failing(ids: &[String], out: &Outcomes) -> Vec<String> {
    ids.iter()
        .filter(|id| out.get(*id).is_none_or(|r| r.phase != Phase::Pass))
        .cloned()
        .collect()
}

/// The stderr tail when pytest-xdist is installed but the run with it loaded
/// didn't start: no report at all, or an empty one next to an error (a usage
/// error or INTERNALERROR still writes a report, with no tests).
fn baseline_failure(
    xdist_installed: bool,
    baseline: Option<&Outcomes>,
    stderr: &str,
) -> Option<String> {
    let failed =
        baseline.is_none_or(|b| b.is_empty() && stderr.to_ascii_lowercase().contains("error"));
    (xdist_installed && failed).then(|| stderr_tail(stderr, 12))
}

/// Compare the two trial runs. `baseline` is `None` when xdist isn't
/// installed (or that run didn't start): then only the hidden run's own
/// failures are counted, with nothing to call a regression.
fn trial_report(
    baseline: Option<&Outcomes>,
    hidden: Option<&Outcomes>,
    stderr: &str,
) -> TrialReport {
    // A pytest usage error still writes a report, with no tests: treat an
    // empty run as not started when the baseline had tests or pytest errored.
    let hidden = hidden.filter(|h| {
        !h.is_empty()
            || !(baseline.is_some_and(|b| !b.is_empty())
                || stderr.to_ascii_lowercase().contains("error"))
    });
    let Some(hidden) = hidden else {
        return TrialReport {
            error: Some(stderr_tail(stderr, 12)),
            ..TrialReport::default()
        };
    };
    let regressions = baseline
        .into_iter()
        .flatten()
        .filter(|(id, rec)| {
            // Failing or skipping without it: either way the uninstall loses it.
            rec.phase == Phase::Pass && hidden.get(*id).is_none_or(|h| h.phase != Phase::Pass)
        })
        .map(|(id, _)| id.clone())
        .collect();
    TrialReport {
        baseline_error: None,
        compared: baseline.is_some(),
        error: None,
        failed: hidden.values().filter(|r| r.phase == Phase::Fail).count(),
        flaky: Vec::new(),
        regressions,
        started: true,
        tests: hidden.len(),
    }
}

fn render_trial(t: &TrialReport, sink: &mut Sink) {
    if let Some(err) = &t.baseline_error {
        sink.out_line(
            "TRIAL: the session did not start with pytest-xdist loaded, so nothing was compared:",
        );
        for line in err.lines() {
            sink.out_line(&format!("    {line}"));
        }
    }
    if !t.started {
        sink.out_line("TRIAL: the session did not start with pytest-xdist hidden:");
        for line in t.error.as_deref().unwrap_or("").lines() {
            sink.out_line(&format!("    {line}"));
        }
        return;
    }
    if !t.flaky.is_empty() {
        sink.out_line(&format!(
            "TRIAL: {} test(s) failed without pytest-xdist but passed when re-run without it \
             (flaky, not a dependency on it; not blocking):",
            t.flaky.len()
        ));
        for id in t.flaky.iter().take(10) {
            sink.out_line(&format!("    {id}"));
        }
        if t.flaky.len() > 10 {
            sink.out_line(&format!("    … and {} more", t.flaky.len() - 10));
        }
    }
    if t.regressions.is_empty() {
        let note = match (t.failed, t.compared) {
            (0, _) => String::new(),
            (n, true) => format!(" ({n} failed, and fail with pytest-xdist loaded too)"),
            (n, false) if t.baseline_error.is_some() => format!(" ({n} failed)"),
            (n, false) => {
                format!(" ({n} failed; pytest-xdist isn't installed, nothing to compare)")
            }
        };
        sink.out_line(&format!(
            "TRIAL: {} test(s) ran with pytest-xdist hidden, none regressed{note}.",
            t.tests
        ));
        return;
    }
    sink.out_line(&format!(
        "TRIAL: {} test(s) pass with pytest-xdist loaded but fail or skip without it:",
        t.regressions.len()
    ));
    for id in t.regressions.iter().take(10) {
        sink.out_line(&format!("    {id}"));
    }
    if t.regressions.len() > 10 {
        sink.out_line(&format!("    … and {} more", t.regressions.len() - 10));
    }
}

/// The last `n` non-blank lines of a child's stderr.
fn stderr_tail(stderr: &str, n: usize) -> String {
    let lines: Vec<&str> = stderr.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

fn rel(root: &Path, p: &Path) -> String {
    p.strip_prefix(root).unwrap_or(p).display().to_string()
}

/// Project `.py` files, pruning caches, VCS dirs, virtualenvs and hidden dirs
/// (the same walk shape as the `--changed` import graph).
fn project_py_files(root: &Path) -> Vec<PathBuf> {
    let walker = ignore::WalkBuilder::new(root)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .filter_entry(|e| {
            let n = e.file_name().to_str().unwrap_or("");
            !matches!(n, "__pycache__" | ".git" | "node_modules" | "site-packages")
                && !e.path().join("pyvenv.cfg").exists()
        })
        .build();
    walker
        .flatten()
        .filter(|e| {
            e.file_type().is_some_and(|t| t.is_file())
                && e.path().extension().and_then(|x| x.to_str()) == Some("py")
        })
        .map(ignore::DirEntry::into_path)
        .collect()
}

/// An installed plugin's `.py` files: the module itself, or its package tree.
fn plugin_py_files(root: &Path) -> Vec<PathBuf> {
    if root.is_file() {
        return vec![root.to_path_buf()];
    }
    ignore::WalkBuilder::new(root)
        .standard_filters(false)
        .build()
        .flatten()
        .filter(|e| {
            e.file_type().is_some_and(|t| t.is_file())
                && e.path().extension().and_then(|x| x.to_str()) == Some("py")
        })
        .map(ignore::DirEntry::into_path)
        .collect()
}

/// pytest-xdist options that only parse while the plugin is loaded. Each is
/// `(flag, takes_value, fix)`; `-n` / `--dist` / `-p xdist` are handled apart.
const XDIST_ONLY: &[(&str, bool, &str)] = &[
    (
        "-d",
        false,
        "drop it: it is xdist's `--dist load` shorthand, which is rstest's default",
    ),
    (
        "--maxprocesses",
        true,
        "drop it: rstest has no separate cap, pass `-n` instead",
    ),
    (
        "--max-worker-restart",
        true,
        "drop it: rstest respawns crashed workers on a fixed budget",
    ),
    (
        "--max-slave-restart",
        true,
        "drop it: rstest respawns crashed workers on a fixed budget",
    ),
    (
        "--tx",
        true,
        "drop it: rstest runs local workers only, no execnet gateways",
    ),
    (
        "--px",
        true,
        "drop it: rstest runs local workers only, no execnet gateways",
    ),
    (
        "--rsyncdir",
        true,
        "drop it: rstest runs local workers, nothing to sync",
    ),
    (
        "--rsyncignore",
        true,
        "drop it: rstest runs local workers, nothing to sync",
    ),
    (
        "--testrunuid",
        true,
        "drop it: rstest generates the run uid (the `testrun_uid` fixture)",
    ),
    (
        "--maxschedchunk",
        true,
        "drop it: rstest's scheduler has no chunk setting",
    ),
    (
        "--loadscope-reorder",
        false,
        "drop it: rstest's scheduler has no such setting",
    ),
    (
        "--no-loadscope-reorder",
        false,
        "drop it: rstest's scheduler has no such setting",
    ),
    ("-f", false, "drop it and use `rstest --watch` instead"),
    (
        "--looponfail",
        false,
        "drop it and use `rstest --watch` instead",
    ),
];

const GONE: &str = "a pytest usage error (exit 4, `unrecognized arguments`) once pytest-xdist \
                    is gone; while installed it parses but does nothing under rstest";

/// Scan one `addopts` source (ini `addopts` or `PYTEST_ADDOPTS`) for xdist
/// options. `tool_dist` is `[tool.rstest] dist`, to tell a mode that is
/// already carried over from one that is silently lost.
fn scan_addopts(tokens: &[String], source: &str, tool_dist: Option<&str>) -> Vec<RemovalFinding> {
    scan_addopts_hits(tokens, source, tool_dist)
        .into_iter()
        .map(|h| h.finding)
        .collect()
}

/// What `--fix` does with one `addopts` finding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum AddoptsEdit {
    /// Drop the tokens.
    Drop,
    /// Drop the tokens and set `[tool.rstest] <key> = <value>`, unless it is
    /// already set to something else (then keep them: a conflict).
    Set(&'static str, String),
    /// `--dist no`: serial, so `numprocesses = 0`, unless the same `addopts`
    /// has `-n` (then xdist's `load`, rstest's default: just drop it).
    DistNo,
    /// Leave it as reported (a value rstest can't carry over).
    Keep,
}

/// One `addopts` finding, with the tokens it covers and its `--fix` edit.
#[derive(Debug, Clone)]
pub(super) struct AddoptsHit {
    pub finding: RemovalFinding,
    pub tokens: std::ops::Range<usize>,
    pub edit: AddoptsEdit,
}

pub(super) fn scan_addopts_hits(
    tokens: &[String],
    source: &str,
    tool_dist: Option<&str>,
) -> Vec<AddoptsHit> {
    let finding = |kind: &str, text: String, why: &str, fix: String| RemovalFinding {
        allowed: false,
        fixed: false,
        blocking: true,
        fix,
        kind: kind.to_string(),
        location: source.to_string(),
        text,
        why: why.to_string(),
    };
    let mut out = Vec::new();
    let mut hit = |kind: &str, i: usize, used: usize, why: &str, fix: String, edit| {
        out.push(AddoptsHit {
            finding: finding(kind, tokens[i..i + used].join(" "), why, fix),
            tokens: i..i + used,
            edit,
        });
    };
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i].as_str();
        let next = tokens.get(i + 1).map(String::as_str);
        // (flag, value, tokens consumed) for a value flag in `--f v`, `--f=v`,
        // or (short flags only) attached `-fv` form.
        let value_of = |flag: &str| -> Option<(Option<&str>, usize)> {
            if tok == flag {
                return Some((next, if next.is_some() { 2 } else { 1 }));
            }
            let rest = tok.strip_prefix(flag)?;
            if let Some(v) = rest.strip_prefix('=') {
                return Some((Some(v), 1));
            }
            (flag.len() == 2 && !rest.is_empty()).then_some((Some(rest), 1))
        };
        if let Some((v, used)) = value_of("-n").or_else(|| value_of("--numprocesses")) {
            // xdist's `logical` (logical cores) is what rstest's `auto` counts.
            let v = match v.unwrap_or("auto") {
                "logical" => "auto",
                v => v,
            };
            let key = if v.parse::<u32>().is_ok() {
                v.to_string()
            } else {
                format!("\"{v}\"")
            };
            let edit = if config::is_valid_numprocesses(v) {
                AddoptsEdit::Set("numprocesses", v.to_string())
            } else {
                AddoptsEdit::Keep
            };
            hit(
                "addopts_ignored",
                i,
                used,
                "rstest never reads `-n` from addopts (it picks the worker count itself), and \
                 it becomes a pytest usage error (exit 4) once pytest-xdist is gone",
                format!(
                    "drop it; pass `rstest -n {v}` or set `[tool.rstest] numprocesses = {key}`"
                ),
                edit,
            );
            i += used;
            continue;
        }
        if let Some((v, used)) = value_of("--dist") {
            let v = v.unwrap_or("");
            let fix = match v {
                "no" => "drop it; use `rstest -n 0` for a single process".to_string(),
                "worksteal" => {
                    "drop it; rstest's default `load` already dispatches slowest-first".to_string()
                }
                _ if tool_dist == Some(v) => {
                    format!("drop it: `[tool.rstest] dist = \"{v}\"` already carries the mode")
                }
                _ => format!("drop it and set `[tool.rstest] dist = \"{v}\"`"),
            };
            let edit = match v {
                "load" | "worksteal" => AddoptsEdit::Drop,
                "no" => AddoptsEdit::DistNo,
                "loadfile" | "loadscope" | "loadgroup" | "each" => {
                    AddoptsEdit::Set("dist", v.to_string())
                }
                _ => AddoptsEdit::Keep,
            };
            let why = if matches!(v, "loadgroup" | "loadscope" | "loadfile") && tool_dist != Some(v)
            {
                "rstest never reads `--dist` from addopts, so this run already uses `load` and \
                 loses the grouping (`xdist_group` / scope / file co-location) with no warning; \
                 once pytest-xdist is gone it is a pytest usage error (exit 4)"
            } else {
                "rstest never reads `--dist` from addopts, and it becomes a pytest usage error \
                 (exit 4) once pytest-xdist is gone"
            };
            hit("addopts_ignored", i, used, why, fix, edit);
            i += used;
            continue;
        }
        if let Some((Some(v), used)) = value_of("-p") {
            if v == "xdist" || v.starts_with("xdist.") {
                hit(
                    "addopts_flag",
                    i,
                    used,
                    "pytest can't load the plugin once pytest-xdist is gone, and stops before \
                     collecting",
                    "drop it".to_string(),
                    AddoptsEdit::Drop,
                );
            }
            i += used;
            continue;
        }
        let mut matched = false;
        for (flag, takes_value, fix) in XDIST_ONLY {
            let used = if *takes_value {
                value_of(flag).map(|(_, used)| used)
            } else {
                (tok == *flag).then_some(1)
            };
            if let Some(used) = used {
                hit(
                    "addopts_flag",
                    i,
                    used,
                    GONE,
                    (*fix).to_string(),
                    AddoptsEdit::Drop,
                );
                i += used;
                matched = true;
                break;
            }
        }
        if !matched {
            i += 1;
        }
    }
    out
}

/// Scan the rest of the pytest config section: `required_plugins` naming
/// pytest-xdist, and xdist's own ini keys.
pub(super) fn scan_ini_keys(
    extra: &[(String, Vec<String>)],
    ini_name: &str,
) -> Vec<RemovalFinding> {
    let mut out = Vec::new();
    for (key, values) in extra {
        match key.as_str() {
            "required_plugins" => {
                for v in values {
                    let name = v.split(['<', '>', '=', '!', '~']).next().unwrap_or("");
                    if name.eq_ignore_ascii_case("pytest-xdist") {
                        out.push(RemovalFinding {
                            allowed: false,
                            fixed: false,
                            blocking: true,
                            fix: "remove `pytest-xdist` from `required_plugins`".to_string(),
                            kind: "required_plugin".to_string(),
                            location: format!("{ini_name} required_plugins"),
                            text: v.clone(),
                            why: "pytest refuses to start (`Missing required plugins: \
                                  pytest-xdist`) once it is gone"
                                .to_string(),
                        });
                    }
                }
            }
            "rsyncdirs" | "rsyncignore" | "looponfailroots" => out.push(RemovalFinding {
                allowed: false,
                fixed: false,
                blocking: false,
                fix: format!("remove `{key}`: rstest has no equivalent"),
                kind: "ini_key".to_string(),
                location: format!("{ini_name} {key}"),
                text: format!("{key} = {}", values.join(" ")),
                why: "an unknown ini key once pytest-xdist is gone: a PytestConfigWarning, and \
                      an error under `--strict-config`"
                    .to_string(),
            }),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests;
