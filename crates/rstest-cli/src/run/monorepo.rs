//! Monorepo driver: sequential/parallel session groups, one child `rstest`
//! process per subproject, results merged into a single summary and report.

use std::path::PathBuf;
use std::time::Instant;

use anyhow::Result;

use super::gates::build_run_meta;
use super::{head_to_none, parse_numprocesses, resolve_changed_base};
use crate::cli::{needs_passthrough_io, Cli};
use crate::reporting::sink::Sink;
use crate::scheduling::pool;
use crate::{doctor, mono, select};

/// Sequential session groups, one per subproject (monorepo P0).
pub(super) fn execute_monorepo(
    cli: &Cli,
    args: &[String],
    root: &std::path::Path,
    projects: Vec<PathBuf>,
    run_uid: &str,
    sink: &mut Sink,
) -> Result<i32> {
    if needs_passthrough_io(args) {
        anyhow::bail!(
            "--pdb/-s/--co need a single pytest session; run inside one project \
             of this monorepo (for --collect-only --report-json discovery, run \
             it once per project)"
        );
    }
    // Validate --doctor-fail-on once here so a malformed condition fails fast
    // at the root, not as N separate child aborts (children re-validate too).
    doctor::parse_conditions(&cli.doctor_fail_on, sink)?;
    validate_monorepo_flags(cli.watch, cli.output.as_deref())?;
    refuse_single_project_flags(cli)?;
    // One seed for every project, so a single `--shuffle=SEED` at the root
    // reproduces the whole run (children print it too).
    let shuffle = resolve_mono_shuffle(cli.shuffle.as_deref(), sink)?;
    let rels: Vec<String> = projects
        .iter()
        .map(|p| {
            p.strip_prefix(root)
                .unwrap_or(p)
                .to_string_lossy()
                // Stable, OS-independent project keys: forward slashes on
                // Windows too, so summary/meta/merged-report keys match the
                // `libs/b` form the gate and report contract expect.
                .replace('\\', "/")
        })
        .collect();
    // Worker budget: the user's -n (or auto = cores), split across projects
    // by their last-known suite time (duration caches). Each project runs as
    // a CHILD rstest process (cwd-isolated, output captured, printed whole).
    let budget = parse_numprocesses(
        &cli.numprocesses
            .clone()
            .unwrap_or_else(|| "auto".to_string()),
        &[],
    )
    .unwrap_or(4)
    .max(1);
    // --changed at a monorepo root: classify projects ONCE against the
    // repo-wide changed set. Directly-changed projects keep --changed;
    // dependents run their FULL suite; the rest are skipped.
    let mono_changed = resolve_changed_base(cli, sink)?;
    let impacts: Option<Vec<mono::ChangeImpact>> = match &mono_changed {
        Some(rev) => {
            let rev = head_to_none(rev);
            let changed = select::changed_files_from_git(root, rev)?;
            let impacts =
                mono::classify_changes(root, &projects, &changed, cli.changed_strict, sink);
            let skipped = impacts
                .iter()
                .filter(|i| **i == mono::ChangeImpact::Unaffected)
                .count();
            sink.warn(&format!(
                "rstest: --changed: {} changed file(s) -> {} of {} projects affected",
                changed.len(),
                projects.len() - skipped,
                projects.len()
            ));
            Some(impacts)
        }
        None => None,
    };
    // Each project's cache dir, the one its child reads and writes: its own
    // `.rstest_cache`, or `<RSTEST_CACHE>/<slug>` when RSTEST_CACHE is set (so
    // projects never share one dir). The planner weighs from the same place.
    let cache_overrides: Vec<Option<PathBuf>> = projects
        .iter()
        .map(|p| crate::cache::mono_override(root, &mono::slug(root, p)))
        .collect();
    let costs: Vec<Option<f64>> = projects
        .iter()
        .zip(&cache_overrides)
        .map(|(p, over)| {
            let own = p.join(crate::cache::DIR_NAME);
            mono::project_cost(over.as_deref().unwrap_or(&own))
        })
        .collect();
    // A project pinning its own numprocesses (e.g. 0 for an
    // order-sensitive suite that needs single-worker mode) keeps it.
    let fixed: Vec<Option<usize>> = projects.iter().map(|p| mono::project_fixed_n(p)).collect();
    let shares = mono::plan_shares_with_fixed(&costs, &fixed, budget);
    sink.out_line(&format!(
        "rstest {} — monorepo: {} projects, {budget} workers ({})",
        env!("CARGO_PKG_VERSION"),
        projects.len(),
        rels.iter()
            .zip(&shares)
            .map(|(r, s)| format!("{r}:-n{s}"))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    let start = Instant::now();
    let exe = std::env::current_exe()?;

    // Launch every project concurrently; the shares cap total worker
    // count at the budget. Output prints in COMPLETION order.
    let (tx, rx) = std::sync::mpsc::channel::<(usize, String, i32)>();
    let mut launched = 0usize;
    let mut skipped_projects: Vec<usize> = Vec::new();
    for (i, (project, rel)) in projects.iter().zip(&rels).enumerate() {
        let impact = impacts
            .as_ref()
            .map(|v| v[i])
            .unwrap_or(mono::ChangeImpact::Direct);
        if impact == mono::ChangeImpact::Unaffected {
            skipped_projects.push(i);
            continue;
        }
        let slug = mono::slug(root, project);
        // Only directly-changed projects narrow further; a dependent runs its
        // full suite (its import graph cannot see the sibling's changes).
        let changed = mono_changed
            .as_deref()
            .filter(|_| impact == mono::ChangeImpact::Direct)
            .map(|rev| (rev, cli.changed_strict));
        let spec = ChildSpec {
            project_python: mono::project_python(project),
            changed,
            ..ChildSpec::from_cli(cli, shares[i], root, &slug, run_uid, shuffle.as_deref())
        };
        let mut cmd = std::process::Command::new(&exe);
        cmd.current_dir(project)
            .env("RSTEST_MONO_PROJECT", rel)
            // Children inherit the root's run uid (one testrun), passed
            // explicitly rather than through the parent's process env.
            .env("RSTEST_RUN_UID", run_uid)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .args(build_child_args(&spec))
            .args(args);
        if let Some(dir) = &cache_overrides[i] {
            cmd.env("RSTEST_CACHE", dir);
        }
        if spawn_child_stream(cmd, i, rel, &tx, sink.err()) {
            launched += 1;
        }
    }
    drop(tx);

    let mut results: Vec<Option<i32>> = vec![None; projects.len()];
    for (i, output, status) in rx {
        sink.out_line(&format!(
            "\n=============== project: {} ===============",
            rels[i]
        ));
        sink.out_inline(&output);
        results[i] = Some(status);
    }
    let _ = launched;

    sink.out_line("\n=============== monorepo summary ===============");
    let mut report_parts: Vec<(String, Option<PathBuf>, Option<i32>, bool)> = Vec::new();
    let mut statuses = Vec::new();
    for (i, (rel, status)) in rels.iter().zip(&results).enumerate() {
        if skipped_projects.contains(&i) {
            sink.out_line(&format!("  {rel:<40} skipped (no changes)"));
            report_parts.push((rel.clone(), None, None, true));
            continue;
        }
        let status = status.unwrap_or(3);
        let slug = mono::slug(root, &projects[i]);
        report_parts.push((
            rel.clone(),
            Some(report_part_path(&slug, run_uid)),
            Some(status),
            false,
        ));
        statuses.push(status);
        sink.out_line(&format!("  {rel:<40} {}", verdict_label(status)));
    }
    if statuses.is_empty() {
        sink.out_line("no projects affected by the change set");
        // Strict gating distinguishes "ran nothing" from "all passed".
        statuses.push(if cli.changed_strict { 5 } else { 0 });
    }
    let merged = pool::merge_statuses(&statuses);
    if let Some(out) = &cli.report_json {
        let out = resolve_report_out(out, root);
        let started_at_epoch =
            crate::time::now_epoch_secs().saturating_sub(start.elapsed().as_secs());
        let run_meta = build_run_meta(start, merged, started_at_epoch, budget);
        write_merged_report(sink.err(), &report_parts, &run_meta, "projects", &out);
    }
    sink.out_line(&format!(
        "{} projects in {:.2}s (exit {merged})",
        statuses.len(),
        start.elapsed().as_secs_f64()
    ));
    Ok(merged)
}

/// Temp location for one project's report part during a monorepo run.
pub(super) fn report_part_path(slug: &str, run_uid: &str) -> PathBuf {
    crate::scratch::dir().join(format!("mono-{run_uid}-{slug}.json"))
}

/// Reject flags that can't be honored at a monorepo root. `--watch` needs a
/// single project; `--output json`/`tap` are live single-session streams that
/// can't be merged across projects (use `--report-json`/`--junitxml`).
pub(super) fn validate_monorepo_flags(watch: bool, output: Option<&str>) -> Result<()> {
    if watch {
        anyhow::bail!("--watch at a monorepo root is not supported yet; run inside a project");
    }
    // The monorepo orchestrator prints per-project banners and a summary around
    // captured child output, so a clean NDJSON stream isn't possible. The merged
    // --report-json document is the machine-readable surface.
    if output == Some("json") {
        anyhow::bail!(
            "--output json streams live per-session results and can't be merged \
             across a monorepo's projects; use --report-json <path> for one merged \
             machine-readable document, or run --output json inside a single project"
        );
    }
    // Same problem for TAP: each child would emit its own version header,
    // numbering, and plan; concatenated, that is not one valid stream.
    if output == Some("tap") {
        anyhow::bail!(
            "--output tap can't be merged across a monorepo's projects; use \
             --junitxml for per-project machine-readable results, or run \
             --output tap inside a single project"
        );
    }
    Ok(())
}

/// Refuse root flags a per-project child can't honor correctly, rather than
/// dropping them (clap consumed them, so they never reach the session either).
/// Everything else the root accepts is forwarded by [`build_child_args`].
fn refuse_single_project_flags(cli: &Cli) -> Result<()> {
    if cli.debug.is_some() {
        anyhow::bail!(
            "--debug needs a single pytest session; run it inside one project of \
             this monorepo"
        );
    }
    if cli.shard.is_some() {
        anyhow::bail!(
            "--shard is not supported at a monorepo root (shard buckets and \
             shard-verify cover one project's collection); run --shard inside \
             each project"
        );
    }
    if cli.cov_diff_fail_under.is_some() || cli.cov_diff_json.is_some() {
        anyhow::bail!(
            "--cov-diff-fail-under/--cov-diff-json are not supported at a monorepo \
             root (diff coverage is scored against one project's coverage data); \
             run them inside each project"
        );
    }
    if cli.stream_json.is_some() {
        anyhow::bail!(
            "--stream-json is not supported at a monorepo root (one live stream \
             can't carry several concurrent project sessions); run it inside a \
             single project, or use --report-json for one merged document"
        );
    }
    // Mirrors the single-project rule: an explicit --changed disables it.
    if cli.since_green && cli.changed.is_none() {
        anyhow::bail!(
            "--since-green is not supported at a monorepo root (each project would \
             track its own green baseline and miss dependents of a changed \
             sibling); use --changed=<rev> at the root, or run --since-green \
             inside a project"
        );
    }
    Ok(())
}

/// Resolve `--shuffle` once at the root: a bare `--shuffle` picks one seed
/// shared by every project (printed here) so the run reproduces from the
/// root; an explicit seed is validated once instead of in every child.
pub(super) fn resolve_mono_shuffle(
    shuffle: Option<&str>,
    sink: &mut Sink,
) -> Result<Option<String>> {
    let Some(v) = shuffle else {
        return Ok(None);
    };
    let seed: u64 = if v == "random" {
        crate::time::now_epoch_nanos() as u64 ^ u64::from(std::process::id())
    } else {
        v.parse()
            .map_err(|_| anyhow::anyhow!("--shuffle seed must be an unsigned integer, got '{v}'"))?
    };
    if v == "random" {
        sink.warn(&format!(
            "rstest: shuffle seed {seed} for every project (reproduce with --shuffle={seed})"
        ));
    }
    Ok(Some(seed.to_string()))
}

/// The per-project inputs the orchestrator translates into one child `rstest`
/// invocation. Kept as a struct (not a long argument list) so [`build_child_args`]
/// stays a pure, unit-testable translation.
pub(super) struct ChildSpec<'a> {
    pub(super) share: usize,
    pub(super) root: &'a std::path::Path,
    pub(super) slug: &'a str,
    pub(super) run_uid: &'a str,
    /// Explicit `--python` from the root invocation (wins over the project venv).
    pub(super) cli_python: Option<&'a str>,
    /// A project-local venv discovered by [`mono::project_python`].
    pub(super) project_python: Option<PathBuf>,
    pub(super) dist: Option<&'a str>,
    pub(super) order: Option<&'a str>,
    pub(super) output: Option<&'a str>,
    pub(super) reruns: Option<u32>,
    pub(super) quarantine: Option<&'a std::path::Path>,
    pub(super) auto_quarantine: Option<u32>,
    pub(super) auto_quarantine_max: Option<u32>,
    pub(super) only_rerun: &'a [String],
    pub(super) worker_timeout: Option<u64>,
    pub(super) doctor: bool,
    /// `(rev, strict)` only for a directly-changed project under `--changed`.
    pub(super) changed: Option<(&'a str, bool)>,
    pub(super) junitxml: Option<&'a std::path::Path>,
    /// Whether the root asked for `--report-json` (the child writes a temp part).
    pub(super) report_json: bool,
    pub(super) doctor_json: Option<&'a std::path::Path>,
    pub(super) doctor_md: Option<&'a std::path::Path>,
    pub(super) doctor_fail_on: &'a [String],
    pub(super) timeout: Option<f64>,
    pub(super) html: Option<&'a std::path::Path>,
    pub(super) fail_on_leak: bool,
    pub(super) xleak: &'a [String],
    pub(super) instrument_workers: bool,
    pub(super) reruns_only_known_flaky: bool,
    pub(super) collect: Option<&'a str>,
    /// The concrete seed [`resolve_mono_shuffle`] chose, shared by all projects.
    pub(super) shuffle: Option<&'a str>,
    pub(super) durations_regress: Option<f64>,
    pub(super) require_baseline: bool,
    pub(super) incremental: bool,
    pub(super) fork_pool: Option<crate::scheduling::warm::ForkPool>,
    /// `--shard K/N`: a matrix child takes the same shard of its collection.
    /// Always `None` at a monorepo root, which refuses it.
    pub(super) shard: Option<&'a str>,
}

impl<'a> ChildSpec<'a> {
    /// The flags every child takes straight from the root's CLI. The
    /// per-child parts (`project_python`, `changed`) start empty.
    pub(super) fn from_cli(
        cli: &'a Cli,
        share: usize,
        root: &'a std::path::Path,
        slug: &'a str,
        run_uid: &'a str,
        shuffle: Option<&'a str>,
    ) -> Self {
        ChildSpec {
            share,
            root,
            slug,
            run_uid,
            cli_python: cli.python.as_deref(),
            project_python: None,
            dist: cli.dist.as_deref(),
            order: cli.order.as_deref(),
            output: cli.output.as_deref(),
            reruns: cli.reruns,
            quarantine: cli.quarantine.as_deref(),
            auto_quarantine: cli.auto_quarantine,
            auto_quarantine_max: cli.auto_quarantine_max,
            only_rerun: &cli.only_rerun,
            worker_timeout: cli.worker_timeout,
            doctor: cli.doctor,
            changed: None,
            junitxml: cli.junitxml.as_deref(),
            report_json: cli.report_json.is_some(),
            doctor_json: cli.doctor_json.as_deref(),
            doctor_md: cli.doctor_md.as_deref(),
            doctor_fail_on: &cli.doctor_fail_on,
            timeout: cli.timeout,
            html: cli.html.as_deref(),
            fail_on_leak: cli.fail_on_leak,
            xleak: &cli.xleak,
            instrument_workers: cli.instrument_workers,
            reruns_only_known_flaky: cli.reruns_only_known_flaky,
            collect: cli.collect.as_deref(),
            shuffle,
            durations_regress: cli.durations_regress,
            require_baseline: cli.require_baseline,
            incremental: cli.incremental,
            fork_pool: cli.fork_pool,
            shard: cli.shard.as_deref(),
        }
    }
}

/// Build the args appended to a child `rstest` process (after the env/pipe
/// setup, before the forwarded pytest `args`): `-n <share>` plus every root
/// flag that must travel to the child. Output paths get the project slug and
/// anchor at the invocation root; `--quarantine` is made absolute (children run
/// with `cwd = project`); `--report-json` points at a temp part the orchestrator
/// merges after the run.
pub(super) fn build_child_args(spec: &ChildSpec) -> Vec<String> {
    let mut a: Vec<String> = vec!["-n".into(), spec.share.to_string()];
    // Explicit --python beats the project-local venv beats the inherited env.
    let python = spec
        .cli_python
        .map(str::to_string)
        .or_else(|| spec.project_python.as_deref().map(path_to_string));
    if let Some(p) = python {
        pair(&mut a, "--python", p);
    }
    if let Some(d) = spec.dist {
        pair(&mut a, "--dist", d.into());
    }
    if let Some(o) = spec.order {
        pair(&mut a, "--order", o.into());
    }
    if let Some(o) = spec.output {
        pair(&mut a, "--output", o.into());
    }
    if let Some(r) = spec.reruns {
        pair(&mut a, "--reruns", r.to_string());
    }
    if let Some(q) = spec.quarantine {
        // Children run with cwd=project, so hand them an absolute path;
        // patterns match each child's project-relative nodeids.
        pair(
            &mut a,
            "--quarantine",
            path_to_string(&std::fs::canonicalize(q).unwrap_or_else(|_| q.to_path_buf())),
        );
    }
    if let Some(n) = spec.auto_quarantine {
        // `=` form: the optional-value flag never takes the next argv item.
        a.push(format!("--auto-quarantine={n}"));
    }
    if let Some(p) = spec.auto_quarantine_max {
        pair(&mut a, "--auto-quarantine-max", p.to_string());
    }
    for pat in spec.only_rerun {
        pair(&mut a, "--only-rerun", pat.clone());
    }
    if let Some(t) = spec.worker_timeout {
        pair(&mut a, "--worker-timeout", t.to_string());
    }
    if spec.doctor {
        a.push("--doctor".into());
    }
    if let Some((rev, strict)) = spec.changed {
        a.push(format!("--changed={rev}"));
        if strict {
            a.push("--changed-strict".into());
        }
    }
    if let Some(p) = spec.junitxml {
        pair(
            &mut a,
            "--junitxml",
            path_to_string(&spec.root.join(mono::suffixed(p, spec.slug))),
        );
    }
    if spec.report_json {
        pair(
            &mut a,
            "--report-json",
            path_to_string(&report_part_path(spec.slug, spec.run_uid)),
        );
    }
    if let Some(p) = spec.doctor_json {
        pair(
            &mut a,
            "--doctor-json",
            path_to_string(&spec.root.join(mono::suffixed(p, spec.slug))),
        );
    }
    if let Some(p) = spec.doctor_md {
        pair(
            &mut a,
            "--doctor-md",
            path_to_string(&spec.root.join(mono::suffixed(p, spec.slug))),
        );
    }
    // Each project gates its own doctor report; a breach fails that child's
    // exit code, which the orchestrator aggregates.
    for c in spec.doctor_fail_on {
        pair(&mut a, "--doctor-fail-on", c.clone());
    }
    if let Some(t) = spec.timeout {
        pair(&mut a, "--timeout", t.to_string());
    }
    if let Some(p) = spec.html {
        pair(
            &mut a,
            "--html",
            path_to_string(&spec.root.join(mono::suffixed(p, spec.slug))),
        );
    }
    // Gates apply per project: a breach fails that child, and so the root.
    if spec.fail_on_leak {
        a.push("--fail-on-leak".into());
    }
    for pat in spec.xleak {
        pair(&mut a, "--xleak", pat.clone());
    }
    if let Some(r) = spec.durations_regress {
        pair(&mut a, "--durations-regress", r.to_string());
    }
    if spec.require_baseline {
        a.push("--require-baseline".into());
    }
    if spec.instrument_workers {
        a.push("--instrument-workers".into());
    }
    if spec.reruns_only_known_flaky {
        a.push("--reruns-only-known-flaky".into());
    }
    if let Some(c) = spec.collect {
        pair(&mut a, "--collect", c.into());
    }
    if let Some(seed) = spec.shuffle {
        a.push(format!("--shuffle={seed}"));
    }
    if spec.incremental {
        a.push("--incremental".into());
    }
    match spec.fork_pool {
        Some(crate::scheduling::warm::ForkPool::Core) => a.push("--fork-pool".into()),
        Some(crate::scheduling::warm::ForkPool::App) => a.push("--fork-pool=app".into()),
        None => {}
    }
    if let Some(k) = spec.shard {
        pair(&mut a, "--shard", k.into());
    }
    a
}

fn pair(args: &mut Vec<String>, flag: &str, value: String) {
    args.push(flag.into());
    args.push(value);
}

fn path_to_string(p: &std::path::Path) -> String {
    p.to_string_lossy().into_owned()
}

/// Spawn one child and stream its captured output + exit code onto `tx` from a
/// worker thread. Returns whether it launched: a spawn failure reports a
/// synthetic exit 3 on the channel (so the project still appears in the summary)
/// and returns `false`.
pub(super) fn spawn_child_stream(
    mut cmd: std::process::Command,
    i: usize,
    rel: &str,
    tx: &std::sync::mpsc::Sender<(usize, String, i32)>,
    err: &mut dyn std::io::Write,
) -> bool {
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = writeln!(err, "rstest: failed to launch project {rel}: {e}");
            let _ = tx.send((i, format!("launch failed: {e}\n"), 3));
            return false;
        }
    };
    let tx = tx.clone();
    std::thread::spawn(move || {
        let (out, status) = child_output(child.wait_with_output());
        let _ = tx.send((i, out, status));
    });
    true
}

/// Normalize a finished child into `(combined output, exit code)`: stdout then
/// stderr concatenated, the process exit code (or 3 if it was signalled). A wait
/// error becomes a synthetic exit 3 with the error as the output.
fn child_output(result: std::io::Result<std::process::Output>) -> (String, i32) {
    match result {
        Ok(o) => {
            let mut text = String::from_utf8_lossy(&o.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&o.stderr));
            (text, o.status.code().unwrap_or(3))
        }
        Err(e) => (format!("wait failed: {e}\n"), 3),
    }
}

/// One project's summary verdict from its child exit code.
pub(super) fn verdict_label(status: i32) -> String {
    match status {
        0 => "ok".to_string(),
        5 => "no tests".to_string(),
        s => format!("FAILED (exit {s})"),
    }
}

/// Resolve the merged `--report-json` output path: an absolute path is used
/// as-is; a relative one anchors at the invocation root (not a child's cwd).
pub(super) fn resolve_report_out(out: &std::path::Path, root: &std::path::Path) -> PathBuf {
    if out.is_absolute() {
        out.to_path_buf()
    } else {
        root.join(out)
    }
}

/// Write the merged monorepo report and clean up the per-project temp parts. A
/// merge/write failure warns (to `w`) but never fails the run — the exit code is
/// already decided by the child statuses.
pub(super) fn write_merged_report(
    w: &mut dyn std::io::Write,
    report_parts: &[(String, Option<PathBuf>, Option<i32>, bool)],
    run_meta: &crate::reporting::report::RunMeta,
    meta_key: &str,
    out: &std::path::Path,
) {
    if let Err(e) = mono::merge_reports(report_parts, run_meta, meta_key, out) {
        let _ = writeln!(w, "rstest: failed to write merged report: {e}");
    }
    for (_, part, _, _) in report_parts {
        if let Some(p) = part {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[cfg(test)]
mod tests;
