//! `rstest report --fleet SPEC...`: one report across many suites' shared
//! caches. Each SPEC is `[name=]remote` (any `--cache-remote` value, or a
//! local `.rstest_cache` dir); each remote's history is pulled into memory,
//! never written locally. Prints the suites by median wall, the flakiest
//! tests across the fleet, and each suite's fixture hotspots.

use std::fmt::Write as _;
use std::path::Path;

use anyhow::Result;
use serde::Serialize;

use crate::dashboard::{run_stats, slowest_fixtures, when, DASH_CSS};
use crate::flaky::FlakyTest;
use crate::reporting::history::{self, median, History};
use crate::reporting::html::{esc, CSS};
use crate::reporting::sink::Sink;

const SCHEMA: u32 = 1;
/// Rows in the cross-fleet flaky list.
const TOP_FLAKY: usize = 20;
/// Fixture hotspots per suite.
const TOP_FIXTURES: usize = 5;
const NEWER: &str = "history written by a newer rstest; report with that version";

/// One `[name=]remote` argument.
#[derive(Debug, PartialEq)]
pub(crate) struct Spec {
    pub(crate) name: String,
    pub(crate) remote: String,
}

/// `name=` is a prefix only when the text before the first `=` is non-empty
/// and has no `/` or `:`, so `./a=b` and `s3://b/k=v` stay whole remotes.
/// The default name is the remote's last path segment.
pub(crate) fn parse_specs(raw: &[String]) -> Result<Vec<Spec>> {
    let mut specs: Vec<Spec> = Vec::new();
    for s in raw {
        let (name, remote) = match s.split_once('=') {
            Some((n, r)) if !n.is_empty() && !n.contains(['/', ':']) => (n.to_string(), r),
            _ => {
                let last = s.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next();
                (
                    last.filter(|l| !l.is_empty()).unwrap_or(s).to_string(),
                    s.as_str(),
                )
            }
        };
        if specs.iter().any(|p| p.name == name) {
            anyhow::bail!(
                "--fleet: two suites are named `{name}`; name each one: `--fleet NAME=REMOTE`"
            );
        }
        specs.push(Spec {
            name,
            remote: remote.to_string(),
        });
    }
    Ok(specs)
}

/// A local `.rstest_cache` dir (holds `history.msgpack`) or a shared-cache
/// remote. A missing directory is an error here, not a cold remote: in a
/// fleet it is a typo.
fn load(remote: &str, sink: &mut Sink) -> Result<History> {
    let local = Path::new(remote).join(history::FILE);
    if local.is_file() {
        if history::from_newer_build(&std::fs::read(&local)?) {
            anyhow::bail!(NEWER);
        }
        return Ok(history::load_from(&local));
    }
    let dir = remote.strip_prefix("file://").unwrap_or(remote);
    if (!remote.contains("://") || remote.starts_with("file://")) && !Path::new(dir).is_dir() {
        anyhow::bail!("no such directory");
    }
    let t = crate::remote::transport_for(remote)?;
    // ponytail: reads base.json twice (here and in `pull`); fold the check
    // into `pull` if large bases make fleet runs slow.
    if let Some(b) = t.read_base()? {
        if crate::remote::base_from_newer_build(&b) {
            anyhow::bail!(NEWER);
        }
    }
    Ok(crate::remote::pull(t.as_ref(), sink)?.history)
}

/// Envelope metadata for the fleet document.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
struct Meta {
    /// Constant producer tag: always `"rstest"`.
    runner: &'static str,
    /// Constant discriminator: always `"fleet"`.
    kind: &'static str,
    /// Document schema version.
    schema: u32,
    /// The rstest version that wrote the document.
    rstest_version: &'static str,
}

/// One report across many suites' shared caches.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub(crate) struct FleetReport {
    /// Envelope metadata.
    meta: Meta,
    /// One row per SPEC: slowest median first, then suites without runs,
    /// then unreachable ones.
    pub(crate) suites: Vec<Suite>,
    /// The flakiest tests across every suite, most flips first, at most 20.
    pub(crate) flaky: Vec<FleetFlaky>,
    /// Each suite's costliest fixtures per run, at most 5 per suite.
    pub(crate) fixtures: Vec<FleetFixture>,
}

/// One suite: one remote.
#[derive(Serialize, Debug)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub(crate) struct Suite {
    /// The SPEC's name, or the remote's last path segment.
    pub(crate) name: String,
    /// The remote as given.
    pub(crate) remote: String,
    /// Why the remote could not be read; the other fields are then empty.
    pub(crate) error: Option<String>,
    /// Recorded runs.
    pub(crate) runs: usize,
    /// Epoch seconds of the newest run.
    pub(crate) last_run_epoch: Option<u64>,
    /// Median run wall seconds over the runs that recorded it (rstest 0.16
    /// on); see `wall_is_test_time`.
    pub(crate) median_wall_seconds: Option<f64>,
    /// No run recorded its wall, so `median_wall_seconds` is the median of
    /// summed test call seconds per run instead.
    pub(crate) wall_is_test_time: bool,
    /// Tests that flipped at least once.
    pub(crate) flaky_tests: usize,
}

/// A flaky test and the suite it belongs to.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub(crate) struct FleetFlaky {
    /// The suite's name.
    pub(crate) suite: String,
    #[serde(flatten)]
    pub(crate) test: FlakyTest,
}

/// One of a suite's costliest fixtures, medians over the runs that set it up.
#[derive(Serialize, Debug, PartialEq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub(crate) struct FleetFixture {
    /// The suite's name.
    pub(crate) suite: String,
    /// `baseid::argname`, relative to that suite's project.
    pub(crate) fixture: String,
    /// The fixture's scope.
    pub(crate) scope: String,
    /// Runs that set it up.
    pub(crate) runs: usize,
    /// Seconds per run: setup and teardown of every setup.
    pub(crate) per_run_seconds: f64,
    /// Setup seconds per setup.
    pub(crate) setup_seconds: f64,
    /// Teardown seconds per setup.
    pub(crate) teardown_seconds: f64,
}

/// Pure over loaded histories, in SPEC order. `auto`: the auto-quarantine
/// threshold the flaky rows are marked against; `cap`: `RSTEST_HISTORY_RUNS`.
pub(crate) fn gather(
    loaded: Vec<(Spec, Result<History, String>)>,
    auto: u32,
    cap: usize,
) -> FleetReport {
    let mut suites = Vec::new();
    let mut flaky = Vec::new();
    let mut fixtures = Vec::new();
    for (spec, h) in loaded {
        let mut row = Suite {
            name: spec.name.clone(),
            remote: spec.remote,
            error: None,
            runs: 0,
            last_run_epoch: None,
            median_wall_seconds: None,
            wall_is_test_time: false,
            flaky_tests: 0,
        };
        let h = match h {
            Ok(h) => h,
            Err(e) => {
                row.error = Some(e);
                suites.push(row);
                continue;
            }
        };
        let mut walls: Vec<f64> = h
            .runs
            .iter()
            .filter_map(|r| r.cost.as_ref().map(|c| f64::from(c.wall)))
            .collect();
        if walls.is_empty() {
            walls = run_stats(&h, cap).iter().map(|r| r.call_seconds).collect();
            row.wall_is_test_time = !walls.is_empty();
        }
        walls.sort_by(f64::total_cmp);
        row.runs = h.runs.len();
        row.last_run_epoch = h.runs.iter().map(|r| r.epoch).max();
        row.median_wall_seconds = median(&walls);
        let f = crate::flaky::gather(&h, auto, 0);
        row.flaky_tests = f.flaky_tests;
        flaky.extend(f.tests.into_iter().map(|test| FleetFlaky {
            suite: spec.name.clone(),
            test,
        }));
        fixtures.extend(slowest_fixtures(&h).into_iter().take(TOP_FIXTURES).map(
            |(fixture, scope, runs, per_run, setup, teardown)| FleetFixture {
                suite: spec.name.clone(),
                fixture,
                scope,
                runs,
                per_run_seconds: per_run,
                setup_seconds: setup,
                teardown_seconds: teardown,
            },
        ));
        suites.push(row);
    }
    // Slowest first; no runs, then unreachable, last.
    let rank = |s: &Suite| (s.error.is_some(), s.median_wall_seconds.is_none());
    suites.sort_by(|a, b| {
        rank(a).cmp(&rank(b)).then_with(|| {
            b.median_wall_seconds
                .unwrap_or(0.0)
                .total_cmp(&a.median_wall_seconds.unwrap_or(0.0))
                .then_with(|| a.name.cmp(&b.name))
        })
    });
    flaky.sort_by(|a, b| {
        b.test
            .flips
            .cmp(&a.test.flips)
            .then(b.test.last_flip_epoch.cmp(&a.test.last_flip_epoch))
            .then_with(|| (&a.suite, &a.test.nodeid).cmp(&(&b.suite, &b.test.nodeid)))
    });
    flaky.truncate(TOP_FLAKY);
    FleetReport {
        meta: Meta {
            runner: "rstest",
            kind: "fleet",
            schema: SCHEMA,
            rstest_version: env!("CARGO_PKG_VERSION"),
        },
        suites,
        flaky,
        fixtures,
    }
}

/// What a suite row says after its run count.
fn status(s: &Suite, now: u64) -> String {
    if let Some(e) = &s.error {
        return format!("unreachable: {e}");
    }
    let Some(med) = s.median_wall_seconds else {
        return format!("{} runs", s.runs);
    };
    let what = if s.wall_is_test_time {
        "test time"
    } else {
        "wall"
    };
    format!(
        "{} runs, last {}, {what} {}, {} flaky",
        s.runs,
        crate::explain::ago(s.last_run_epoch.unwrap_or(0), now),
        crate::cost::secs(med),
        s.flaky_tests
    )
}

pub(crate) fn render(r: &FleetReport, now: u64) -> Vec<String> {
    let mut out = vec![format!(
        "{} suite(s), slowest median wall first:",
        r.suites.len()
    )];
    let w = r.suites.iter().map(|s| s.name.len()).max().unwrap_or(0);
    for s in &r.suites {
        out.push(format!("  {:<w$}  {}", s.name, status(s, now)));
    }
    if r.suites.iter().any(|s| s.wall_is_test_time) {
        out.push(
            "  (test time: summed test call seconds, for runs recorded before rstest 0.16)".into(),
        );
    }
    if !r.flaky.is_empty() {
        out.push(String::new());
        out.push("Flakiest tests across the fleet:".into());
        for f in &r.flaky {
            out.push(format!(
                "  {:>3} flips  {:<7}  {}: {}",
                f.test.flips, f.test.trend, f.suite, f.test.nodeid
            ));
        }
    }
    if !r.fixtures.is_empty() {
        out.push(String::new());
        out.push("Fixture hotspots (median seconds per run, setup and teardown):".into());
        let mut last = "";
        for f in &r.fixtures {
            if f.suite != last {
                out.push(format!("  {}", f.suite));
                last = &f.suite;
            }
            out.push(format!(
                "    {:>8}  {:<8}  {}",
                crate::cost::secs(f.per_run_seconds),
                f.scope,
                f.fixture
            ));
        }
    }
    out
}

#[allow(clippy::write_with_newline)]
fn render_html(r: &FleetReport, now: u64) -> String {
    let mut html = String::from(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <title>rstest fleet</title>\n<style>\n",
    );
    html.push_str(CSS);
    html.push_str(DASH_CSS);
    let _ = write!(
        html,
        "\n</style>\n</head>\n<body>\n<header>\n<h1>rstest fleet</h1>\n\
         <p class=\"meta\">{} suite(s)</p>\n</header>\n",
        r.suites.len()
    );
    html.push_str(
        "<section>\n<h2>Suites</h2>\n<p class=\"muted\">Slowest median wall first. \
         <em>test time</em>: summed test call seconds, for runs recorded before rstest 0.16.</p>\n\
         <table><thead><tr><th>suite</th><th class=\"num\">runs</th><th>last run</th>\
         <th class=\"num\">median</th><th class=\"num\">flaky</th><th>remote</th></tr></thead><tbody>\n",
    );
    for s in &r.suites {
        let (last, med) = match (&s.error, s.median_wall_seconds) {
            (Some(e), _) => (format!("unreachable: {}", esc(e)), String::new()),
            (None, None) => ("-".into(), String::new()),
            (None, Some(m)) => (
                when(s.last_run_epoch.unwrap_or(0), now),
                format!(
                    "{}{}",
                    esc(&crate::cost::secs(m)),
                    if s.wall_is_test_time {
                        " <em>test time</em>"
                    } else {
                        ""
                    }
                ),
            ),
        };
        let _ = write!(
            html,
            "<tr><td>{}</td><td class=\"num\">{}</td><td>{last}</td><td class=\"num\">{med}</td>\
             <td class=\"num\">{}</td><td class=\"nid\">{}</td></tr>\n",
            esc(&s.name),
            s.runs,
            s.flaky_tests,
            esc(&s.remote),
        );
    }
    html.push_str("</tbody></table>\n</section>\n");
    if !r.flaky.is_empty() {
        html.push_str(
            "<section>\n<h2>Flakiest tests</h2>\n<table><thead><tr><th class=\"num\">flips</th>\
             <th>trend</th><th>last flip</th><th>suite</th><th>test</th></tr></thead><tbody>\n",
        );
        for f in &r.flaky {
            let _ = write!(
                html,
                "<tr><td class=\"num\">{}</td><td>{}</td><td>{}</td><td>{}</td>\
                 <td class=\"nid\">{}</td></tr>\n",
                f.test.flips,
                f.test.trend,
                when(f.test.last_flip_epoch, now),
                esc(&f.suite),
                esc(&f.test.nodeid),
            );
        }
        html.push_str("</tbody></table>\n</section>\n");
    }
    if !r.fixtures.is_empty() {
        html.push_str(
            "<section>\n<h2>Fixture hotspots</h2>\n<p class=\"muted\">Each suite's costliest \
             fixtures: median seconds per run (setup and teardown of every setup), and setup \
             and teardown per setup.</p>\n<table><thead><tr><th>suite</th>\
             <th class=\"num\">per run</th><th class=\"num\">setup</th>\
             <th class=\"num\">teardown</th><th class=\"num\">runs</th><th>scope</th>\
             <th>fixture</th></tr></thead><tbody>\n",
        );
        for f in &r.fixtures {
            let _ = write!(
                html,
                "<tr><td>{}</td><td class=\"num\">{:.3}s</td><td class=\"num\">{:.3}s</td>\
                 <td class=\"num\">{:.3}s</td><td class=\"num\">{}</td><td>{}</td>\
                 <td class=\"nid\">{}</td></tr>\n",
                esc(&f.suite),
                f.per_run_seconds,
                f.setup_seconds,
                f.teardown_seconds,
                f.runs,
                esc(&f.scope),
                esc(&f.fixture),
            );
        }
        html.push_str("</tbody></table>\n</section>\n");
    }
    let _ = write!(
        html,
        "<div id=\"tip\" role=\"tooltip\" hidden></div>\n<script>\n{}\n</script>\n</body>\n</html>\n",
        crate::dashboard::DASH_JS
    );
    html
}

/// `rstest report --fleet SPEC... [--json] [--out FILE]`. Exits 1 only when
/// no remote could be read.
pub fn run_fleet(sink: &mut Sink, raw: &[String], json: bool, out: Option<&Path>) -> Result<i32> {
    let specs = parse_specs(raw)?;
    let loaded = specs
        .into_iter()
        .map(|s| {
            let h = load(&s.remote, sink).map_err(|e| format!("{e:#}"));
            (s, h)
        })
        .collect();
    let cwd = std::env::current_dir()?;
    let auto = crate::config::auto_quarantine_at(&cwd, &mut std::io::sink());
    let report = gather(loaded, auto, history::cap());
    let now = crate::time::now_epoch_secs();
    if json {
        let mut bytes = serde_json::to_vec_pretty(&report)?;
        bytes.push(b'\n');
        sink.out().write_all(&bytes)?;
    }
    if let Some(path) = out {
        crate::reporting::write_output(path, render_html(&report, now))?;
        sink.out_line(&format!("rstest: report: wrote {}", path.display()));
    }
    if !json && out.is_none() {
        for line in render(&report, now) {
            sink.out_line(&line);
        }
    }
    Ok(i32::from(report.suites.iter().all(|s| s.error.is_some())))
}

#[cfg(test)]
mod tests;
