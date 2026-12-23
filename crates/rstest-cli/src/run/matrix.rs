//! `--python 3.10,3.12,3.13t`: one child `rstest` per interpreter, all run at
//! once from the invocation dir and sharing one worker budget; one summary,
//! one merged `--report-json`, one exit code. Reuses the monorepo driver's
//! child plumbing ([`ChildSpec`], [`build_child_args`], the merge).

use std::path::PathBuf;
use std::time::Instant;

use anyhow::Result;

use super::gates::build_run_meta;
use super::{parse_numprocesses, resolve_changed_base};
use crate::cli::{needs_passthrough_io, Cli};
use crate::mono::run::{
    build_child_args, report_part_path, resolve_mono_shuffle, resolve_report_out,
    spawn_child_stream, verdict_label, write_merged_report, ChildSpec,
};
use crate::reporting::sink::Sink;
use crate::scheduling::pool;
use crate::{cache, discover, doctor, mono};

pub(super) fn execute_matrix(
    cli: &Cli,
    args: &[String],
    entries: &[String],
    run_uid: &str,
    sink: &mut Sink,
) -> Result<i32> {
    if needs_passthrough_io(args) {
        anyhow::bail!("--pdb/-s/--co need a single pytest session; pass one --python");
    }
    refuse_matrix_flags(cli)?;
    doctor::parse_conditions(&cli.doctor_fail_on, sink)?;
    if let Some(o) = &cli.order {
        o.parse::<pool::Order>().map_err(|e| anyhow::anyhow!(e))?;
    }
    if let Some(ratio) = cli.durations_regress {
        super::gates::validate_regress_ratio(ratio)?;
    }
    let root = std::env::current_dir()?;
    let interpreters = discover::resolve_matrix(&root, entries)?;
    let shuffle = resolve_mono_shuffle(cli.shuffle.as_deref(), sink)?;
    let changed = resolve_changed_base(cli, sink)?;

    // Each interpreter keeps its own durations, lastfailed and incremental
    // index: `<cache>/matrix/<label>`. With the cacheprovider off, each child
    // makes its own scratch dir as a single run does.
    let cache_dirs: Vec<Option<PathBuf>> = interpreters
        .iter()
        .map(|(label, _)| {
            (!cache::cacheprovider_disabled(args)).then(|| cache::dir().join("matrix").join(label))
        })
        .collect();
    let budget = parse_numprocesses(
        &cli.numprocesses
            .clone()
            .unwrap_or_else(|| "auto".to_string()),
        &[],
    )
    .unwrap_or(4)
    .max(1);
    let costs: Vec<Option<f64>> = cache_dirs
        .iter()
        .map(|d| d.as_deref().and_then(mono::project_cost))
        .collect();
    let fixed = vec![mono::project_fixed_n(&root); interpreters.len()];
    let shares = mono::plan_shares_with_fixed(&costs, &fixed, budget);
    let labels: Vec<&str> = interpreters.iter().map(|(l, _)| l.as_str()).collect();
    sink.out_line(&format!(
        "rstest {} — python matrix: {} interpreters, {budget} workers ({})",
        env!("CARGO_PKG_VERSION"),
        interpreters.len(),
        labels
            .iter()
            .zip(&shares)
            .map(|(l, s)| format!("{l}:-n{s}"))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    let total: usize = shares.iter().sum();
    if total > budget {
        sink.warn(&format!(
            "rstest: every interpreter gets at least one worker: {total} workers, over the budget of {budget}"
        ));
    }

    let start = Instant::now();
    let exe = std::env::current_exe()?;
    let (tx, rx) = std::sync::mpsc::channel::<(usize, String, i32)>();
    for (i, (label, python)) in interpreters.iter().enumerate() {
        let python = python.to_string_lossy();
        let spec = ChildSpec {
            cli_python: Some(&python),
            changed: changed.as_deref().map(|rev| (rev, cli.changed_strict)),
            ..ChildSpec::from_cli(cli, shares[i], &root, label, run_uid, shuffle.as_deref())
        };
        let mut cmd = std::process::Command::new(&exe);
        cmd.current_dir(&root)
            .env("RSTEST_MATRIX_LABEL", label)
            .env("RSTEST_RUN_UID", run_uid)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .args(build_child_args(&spec))
            .args(args);
        if let Some(dir) = &cache_dirs[i] {
            cmd.env("RSTEST_CACHE", dir);
        }
        spawn_child_stream(cmd, i, label, &tx, sink.err());
    }
    drop(tx);

    let mut results: Vec<i32> = vec![3; interpreters.len()];
    for (i, output, status) in rx {
        let (label, python) = &interpreters[i];
        sink.out_line(&format!(
            "\n=============== python: {label} ({}) ===============",
            python.display()
        ));
        sink.out_inline(&output);
        results[i] = status;
    }

    sink.out_line("\n=============== python matrix summary ===============");
    for (label, status) in labels.iter().zip(&results) {
        sink.out_line(&format!("  {label:<16} {}", verdict_label(*status)));
    }
    let merged = pool::merge_statuses(&results);
    if let Some(out) = &cli.report_json {
        let parts: Vec<_> = labels
            .iter()
            .zip(&results)
            .map(|(l, s)| {
                (
                    l.to_string(),
                    Some(report_part_path(l, run_uid)),
                    Some(*s),
                    false,
                )
            })
            .collect();
        let started_at_epoch =
            crate::time::now_epoch_secs().saturating_sub(start.elapsed().as_secs());
        let run_meta = build_run_meta(start, merged, started_at_epoch, budget);
        let out = resolve_report_out(out, &root);
        write_merged_report(sink.err(), &parts, &run_meta, "interpreters", &out);
    }
    sink.out_line(&format!(
        "{} interpreters in {:.2}s (exit {merged})",
        results.len(),
        start.elapsed().as_secs_f64()
    ));
    Ok(merged)
}

/// Root flags a per-interpreter child can't honor: one live stream or
/// session, one cache, or flags the child args don't carry. Refused rather
/// than silently dropped.
pub(super) fn refuse_matrix_flags(cli: &Cli) -> Result<()> {
    let refused = [
        (cli.watch, "--watch"),
        (
            matches!(cli.output.as_deref(), Some("json" | "tap")),
            "--output json/tap (use --report-json for one merged document)",
        ),
        (cli.stream_json.is_some(), "--stream-json"),
        (cli.debug.is_some(), "--debug"),
        (
            cli.cache_pull || cli.cache_push,
            "--cache-pull/--cache-push",
        ),
        (
            cli.cov_diff_fail_under.is_some() || cli.cov_diff_json.is_some(),
            "--cov-diff-fail-under/--cov-diff-json",
        ),
        (cli.since_green && cli.changed.is_none(), "--since-green"),
        (cli.budget.is_some(), "--budget"),
    ];
    if let Some((_, flag)) = refused.iter().find(|(on, _)| *on) {
        anyhow::bail!(
            "{flag} is not supported with a --python list; run one interpreter at a time"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::refuse_matrix_flags;
    use clap::Parser;

    fn cli(extra: &[&str]) -> crate::cli::Cli {
        let mut argv = vec!["rstest", "--python", "3.10,3.12"];
        argv.extend_from_slice(extra);
        crate::cli::Cli::parse_from(argv)
    }

    #[test]
    fn refuses_flags_a_child_cannot_honor_and_allows_shard() {
        assert!(refuse_matrix_flags(&cli(&[])).is_ok());
        assert!(refuse_matrix_flags(&cli(&["--shard", "1/2"])).is_ok());
        for (argv, want) in [
            (&["--output", "json"][..], "--output json/tap"),
            (&["--output", "tap"][..], "--output json/tap"),
            (&["--watch"][..], "--watch"),
            (&["--debug"][..], "--debug"),
            (&["--cache-push"][..], "--cache-pull/--cache-push"),
            (&["--since-green"][..], "--since-green"),
            (&["--budget", "5m"][..], "--budget"),
        ] {
            let err = refuse_matrix_flags(&cli(argv)).unwrap_err().to_string();
            assert!(err.starts_with(want), "{argv:?}: {err}");
            assert!(err.contains("with a --python list"), "{err}");
        }
    }
}
