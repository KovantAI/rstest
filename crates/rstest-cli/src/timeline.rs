//! `rstest report --timeline`: when each worker of a pool run was busy, from
//! the replay journal. The pool loops record one span per journaled item
//! start ([`Recorder`]), so `spans[w][k]` times `assignment[w][k]`; the
//! renderer draws them as a text gantt, one row per worker.

use std::path::Path;
use std::time::Instant;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::replay::Journal;
use crate::reporting::sink::Sink;

const SCHEMA: u32 = 1;

/// Busy spans of one pool run, in ms since the pool spawned.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Timeline {
    /// Pool wall time: spawn to journal write.
    pub pool_ms: u32,
    /// Per worker: its first event (imported and collecting).
    pub ready_ms: Vec<u32>,
    /// Per worker: `[start, stop]` of each test, 1:1 with `assignment`.
    pub spans: Vec<Vec<[u32; 2]>>,
    /// Item starts not drawn: rerun attempts and tests redistributed after a
    /// crash (the journal keeps the first attempt only).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub untracked: u32,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// Records the journal's per-worker order and the matching spans. An empty
/// recorder (journaling off) ignores every call.
pub struct Recorder {
    t0: Instant,
    pub assignment: Vec<Vec<String>>,
    tl: Timeline,
    /// Slot `w`'s span still running.
    open: Vec<bool>,
    seen: Vec<bool>,
}

impl Recorder {
    pub fn new(n: usize, t0: Instant) -> Self {
        Recorder {
            t0,
            assignment: vec![Vec::new(); n],
            tl: Timeline {
                ready_ms: vec![0; n],
                spans: vec![Vec::new(); n],
                ..Timeline::default()
            },
            open: vec![false; n],
            seen: vec![false; n],
        }
    }

    fn now(&self) -> u32 {
        u32::try_from(self.t0.elapsed().as_millis()).unwrap_or(u32::MAX)
    }

    /// Any event from slot `w`: the first one marks it ready.
    pub fn seen(&mut self, w: usize) {
        if let Some(s) = self.seen.get_mut(w).filter(|s| !**s) {
            *s = true;
            self.tl.ready_ms[w] = self.now();
        }
    }

    /// Slot `w` started `id`, its first attempt. A span left open (the
    /// worker crashed and respawned) closes here.
    pub fn start(&mut self, w: usize, id: String) {
        if w >= self.assignment.len() {
            return;
        }
        self.done(w);
        let t = self.now();
        self.assignment[w].push(id);
        self.tl.spans[w].push([t, t]);
        self.open[w] = true;
    }

    /// A worker started a test already journaled (a rerun attempt).
    pub fn untracked(&mut self) {
        self.tl.untracked += 1;
    }

    /// Slot `w` finished its item; a rerun attempt's done has no open span.
    pub fn done(&mut self, w: usize) {
        if self.open.get(w).copied().unwrap_or(false) {
            let t = self.now();
            if let Some(s) = self.tl.spans[w].last_mut() {
                s[1] = t;
            }
            self.open[w] = false;
        }
    }

    /// The assignment and the timeline, open spans closed now.
    pub fn finish(mut self) -> (Vec<Vec<String>>, Timeline) {
        for w in 0..self.open.len() {
            self.done(w);
        }
        self.tl.pool_ms = self.now();
        (self.assignment, self.tl)
    }
}

/// One drawn test.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub(crate) struct Span {
    /// The test's nodeid.
    nodeid: String,
    /// Seconds since the pool spawned.
    start: f64,
    /// Seconds since the pool spawned.
    stop: f64,
}

/// One worker's row.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub(crate) struct WorkerRow {
    /// Slot name, `gw0`, `gw1`, ...
    worker: String,
    /// Seconds from spawn to the worker's first event.
    ready_seconds: f64,
    /// Seconds spent inside tests.
    busy_seconds: f64,
    /// Seconds from its last test's end to the end of the run.
    idle_tail_seconds: f64,
    /// Tests drawn on this row.
    tests: usize,
    /// Its tests in run order.
    spans: Vec<Span>,
}

/// `rstest report --timeline --json`.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub(crate) struct TimelineDoc {
    /// Document schema version.
    schema: u32,
    /// The recorded run's uid.
    run_uid: String,
    /// Worker count.
    workers: usize,
    /// Pool wall time: spawn to the end of the run.
    pool_seconds: f64,
    /// Rerun attempts and redistributed tests the journal does not time;
    /// their time shows as idle.
    untracked: u32,
    /// One row per worker.
    workers_detail: Vec<WorkerRow>,
}

fn secs(ms: u32) -> f64 {
    f64::from(ms) / 1000.0
}

pub(crate) fn doc(j: &Journal, tl: &Timeline) -> TimelineDoc {
    let rows = j
        .assignment
        .iter()
        .zip(&tl.spans)
        .enumerate()
        .map(|(w, (ids, spans))| {
            let busy: u32 = spans.iter().map(|[a, b]| b.saturating_sub(*a)).sum();
            let last = spans.iter().map(|s| s[1]).max().unwrap_or(0);
            WorkerRow {
                worker: format!("gw{w}"),
                ready_seconds: secs(tl.ready_ms.get(w).copied().unwrap_or(0)),
                busy_seconds: secs(busy),
                idle_tail_seconds: secs(tl.pool_ms.saturating_sub(last)),
                tests: spans.len().min(ids.len()),
                spans: ids
                    .iter()
                    .zip(spans)
                    .map(|(id, [a, b])| Span {
                        nodeid: id.clone(),
                        start: secs(*a),
                        stop: secs(*b),
                    })
                    .collect(),
            }
        })
        .collect();
    TimelineDoc {
        schema: SCHEMA,
        run_uid: j.run_uid.clone(),
        workers: j.workers,
        pool_seconds: secs(tl.pool_ms),
        untracked: tl.untracked,
        workers_detail: rows,
    }
}

/// The text gantt: one column per time bucket. `#` busy at least half the
/// bucket, `+` partly busy, `.` not yet ready, space idle.
pub(crate) fn render(d: &TimelineDoc, columns: usize) -> Vec<String> {
    let label = d.workers_detail.len().saturating_sub(1).to_string().len() + 2;
    let width = columns.saturating_sub(label + 3).clamp(10, 200);
    let pool = d.pool_seconds.max(1e-3);
    let bucket = pool / width as f64;
    let mut out = vec![format!(
        "run {}: {} workers, {:.1}s pool wall time, one column = {:.2}s",
        d.run_uid, d.workers, d.pool_seconds, bucket
    )];
    for r in &d.workers_detail {
        let bar: String = (0..width)
            .map(|c| {
                let (lo, hi) = (c as f64 * bucket, (c + 1) as f64 * bucket);
                let busy: f64 = r
                    .spans
                    .iter()
                    .map(|s| (s.stop.min(hi) - s.start.max(lo)).max(0.0))
                    .sum();
                // A sub-ms test spans 0 s; still mark the bucket it ran in.
                let touched = r.spans.iter().any(|s| s.start >= lo && s.start < hi);
                if busy >= bucket / 2.0 {
                    '#'
                } else if busy > 0.0 || touched {
                    '+'
                } else if hi <= r.ready_seconds {
                    '.'
                } else {
                    ' '
                }
            })
            .collect();
        out.push(format!("{:<label$} |{bar}|", r.worker));
    }
    out.push(String::new());
    for r in &d.workers_detail {
        out.push(format!(
            "{:<label$} {:>3.0}% busy  {:>4} tests  ready {:.1}s  idle tail {:.1}s",
            r.worker,
            100.0 * r.busy_seconds / pool,
            r.tests,
            r.ready_seconds,
            r.idle_tail_seconds,
        ));
    }
    let longest = d
        .workers_detail
        .iter()
        .flat_map(|r| r.spans.iter().map(move |s| (s, &r.worker)))
        .max_by(|a, b| (a.0.stop - a.0.start).total_cmp(&(b.0.stop - b.0.start)));
    if let Some((s, w)) = longest {
        // A journal may be a downloaded artifact: escape control characters.
        let id = if s.nodeid.chars().any(char::is_control) {
            format!("{:?}", s.nodeid)
        } else {
            s.nodeid.clone()
        };
        out.push(format!(
            "longest test: {:.1}s on {w}: {id}",
            s.stop - s.start
        ));
    }
    if d.untracked > 0 {
        // ponytail: the journal keeps first attempts only; record rerun spans
        // separately if users ask to see them.
        out.push(format!(
            "{} rerun or redistributed attempt(s) not drawn; their time shows as idle",
            d.untracked
        ));
    }
    out
}

/// `rstest report --timeline [RUN_ID] [--journal FILE] [--json]`.
pub fn run_timeline(
    sink: &mut Sink,
    run_id: Option<&str>,
    journal: Option<&Path>,
    json: bool,
) -> Result<i32> {
    let j = crate::replay::load(run_id, journal)?;
    let Some(tl) = j.timeline.as_ref() else {
        sink.out_line(&format!(
            "rstest: report: run {} has no timeline: it was recorded by rstest {}, before \
             journals carried one",
            j.run_uid, j.rstest_version
        ));
        return Ok(0);
    };
    let d = doc(&j, tl);
    if json {
        let mut bytes = serde_json::to_vec_pretty(&d)?;
        bytes.push(b'\n');
        sink.out().write_all(&bytes)?;
    } else {
        for line in render(&d, sink.columns()) {
            sink.out_line(&line);
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests;
