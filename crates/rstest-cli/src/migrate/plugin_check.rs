//! `rstest plugin-check`: run a pytest plugin's own test suite (the cwd) under
//! plain pytest, under rstest in a real pool, and, only when the pool run
//! differs, under rstest `-n 0`. Prints one row in the
//! `docs/reference/top-100-plugins.md` table format, so a plugin author gets
//! the same verdict the corpus gives the top 100, and can keep it in CI.

use std::path::Path;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::check::MigrateMeta;
use super::try_cmd::{
    compute_parity, dead_master_warnings, not_comparable, pytest_leg, red_note, rstest_leg,
    time_run, TimedRun,
};
use crate::cli::split_args;
use crate::reporting::sink::Sink;
use crate::scheduling::worker;
use crate::triage::Phase;

/// The compatibility verdict, a subset of the top-100 marks: 🟦 Native and
/// ➖ N/A are judgment calls this command never makes.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "kebab-case")]
pub enum Verdict {
    /// Identical to pytest in the pool, and nothing found that the pool drops.
    Works,
    /// Identical to pytest in the pool, but the plugin has code that waits for
    /// an xdist controller, or paints the terminal, which rstest owns.
    Caveat,
    /// Differs in the pool, identical at `-n 0`: run single-worker.
    #[serde(rename = "n0")]
    SerialOnly,
    /// Differs at `-n 0` too: a pytest version difference or an rstest bug.
    DiffersSerially,
}

impl Verdict {
    fn mark(self) -> &'static str {
        match self {
            Verdict::Works => "✅ Works",
            Verdict::Caveat => "⚠️ Caveat",
            Verdict::SerialOnly => "🔶 `-n 0`",
            Verdict::DiffersSerially => "❓ Differs serially",
        }
    }
}

/// The verdict table: pool parity, `-n 0` parity (`None` when not run, i.e.
/// the pool was identical) and whether it has code the pool drops ([`caveats`]).
fn verdict(pool_identical: bool, serial_identical: Option<bool>, caveat: bool) -> Verdict {
    match (pool_identical, serial_identical) {
        (true, _) if caveat => Verdict::Caveat,
        (true, _) => Verdict::Works,
        (false, Some(true)) => Verdict::SerialOnly,
        (false, _) => Verdict::DiffersSerially,
    }
}

/// The plugin under test, from the probe.
#[derive(Serialize, Default)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PluginInfo {
    /// The distribution installed from the cwd, else `[project].name` from
    /// `./pyproject.toml`, else the cwd's name; PEP 503-normalized.
    pub name: String,
    /// The installed distribution's version; absent when it isn't installed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Its `pytest11` entry points (`name = module`); empty when it has none,
    /// in which case workers load it only through the suite's own conftest.
    pub entry_points: Vec<String>,
    /// Its command-line flags that rstest owns too: before a `--`, rstest
    /// takes them and the plugin never sees them.
    pub shadowed_flags: Vec<String>,
    /// What it paints on the terminal while tests run, not shown at `-n >= 2`:
    /// `pytest_report_teststatus`, or its `TerminalReporter` subclasses.
    pub terminal: Vec<String>,
    /// Whether the pool's workers loaded it through its entry point (report-json's
    /// `meta.plugins`). False also when the suite loads it by module name.
    pub loaded: bool,
}

/// One leg's result.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct Leg {
    /// `pytest`, `rstest` (the pool) or `rstest -n 0`.
    pub label: &'static str,
    /// The `-n` it ran at (`–` for pytest).
    pub n: String,
    /// Tests recorded.
    pub tests: usize,
    /// Wall time, seconds.
    pub wall: f64,
    /// Tests that differ from the pytest baseline (outcome, or present on one
    /// side only). Absent for the baseline itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub differ: Option<usize>,
}

/// The `--plugin-check-json` document (schema 1). Written only when there is
/// a verdict; a run with none removes a stale file instead.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PluginCheckDoc {
    /// Envelope: producer, document kind (`"plugin-check"`) and schema version.
    pub meta: MigrateMeta,
    /// The plugin under test.
    pub plugin: PluginInfo,
    /// The verdict.
    pub verdict: Verdict,
    /// The legs that ran, baseline first.
    pub legs: Vec<Leg>,
    /// The dead-master-path warnings from the pool run, verbatim.
    pub dead_master: Vec<String>,
    /// The top-100 table row, as printed.
    pub row: String,
}

/// PEP 503 normalization, so `pytest_foo`, `Pytest.Foo` and `pytest-foo` match.
fn normalize(name: &str) -> String {
    name.to_ascii_lowercase().replace(['_', '.'], "-")
}

/// The plugin's name: `[project].name` from `pyproject` text, else `dir`.
fn plugin_name(pyproject: Option<&str>, dir: &str) -> String {
    pyproject
        .and_then(|t| toml::from_str::<toml::Table>(t).ok())
        .and_then(|d| d.get("project")?.get("name")?.as_str().map(str::to_string))
        .unwrap_or_else(|| dir.to_string())
}

/// Whether a dead-master warning is about this plugin (its label is
/// `<dist> <version>`) rather than another installed plugin or a conftest.
fn names_plugin(line: &str, name: &str) -> bool {
    normalize(line).starts_with(&format!("rstest: warning: {} ", normalize(name)))
}

/// What `rstest_worker.pluginprobe` reports about the installed plugin; all
/// empty when it isn't installed or the probe failed.
#[derive(Deserialize, Default, Debug, PartialEq)]
#[serde(default)]
struct Probe {
    name: Option<String>,
    version: Option<String>,
    /// `pytest11` entry points, `name = module`.
    eps: Vec<String>,
    /// Command-line flags the plugin adds to pytest's parser.
    flags: Vec<String>,
    /// What it paints on the terminal while tests run.
    terminal: Vec<String>,
}

/// Probe the distribution installed from `cwd` (PEP 610 `direct_url.json`, so
/// `pip install -e .` from a setup.py-only repo or a checkout whose directory
/// isn't the distribution's name is still found); else the one named `name`.
fn probe(python: &Path, cwd: &Path, name: &str) -> Probe {
    let mut cmd = std::process::Command::new(python);
    cmd.args(["-m", "rstest_worker.pluginprobe", name])
        .arg(cwd)
        .env("PYTHONPATH", worker::worker_pythonpath())
        .stderr(std::process::Stdio::null());
    worker::scrub_secrets(&mut cmd);
    cmd.output()
        .ok()
        .and_then(|o| serde_json::from_slice(&o.stdout).ok())
        .unwrap_or_default()
}

/// The plugin's flags that rstest takes from its command line before pytest
/// sees them. Asked of [`split_args`] itself, with a value after the flag so
/// `--output DIR` (forwarded unless DIR is an rstest style) doesn't count.
fn shadowed(flags: &[String]) -> Vec<String> {
    flags
        .iter()
        .filter(|f| {
            let (own, _) = split_args([f.to_string(), "value".to_string()]);
            own.contains(f)
        })
        .cloned()
        .collect()
}

/// Whether report-json's `meta.plugins` (`<name> <version>`) lists `name`.
fn loaded(plugins: &[String], name: &str) -> bool {
    plugins
        .iter()
        .filter_map(|p| p.split(' ').next())
        .any(|p| normalize(p) == normalize(name))
}

/// The top-100 table header (columns: #, Plugin, ~Downloads, Verdict, V, Note).
const HEADER: &str = "| # | Plugin | ~Downloads | Verdict | V | Note |\n|---|---|---|---|---|---|";

/// What the pool drops though the suite is identical, as note clauses.
fn caveats(dead_master: bool, terminal: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    if dead_master {
        out.push(
            "it has code that runs only on an xdist controller; check that path by hand".into(),
        );
    }
    if !terminal.is_empty() {
        out.push(format!(
            "it paints the terminal ({}), which shows only at -n 0",
            terminal.join(", ")
        ));
    }
    out
}

fn autoload_off() -> bool {
    std::env::var_os("PYTEST_DISABLE_PLUGIN_AUTOLOAD").is_some()
}

/// The warning for a plugin whose entry point exists but loaded in no worker
/// (`-p no:<name>` in addopts): the verdict then says little about it. With
/// autoload off, [`identify`] already said so.
fn not_loaded_note(plugin: &PluginInfo, autoload_off: bool) -> Option<String> {
    (!autoload_off && !plugin.entry_points.is_empty() && !plugin.loaded).then(|| {
        format!(
            "rstest plugin-check: note: the workers did not load {} through its entry point \
             (is there a `-p no:` in addopts?): the verdict covers it only where the suite loads it itself.",
            plugin.name
        )
    })
}

/// The note's sentence on flags rstest takes first; empty when there are none.
fn shadowed_note(flags: &[String]) -> String {
    if flags.is_empty() {
        return String::new();
    }
    let list: Vec<String> = flags.iter().map(|f| format!("`{f}`")).collect();
    format!(
        " rstest owns {} on its command line; pass the plugin's after `--`.",
        list.join(", ")
    )
}

/// The row's note. `versions` is the baseline's "Python X, pytest Y".
fn note(
    v: Verdict,
    tests: usize,
    pool_n: &str,
    pool_differ: usize,
    versions: &str,
    caveats: &[String],
) -> String {
    let at = format!("-n {pool_n}");
    let body = match v {
        Verdict::Works => format!("Own suite: {tests} tests identical to pytest at {at}"),
        Verdict::Caveat => format!(
            "Own suite: {tests} tests identical to pytest at {at}, but {}",
            caveats.join("; ")
        ),
        Verdict::SerialOnly => format!(
            "Own suite: {pool_differ} of {tests} tests differ from pytest at {at}, \
             identical at -n 0"
        ),
        Verdict::DiffersSerially => format!(
            "Own suite: {pool_differ} of {tests} tests differ from pytest at {at} and at -n 0 \
             (a pytest version difference or an rstest bug; file an issue)"
        ),
    };
    format!("{body} (rstest {}, {versions}).", env!("CARGO_PKG_VERSION"))
}

/// One table row; `|` in a cell is escaped so it can't split the row.
fn row(name: &str, v: Verdict, note: &str) -> String {
    let esc = |s: &str| s.replace('|', "\\|");
    format!(
        "| – | {} | – | {} | V | {} |",
        esc(name),
        v.mark(),
        esc(note)
    )
}

/// `args` plus a pytest cache directory of the leg's own. Plugins keep state
/// there (pytest-pylint skips the files that passed last time), so a shared
/// one makes the later legs differ from the first.
fn with_own_cache(args: &[String], tmp: &Path, leg: &str) -> Vec<String> {
    let dir = tmp.join(format!("plugin-check-cache-{leg}"));
    let _ = std::fs::remove_dir_all(&dir);
    let mut out = args.to_vec();
    out.extend(["-o".into(), format!("cache_dir={}", dir.display())]);
    out
}

fn leg(label: &'static str, n: &str, run: &TimedRun, differ: Option<usize>) -> Leg {
    Leg {
        label,
        n: n.to_string(),
        tests: run.outcomes.as_ref().map_or(0, |o| o.len()),
        wall: run.wall,
        differ,
    }
}

/// No verdict: say why, drop a stale JSON document, exit 2.
fn no_verdict(sink: &mut Sink, json: Option<&Path>, reason: &str) -> i32 {
    if let Some(p) = json {
        let _ = std::fs::remove_file(p);
    }
    sink.out_line(&format!(
        "rstest plugin-check: no verdict: {reason}.\n\
         The suite must collect cleanly and run at least one test under both runners \
         (check `python -m pytest -q`)."
    ));
    2
}

/// Find the plugin in the cwd and say on stderr when it can't be auto-loaded.
/// `loaded` stays false until the pool leg has run.
fn identify(python: &Path, sink: &mut Sink) -> Result<PluginInfo> {
    let cwd = std::env::current_dir()?;
    let dir = cwd
        .file_name()
        .map_or_else(String::new, |d| d.to_string_lossy().into_owned());
    let name = plugin_name(
        std::fs::read_to_string(cwd.join("pyproject.toml"))
            .ok()
            .as_deref(),
        &dir,
    );
    let found = probe(python, &cwd, &name);
    let name = normalize(&found.name.unwrap_or(name));
    if found.eps.is_empty() {
        sink.warn(&format!(
            "rstest plugin-check: note: {name} is not installed with a pytest11 entry point \
             (pip install -e .): workers load it only through the suite's own conftest/pytester."
        ));
    }
    if autoload_off() {
        sink.warn(
            "rstest plugin-check: note: PYTEST_DISABLE_PLUGIN_AUTOLOAD is set, so the entry \
             point was not auto-loaded in either run.",
        );
    }
    Ok(PluginInfo {
        name,
        version: found.version,
        entry_points: found.eps,
        shadowed_flags: shadowed(&found.flags),
        terminal: found.terminal,
        loaded: false,
    })
}

/// `rstest plugin-check`: see the module doc. Progress and notes go to stderr,
/// the table to stdout. Exit 0 ✅ Works, 1 any other verdict, 2 no verdict.
pub fn run_plugin_check(
    python: &Path,
    args: &[String],
    json: Option<&Path>,
    sink: &mut Sink,
) -> Result<i32> {
    let mut plugin = identify(python, sink)?;
    let tmp = crate::scratch::dir();
    let rec = tmp.join("plugin-check.json");
    let rs_err = tmp.join("plugin-check.stderr");
    let exe = std::env::current_exe()?;
    let pool_n = crate::triage::parallel_n();
    let run_rstest = |n: &str| {
        let args = with_own_cache(args, &tmp, n);
        let mut cmd = rstest_leg(&exe, python, n, &args, &rec);
        cmd.stderr(
            std::fs::File::create(&rs_err)
                .map(std::process::Stdio::from)
                .unwrap_or_else(|_| std::process::Stdio::null()),
        );
        let r = time_run(cmd, &rec);
        let _ = std::fs::remove_file(&rec);
        let err = std::fs::read_to_string(&rs_err).unwrap_or_default();
        let _ = std::fs::remove_file(&rs_err);
        (r, err)
    };

    sink.warn("rstest plugin-check: 1/3 pytest…");
    let base_args = with_own_cache(args, &tmp, "pytest");
    let base = time_run(pytest_leg(python, &base_args, &rec), &rec);
    let _ = std::fs::remove_file(&rec);
    let Some(base_out) = base.outcomes.as_ref() else {
        return Ok(no_verdict(
            sink,
            json,
            &format!("pytest produced no run (exit {})", base.code),
        ));
    };
    if let Some(reason) = not_comparable("pytest", base_out, &base.collect_errors, base.code) {
        return Ok(no_verdict(sink, json, &reason));
    }

    // Each rstest leg must be comparable, or the verdict blesses tests nobody ran.
    let compare = |side: &str, r: &TimedRun| -> Result<super::try_cmd::Parity, String> {
        let out = r
            .outcomes
            .as_ref()
            .ok_or_else(|| format!("{side} produced no run (exit {})", r.code))?;
        if let Some(reason) = not_comparable(side, out, &r.collect_errors, r.code) {
            return Err(reason);
        }
        Ok(compute_parity(base_out, out))
    };
    let differ = |p: &super::try_cmd::Parity| p.diffs + p.only_py + p.only_rs;

    sink.warn(&format!("rstest plugin-check: 2/3 rstest -n {pool_n}…"));
    let (pool, pool_err) = run_rstest(&pool_n);
    let pool_p = match compare("rstest", &pool) {
        Ok(p) => p,
        Err(reason) => return Ok(no_verdict(sink, json, &reason)),
    };
    let mut legs = vec![
        leg("pytest", "–", &base, None),
        leg("rstest", &pool_n, &pool, Some(differ(&pool_p))),
    ];

    let serial_identical = if pool_p.identical {
        sink.warn("rstest plugin-check: 3/3 rstest -n 0 skipped (pool identical to pytest)");
        None
    } else {
        sink.warn("rstest plugin-check: 3/3 rstest -n 0…");
        let (serial, _) = run_rstest("0");
        let p = match compare("rstest -n 0", &serial) {
            Ok(p) => p,
            Err(reason) => return Ok(no_verdict(sink, json, &reason)),
        };
        legs.push(leg("rstest -n 0", "0", &serial, Some(differ(&p))));
        Some(p.identical)
    };

    let dead: Vec<String> = dead_master_warnings(&pool_err)
        .into_iter()
        .map(str::to_string)
        .collect();
    plugin.loaded = loaded(&pool.plugins, &plugin.name);
    let caveats = caveats(
        dead.iter().any(|l| names_plugin(l, &plugin.name)),
        &plugin.terminal,
    );
    let v = verdict(pool_p.identical, serial_identical, !caveats.is_empty());
    let versions = base.versions.as_deref().unwrap_or("pytest");
    let pool_differ = differ(&pool_p);
    let note = note(v, base_out.len(), &pool_n, pool_differ, versions, &caveats)
        + &shadowed_note(&plugin.shadowed_flags);
    let r = row(&plugin.name, v, &note);

    sink.out_line(HEADER);
    sink.out_line(&r);
    for line in &dead {
        sink.warn(&format!("  {line}"));
    }
    if let Some(n) = not_loaded_note(&plugin, autoload_off()) {
        sink.warn(&n);
    }
    if base.code != 0 {
        let failing = base_out.values().filter(|r| r.phase == Phase::Fail).count();
        sink.warn(&red_note(failing, base.collect_errors.len(), base.code));
    }

    if let Some(path) = json {
        let doc = PluginCheckDoc {
            meta: MigrateMeta {
                kind: "plugin-check".into(),
                runner: "rstest".into(),
                schema: 1,
            },
            plugin,
            verdict: v,
            legs,
            dead_master: dead,
            row: r,
        };
        crate::reporting::write_output(path, serde_json::to_string_pretty(&doc)?)?;
    }
    Ok(if v == Verdict::Works { 0 } else { 1 })
}

#[cfg(test)]
mod tests;
