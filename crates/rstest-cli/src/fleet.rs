//! `rstest report --fleet SPEC...`: one report across many suites' shared
//! caches. Each SPEC is `[name=]remote` (any `--cache-remote` value, or a
//! local `.rstest_cache` dir); each remote's history is pulled into memory,
//! never written locally. Prints the suites by median wall, the flakiest
//! tests across the fleet, and each suite's fixture hotspots.

use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context as _, Result};
use serde::Serialize;

use crate::dashboard::{run_metrics, run_stats, slowest_fixtures, when, DASH_CSS};
use crate::flaky::FlakyTest;
use crate::reporting::history::{self, median, History};
use crate::reporting::html::{esc, CSS};
use crate::reporting::sink::Sink;

const SCHEMA: u32 = 1;
/// Rows in the cross-fleet flaky list.
const TOP_FLAKY: usize = 20;
/// Fixture hotspots per suite.
const TOP_FIXTURES: usize = 5;
/// Runs before the newest that its trend deltas compare against.
pub(crate) const WINDOW: usize = 10;
const NEWER: &str = "history written by a newer rstest; report with that version";

/// One `[name=]remote` argument.
#[derive(Debug, PartialEq)]
pub(crate) struct Spec {
    pub(crate) name: String,
    pub(crate) remote: String,
}

/// The CLI that reads a CI-host SPEC (`gh:`, `gl:`); `None` for a remote.
fn ci_cli(remote: &str) -> Option<&'static str> {
    match remote.split_once(':')?.0 {
        "gh" => Some("gh"),
        "gl" => Some("glab"),
        _ => None,
    }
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
        // CI-host names are per expanded suite, checked after loading.
        if ci_cli(remote).is_none() && specs.iter().any(|p| p.name == name) {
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
    #[serde(skip)]
    regress: bool,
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
    /// The newest run's metrics against the median of the 10 runs before
    /// it; absent when no run recorded them (before rstest 0.16).
    pub(crate) trend: Option<Trend>,
}

/// The newest run against the median of up to 10 runs before it. A change
/// is absent when no earlier run has the metric.
#[derive(Serialize, Debug, PartialEq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub(crate) struct Trend {
    /// Newest run's wall seconds.
    pub(crate) wall_seconds: f64,
    /// Its change, in percent.
    pub(crate) wall_change_pct: Option<f64>,
    /// Newest multi-worker run's parallel efficiency, in percent.
    pub(crate) efficiency_pct: Option<f64>,
    /// Its change, in percentage points.
    pub(crate) efficiency_change_pt: Option<f64>,
    /// Newest run's longest test (setup and call), in seconds.
    pub(crate) long_pole_seconds: f64,
    /// Its change, in percent.
    pub(crate) long_pole_change_pct: Option<f64>,
}

/// `(newest, median of up to `n` values before it)`; the median is `None`
/// with nothing before it.
pub(crate) fn delta(series: &[f64], n: usize) -> Option<(f64, Option<f64>)> {
    let (&last, prior) = series.split_last()?;
    let mut prior = prior[prior.len().saturating_sub(n)..].to_vec();
    prior.sort_by(f64::total_cmp);
    Some((last, median(&prior)))
}

fn pct(now: f64, base: Option<f64>) -> Option<f64> {
    base.filter(|b| *b > 0.0).map(|b| 100.0 * (now - b) / b)
}

/// [`Trend`] over a suite's runs, oldest first by epoch.
pub(crate) fn trend(h: &History) -> Option<Trend> {
    let m = run_metrics(h);
    let mut runs: Vec<_> = h
        .runs
        .iter()
        .filter_map(|r| Some((r.epoch, m.get(&r.seq)?)))
        .collect();
    runs.sort_by_key(|r| r.0);
    let series = |f: &dyn Fn(&crate::dashboard::RunMetrics) -> Option<f64>| -> Vec<f64> {
        runs.iter().filter_map(|(_, m)| f(m)).collect()
    };
    let (wall, wall_base) = delta(&series(&|m| Some(m.wall)), WINDOW)?;
    let (pole, pole_base) = delta(&series(&|m| Some(m.long_pole)), WINDOW)?;
    let eff = delta(&series(&|m| m.efficiency.map(|e| 100.0 * e)), WINDOW);
    Some(Trend {
        wall_seconds: wall,
        wall_change_pct: pct(wall, wall_base),
        efficiency_pct: eff.map(|e| e.0),
        efficiency_change_pt: eff.and_then(|(now, base)| Some(now - base?)),
        long_pole_seconds: pole,
        long_pole_change_pct: pct(pole, pole_base),
    })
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
/// `regress`: order the suites by their newest run's wall change instead,
/// largest rise first.
pub(crate) fn gather(
    loaded: Vec<(Spec, Result<History, String>)>,
    auto: u32,
    cap: usize,
    regress: bool,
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
            trend: None,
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
        row.trend = trend(&h);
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
    let change = |s: &Suite| {
        s.trend
            .as_ref()
            .and_then(|t| t.wall_change_pct)
            .unwrap_or(f64::NEG_INFINITY)
    };
    suites.sort_by(|a, b| {
        rank(a).cmp(&rank(b)).then_with(|| {
            let by = if regress {
                change(b).total_cmp(&change(a))
            } else {
                std::cmp::Ordering::Equal
            };
            by.then_with(|| {
                b.median_wall_seconds
                    .unwrap_or(0.0)
                    .total_cmp(&a.median_wall_seconds.unwrap_or(0.0))
            })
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
        regress,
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
    let mut line = format!(
        "{} runs, last {}, {what} {}, {} flaky",
        s.runs,
        crate::explain::ago(s.last_run_epoch.unwrap_or(0), now),
        crate::cost::secs(med),
        s.flaky_tests
    );
    if let Some(t) = &s.trend {
        line.push_str(&format!("; newest {}", trend_text(t)));
    }
    line
}

/// `wall 4m12s ▲18%, efficiency 61% ▼9pt, long pole 40.0s ▲2%`.
pub(crate) fn trend_text(t: &Trend) -> String {
    let arrow = |d: f64, unit: &str| {
        if d.abs() < 0.5 {
            format!(" ={unit}")
        } else {
            format!(" {}{:.0}{unit}", if d > 0.0 { '▲' } else { '▼' }, d.abs())
        }
    };
    let ch = |d: Option<f64>, unit: &str| d.map_or(String::new(), |d| arrow(d, unit));
    let mut out = format!(
        "wall {}{}",
        crate::cost::secs(t.wall_seconds),
        ch(t.wall_change_pct, "%")
    );
    if let Some(e) = t.efficiency_pct {
        out.push_str(&format!(
            ", efficiency {e:.0}%{}",
            ch(t.efficiency_change_pt, "pt")
        ));
    }
    out.push_str(&format!(
        ", long pole {}{}",
        crate::cost::secs(t.long_pole_seconds),
        ch(t.long_pole_change_pct, "%")
    ));
    out
}

pub(crate) fn render(r: &FleetReport, now: u64) -> Vec<String> {
    let mut out = vec![format!(
        "{} suite(s), {}:",
        r.suites.len(),
        if r.regress {
            "largest wall rise first"
        } else {
            "slowest median wall first"
        }
    )];
    let w = r.suites.iter().map(|s| s.name.len()).max().unwrap_or(0);
    for s in &r.suites {
        out.push(format!("  {:<w$}  {}", s.name, status(s, now)));
    }
    if r.suites.iter().any(|s| s.trend.is_some()) {
        out.push(format!(
            "  (newest: the newest run against the median of the {WINDOW} before it)"
        ));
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
    let _ = write!(
        html,
        "<section>\n<h2>Suites</h2>\n<p class=\"muted\">{}. <em>Newest run</em>: the newest \
         run against the median of the {WINDOW} before it. \
         <em>test time</em>: summed test call seconds, for runs recorded before rstest 0.16.</p>\n\
         <table><thead><tr><th>suite</th><th class=\"num\">runs</th><th>last run</th>\
         <th class=\"num\">median</th><th class=\"num\">flaky</th><th>newest run</th>\
         <th>remote</th></tr></thead><tbody>\n",
        if r.regress {
            "Largest wall rise first"
        } else {
            "Slowest median wall first"
        }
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
        let _ =
            write!(
            html,
            "<tr><td>{}</td><td class=\"num\">{}</td><td>{last}</td><td class=\"num\">{med}</td>\
             <td class=\"num\">{}</td><td>{}</td><td class=\"nid\">{}</td></tr>\n",
            esc(&s.name),
            s.runs,
            s.flaky_tests,
            s.trend.as_ref().map_or(String::new(), |t| esc(&trend_text(t))),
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

/// Artifact name prefix of a shared-cache segment upload; the scope sits
/// between it and `--` (`rstest-seg-py3.13--<run>-<attempt>-<shard>`).
const SEG_PREFIX: &str = "rstest-seg-";
/// Newest runs per suite a `gh:` source downloads, and newest pipelines per
/// project a `gl:` source reads.
const CI_RUNS: usize = 20;

/// Group `repo`'s segment artifacts (newest first) by scope, keeping those
/// from trusted runs (`push`, default branch) among each scope's newest `n`
/// runs. Names without `--` carry no scope and are skipped. Scopes sorted.
pub(crate) fn by_scope(
    arts: Vec<crate::remote::gh::Artifact>,
    trusted: &std::collections::HashSet<String>,
    n: usize,
) -> Vec<(String, Vec<crate::remote::gh::Artifact>)> {
    let mut scopes: std::collections::BTreeMap<String, (Vec<String>, Vec<_>)> =
        std::collections::BTreeMap::new();
    for a in arts.into_iter().filter(|a| trusted.contains(&a.run)) {
        let Some((scope, _)) = a
            .name
            .strip_prefix(SEG_PREFIX)
            .and_then(|r| r.split_once("--"))
        else {
            continue;
        };
        let (runs, keep) = scopes.entry(scope.to_string()).or_default();
        if !runs.contains(&a.run) {
            runs.push(a.run.clone());
        }
        if runs.len() <= n {
            keep.push(a);
        }
    }
    scopes.into_iter().map(|(s, (_, keep))| (s, keep)).collect()
}

type Loaded = Vec<(Spec, Result<History, String>)>;

/// Expand `gh:OWNER` or `gh:OWNER/REPO` into one suite per repo and
/// artifact scope, named `repo/scope`, each pulled from its newest
/// [`CI_RUNS`] runs' segment artifacts, downloaded under `root`. A repo
/// that can't be read is an unreachable row. Also returns the count of
/// repos with no segment artifacts.
pub(crate) fn load_gh(
    runner: &dyn crate::remote::gh::CommandRunner,
    target: &str,
    root: &Path,
    sink: &mut Sink,
) -> (Loaded, usize) {
    use crate::remote::gh;
    let repos = if target.contains('/') {
        gh::default_branch(runner, target).map(|b| vec![(target.to_string(), b)])
    } else {
        gh::list_repos(runner, target)
    };
    let scopes = |repo: &str, branch: &str| {
        let arts = gh::repo_artifacts(runner, repo, SEG_PREFIX)?;
        if arts.is_empty() {
            return Ok(Vec::new());
        }
        let trusted = gh::push_runs(runner, repo, branch)?;
        Ok(by_scope(arts, &trusted, CI_RUNS))
    };
    let fetch = |repo: &str, a: &gh::Artifact, dl: &Path| {
        let run = gh::Run {
            repo: Some(repo.into()),
            id: a.run.clone(),
        };
        gh::download_artifact(runner, &run, &a.name, dl)
    };
    expand("gh:", target, repos, &scopes, &fetch, root, sink)
}

/// [`load_gh`] for GitLab: `gl:GROUP` (subgroups included), `gl:USER` or
/// `gl:GROUP/PROJECT`, from each project's newest [`CI_RUNS`] default-branch
/// push pipelines.
pub(crate) fn load_gl(
    runner: &dyn crate::remote::gh::CommandRunner,
    target: &str,
    root: &Path,
    sink: &mut Sink,
) -> (Loaded, usize) {
    use crate::remote::gl;
    let scopes = |project: &str, branch: &str| {
        let arts = gl::push_artifacts(runner, project, branch, SEG_PREFIX, CI_RUNS)?;
        // Already only trusted pipelines, and capped.
        let all = arts.iter().map(|a| a.run.clone()).collect();
        Ok(by_scope(arts, &all, usize::MAX))
    };
    let fetch = |project: &str, a: &crate::remote::gh::Artifact, dl: &Path| {
        gl::download_segments(runner, project, a, dl)
    };
    let projects = gl::list_projects(runner, target);
    expand("gl:", target, projects, &scopes, &fetch, root, sink)
}

type Scopes = Vec<(String, Vec<crate::remote::gh::Artifact>)>;
/// Downloads one artifact of a repo into a directory.
type Fetch<'a> = &'a dyn Fn(&str, &crate::remote::gh::Artifact, &Path) -> Result<()>;

/// One suite per repo and scope from a CI host's `repos` (path, default
/// branch): `scopes` lists a repo's trusted artifacts, `fetch` downloads one.
fn expand(
    scheme: &str,
    target: &str,
    repos: Result<Vec<(String, String)>>,
    scopes: &dyn Fn(&str, &str) -> Result<Scopes>,
    fetch: Fetch,
    root: &Path,
    sink: &mut Sink,
) -> (Loaded, usize) {
    let unreachable = |name: &str, e: anyhow::Error| {
        (
            Spec {
                name: name.into(),
                remote: format!("{scheme}{target}"),
            },
            Err(format!("{e:#}")),
        )
    };
    let repos = match repos {
        Ok(r) => r,
        Err(e) => return (vec![unreachable(target, e)], 0),
    };
    let mut out = Vec::new();
    let mut bare = 0;
    for (repo, branch) in &repos {
        // Relative to the target, so same-named projects of two GitLab
        // subgroups stay apart; a repo named outright is its last segment.
        let short = repo
            .get(..target.len())
            .filter(|p| p.eq_ignore_ascii_case(target))
            .and_then(|_| repo[target.len()..].strip_prefix('/'))
            .unwrap_or_else(|| repo.rsplit('/').next().unwrap_or(repo));
        let found = match scopes(repo, branch) {
            Ok(v) if v.is_empty() => {
                bare += 1;
                continue;
            }
            Ok(v) => v,
            Err(e) => {
                out.push(unreachable(short, e));
                continue;
            }
        };
        for (scope, arts) in found {
            let dir = root.join(out.len().to_string());
            let h = pull_artifacts(fetch, repo, &arts, &dir, sink).map_err(|e| format!("{e:#}"));
            out.push((
                Spec {
                    name: format!("{short}/{scope}"),
                    remote: format!("{scheme}{repo}"),
                },
                h,
            ));
        }
    }
    (out, bare)
}

/// Download `arts` into `dir/segments/` (the dir-remote layout) and pull.
fn pull_artifacts(
    fetch: Fetch,
    repo: &str,
    arts: &[crate::remote::gh::Artifact],
    dir: &Path,
    sink: &mut Sink,
) -> Result<History> {
    let segs = dir.join("segments");
    std::fs::create_dir_all(&segs)?;
    // ponytail: sequential downloads; parallel if large orgs get slow.
    for (k, a) in arts.iter().enumerate() {
        let dl = dir.join("dl").join(k.to_string());
        fetch(repo, a, &dl)?;
        for f in std::fs::read_dir(&dl)?.flatten() {
            let name = f.file_name();
            if name.to_string_lossy().starts_with("seg-") {
                std::fs::rename(f.path(), segs.join(name))?;
            }
        }
    }
    let t = crate::remote::DirTransport::new(dir);
    Ok(crate::remote::pull(&t, sink)?.history)
}

/// `(host, path)` of a git remote URL: `git@host:o/r.git`,
/// `https://host/o/r`, `ssh://git@host:22/o/r.git`. Credentials and port are
/// dropped.
fn parse_origin(url: &str) -> Option<(&str, &str)> {
    let url = url.trim();
    let (authority, path) = match url.split_once("://") {
        Some((_, rest)) => rest.split_once('/')?,
        None => url.split_once(':')?,
    };
    let host = authority.rsplit('@').next()?.split(':').next()?;
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    (path.contains('/') && path.split('/').all(|s| !s.is_empty())).then_some((host, path))
}

/// The SPECs `(owner, repo)` this job or checkout belongs to: `gh:OWNER` and
/// `gh:OWNER/REPO` from GitHub Actions' env, `gl:` the top-level group and
/// project from GitLab CI's, else from the `origin` remote (github.com,
/// gitlab.com or the `GITLAB_HOST` instance).
pub(crate) fn ci_home(
    env: &dyn Fn(&str) -> Option<String>,
    origin: &dyn Fn() -> Option<String>,
) -> Option<(String, Option<String>)> {
    let env = |k: &str| env(k).filter(|v| !v.is_empty());
    if let Some(owner) = env("GITHUB_REPOSITORY_OWNER") {
        let repo = env("GITHUB_REPOSITORY").filter(|r| r.contains('/'));
        return Some((format!("gh:{owner}"), repo.map(|r| format!("gh:{r}"))));
    }
    if let Some(root) = env("CI_PROJECT_ROOT_NAMESPACE") {
        let project = env("CI_PROJECT_PATH");
        return Some((format!("gl:{root}"), project.map(|p| format!("gl:{p}"))));
    }
    let url = origin()?;
    let (host, path) = parse_origin(&url)?;
    let own = env("GITLAB_HOST");
    let own = own.as_deref().map(|h| {
        let h = h.split_once("://").map_or(h, |(_, rest)| rest);
        h.split(['/', ':']).next().unwrap_or(h)
    });
    let scheme = match host {
        "github.com" if path.matches('/').count() == 1 => "gh",
        "gitlab.com" => "gl",
        h if own == Some(h) => "gl",
        _ => return None,
    };
    let owner = path.split('/').next()?;
    Some((
        format!("{scheme}:{owner}"),
        Some(format!("{scheme}:{path}")),
    ))
}

fn real_home() -> Option<(String, Option<String>)> {
    ci_home(&|k| std::env::var(k).ok(), &|| {
        let out = std::process::Command::new("git")
            .args(["remote", "get-url", "origin"])
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    })
}

/// A scratch dir for downloaded artifacts, removed on drop. Created
/// atomically under an unpredictable name, owner-only on Unix: a path
/// another local user pre-created (or symlinked) is an error, never reused,
/// so nobody can plant segments in it.
struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new() -> Result<Self> {
        use std::hash::{BuildHasher, Hasher};
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u128(crate::time::now_epoch_nanos());
        let path = std::env::temp_dir().join(format!(
            "rstest-fleet-{}-{:016x}",
            std::process::id(),
            h.finish()
        ));
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut b = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
        b.create(&path)
            .with_context(|| format!("creating scratch dir {}", path.display()))?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Expand a CI-host SPEC (one [`ci_cli`] knows).
fn load_ci(
    runner: &dyn crate::remote::gh::CommandRunner,
    remote: &str,
    root: &Path,
    sink: &mut Sink,
) -> (Loaded, usize) {
    match remote.strip_prefix("gl:") {
        Some(target) => load_gl(runner, target, root, sink),
        None => load_gh(runner, remote.trim_start_matches("gh:"), root, sink),
    }
}

/// Load every SPEC: `gh:` and `gl:` ones expand into a suite per repo and scope.
fn load_all(
    runner: &dyn crate::remote::gh::CommandRunner,
    specs: Vec<Spec>,
    root: &Path,
    sink: &mut Sink,
) -> Result<Loaded> {
    let missing =
        |cli| specs.iter().any(|s| ci_cli(&s.remote) == Some(cli)) && !runner.program_exists(cli);
    if missing("gh") {
        anyhow::bail!(
            "--fleet gh:... needs the `gh` CLI on PATH, logged in (`gh auth login`, or \
             GH_TOKEN set; an org's private repos need an App token or PAT with actions:read)"
        );
    }
    if missing("glab") {
        anyhow::bail!(
            "--fleet gl:... needs the `glab` CLI on PATH, logged in (`glab auth login`, or \
             GITLAB_TOKEN set to a token with read_api; GITLAB_HOST names a self-managed instance)"
        );
    }
    let mut loaded = Vec::new();
    let mut bare = 0;
    for (i, s) in specs.into_iter().enumerate() {
        match ci_cli(&s.remote) {
            Some(_) => {
                let (l, b) = load_ci(runner, &s.remote, &root.join(i.to_string()), sink);
                loaded.extend(l);
                bare += b;
            }
            None => {
                let h = load(&s.remote, sink).map_err(|e| format!("{e:#}"));
                loaded.push((s, h));
            }
        }
    }
    if bare > 0 {
        sink.warn(&format!(
            "rstest: report: {bare} repo(s) without {SEG_PREFIX}* artifacts from default-branch push runs"
        ));
    }
    let mut seen = std::collections::HashSet::new();
    for (s, _) in &loaded {
        if !seen.insert(s.name.clone()) {
            anyhow::bail!(
                "--fleet: two suites are named `{}`; name each one: `--fleet NAME=REMOTE`",
                s.name
            );
        }
    }
    Ok(loaded)
}

/// `rstest report --fleet [SPEC...] [--sort regress] [--json] [--out FILE]`.
/// No SPEC: the GitHub owner or GitLab top-level group of this job or
/// checkout (`gh:OWNER`, `gl:GROUP`). Exits 1
/// only when no remote could be read.
pub fn run_fleet(
    sink: &mut Sink,
    raw: &[String],
    regress: bool,
    json: bool,
    out: Option<&Path>,
) -> Result<i32> {
    let raw = if raw.is_empty() {
        let Some((owner, _)) = real_home() else {
            anyhow::bail!(
                "--fleet with no SPEC reads this checkout's GitHub owner or GitLab group, and \
                 found none (not a GitHub Actions or GitLab CI job, no github.com, gitlab.com \
                 or GITLAB_HOST origin): pass SPECs, e.g. `--fleet gh:ORG`, `--fleet gl:GROUP` or `--fleet s3://bucket/prefix`"
            );
        };
        sink.warn(&format!("rstest: report: fleet source {owner}"));
        vec![owner]
    } else {
        raw.to_vec()
    };
    let specs = parse_specs(&raw)?;
    let scratch = Scratch::new()?;
    let loaded = load_all(&crate::remote::gh::RealRunner, specs, &scratch.0, sink)?;
    drop(scratch);
    let cwd = std::env::current_dir()?;
    let auto = crate::config::auto_quarantine_at(&cwd, &mut std::io::sink());
    let report = gather(loaded, auto, history::cap(), regress);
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

/// Plain `rstest report` with no local history: this repo's newest-run
/// scope from its segment artifacts (`gh:OWNER/REPO`, `gl:GROUP/PROJECT`), or
/// `None` when there is no such home, no `gh` / `glab`, or nothing to read (the caller keeps its
/// "no history yet" message).
pub(crate) fn repo_history(sink: &mut Sink) -> Option<History> {
    let (_, repo) = real_home()?;
    let repo = repo?;
    let runner = crate::remote::gh::RealRunner;
    use crate::remote::gh::CommandRunner as _;
    if !runner.program_exists(ci_cli(&repo)?) {
        return None;
    }
    let scratch = Scratch::new().ok()?;
    let (loaded, _) = load_ci(&runner, &repo, &scratch.0, sink);
    let (picked, others) = pick_newest(loaded, sink)?;
    let also = if others.is_empty() {
        String::new()
    } else {
        format!(
            " (also: {}; `rstest report --fleet {repo}` shows all)",
            others.join(", ")
        )
    };
    sink.warn(&format!(
        "rstest: report: no local history; reading {repo} suite {}{also}",
        picked.0
    ));
    Some(picked.1)
}

/// The readable suite with the newest run, and the other suites' names.
/// Unreachable rows are warned.
pub(crate) fn pick_newest(
    loaded: Loaded,
    sink: &mut Sink,
) -> Option<((String, History), Vec<String>)> {
    let mut ok: Vec<(String, History)> = Vec::new();
    for (s, h) in loaded {
        match h {
            Ok(h) if !h.runs.is_empty() => ok.push((s.name, h)),
            Ok(_) => {}
            Err(e) => sink.warn(&format!("rstest: report: {}: unreachable: {e}", s.name)),
        }
    }
    let newest = |h: &History| h.runs.iter().map(|r| r.epoch).max().unwrap_or(0);
    let i = (0..ok.len()).max_by_key(|&i| newest(&ok[i].1))?;
    let picked = ok.swap_remove(i);
    Some((picked, ok.into_iter().map(|(n, _)| n).collect()))
}

#[cfg(test)]
mod tests;
