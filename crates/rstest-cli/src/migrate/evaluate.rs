//! `rstest evaluate`: the adoption benchmark on the user's own suite. Four
//! legs, each recording per-test outcomes: pytest serial (the baseline),
//! pytest-xdist `-n auto` (when installed), rstest `-n auto` cold (an empty
//! private cache) and warm (the same cache, now holding the cold run's
//! durations). Prints one markdown table, wall time, speedup and parity
//! against the baseline per leg, ready to paste into a PR or an issue.

use std::path::Path;

use anyhow::Result;

use super::try_cmd::{
    commits_per_day, compute_parity, dead_master_warnings, fmt_secs, not_comparable, pytest_leg,
    red_note, rstest_leg, time_run, Parity, TimedRun,
};
use super::{Outcomes, Phase};
use crate::reporting::sink::Sink;

/// Whether `python` can import pytest-xdist (the xdist leg runs only then).
fn has_xdist(python: &Path) -> bool {
    std::process::Command::new(python)
        .args(["-c", "import xdist"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// `base / wall`, 0 for a run that took no time.
fn speedup(base: f64, wall: f64) -> f64 {
    if wall > 0.0 {
        base / wall
    } else {
        0.0
    }
}

/// A leg's parity against the baseline: `Ok` with the comparison, or `Err`
/// with why there is none (no readable record, a collection error, no tests).
fn leg_parity(side: &str, run: &TimedRun, base: &Outcomes) -> Result<Parity, String> {
    let Some(out) = run.outcomes.as_ref() else {
        return Err(format!("no result (exit {})", run.code));
    };
    if let Some(reason) = not_comparable(side, out, &run.collect_errors, run.code) {
        return Err(reason);
    }
    Ok(compute_parity(base, out))
}

fn parity_cell(p: &Result<Parity, String>) -> String {
    match p {
        Ok(p) if p.identical => "identical".to_string(),
        Ok(p) => format!(
            "⚠ {} of {} differ ({} different outcome, {} only in pytest, {} only in this run)",
            p.diffs + p.only_py + p.only_rs,
            p.total,
            p.diffs,
            p.only_py,
            p.only_rs
        ),
        Err(reason) => format!("✗ {reason}"),
    }
}

/// The finished legs. `xdist` is `None` when pytest-xdist isn't installed.
struct Legs<'a> {
    base: &'a TimedRun,
    base_out: &'a Outcomes,
    xdist: Option<&'a TimedRun>,
    cold: &'a TimedRun,
    warm: &'a TimedRun,
}

/// The markdown report and the exit code: 0 when both rstest legs match
/// pytest, 1 when either differs, 2 when either has nothing to compare. The
/// xdist leg is reported but never decides the exit: it isn't rstest.
fn render(legs: &Legs, dead_master: &[&str], commits: Option<u64>) -> (String, i32) {
    let Legs {
        base,
        base_out,
        xdist,
        cold,
        warm,
    } = *legs;
    // Per leg: with no duration history, `-n auto` may resolve narrower cold.
    let workers = |r: &TimedRun| {
        r.workers.map_or("-n auto".to_string(), |n| {
            format!("-n auto = -n {}", n.max(1))
        })
    };
    let row = |label: &str, wall: f64, parity: String| {
        format!(
            "| {label} | {} | {:.1}× | {parity} |\n",
            fmt_secs(wall),
            speedup(base.wall, wall)
        )
    };

    let mut md = String::from("## rstest evaluate\n\n");
    md += "| run | wall | vs pytest | parity vs pytest |\n|---|---:|---:|---|\n";
    md += &row(
        "pytest (serial)",
        base.wall,
        format!("baseline: {} tests", base_out.len()),
    );
    match xdist {
        Some(x) => {
            md += &row(
                "pytest-xdist -n auto",
                x.wall,
                parity_cell(&leg_parity("pytest-xdist", x, base_out)),
            )
        }
        None => md += "| pytest-xdist -n auto | – | – | not installed |\n",
    }
    let cold_p = leg_parity("rstest", cold, base_out);
    let warm_p = leg_parity("rstest", warm, base_out);
    md += &row(
        &format!("rstest {}, cold (no cache)", workers(cold)),
        cold.wall,
        parity_cell(&cold_p),
    );
    md += &row(
        &format!("rstest {}, warm", workers(warm)),
        warm.wall,
        parity_cell(&warm_p),
    );

    md += &format!(
        "\nrstest {}, {}, {} {}, {} CPUs.\n",
        env!("CARGO_PKG_VERSION"),
        base.versions.as_deref().unwrap_or("pytest"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        std::thread::available_parallelism().map_or(1, |n| n.get())
    );
    md += "Cold is a first run (no duration history, as in CI without a persisted \
           `.rstest_cache`); warm is every run after it.\n";

    let saved = (base.wall - warm.wall).max(0.0);
    if saved >= 1.0 {
        md += &format!("\nWarm saves {} per run against pytest", fmt_secs(saved));
        if let Some(n) = commits {
            md += &format!(
                " (≈ {} over the last 30 days, {n} commits ≈ CI runs)",
                fmt_secs(saved * n as f64)
            );
        }
        if let Some(x) = xdist.filter(|x| x.outcomes.is_some() && x.wall > warm.wall) {
            md += &format!(" and {} against pytest-xdist", fmt_secs(x.wall - warm.wall));
        }
        md += ".\n";
    }
    if !dead_master.is_empty() {
        md += "\nPlugins that expect an xdist controller:\n\n";
        for line in dead_master {
            md += &format!("- {line}\n");
        }
    }
    if base.code != 0 {
        let failing = base_out.values().filter(|r| r.phase == Phase::Fail).count();
        md += &format!(
            "\n{}\n",
            red_note(failing, base.collect_errors.len(), base.code).trim()
        );
    }

    let code = match (&cold_p, &warm_p) {
        (Err(_), _) | (_, Err(_)) => 2,
        (Ok(c), Ok(w)) if c.identical && w.identical => 0,
        _ => 1,
    };
    md += match code {
        0 => "\n→ drop-in ready: identical outcomes to pytest, cold and warm.\n",
        1 => "\n→ some tests differ. Run `rstest migrate-check` to classify each and get the fix.\n",
        _ => "\n→ no verdict for rstest: see the ✗ rows. `rstest migrate-check` explains a refused dispatch.\n",
    };
    (md, code)
}

/// `rstest evaluate`: see the module doc. Progress goes to stderr, the report
/// to stdout, so `rstest evaluate > evaluate.md` keeps only the report.
pub fn run_evaluate(python: &Path, args: &[String], sink: &mut Sink) -> Result<i32> {
    let tmp = crate::scratch::dir();
    let rec = tmp.join("evaluate.json");
    let run = |cmd: std::process::Command| {
        let r = time_run(cmd, &rec);
        let _ = std::fs::remove_file(&rec);
        r
    };
    let xdist_on = has_xdist(python);
    let steps = if xdist_on { 4 } else { 3 };

    sink.warn(&format!("rstest evaluate: 1/{steps} pytest (serial)…"));
    let base = run(pytest_leg(python, args, &rec));
    let Some(base_out) = base.outcomes.as_ref() else {
        sink.out_line(
            "rstest evaluate: couldn't run pytest (is it installed and your suite collectable?).\n\
             Try `python -m pytest -q` yourself, then re-run `rstest evaluate`.",
        );
        return Ok(2);
    };
    if let Some(reason) = not_comparable("pytest", base_out, &base.collect_errors, base.code) {
        sink.out_line(&format!(
            "rstest evaluate: could not compare: {reason}.\n\
             Parity needs a suite that collects cleanly and runs at least one test."
        ));
        return Ok(2);
    }

    let xdist = xdist_on.then(|| {
        sink.warn(&format!(
            "rstest evaluate: 2/{steps} pytest-xdist (-n auto)…"
        ));
        let a: Vec<String> = args
            .iter()
            .cloned()
            .chain(["-n".into(), "auto".into()])
            .collect();
        run(pytest_leg(python, &a, &rec))
    });

    // A private, empty cache: cold is a true first run whatever the project's
    // own `.rstest_cache` holds, and that cache is neither read nor written.
    let cache = tmp.join("evaluate-cache");
    let _ = std::fs::remove_dir_all(&cache);
    let exe = std::env::current_exe()?;
    let rs_err = tmp.join("evaluate-rstest.stderr");
    let rstest = |sink: &mut Sink, n: usize, what: &str| {
        sink.warn(&format!(
            "rstest evaluate: {n}/{steps} rstest (-n auto, {what})…"
        ));
        let mut cmd = rstest_leg(&exe, python, args, &rec);
        cmd.env("RSTEST_CACHE", &cache).stderr(
            std::fs::File::create(&rs_err)
                .map(std::process::Stdio::from)
                .unwrap_or_else(|_| std::process::Stdio::null()),
        );
        run(cmd)
    };
    let cold = rstest(sink, steps - 1, "cold");
    // Plugins don't change between the two runs: the cold run's scan is enough.
    let cold_err = std::fs::read_to_string(&rs_err).unwrap_or_default();
    let warm = rstest(sink, steps, "warm");
    let _ = std::fs::remove_file(&rs_err);
    let _ = std::fs::remove_dir_all(&cache);

    let legs = Legs {
        base: &base,
        base_out,
        xdist: xdist.as_ref(),
        cold: &cold,
        warm: &warm,
    };
    let (md, code) = render(
        &legs,
        &dead_master_warnings(&cold_err),
        commits_per_day().map(|(_, n)| n),
    );
    sink.out_line(md.trim_end());
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrate::Rec;

    fn outcomes(entries: &[(&str, Phase)]) -> Outcomes {
        entries
            .iter()
            .map(|(id, phase)| {
                let rec = Rec {
                    phase: *phase,
                    wall: 0.0,
                    cpu: None,
                    resource: None,
                };
                (id.to_string(), rec)
            })
            .collect()
    }

    fn timed(out: Option<Outcomes>, wall: f64, code: i32) -> TimedRun {
        TimedRun {
            outcomes: out,
            collect_errors: vec![],
            workers: Some(8),
            versions: Some("Python 3.12.1, pytest 9.2.0".into()),
            wall,
            code,
        }
    }

    fn ab() -> Outcomes {
        outcomes(&[("a", Phase::Pass), ("b", Phase::Pass)])
    }

    #[test]
    fn all_identical_is_exit_0_with_every_row() {
        let base = timed(Some(ab()), 100.0, 0);
        let x = timed(Some(ab()), 40.0, 0);
        let cold = timed(Some(ab()), 50.0, 0);
        let warm = timed(Some(ab()), 25.0, 0);
        let legs = Legs {
            base: &base,
            base_out: base.outcomes.as_ref().unwrap(),
            xdist: Some(&x),
            cold: &cold,
            warm: &warm,
        };
        let (md, code) = render(&legs, &[], Some(30));
        assert_eq!(code, 0, "{md}");
        assert!(
            md.contains("| pytest (serial) | 1m40s | 1.0× | baseline: 2 tests |"),
            "{md}"
        );
        assert!(
            md.contains("| pytest-xdist -n auto | 40.0s | 2.5× | identical |"),
            "{md}"
        );
        assert!(
            md.contains("| rstest -n auto = -n 8, cold (no cache) | 50.0s | 2.0× | identical |"),
            "{md}"
        );
        assert!(
            md.contains("| rstest -n auto = -n 8, warm | 25.0s | 4.0× | identical |"),
            "{md}"
        );
        assert!(
            md.contains("Warm saves 1m15s per run against pytest"),
            "{md}"
        );
        assert!(md.contains("37m30s over the last 30 days"), "{md}");
        assert!(md.contains("and 15.0s against pytest-xdist"), "{md}");
        assert!(md.contains("pytest 9.2.0"), "{md}");
    }

    #[test]
    fn a_warm_divergence_is_exit_1_and_xdist_never_decides() {
        let base = timed(Some(ab()), 10.0, 0);
        // xdist differs, rstest cold matches: still 0.
        let x = timed(Some(outcomes(&[("a", Phase::Pass)])), 5.0, 0);
        let ok = timed(Some(ab()), 5.0, 0);
        let legs = Legs {
            base: &base,
            base_out: base.outcomes.as_ref().unwrap(),
            xdist: Some(&x),
            cold: &ok,
            warm: &ok,
        };
        let (md, code) = render(&legs, &[], None);
        assert_eq!(code, 0, "{md}");
        assert!(
            md.contains("⚠ 1 of 2 differ (0 different outcome, 1 only in pytest"),
            "{md}"
        );

        let bad = timed(
            Some(outcomes(&[("a", Phase::Pass), ("b", Phase::Fail)])),
            5.0,
            1,
        );
        let legs = Legs { warm: &bad, ..legs };
        let (md, code) = render(&legs, &[], None);
        assert_eq!(code, 1, "{md}");
        assert!(md.contains("migrate-check"), "{md}");
    }

    #[test]
    fn an_rstest_leg_without_a_record_is_exit_2_and_no_xdist_row_says_so() {
        let base = timed(Some(ab()), 10.0, 0);
        let ok = timed(Some(ab()), 5.0, 0);
        let none = timed(None, 1.0, 3);
        let legs = Legs {
            base: &base,
            base_out: base.outcomes.as_ref().unwrap(),
            xdist: None,
            cold: &none,
            warm: &ok,
        };
        let (md, code) = render(&legs, &[], None);
        assert_eq!(code, 2, "{md}");
        assert!(md.contains("✗ no result (exit 3)"), "{md}");
        assert!(
            md.contains("| pytest-xdist -n auto | – | – | not installed |"),
            "{md}"
        );
        // Saved < 1s against a 10s baseline? No: 5s saved, but no commits.
        assert!(
            md.contains("Warm saves 5.0s per run against pytest.\n"),
            "{md}"
        );
    }

    #[test]
    fn each_rstest_row_names_its_own_worker_count() {
        // Regression: both rows took the cold run's count, but a cold
        // `-n auto` can resolve to -n 1 (no durations yet) and warm to -n 8.
        let base = timed(Some(ab()), 10.0, 0);
        let cold = TimedRun {
            workers: Some(0),
            ..timed(Some(ab()), 10.0, 0)
        };
        let warm = timed(Some(ab()), 2.0, 0);
        let legs = Legs {
            base: &base,
            base_out: base.outcomes.as_ref().unwrap(),
            xdist: None,
            cold: &cold,
            warm: &warm,
        };
        let (md, _) = render(&legs, &[], None);
        assert!(
            md.contains("| rstest -n auto = -n 1, cold (no cache) |"),
            "{md}"
        );
        assert!(md.contains("| rstest -n auto = -n 8, warm |"), "{md}");
    }

    #[test]
    fn a_red_baseline_is_called_pre_existing() {
        let base = timed(Some(outcomes(&[("a", Phase::Fail)])), 1.0, 1);
        let same = timed(Some(outcomes(&[("a", Phase::Fail)])), 1.0, 1);
        let legs = Legs {
            base: &base,
            base_out: base.outcomes.as_ref().unwrap(),
            xdist: None,
            cold: &same,
            warm: &same,
        };
        let (md, code) = render(
            &legs,
            &["rstest: warning: pytest-foo ... xdist controller"],
            None,
        );
        assert_eq!(code, 0, "{md}");
        assert!(md.contains("already red (1 failing)"), "{md}");
        assert!(md.contains("- rstest: warning: pytest-foo"), "{md}");
        assert!(!md.contains("Warm saves"), "{md}");
    }
}
