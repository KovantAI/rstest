//! `--stress-new N`: after the run, rerun the tests that are new or edited in
//! the diff N times and fail on any failure, so a flaky test is caught before
//! it merges.
//!
//! Each round is a child rstest over those tests alone, in fresh processes and
//! a different order. Requeueing them in this run's pool would be cheaper but
//! would miss import and hash-seed flakes, and would blame a test that cannot
//! run twice in one process. A round gets a cache of its own (`RSTEST_CACHE`,
//! pytest's `cache_dir`), so none of it reaches the project's history, flakes,
//! durations, coverage index or `replay/latest.json`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};

use super::{pool, GateCtx, RunConfig};
use crate::cache;
use crate::cli::Cli;
use crate::incremental::{cov_scope, coverage_skip};
use crate::reporting::report::{ReportDoc, Run};
use crate::reporting::sink::Sink;
use crate::scheduling::interrupt;
use crate::session_args::{coverage_requested, positional_mask};
use crate::text::{nodeid_file, plural};
use crate::triage::bisect::{argsfile_body, MAXFAIL_LIFT};
use crate::{config, replay, scratch, select};

/// `--stress-new`, resolved before the run.
pub(super) struct Plan {
    rounds: u32,
    /// The diff base, a commit in this clone.
    base: String,
    quarantine: Option<PathBuf>,
}

pub(super) enum Verdict {
    Passed,
    Failed,
    Interrupted,
}

/// Resolve `--stress-new` up front, so a flag it can't work with or a base
/// that isn't in a shallow clone fails before any test runs.
pub(super) fn plan(
    cli: &Cli,
    cfg: &RunConfig,
    changed_base: Option<&str>,
    sink: &mut Sink,
) -> Result<Option<Plan>> {
    let Some(rounds) = cli.stress_new else {
        return Ok(None);
    };
    // A run that writes no journal (RSTEST_NO_REPLAY_JOURNAL) would not clear it.
    replay::clear_stress();
    if cli.watch {
        anyhow::bail!("--stress-new is not supported with --watch (it gates one run)");
    }
    if cfg.path.is_passthrough() {
        anyhow::bail!("--stress-new needs the parallel pool; drop -s/--pdb/--co/--debug");
    }
    if cfg.dist == pool::Dist::Each {
        anyhow::bail!("--stress-new is not supported with --dist each");
    }
    // A monorepo or matrix root picks its children's -n: 1 is just a small
    // share, 0 a project that pins single-worker mode.
    let child = ["RSTEST_MONO_PROJECT", "RSTEST_MATRIX_LABEL"]
        .iter()
        .any(|v| std::env::var_os(v).is_some());
    match cli.numprocesses.as_deref() {
        Some("0") if child => {
            sink.warn("rstest: --stress-new: skipped, this project runs at -n 0");
            return Ok(None);
        }
        Some(n @ ("0" | "1")) if !child => anyhow::bail!(
            "--stress-new reruns tests in parallel and can't be combined with -n {n}; \
             use -n 2 or more"
        ),
        _ => {}
    }
    let rev = match changed_base {
        Some(rev) => rev.to_string(),
        None => select::resolve_base_rev("--stress-new", "HEAD", sink)?,
    };
    let base = select::commit_sha(&rev)
        .with_context(|| format!("--stress-new: the diff base {rev} is not in this git clone"))?;
    Ok(Some(Plan {
        rounds,
        base,
        quarantine: cli.quarantine.clone(),
    }))
}

/// Run the stress rounds for a finished run, if asked for. A run that was
/// interrupted or never got to its tests has nothing to stress.
pub(super) fn gate_stress(
    ctx: GateCtx,
    outcome: &mut pool::PoolOutcome,
    sink: &mut Sink,
) -> Result<Verdict> {
    let Some(plan) = ctx.post.stress.filter(|_| outcome.exitstatus <= 1) else {
        return Ok(Verdict::Passed);
    };
    let ids = candidates(&ctx.cfg.python, &plan.base, &outcome.run)?;
    if ids.is_empty() {
        sink.warn("rstest: --stress-new: no new or edited test passed in this run");
        return Ok(Verdict::Passed);
    }
    // The rounds may need the ports and databases the workers still hold.
    outcome.reap_workers();
    sink.warn(&format!(
        "rstest: --stress-new: {} new or edited test{} x {} round{}",
        ids.len(),
        plural(ids.len()),
        plan.rounds,
        plural(plan.rounds),
    ));
    let rounds = Rounds::new(ctx, plan, ids)?;
    let _guard = interrupt::Guard::install();
    let mut tally = Tally::default();
    for round in 1..=plan.rounds {
        let result = rounds.run(round)?;
        match interrupt::requested() {
            // The round was cut short: its failures are not the tests'.
            Some(interrupt::DEADLINE) => break,
            Some(_) => {
                sink.warn("rstest: --stress-new: interrupted");
                return Ok(Verdict::Interrupted);
            }
            None => {}
        }
        let doc = match result.doc {
            Ok(doc) => doc,
            Err(stderr) => {
                sink.warn(&format!(
                    "rstest: --stress-new: round {round} did not run:\n{}",
                    stderr.trim_end()
                ));
                return Ok(Verdict::Failed);
            }
        };
        if tally.add(round, &rounds.ids, &doc) && tally.replay.is_none() {
            tally.replay = rounds.keep_journal(&result.uid).then_some(result.uid);
        }
    }
    Ok(tally.report(rounds.ids.len(), plan.rounds, sink))
}

/// The tests to stress: they ran and passed here, and their function (or its
/// class) is new or edited since `base`.
// ponytail: an edited fixture, helper, conftest.py or base class in another
// file stresses nothing; map those through the import graph if flakes from
// there get missed.
fn candidates(python: &Path, base: &str, run: &Run) -> Result<Vec<String>> {
    let root = cache::base_dir();
    let changed: HashSet<String> = select::changed_files_from_git(&root, Some(base))?
        .iter()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .filter(|f| f.ends_with(".py"))
        .collect();
    let mut passed: BTreeMap<&str, Vec<(usize, &str)>> = BTreeMap::new();
    for (id, e) in run.tests() {
        let file = nodeid_file(id);
        let ran_green = e.call.as_deref() == Some("passed") && !e.any_phase_failed() && !e.cached;
        if ran_green && changed.contains(file) {
            passed.entry(file).or_default().push((e.seq, id));
        }
    }
    // pytest collects in the order it is given, and the affinity modes promise
    // a file's tests keep theirs.
    passed.values_mut().for_each(|ids| ids.sort_unstable());
    if passed.is_empty() {
        return Ok(Vec::new());
    }
    let sources: BTreeMap<&str, Option<String>> = passed
        .keys()
        .map(|f| (*f, select::file_at(&root, base, f)))
        .collect();
    let request = serde_json::json!({ "root": root, "base": sources });
    let defs: HashMap<String, HashSet<String>> = coverage_skip::ask_modhash(python, &request)
        .context("--stress-new: could not compare the changed test files with the base")?;
    Ok(passed
        .into_iter()
        .flat_map(|(file, ids)| {
            let defs = defs.get(file);
            // A file the helper could not read: stress all of it.
            ids.into_iter()
                .map(|(_, id)| id)
                .filter(move |id| defs.is_none_or(|d| is_changed(id, d)))
        })
        .map(str::to_string)
        .collect())
}

/// Whether `defs` (qualified names) holds the test function of `nodeid` or a
/// class around it.
fn is_changed(nodeid: &str, defs: &HashSet<String>) -> bool {
    // A param id can hold anything, `::` included, so cut it off first.
    let name = &nodeid[nodeid_file(nodeid).len()..];
    let name = name.split('[').next().unwrap_or(name);
    let mut qualname = String::new();
    name.split("::").filter(|p| !p.is_empty()).any(|part| {
        if !qualname.is_empty() {
            qualname.push('.');
        }
        qualname.push_str(part);
        defs.contains(&qualname)
    })
}

/// What every round shares.
struct Rounds<'a> {
    cfg: &'a RunConfig,
    plan: &'a Plan,
    ids: Vec<String>,
    /// The pytest args, without a selection.
    session: Vec<String>,
    /// An `@argsfile` naming `ids`, too many for argv in a large diff.
    argsfile: PathBuf,
    /// pytest's cache is on, so rounds need one of their own.
    pytest_cache: bool,
}

struct Round {
    uid: String,
    /// The round's report, or its stderr when it wrote none.
    doc: std::result::Result<ReportDoc, String>,
}

impl<'a> Rounds<'a> {
    fn new(ctx: GateCtx<'a>, plan: &'a Plan, ids: Vec<String>) -> Result<Self> {
        let root = cache::base_dir();
        let argsfile = scratch::dir().join("stress-ids.txt");
        std::fs::write(&argsfile, argsfile_body(&root, &ids))?;
        let effective = cov_scope::effective_pytest_args(&ctx.cfg.scope, ctx.args);
        Ok(Rounds {
            cfg: ctx.cfg,
            plan,
            session: session_args(ctx.args, &effective, &root),
            ids,
            argsfile,
            pytest_cache: !cache::cacheprovider_disabled(&effective),
        })
    }

    fn cache_dir(uid: &str) -> PathBuf {
        scratch::dir().join(format!("stress-{uid}"))
    }

    /// rstest's own flags for one round. The run's `[tool.rstest]` applies to
    /// the child too, so what would change the outcome is pinned here.
    fn flags(&self, seed: u32) -> Vec<String> {
        let cfg = self.cfg;
        let workers = cfg.n.min(self.ids.len()).max(2);
        let mut flags = vec![
            format!("--numprocesses={workers}"),
            format!("--shuffle={seed}"),
            format!("--dist={}", cfg.dist.name()),
            "--order=throughput".into(),
            "--collect=full".into(),
            "--reruns=0".into(),
            "--auto-quarantine=0".into(),
            "--output=dots".into(),
        ];
        if let Some(secs) = cfg.worker_env.timeout {
            flags.push(format!("--timeout={secs}"));
        }
        if let Some(secs) = cfg.worker_timeout {
            flags.push(format!("--worker-timeout={secs}"));
        }
        // Rounded up: the child never stops before this run's own deadline.
        if let Some(left) = interrupt::remaining() {
            flags.push(format!("--deadline={}", left.as_secs() + 1));
        }
        flags
    }

    fn run(&self, seed: u32) -> Result<Round> {
        let uid = super::new_run_uid();
        let cache = Self::cache_dir(&uid);
        let report = scratch::dir().join(format!("stress-{uid}.json"));
        // A file, not a pipe: see `triage::run_session_capture`.
        let err_path = scratch::dir().join(format!("stress-{uid}.stderr"));
        let mut cmd = Command::new(std::env::current_exe()?);
        cmd.arg("--python")
            .arg(&self.cfg.python)
            .args(self.flags(seed))
            .arg("--report-json")
            .arg(&report);
        if let Some(file) = &self.plan.quarantine {
            cmd.arg("--quarantine").arg(file);
        }
        cmd.arg("--").args(&self.session);
        if self.pytest_cache {
            cmd.arg("-o")
                .arg(format!("cache_dir={}", cache.join("pytest").display()));
        }
        // ponytail: a SIGTERM sent to this process alone waits for the round to
        // end (Ctrl+C reaches the child too); forward it if CI cancels need it.
        cmd.arg(format!("@{}", self.argsfile.display()))
            .env("RSTEST_CACHE", &cache)
            .env("RSTEST_RUN_UID", &uid)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::fs::File::create(&err_path)?)
            .status()?;
        let doc = ReportDoc::read(&report).map_err(|_| {
            String::from_utf8_lossy(&std::fs::read(&err_path).unwrap_or_default()).into_owned()
        });
        Ok(Round { uid, doc })
    }

    /// Save a round's journal for `rstest replay`; false when there is none to
    /// save, or no project cache to keep it in.
    fn keep_journal(&self, uid: &str) -> bool {
        let file = Self::cache_dir(uid).join(replay::DIR).join(replay::LATEST);
        let root = cache::base_dir();
        let ids = self
            .ids
            .iter()
            .map(|id| root.join(id).display().to_string());
        let args = self.session.iter().cloned().chain(ids).collect();
        self.pytest_cache && replay::adopt(&file, args)
    }
}

/// The run's pytest args for a round: the selection and coverage dropped,
/// `-x` / `--maxfail` lifted, rootdir and config pinned to this run's (pytest
/// would look for them again from the few files selected).
fn session_args(args: &[String], effective: &[String], root: &Path) -> Vec<String> {
    let names_a_file = |a: &str| Path::new(nodeid_file(a.strip_prefix('@').unwrap_or(a))).exists();
    let kept: Vec<String> = args
        .iter()
        .zip(positional_mask(args))
        .filter(|(a, positional)| *a != "--" && !(*positional && names_a_file(a)))
        .map(|(a, _)| a.clone())
        .collect();
    let mut out = without_coverage(&kept);
    // `--cov` from addopts / PYTEST_ADDOPTS can only be switched off.
    if coverage_requested(effective) && !coverage_requested(args) {
        out.push("--no-cov".into());
    }
    out.push(MAXFAIL_LIFT.into());
    out.push(format!("--rootdir={}", root.display()));
    let own_config = args.iter().any(|a| {
        a.starts_with("-c") || a.starts_with("--config-file") || a.starts_with("--inifile")
    });
    let found = config::discover(root, &mut std::io::sink());
    if let Some(ini) = found.inifile.filter(|_| !own_config) {
        out.push("-c".into());
        out.push(ini.display().to_string());
    }
    out
}

/// `args` minus pytest-cov's options: a round must not touch the run's
/// coverage data, and a few tests would miss any `--cov-fail-under`.
fn without_coverage(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut it = args.iter().peekable();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--cov" => {
                it.next_if(|v| !v.starts_with('-'));
            }
            "--cov-report" | "--cov-config" | "--cov-context" | "--cov-fail-under" => {
                it.next();
            }
            _ if a == "--no-cov-on-fail" || a.starts_with("--cov=") || a.starts_with("--cov-") => {}
            _ => out.push(a.clone()),
        }
    }
    out
}

/// How one test did over the rounds.
struct Failures {
    count: u32,
    first_round: u32,
    text: String,
}

#[derive(Default)]
struct Tally {
    completed: u32,
    failed: BTreeMap<String, Failures>,
    /// The first failing round's run uid, when its journal was kept.
    replay: Option<String>,
}

impl Tally {
    /// Count one round; returns whether a stressed test failed in it. A test
    /// missing from the report counts as failed: it passed in the main run, so
    /// its file failed to import or its worker died.
    fn add(&mut self, round: u32, ids: &[String], doc: &ReportDoc) -> bool {
        self.completed += 1;
        let mut any = false;
        for id in ids {
            let text = match doc.tests.get(id) {
                Some(t) if !t.is_fail() || t.quarantined => continue,
                Some(t) => t.longrepr.clone().unwrap_or_default(),
                None => doc
                    .collect_error_reprs
                    .get(nodeid_file(id))
                    .cloned()
                    .unwrap_or_else(|| "did not run".into()),
            };
            any = true;
            self.failed
                .entry(id.clone())
                .or_insert(Failures {
                    count: 0,
                    first_round: round,
                    text,
                })
                .count += 1;
        }
        any
    }

    fn report(&self, tests: usize, asked: u32, sink: &mut Sink) -> Verdict {
        let done = self.completed;
        if done < asked {
            sink.warn(&format!(
                "rstest: --stress-new: --deadline passed after {done} of {asked} rounds"
            ));
        }
        // Nothing was checked, so the gate can't call the tests stable.
        if done == 0 {
            return Verdict::Failed;
        }
        if self.failed.is_empty() {
            sink.warn(&format!(
                "rstest: --stress-new: {tests} test{} passed {done} round{}",
                plural(tests),
                plural(done)
            ));
            return Verdict::Passed;
        }
        let palette = sink.palette();
        sink.warn(&format!(
            "\n{}",
            palette.bold_red("=========== flaky new or edited tests (--stress-new) ===========")
        ));
        for (id, f) in &self.failed {
            sink.warn(&format!(
                "  {id}  failed {}/{done}, first in round {} (--shuffle={})",
                f.count, f.first_round, f.first_round
            ));
            for line in f.text.trim_end().lines() {
                sink.warn(&format!("    {line}"));
            }
        }
        if let Some(uid) = &self.replay {
            sink.warn(&format!(
                "rstest: --stress-new: reproduce the first failing round with: rstest replay {uid}"
            ));
        }
        Verdict::Failed
    }
}

#[cfg(test)]
mod tests;
