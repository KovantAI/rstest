//! `rstest explain <nodeid>`: print one test's dossier from the caches without
//! running anything.
//!
//! rstest accretes rich per-test data across runs — the duration cache, the
//! flake/fail log, the last-green outcome set, the coverage index — but every
//! surface renders it suite-wide. `explain` answers "tell me everything about
//! THIS test" by reading those caches and merging the entries keyed on one
//! nodeid. Run-less and interpreter-free, like `cache-compact` / `shard-verify`.
//!
//! What the local caches can source today: the last recorded call-phase
//! duration, flake/fail counts + last-event epoch, whether the test was green on
//! the last incremental run (plus its source line), its coverage footprint
//! (which files it covered), and its recent run history (outcome series,
//! duration spread, the commit it last passed and first failed at).

use std::collections::BTreeSet;

use anyhow::Result;
use serde::Serialize;

use crate::reporting::color::Palette;
use crate::reporting::flakes::FlakeStats;
use crate::reporting::history::{failing_now, is_fail, is_pass, Entry, RunMeta};
use crate::reporting::sink::Sink;
use crate::select::{CoverageIndex, COVERAGE_INDEX_FILE, COVERAGE_INDEX_SCHEMA};

const SCHEMA: u32 = 1;
/// Suspect commits listed in the human report (`--json` carries all).
const SUSPECTS_SHOWN: usize = 10;

/// Envelope metadata for the explain document.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
struct Meta {
    /// Constant producer tag: always `"rstest"`.
    runner: &'static str,
    /// Constant discriminator: always `"explain"`.
    kind: &'static str,
    /// Document schema version.
    schema: u32,
    /// The rstest version that wrote the document.
    rstest_version: &'static str,
}

/// The coverage footprint of one test: the source files it covered and the
/// total number of covered lines across them.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
struct Coverage {
    /// Number of source files the test covered.
    file_count: usize,
    /// Covered lines, summed across those files.
    line_count: usize,
    /// Covered source files, sorted, rootdir-relative (the coverage-index keys).
    files: Vec<String>,
}

/// A commit in a suspect range (`git log <good>..<bad>`).
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub(crate) struct SuspectCommit {
    /// Abbreviated commit hash.
    pub(crate) sha: String,
    /// Author name.
    pub(crate) author: String,
    /// First line of the commit message.
    pub(crate) subject: String,
}

/// The test's recent runs from the per-test history (oldest first).
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
struct HistorySummary {
    /// Number of recorded runs.
    runs: usize,
    /// Outcome per run, oldest first: `passed`, `failed`, `errors`, `skipped`,
    /// `xfailed`, `xpassed`, `quarantined`, `flaky` or `crashed`.
    outcomes: Vec<String>,
    /// Median call-phase seconds over passing runs.
    call_median: Option<f64>,
    /// 95th percentile (nearest rank) call-phase seconds over passing runs.
    call_p95: Option<f64>,
    /// Median setup-phase seconds over passing runs.
    setup_median: Option<f64>,
    /// Commit of the most recent passing run; suffixed `-dirty` when that run
    /// had uncommitted changes.
    last_pass_commit: Option<String>,
    /// When the latest non-skipped run failed: commit of the first run in that
    /// failing streak (skips inside the streak are ignored). Suffixed `-dirty`
    /// like `last_pass_commit`.
    first_fail_commit: Option<String>,
    /// When the latest run failed: whether the environment fingerprint
    /// (interpreter, lockfiles, installed packages) differs between the last
    /// passing run and the first failing one.
    env_changed: Option<bool>,
    /// When the latest run failed: the commits after `last_pass_commit` up to
    /// `first_fail_commit` (`git log last..first`), newest first. Empty when
    /// both are the same commit, or the failing one is an ancestor of the
    /// passing one; null when git can't resolve them here.
    suspect_commits: Option<Vec<SuspectCommit>>,
    /// Flips in the recorded runs: a pass only on rerun, or a failure right
    /// after a pass (the `--auto-quarantine` rule).
    flips: usize,
    /// Flips at which `--auto-quarantine` catches a test (`[tool.rstest]
    /// auto-quarantine` or the default; `0` = off).
    auto_quarantine_at: u32,
    /// Whether the next run auto-quarantines this test (`flips` reached
    /// `auto_quarantine_at` and its last 3 pass/fail runs did not all fail),
    /// unless the `--auto-quarantine-max` cap trips.
    auto_quarantined_next_run: bool,
}

/// The merged per-nodeid dossier. `null` fields are simply absent from every
/// cache (e.g. a never-flaked test has no `flakes` entry). `found` is false when
/// the nodeid appears in no cache at all.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub(crate) struct ExplainReport {
    /// Envelope: producer, document kind, schema version and rstest version.
    meta: Meta,
    /// The node id that was explained, as given.
    nodeid: String,
    /// Whether the node id appears in any cache.
    found: bool,
    /// Last recorded call-phase duration in seconds (see `history` for the
    /// spread).
    duration_seconds: Option<f64>,
    /// `"passed"` if the test was green on the last incremental run; `null`
    /// otherwise (absence is not proof of failure; see `flakes` for fail
    /// history).
    last_outcome: Option<&'static str>,
    /// Source def line (1-based) recorded on the last incremental run, if known.
    source_line: Option<u64>,
    /// Cross-run flake/fail counts + last-event epoch, if the test has any.
    flakes: Option<FlakeStats>,
    /// Files this test covered, if a warm coverage index has it.
    coverage: Option<Coverage>,
    /// Recent runs, if the per-test history has any.
    history: Option<HistorySummary>,
    /// Waits left running across tests (see the doctor's absorbed waits):
    /// `null` unless this test leaves one or carried one.
    waits: Option<Waits>,
    /// The fixtures this test declares (its fixture closure, autouse
    /// included, as of the last run it ran in), with their recorded times.
    /// Empty when no run recorded its fixtures.
    fixtures: Vec<FixtureBreakdown>,
}

/// One fixture a test declares, and its time over the recorded runs that set
/// it up (for every test using it, not only this one).
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
struct FixtureBreakdown {
    /// `baseid::argname`, or the bare argname for a plugin or root-conftest
    /// fixture.
    fixture: String,
    /// Its scope, as recorded; `null` when no recorded run set it up.
    scope: Option<String>,
    /// Recorded runs that set it up.
    runs: usize,
    /// Median setup seconds per setup over those runs. A fixture that
    /// fetches another with `request.getfixturevalue` includes its setup.
    setup_median: Option<f64>,
    /// Median teardown seconds per setup over those runs.
    teardown_median: Option<f64>,
}

/// Each fixture in `declared` with its per-setup medians from `history`.
fn fixture_breakdown(
    declared: &[String],
    history: &crate::reporting::history::History,
) -> Vec<FixtureBreakdown> {
    let series = history.fixture_series();
    let round = |x: f64| (x * 1e4).round() / 1e4;
    declared
        .iter()
        .map(|id| {
            // A name can be set up under more than one scope across runs (an
            // edited fixture): take the one with the most runs.
            let best = series
                .iter()
                .filter(|((f, _), _)| f == id)
                .max_by_key(|(_, s)| s.len());
            let per = |pick: fn(&crate::reporting::history::FixtureTiming) -> f32| {
                best.and_then(|(_, s)| {
                    let mut v: Vec<f64> = s
                        .iter()
                        .map(|(_, f)| f64::from(pick(f)) / f64::from(f.count.max(1)))
                        .collect();
                    v.sort_by(f64::total_cmp);
                    median(&v).map(round)
                })
            };
            FixtureBreakdown {
                fixture: id.clone(),
                scope: best.map(|((_, sc), _)| sc.to_string()),
                runs: best.map_or(0, |(_, s)| s.len()),
                setup_median: per(|f| f.setup),
                teardown_median: per(|f| f.teardown),
            }
        })
        .collect()
}

/// This test's side of an absorbed wait, from the run history and the replay
/// journals of the same runs.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
struct Waits {
    /// Set when this test leaves work running that the next test on its
    /// worker waits out.
    leaves: Option<crate::reporting::absorbed::AbsorbedWait>,
    /// Waits this test carried: runs where it ran right after a test that
    /// leaves one and was slower by it.
    absorbs: Vec<crate::reporting::absorbed::Absorbed>,
}

fn is_neutral(outcome: &str) -> bool {
    !is_pass(outcome) && !is_fail(outcome)
}

/// Middle value (mean of the two middles for an even count). `v` sorted.
pub(crate) fn median(v: &[f64]) -> Option<f64> {
    let n = v.len();
    match n {
        0 => None,
        _ if n % 2 == 1 => Some(v[n / 2]),
        _ => Some((v[n / 2 - 1] + v[n / 2]) / 2.0),
    }
}

/// Nearest-rank 95th percentile. `v` sorted.
fn p95(v: &[f64]) -> Option<f64> {
    let rank = (v.len() as f64 * 0.95).ceil() as usize;
    v.get(rank.checked_sub(1)?).copied()
}

/// Seconds rounded to 4 places (the report's precision; drops f32 noise).
fn round4(x: f32) -> f64 {
    (f64::from(x) * 1e4).round() / 1e4
}

fn summarize(series: &[(&RunMeta, &Entry)]) -> Option<HistorySummary> {
    if series.is_empty() {
        return None;
    }
    let passing: Vec<&Entry> = series
        .iter()
        .map(|(_, e)| *e)
        .filter(|e| is_pass(e.outcome_name()))
        .collect();
    let mut call: Vec<f64> = passing.iter().filter_map(|e| e.call.map(round4)).collect();
    let mut setup: Vec<f64> = passing.iter().map(|e| round4(e.setup)).collect();
    call.sort_by(f64::total_cmp);
    setup.sort_by(f64::total_cmp);
    let last_pass_commit = series
        .iter()
        .rev()
        .find(|(_, e)| is_pass(e.outcome_name()))
        .and_then(|(r, _)| r.commit.clone());
    let last_pass = series.iter().rev().find(|(_, e)| is_pass(e.outcome_name()));
    // Skips and other neutral outcomes neither break nor start the streak.
    let first_fail = series
        .iter()
        .rev()
        .filter(|(_, e)| !is_neutral(e.outcome_name()))
        .take_while(|(_, e)| is_fail(e.outcome_name()))
        .last();
    let first_fail_commit = first_fail.and_then(|(r, _)| r.commit.clone());
    let env_changed = match (last_pass, first_fail) {
        (Some((p, _)), Some((f, _))) => Some(p.env != f.env),
        _ => None,
    };
    Some(HistorySummary {
        runs: series.len(),
        outcomes: series
            .iter()
            .map(|(_, e)| e.outcome_name().to_string())
            .collect(),
        call_median: median(&call),
        call_p95: p95(&call),
        setup_median: median(&setup),
        last_pass_commit,
        first_fail_commit,
        env_changed,
        suspect_commits: None,
        flips: crate::reporting::history::flip_positions(series.iter().copied()).len(),
        auto_quarantine_at: 0,
        auto_quarantined_next_run: false,
    })
}

/// Whether the next run auto-quarantines this test: the same rule as
/// `History::flippers`.
fn quarantines_next_run(h: &HistorySummary) -> bool {
    h.auto_quarantine_at > 0
        && h.flips >= h.auto_quarantine_at as usize
        && !failing_now(h.outcomes.iter().map(String::as_str))
}

/// A history commit without its `-dirty` marker: the sha git knows.
fn bare_sha(c: &str) -> &str {
    c.strip_suffix("-dirty").unwrap_or(c)
}

/// The commits that could have broken the test: `git log last..first`.
/// `None` when git fails (not a checkout, or a commit this clone lacks).
/// A `-dirty` marker is dropped: git only knows the bare sha.
pub(crate) fn suspects(
    last: &str,
    first: &str,
    git: impl Fn(&[&str]) -> Result<String>,
) -> Option<Vec<SuspectCommit>> {
    let range = format!("{}..{}", bare_sha(last), bare_sha(first));
    let out = git(&["log", "--format=%h%x1f%an%x1f%s", &range]).ok()?;
    Some(
        out.lines()
            .filter_map(|l| {
                let mut f = l.splitn(3, '\x1f');
                Some(SuspectCommit {
                    sha: f.next()?.to_string(),
                    author: f.next()?.to_string(),
                    subject: f.next()?.to_string(),
                })
            })
            .collect(),
    )
}

/// One character per run for the human strip.
pub(crate) fn glyph(outcome: &str) -> char {
    if is_pass(outcome) {
        if outcome == "flaky" {
            '~'
        } else {
            '✓'
        }
    } else if is_fail(outcome) {
        '✗'
    } else {
        '-'
    }
}

/// Read the coverage index straight from the cache dir (schema-checked). `None`
/// when missing / corrupt / stale — a cold index just means no footprint.
fn load_coverage_index() -> Option<CoverageIndex> {
    let bytes = std::fs::read(crate::cache::file(COVERAGE_INDEX_FILE)).ok()?;
    let idx: CoverageIndex = serde_json::from_slice(&bytes).ok()?;
    (idx.schema == COVERAGE_INDEX_SCHEMA).then_some(idx)
}

/// The coverage footprint of `nodeid`: which files it covered and how many lines
/// total. The index is keyed file -> line -> [nodeids], so this inverts it for
/// the one test. `None` when the test covered nothing (or the index is cold).
fn footprint(index: &CoverageIndex, nodeid: &str) -> Option<Coverage> {
    let mut files: BTreeSet<&str> = BTreeSet::new();
    let mut line_count = 0usize;
    for (file, cov) in &index.files {
        for ids in cov.lines.values() {
            if ids.iter().any(|id| id == nodeid) {
                files.insert(file.as_str());
                line_count += 1;
            }
        }
    }
    if files.is_empty() {
        return None;
    }
    Some(Coverage {
        file_count: files.len(),
        line_count,
        files: files.into_iter().map(str::to_string).collect(),
    })
}

/// Gather every cache into one dossier for `nodeid`. Pure over the on-disk
/// caches; `found` is false only when the id is absent from all of them.
fn gather(nodeid: &str) -> ExplainReport {
    let scope = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));

    let duration_seconds = crate::scheduling::durations::load().get(nodeid).copied();
    let flakes = crate::reporting::flakes::load().get(nodeid).copied();
    let (green, lines) = crate::coverage_skip::load_raw(&scope);
    let last_outcome = green.contains(nodeid).then_some("passed");
    // The outcomes store keeps pytest's 0-based `location` line; report it
    // 1-based like every other human-facing surface (e.g. CI annotations).
    let source_line = lines.get(nodeid).map(|l| l + 1);
    let coverage = load_coverage_index().and_then(|idx| footprint(&idx, nodeid));
    let recorded = crate::reporting::history::load();
    let mut history = summarize(&recorded.series(nodeid));
    if let Some(h) = &mut history {
        if let (Some(last), Some(first)) = (&h.last_pass_commit, &h.first_fail_commit) {
            h.suspect_commits = suspects(last, first, crate::select::git_stdout);
        }
        // Config warnings belong to a run, not to this read-only view.
        h.auto_quarantine_at = crate::config::rstest_settings(&scope, &mut std::io::sink())
            .auto_quarantine
            .unwrap_or(crate::cli::AUTO_QUARANTINE);
        h.auto_quarantined_next_run = quarantines_next_run(h);
    }

    let waits = {
        let orders = crate::replay::recent_orders();
        let culprits = crate::reporting::absorbed::absorbed_waits(&recorded, &orders);
        let leaves = culprits.iter().find(|c| c.culprit == nodeid).cloned();
        let absorbs =
            crate::reporting::absorbed::absorbed_by(&recorded, &culprits, &orders, nodeid);
        (leaves.is_some() || !absorbs.is_empty()).then_some(Waits { leaves, absorbs })
    };

    let fixtures = crate::reporting::fixture_uses::load()
        .get(nodeid)
        .map(|declared| fixture_breakdown(declared, &recorded))
        .unwrap_or_default();

    let found = duration_seconds.is_some()
        || flakes.is_some()
        || last_outcome.is_some()
        || source_line.is_some()
        || coverage.is_some()
        || history.is_some()
        || !fixtures.is_empty();

    ExplainReport {
        meta: Meta {
            runner: "rstest",
            kind: "explain",
            schema: SCHEMA,
            rstest_version: env!("CARGO_PKG_VERSION"),
        },
        nodeid: nodeid.to_string(),
        found,
        duration_seconds,
        last_outcome,
        source_line,
        flakes,
        coverage,
        history,
        waits,
        fixtures,
    }
}

/// Up to `n` cached nodeids that contain `needle` as a substring, sorted — the
/// "did you mean" list when an exact id matched nothing. Unions the keys of the
/// duration and flake caches (the two suite-wide ones every project has).
fn suggestions(needle: &str, n: usize) -> Vec<String> {
    let mut hits: BTreeSet<String> = BTreeSet::new();
    for id in crate::scheduling::durations::load().into_keys() {
        if id.contains(needle) {
            hits.insert(id);
        }
    }
    for id in crate::reporting::flakes::load().into_keys() {
        if id.contains(needle) {
            hits.insert(id);
        }
    }
    hits.into_iter().take(n).collect()
}

/// Render an epoch as a coarse "Nd ago" / "Nh ago" relative to `now`. A future
/// or zeroed epoch (clock skew) reads as "just now" rather than a negative age.
pub(crate) fn ago(epoch: u64, now: u64) -> String {
    let secs = now.saturating_sub(epoch);
    if secs < 60 {
        "just now".to_string()
    } else if secs < 60 * 60 {
        format!("{}m ago", secs / 60)
    } else if secs < 24 * 60 * 60 {
        format!("{}h ago", secs / (60 * 60))
    } else {
        format!("{}d ago", secs / (24 * 60 * 60))
    }
}

pub fn run_explain(sink: &mut Sink, nodeid: &str, json: bool) -> Result<i32> {
    let report = gather(nodeid);
    if json {
        let mut bytes = serde_json::to_vec_pretty(&report)?;
        bytes.push(b'\n');
        sink.out().write_all(&bytes)?;
        // A missing test is not an error for tooling (it may probe ids); the
        // `found` flag carries that, and the exit code stays 0 with --json.
        return Ok(0);
    }
    render(sink, &report);
    // Human mode: a nodeid the caches have never heard of exits non-zero so a
    // typo'd id in a shell one-liner is noticed.
    Ok(if report.found { 0 } else { 1 })
}

fn render(sink: &mut Sink, r: &ExplainReport) {
    let pal = sink.palette();
    if !r.found {
        render_not_found(sink, pal, &r.nodeid);
        return;
    }
    sink.out_line(&format!("test: {}", r.nodeid));
    if let Some(line) = r.source_line {
        sink.out_line(&pal.dim(&format!("  {}:{line}", crate::text::nodeid_file(&r.nodeid))));
    }
    sink.out_line("");

    // Duration.
    match r.duration_seconds {
        Some(d) => sink.out_line(&format!("  duration   {d:.4}s (last recorded)")),
        None => sink.out_line(&format!("  duration   {}", pal.dim("no cached timing"))),
    }

    // Outcome.
    match r.last_outcome {
        Some(_) => sink.out_line(&format!(
            "  outcome    {} last incremental run",
            pal.green("passed")
        )),
        None => sink.out_line(&format!("  outcome    {}", pal.dim("no last-green record"))),
    }

    // Flake / fail history.
    match &r.flakes {
        Some(f) => {
            let now = crate::time::now_epoch_secs();
            let mut parts = Vec::new();
            if f.flaky > 0 {
                parts.push(pal.yellow(&format!("flaked {}x", f.flaky)));
            }
            if f.failed > 0 {
                parts.push(pal.red(&format!("failed {}x", f.failed)));
            }
            if parts.is_empty() {
                parts.push("no events".to_string());
            }
            sink.out_line(&format!(
                "  flakes     {} (last {})",
                parts.join(", "),
                ago(f.last_epoch, now),
            ));
        }
        None => sink.out_line(&format!(
            "  flakes     {}",
            pal.dim("no flake/fail history")
        )),
    }

    // Recent runs.
    match &r.history {
        Some(h) => {
            let strip: String = h.outcomes.iter().map(|o| glyph(o)).collect();
            sink.out_line(&format!(
                "  history    {strip} ({} runs, oldest first)",
                h.runs
            ));
            if let (Some(m), Some(p)) = (h.call_median, h.call_p95) {
                sink.out_line(&format!("             call median {m:.4}s, p95 {p:.4}s"));
            }
            // 10-char sha, keeping a `-dirty` marker.
            let short = |c: &str| {
                let (sha, dirty) = c.strip_suffix("-dirty").map_or((c, ""), |s| (s, "-dirty"));
                format!("{}{dirty}", sha.chars().take(10).collect::<String>())
            };
            if let Some(c) = &h.last_pass_commit {
                sink.out_line(&format!("             last passed at {}", short(c)));
            }
            if let Some(c) = &h.first_fail_commit {
                sink.out_line(&format!(
                    "             {} since {}",
                    pal.red("failing"),
                    short(c)
                ));
            }
            let (last, first) = (
                h.last_pass_commit.as_deref().unwrap_or_default(),
                h.first_fail_commit.as_deref().unwrap_or_default(),
            );
            let dirty = last.ends_with("-dirty") || first.ends_with("-dirty");
            match &h.suspect_commits {
                // An empty `git log last..first` with different commits: the
                // failing one is an ancestor of the passing one.
                Some(cs) if cs.is_empty() && bare_sha(last) != bare_sha(first) => {
                    sink.out_line(&format!(
                        "             {}",
                        pal.dim("failing commit is older than the last pass: a code change")
                    ))
                }
                Some(cs) if cs.is_empty() && dirty => sink.out_line(&format!(
                    "             {}",
                    pal.dim("same commit as the last pass, but with uncommitted edits")
                )),
                Some(cs) if cs.is_empty() => sink.out_line(&format!(
                    "             {}",
                    pal.dim("same commit as the last pass: not a code change")
                )),
                Some(cs) => {
                    sink.out_line(&format!("             {} commit(s) in between:", cs.len()));
                    for c in cs.iter().take(SUSPECTS_SHOWN) {
                        sink.out_line(&format!(
                            "               {} {} ({})",
                            c.sha, c.subject, c.author
                        ));
                    }
                    if cs.len() > SUSPECTS_SHOWN {
                        sink.out_line(&pal.dim(&format!(
                            "               ... {} more (--json lists all)",
                            cs.len() - SUSPECTS_SHOWN
                        )));
                    }
                }
                None if h.first_fail_commit.is_some() && h.last_pass_commit.is_some() => sink
                    .out_line(&format!(
                        "             {}",
                        pal.dim(
                            "commits in between: unknown here (not a git checkout, or not fetched)"
                        )
                    )),
                None => {}
            }
            if h.auto_quarantined_next_run {
                sink.out_line(&format!(
                    "             {}",
                    pal.yellow(&format!(
                        "flipped {}x: auto-quarantined on the next run (at {}+ flips)",
                        h.flips, h.auto_quarantine_at
                    ))
                ));
            } else if h.flips > 0 && h.auto_quarantine_at > 0 {
                // At the threshold but not quarantined: `failing_now` released it.
                let why = if h.flips >= h.auto_quarantine_at as usize {
                    ": failing steadily now, so not quarantined"
                } else {
                    ""
                };
                sink.out_line(&format!(
                    "             flipped {}x (auto-quarantine at {}){why}",
                    h.flips, h.auto_quarantine_at
                ));
            }
            if h.env_changed == Some(true) {
                sink.out_line(&format!(
                    "             {}",
                    pal.yellow(
                        "environment changed too (interpreter, lockfile or installed packages)"
                    )
                ));
            }
        }
        None => sink.out_line(&format!("  history    {}", pal.dim("no recorded runs"))),
    }

    // The fixtures it declares.
    let mut label = "  fixtures   ";
    for f in &r.fixtures {
        let times = match (f.setup_median, f.teardown_median, &f.scope) {
            (Some(s), Some(t), Some(scope)) => format!(
                "{scope}: setup {s:.4}s, teardown {t:.4}s per setup ({} runs)",
                f.runs
            ),
            _ => pal.dim("no recorded runs"),
        };
        sink.out_line(&format!("{label}{}  {times}", f.fixture));
        label = "             ";
    }

    // Waits left running across tests.
    if let Some(w) = &r.waits {
        let mut label = "  waits      ";
        if let Some(l) = &w.leaves {
            sink.out_line(&format!(
                "{label}{} ~{:.2}s for the next test on its worker ({} of {} runs); absorbed by {}",
                pal.yellow("leaves"),
                l.lump_seconds,
                l.runs,
                l.of_runs,
                l.absorbed_by.join(", ")
            ));
            label = "             ";
        }
        for a in &w.absorbs {
            sink.out_line(&format!(
                "{label}absorbed ~{:.2}s left by {} ({} run(s)), not its own time",
                a.lump_seconds, a.culprit, a.runs
            ));
            label = "             ";
        }
    }

    // Coverage footprint.
    match &r.coverage {
        Some(c) => {
            sink.out_line(&format!(
                "  coverage   covers {} file(s), {} line(s):",
                c.file_count, c.line_count,
            ));
            for f in &c.files {
                sink.out_line(&format!("               {f}"));
            }
        }
        None => sink.out_line(&format!(
            "  coverage   {}",
            pal.dim("cold — run with --cov-context=test to populate the index"),
        )),
    }
}

fn render_not_found(sink: &mut Sink, pal: Palette, nodeid: &str) {
    sink.warn(&format!(
        "{} explain: no cached data for {nodeid}",
        pal.outcome("FAILED"),
    ));
    let hints = suggestions(nodeid, 5);
    if !hints.is_empty() {
        sink.warn("  did you mean:");
        for h in &hints {
            sink.warn(&format!("    {h}"));
        }
    }
}

#[cfg(test)]
mod tests;
