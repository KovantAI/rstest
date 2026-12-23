//! `rstest plugin-check`: run a pytest plugin's own test suite (the cwd) under
//! plain pytest, under rstest in a real pool, and, only when the pool run
//! differs, under rstest `-n 0`. Prints one row in the
//! `docs/reference/top-100-plugins.md` table format, so a plugin author gets
//! the same verdict the corpus gives the top 100, and can keep it in CI.

use std::path::Path;

use anyhow::Result;
use serde::Serialize;

use super::check::MigrateMeta;
use super::try_cmd::{
    compute_parity, dead_master_warnings, not_comparable, pytest_leg, red_note, rstest_leg,
    time_run, TimedRun,
};
use crate::reporting::sink::Sink;
use crate::triage::Phase;

/// The compatibility verdict, a subset of the top-100 marks: 🟦 Native and
/// ➖ N/A are judgment calls this command never makes.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "kebab-case")]
pub enum Verdict {
    /// Identical to pytest in the pool, and no controller-gated code found.
    Works,
    /// Identical to pytest in the pool, but the dead-master scan flagged code
    /// that waits for an xdist controller: check that path by hand.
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
/// the pool was identical) and whether a dead-master warning names the plugin.
fn verdict(pool_identical: bool, serial_identical: Option<bool>, dead_master: bool) -> Verdict {
    match (pool_identical, serial_identical) {
        (true, _) if dead_master => Verdict::Caveat,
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

/// The installed distribution's name, version and `pytest11` entry points.
/// The distribution installed from `cwd` wins (PEP 610 `direct_url.json`, so
/// `pip install -e .` from a setup.py-only repo or a checkout whose directory
/// isn't the distribution's name is still found); else the one named `name`.
fn probe(python: &Path, cwd: &Path, name: &str) -> (Option<String>, Option<String>, Vec<String>) {
    const SCRIPT: &str = r#"
import json, sys
from importlib import metadata as m
from pathlib import Path
from urllib.parse import urlparse
from urllib.request import url2pathname

def here(d):
    try:
        url = json.loads(d.read_text("direct_url.json") or "{}").get("url", "")
        path = Path(url2pathname(urlparse(url).path)).resolve()
        return url.startswith("file:") and path == Path(sys.argv[2]).resolve()
    except Exception:
        return False

d = next((d for d in m.distributions() if here(d)), None)
try:
    d = d or m.distribution(sys.argv[1])
except m.PackageNotFoundError:
    print("{}")
    sys.exit()
eps = [f"{e.name} = {e.value}" for e in d.entry_points if e.group == "pytest11"]
print(json.dumps({"name": d.metadata["Name"], "version": d.version, "eps": eps}))
"#;
    let doc: Option<serde_json::Value> = std::process::Command::new(python)
        .args(["-c", SCRIPT, name])
        .arg(cwd)
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .and_then(|o| serde_json::from_slice(&o.stdout).ok());
    let field = |k: &str| {
        doc.as_ref()
            .and_then(|d| d.get(k)?.as_str().map(str::to_string))
    };
    let eps = doc
        .as_ref()
        .and_then(|d| d.get("eps")?.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|e| e.as_str().map(str::to_string))
        .collect();
    (field("name"), field("version"), eps)
}

/// The top-100 table header (columns: #, Plugin, ~Downloads, Verdict, V, Note).
const HEADER: &str = "| # | Plugin | ~Downloads | Verdict | V | Note |\n|---|---|---|---|---|---|";

/// The row's note. `versions` is the baseline's "Python X, pytest Y".
fn note(v: Verdict, tests: usize, pool_n: &str, pool_differ: usize, versions: &str) -> String {
    let at = format!("-n {pool_n}");
    let body = match v {
        Verdict::Works => format!("Own suite: {tests} tests identical to pytest at {at}"),
        Verdict::Caveat => format!(
            "Own suite: {tests} tests identical to pytest at {at}, but it has code that runs \
             only on an xdist controller; check that path by hand"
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

/// `rstest plugin-check`: see the module doc. Progress and notes go to stderr,
/// the table to stdout. Exit 0 ✅ Works, 1 any other verdict, 2 no verdict.
pub fn run_plugin_check(
    python: &Path,
    args: &[String],
    json: Option<&Path>,
    sink: &mut Sink,
) -> Result<i32> {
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
    let (dist, version, entry_points) = probe(python, &cwd, &name);
    let name = normalize(&dist.unwrap_or(name));
    if entry_points.is_empty() {
        sink.warn(&format!(
            "rstest plugin-check: note: {name} is not installed with a pytest11 entry point \
             (pip install -e .): workers load it only through the suite's own conftest/pytester."
        ));
    }
    if std::env::var_os("PYTEST_DISABLE_PLUGIN_AUTOLOAD").is_some() {
        sink.warn(
            "rstest plugin-check: note: PYTEST_DISABLE_PLUGIN_AUTOLOAD is set, so the entry \
             point was not auto-loaded in either run.",
        );
    }

    let tmp = crate::scratch::dir();
    let rec = tmp.join("plugin-check.json");
    let rs_err = tmp.join("plugin-check.stderr");
    let exe = std::env::current_exe()?;
    let pool_n = crate::triage::parallel_n();
    let run_rstest = |n: &str| {
        let mut cmd = rstest_leg(&exe, python, n, args, &rec);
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
    let base = time_run(pytest_leg(python, args, &rec), &rec);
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
    let v = verdict(
        pool_p.identical,
        serial_identical,
        dead.iter().any(|l| names_plugin(l, &name)),
    );
    let versions = base.versions.as_deref().unwrap_or("pytest");
    let r = row(
        &name,
        v,
        &note(v, base_out.len(), &pool_n, differ(&pool_p), versions),
    );

    sink.out_line(HEADER);
    sink.out_line(&r);
    for line in &dead {
        sink.warn(&format!("  {line}"));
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
            plugin: PluginInfo {
                name,
                version,
                entry_points,
            },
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
