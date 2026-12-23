//! `rstest report --cost`: what the recorded runs cost, per runner size, read
//! from the run history (`.rstest_cache/history.msgpack`) without running
//! anything. Runs are grouped by the runner's core count and `-n`; per group:
//! median wall, billed core-minutes, how busy the workers were, and the
//! smallest `-n` that keeps the wall within 10%.

use std::collections::{BTreeMap, HashMap};

use anyhow::Result;
use serde::Serialize;

use crate::reporting::history::median;
use crate::reporting::history::{History, RunCost};
use crate::reporting::sink::Sink;

const SCHEMA: u32 = 1;
/// Whole-suite runs per group the medians are taken over, newest first.
const NEWEST: usize = 20;
/// A run with fewer tests than this share of its group's largest is a
/// subset run (`--changed`, `--lf`, `-k`) and is left out.
const WHOLE_SUITE: f64 = 0.9;
/// A worker idle this share of the run or more counts as idle.
const IDLE: f64 = 0.4;
/// The suggested `-n` keeps the estimated wall within this factor of today's.
const SLACK: f64 = 1.1;

/// Envelope metadata for the cost document.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
struct Meta {
    /// Constant producer tag: always `"rstest"`.
    runner: &'static str,
    /// Constant discriminator: always `"cost"`.
    kind: &'static str,
    /// Document schema version.
    schema: u32,
    /// The rstest version that wrote the document.
    rstest_version: &'static str,
}

/// What the recorded runs cost, per runner size.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub(crate) struct CostReport {
    /// Envelope metadata.
    meta: Meta,
    /// Recorded runs with no cost data (written before history schema 4).
    pub(crate) runs_without_cost: usize,
    /// Runs left out for running under 90% of their group's largest test
    /// count (`--changed`, `--lf`, `-k`).
    pub(crate) subset_runs: usize,
    /// One group per core count and `-n`, fewest cores first.
    pub(crate) groups: Vec<CostGroup>,
}

/// Runs on one runner size with one `-n`. Every value is the median over the
/// group's newest 20 whole-suite runs.
#[derive(Serialize, Debug, PartialEq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub(crate) struct CostGroup {
    /// The runner's core count (`available_parallelism`).
    pub(crate) cores: u16,
    /// Pool size (`-n`); 1 for an in-process run.
    pub(crate) workers: u16,
    /// Runs the medians are over.
    pub(crate) runs: usize,
    /// Of those, runs that measured CPU (`--doctor`, a live stream).
    pub(crate) cpu_runs: usize,
    /// Run wall seconds.
    pub(crate) wall_seconds: f64,
    /// Billed core-minutes per run: cores x wall.
    pub(crate) core_minutes: f64,
    /// Summed test time over every worker, in seconds.
    pub(crate) busy_seconds: f64,
    /// Busy time over workers x wall, 0 to 1.
    pub(crate) busy_share: f64,
    /// Workers idle 40% or more of the run.
    pub(crate) idle_workers: usize,
    /// The longest single test (setup and call), in seconds: no `-n` makes
    /// the wall shorter.
    pub(crate) long_pole_seconds: f64,
    /// The smallest `-n` whose estimated wall stays within 10% of today's;
    /// absent when no smaller `-n` does.
    pub(crate) suggested_workers: Option<u16>,
    /// That `-n`'s estimated wall seconds.
    pub(crate) suggested_wall_seconds: Option<f64>,
}

/// One run of a group: its cost, tests recorded, and longest test.
type RunRow<'a> = (&'a RunCost, usize, f64);

pub(crate) fn gather(h: &History) -> CostReport {
    // Per run: tests recorded and the longest single test (setup + call).
    let mut per_run: HashMap<u64, (usize, f64)> = HashMap::new();
    for e in h.tests.values().flatten() {
        let slot = per_run.entry(e.run).or_default();
        slot.0 += 1;
        slot.1 = slot.1.max(f64::from(e.call.unwrap_or(0.0) + e.setup));
    }
    let mut by_size: BTreeMap<(u16, u16), Vec<RunRow>> = BTreeMap::new();
    let mut runs_without_cost = 0;
    // `runs` is in `seq` order: oldest first.
    for r in &h.runs {
        match &r.cost {
            None => runs_without_cost += 1,
            Some(c) => {
                let (n, pole) = per_run.get(&r.seq).copied().unwrap_or_default();
                by_size
                    .entry((c.cores, c.workers))
                    .or_default()
                    .push((c, n, pole));
            }
        }
    }
    let mut subset_runs = 0;
    let groups = by_size
        .into_iter()
        .map(|((cores, workers), runs)| {
            let max = runs.iter().map(|r| r.1).max().unwrap_or(0) as f64;
            let whole: Vec<RunRow> = runs
                .iter()
                .copied()
                .filter(|r| r.1 as f64 >= WHOLE_SUITE * max)
                .collect();
            subset_runs += runs.len() - whole.len();
            group(cores, workers, &whole[whole.len().saturating_sub(NEWEST)..])
        })
        .collect();
    CostReport {
        meta: Meta {
            runner: "rstest",
            kind: "cost",
            schema: SCHEMA,
            rstest_version: env!("CARGO_PKG_VERSION"),
        },
        runs_without_cost,
        subset_runs,
        groups,
    }
}

fn group(cores: u16, workers: u16, runs: &[RunRow]) -> CostGroup {
    let med = |f: &dyn Fn(&RunRow) -> f64| {
        let mut v: Vec<f64> = runs.iter().map(f).collect();
        v.sort_by(f64::total_cmp);
        median(&v).unwrap_or(0.0)
    };
    let busy_of = |c: &RunCost| c.busy.iter().copied().map(f64::from).sum::<f64>();
    let wall = med(&|r| f64::from(r.0.wall));
    let busy = med(&|r| busy_of(r.0));
    let pole = med(&|r| r.2);
    let busy_share = med(&|r| {
        let room = f64::from(r.0.wall) * f64::from(r.0.workers.max(1));
        if room > 0.0 {
            busy_of(r.0) / room
        } else {
            0.0
        }
    });
    let idle_workers = med(&|r| {
        let w = f64::from(r.0.wall);
        r.0.busy
            .iter()
            .filter(|&&b| w <= 0.0 || 1.0 - f64::from(b) / w >= IDLE)
            .count() as f64
    })
    .round() as usize;
    // ponytail: heuristic. The wall at k workers is today's overhead (startup,
    // collection, imbalance) plus the larger of an even share of the busy
    // time and the long pole. Replay the per-test times through the
    // scheduler if the estimate misleads.
    let bound = |k: u16| (busy / f64::from(k.max(1))).max(pole);
    let overhead = (wall - bound(workers)).max(0.0);
    let suggested = (1..workers).find(|&k| overhead + bound(k) <= wall * SLACK);
    CostGroup {
        cores,
        workers,
        runs: runs.len(),
        cpu_runs: runs.iter().filter(|r| r.0.cpu.is_some()).count(),
        wall_seconds: wall,
        core_minutes: f64::from(cores) * wall / 60.0,
        busy_seconds: busy,
        busy_share,
        idle_workers,
        long_pole_seconds: pole,
        suggested_workers: suggested,
        suggested_wall_seconds: suggested.map(|k| overhead + bound(k)),
    }
}

pub fn run_cost(sink: &mut Sink, json: bool) -> Result<i32> {
    let h = crate::reporting::history::load();
    let report = gather(&h);
    if json {
        let mut bytes = serde_json::to_vec_pretty(&report)?;
        bytes.push(b'\n');
        sink.out().write_all(&bytes)?;
    } else {
        for line in render(&report) {
            sink.out_line(&line);
        }
    }
    Ok(0)
}

/// `90.0s` under a minute, `3m20s` from one up.
pub(crate) fn secs(s: f64) -> String {
    if s < 59.95 {
        format!("{s:.1}s")
    } else {
        let s = s.round() as u64;
        format!("{}m{:02}s", s / 60, s % 60)
    }
}

pub(crate) fn render(r: &CostReport) -> Vec<String> {
    let mut out = Vec::new();
    if r.groups.is_empty() {
        out.push(if r.runs_without_cost == 0 {
            "rstest: report: no run history yet (.rstest_cache/history.msgpack is written by every run)"
                .to_string()
        } else {
            format!(
                "rstest: report: all {} recorded runs predate cost data; the next run records it",
                r.runs_without_cost
            )
        });
        return out;
    }
    out.push(format!(
        "Cost per runner size (median of the newest {NEWEST} whole-suite runs):"
    ));
    for g in &r.groups {
        out.push(String::new());
        out.push(format!(
            "  {} cores, -n {}: {} run(s), wall {}, {:.1} core-minutes per run, workers busy {:.0}%",
            g.cores,
            g.workers,
            g.runs,
            secs(g.wall_seconds),
            g.core_minutes,
            100.0 * g.busy_share,
        ));
        if g.workers < g.cores {
            out.push(format!(
                "    -n {} on {} cores: {} cores unused",
                g.workers,
                g.cores,
                g.cores - g.workers
            ));
        }
        let mut hint = Vec::new();
        if g.idle_workers > 0 {
            hint.push(format!(
                "{} of {} workers idle 40% or more of the run",
                g.idle_workers, g.workers
            ));
        }
        if let (Some(k), Some(est)) = (g.suggested_workers, g.suggested_wall_seconds) {
            hint.push(format!(
                "-n {k} keeps wall within 10% (est. {}, long pole {})",
                secs(est),
                secs(g.long_pole_seconds)
            ));
        }
        if !hint.is_empty() {
            out.push(format!("    {}", hint.join("; ")));
        }
    }
    let runs: usize = r.groups.iter().map(|g| g.runs).sum();
    let cpu: usize = r.groups.iter().map(|g| g.cpu_runs).sum();
    let mut notes = vec![format!("CPU measured on {cpu} of {runs} runs")];
    if r.subset_runs > 0 {
        notes.push(format!("{} subset run(s) left out", r.subset_runs));
    }
    if r.runs_without_cost > 0 {
        notes.push(format!("{} run(s) predate cost data", r.runs_without_cost));
    }
    out.push(String::new());
    out.push(format!("{}.", notes.join("; ")));
    out
}

#[cfg(test)]
mod tests;
