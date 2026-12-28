//! Dispatch ordering policy over the duration cache: long poles first
//! (`dispatch_order`), fail-fast suspects first (`failfast_order`) and the
//! `--budget` pick (`budget_select`).

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::reporting::flakes::FlakeStats;

/// Items with a cached duration above this run first, longest first.
pub(super) const SLOW_THRESHOLD_SECS: f64 = 1.0;

/// Build the dispatch order: slow long-poles first (individually, longest
/// first, so they spread across workers immediately), then everything else
/// in collection order (contiguous = module locality preserved).
pub(super) fn dispatch_order(ids: &[String], cache: &HashMap<String, f64>) -> Vec<u64> {
    if cache.is_empty() {
        return (0..ids.len() as u64).collect();
    }
    let mut slow: Vec<(u64, f64)> = Vec::new();
    let mut rest: Vec<u64> = Vec::new();
    for (i, id) in ids.iter().enumerate() {
        match cache.get(id) {
            Some(&d) if d >= SLOW_THRESHOLD_SECS => slow.push((i as u64, d)),
            _ => rest.push(i as u64),
        }
    }
    slow.sort_by(|a, b| b.1.total_cmp(&a.1));
    slow.into_iter().map(|(i, _)| i).chain(rest).collect()
}

/// How many leading entries of `order` are cached long poles (at or over
/// [`SLOW_THRESHOLD_SECS`]).
fn long_pole_prefix(ids: &[String], order: &[u64], cache: &HashMap<String, f64>) -> usize {
    order
        .iter()
        .take_while(|&&i| {
            cache
                .get(&ids[i as usize])
                .is_some_and(|&d| d >= SLOW_THRESHOLD_SECS)
        })
        .count()
}

/// `--dist load`'s throughput order: [`dispatch_order`] over the ids passing
/// `include`, and the length of its long-pole prefix (dispatched one at a
/// time).
pub(super) fn throughput(
    ids: &[String],
    cache: &HashMap<String, f64>,
    include: impl Fn(u64) -> bool,
) -> (Vec<u64>, usize) {
    let order: Vec<u64> = dispatch_order(ids, cache)
        .into_iter()
        .filter(|&i| include(i))
        .collect();
    let slow_count = long_pole_prefix(ids, &order, cache);
    (order, slow_count)
}

/// Most suspects fail-fast pulls to the front (and dispatches one at a time).
/// Bounds the damage of a mass failure: after one bad commit fails thousands
/// of tests, every later run would otherwise single-dispatch all of them for
/// the whole retention window. Suspects past the cap rejoin the clean tail.
pub(super) const FAILFAST_SUSPECT_CAP: usize = 128;

/// [`crate::select::near_changes`] tiers, closest first: a test file edited in the working
/// tree, a test file changed since the base, a test that reaches a changed
/// source file (coverage index, else import graph).
pub const NEAR_DIRTY_TEST: u8 = 0;
pub const NEAR_TEST: u8 = 1;
pub const NEAR_AFFECTED: u8 = 2;

/// Past this share of the run's tests, [`NEAR_AFFECTED`] stops
/// ranking anything: a change to a core module reaches nearly every test, and
/// pulling them all forward is just the throughput order with worse packing.
const NEAR_AFFECTED_MAX_SHARE: f64 = 0.25;

/// What fail-fast ranks on besides durations: failure/flake records
/// (`flakes.json`), proximity to changed code ([`crate::select::near_changes`])
/// and co-failure partners ([`crate::reporting::history::History::cofail`]). Empty = throughput order.
#[derive(Debug, Default)]
pub(super) struct FailFastSignals {
    pub flakes: HashMap<String, FlakeStats>,
    pub near: HashMap<String, u8>,
    pub cofail: crate::reporting::history::CoFail,
}

/// A suspect whose failure follows an earlier suspect's this often is the
/// same failure cluster, so it doesn't lead alongside it.
const COFAIL_SHADOW_P: f32 = 0.8;

/// What [`failfast_order`] pulled to the front, per group.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub(super) struct FailFastLead {
    pub failed: usize,
    pub near: usize,
    pub flaky: usize,
}

impl FailFastLead {
    pub fn len(&self) -> usize {
        self.failed + self.near + self.flaky
    }
}

/// Fail-fast dispatch order: surface a red as early as possible. Suspects go
/// first, in three groups:
/// 1. hard-failed on record, most recent failure first (`failed_epoch` desc,
///    so a test that failed last run beats one that failed often long ago),
///    then failure count;
/// 2. near a code change (`near`, from [`crate::select::near_changes`]), by
///    tier;
/// 3. flaky-only, most recent flake first, then flake count.
///
/// Full ties keep collection order (a same-run cohort stays module-contiguous).
/// A suspect that nearly always fails with one ranked ahead of it
/// ([`COFAIL_SHADOW_P`]) moves behind the other suspects, so the lead covers
/// distinct failures first. At most [`FAILFAST_SUSPECT_CAP`] suspects lead. Everything after is exactly
/// [`dispatch_order`]: long poles longest-first, then collection order, so
/// clean tests keep module locality and workers still pack. Returns the order
/// and what the suspect lead is made of; the caller dispatches that lead and
/// the long poles behind it one test at a time. Only ids passing `include` are
/// returned. Pairs with `--maxfail`/`-x` for true early exit.
pub(super) fn failfast_order(
    ids: &[String],
    cache: &HashMap<String, f64>,
    signals: &FailFastSignals,
    include: impl Fn(u64) -> bool,
) -> (Vec<u64>, FailFastLead) {
    let FailFastSignals {
        flakes,
        near,
        cofail,
    } = signals;
    // Filter (shard / serial) BEFORE ranking and capping, so the cap and the
    // affected share count only tests this run will actually dispatch.
    let included: Vec<u64> = (0..ids.len() as u64).filter(|&i| include(i)).collect();
    let class = suspects(ids, flakes, near, &included);
    let (mut suspects, mut clean): (Vec<u64>, Vec<u64>) = included
        .into_iter()
        .partition(|&i| class[i as usize].is_some());
    // Stable: full ties keep collection order.
    suspects.sort_by_cached_key(|&i| {
        let f = flakes.get(&ids[i as usize]).copied().unwrap_or_default();
        match class[i as usize] {
            Some(Suspect::Near(tier)) => (1, tier, Reverse(0), Reverse(0), Reverse(0)),
            // Recency: last hard failure for failed tests, last flake otherwise.
            g => {
                let recency = if f.failed > 0 {
                    f.failed_epoch()
                } else {
                    f.last_epoch
                };
                (
                    if g == Some(Suspect::Flaky) { 2 } else { 0 },
                    0,
                    Reverse(recency),
                    Reverse(f.failed),
                    Reverse(f.flaky),
                )
            }
        }
    });
    // One test per co-failure cluster first: a suspect that nearly always
    // fails along with one already ahead of it goes behind the rest of the
    // lead (and is the first to fall past the cap).
    let mut shadowed: HashSet<&str> = HashSet::new();
    let (mut first, mut behind) = (Vec::new(), Vec::new());
    for i in suspects {
        let id = ids[i as usize].as_str();
        if shadowed.contains(id) {
            behind.push(i);
            continue;
        }
        let partners = cofail.get(id).into_iter().flatten();
        shadowed.extend(
            partners
                .filter(|(_, p)| *p >= COFAIL_SHADOW_P)
                .map(|(b, _)| b.as_str()),
        );
        first.push(i);
    }
    first.extend(behind);
    let mut suspects = first;
    if suspects.len() > FAILFAST_SUSPECT_CAP {
        clean.extend(suspects.drain(FAILFAST_SUSPECT_CAP..));
        clean.sort_unstable();
    }
    let mut lead = FailFastLead::default();
    for &i in &suspects {
        match class[i as usize] {
            Some(Suspect::Failed) => lead.failed += 1,
            Some(Suspect::Near(_)) => lead.near += 1,
            _ => lead.flaky += 1,
        }
    }
    // Clean tail: reuse throughput ordering over the clean subset.
    let clean_ids: Vec<String> = clean.iter().map(|&i| ids[i as usize].clone()).collect();
    let order = suspects
        .into_iter()
        .chain(
            dispatch_order(&clean_ids, cache)
                .into_iter()
                .map(|j| clean[j as usize]),
        )
        .collect();
    (order, lead)
}

/// [`failfast_order`] plus its single-dispatch prefix: the suspect lead AND
/// the long poles right behind it, so reds spread across workers at once and
/// slow tests still don't pile onto one worker's chunk.
pub(super) fn failfast_plan(
    ids: &[String],
    cache: &HashMap<String, f64>,
    signals: &FailFastSignals,
    include: impl Fn(u64) -> bool,
) -> (Vec<u64>, usize, FailFastLead) {
    let (order, lead) = failfast_order(ids, cache, signals, include);
    let n = lead.len();
    let slow_count = n + long_pole_prefix(ids, &order[n..], cache);
    (order, slow_count, lead)
}

/// Why [`failfast_order`] leads a test, and how [`budget_select`] ranks it.
/// Ordered as they lead: hard-failed, then near a change (closest tier
/// first), then flaky.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Suspect {
    Failed,
    Near(u8),
    Flaky,
}

/// `id`'s [`crate::select::near_changes`] tier: its own nodeid where the
/// coverage map is that precise, else its file's.
fn near_tier(near: &HashMap<String, u8>, id: &str) -> Option<u8> {
    near.get(id)
        .or_else(|| near.get(crate::text::nodeid_file(id)))
        .copied()
}

/// Each test's [`Suspect`] class, indexed like `ids` (`None` = clean, or not in
/// `included`). A hard failure outranks proximity. Past
/// [`NEAR_AFFECTED_MAX_SHARE`] of `included`, the affected tier ranks nothing.
fn suspects(
    ids: &[String],
    flakes: &HashMap<String, FlakeStats>,
    near: &HashMap<String, u8>,
    included: &[u64],
) -> Vec<Option<Suspect>> {
    let affected = included
        .iter()
        .filter(|&&i| near_tier(near, &ids[i as usize]) == Some(NEAR_AFFECTED))
        .count();
    let max_tier = if affected as f64 > included.len() as f64 * NEAR_AFFECTED_MAX_SHARE {
        NEAR_AFFECTED - 1
    } else {
        NEAR_AFFECTED
    };
    let mut class = vec![None; ids.len()];
    for &i in included {
        let id = ids[i as usize].as_str();
        let f = flakes.get(id);
        class[i as usize] = match near_tier(near, id).filter(|&t| t <= max_tier) {
            _ if f.is_some_and(|f| f.failed > 0) => Some(Suspect::Failed),
            Some(t) => Some(Suspect::Near(t)),
            None if f.is_some_and(|f| f.flaky > 0) => Some(Suspect::Flaky),
            None => None,
        };
    }
    class
}

/// What [`budget_select`] picked, and why, for the summary line.
#[derive(Debug, Default, PartialEq)]
pub(super) struct BudgetPick {
    /// Indices into `ids` to run.
    pub keep: std::collections::HashSet<u64>,
    /// Estimated wall seconds of the picked tests on the pool, the session
    /// fixtures' per-worker cost included.
    pub est_secs: f64,
    /// Tests the budget chose from (those passing `include`).
    pub candidates: usize,
    /// Picked from a test file changed since the base (always run).
    pub changed: usize,
    pub failed: usize,
    /// Picked for reaching a changed source file.
    pub near: usize,
    pub flaky: usize,
    /// Picked with no signal, shortest first, to use what was left.
    pub fill: usize,
    /// No candidate has a recorded duration, so there is nothing to estimate
    /// from: every candidate is kept.
    pub cold: bool,
}

/// `--budget`: the tests most worth running in `budget_secs` of wall time on
/// `workers` workers. Only ids passing `include` (shard bucket, incremental
/// skips) are candidates.
///
/// - Tests in a test file changed since the base (`near` tiers
///   [`NEAR_DIRTY_TEST`] and [`NEAR_TEST`])
///   always run, over budget or not.
/// - Then the [`Suspect`] groups, in [`failfast_order`]'s order: hard-failed,
///   reaching a changed source file, flaky. Within a group, cheapest first:
///   the group sets the risk, so the cheapest test is the most risk per second.
/// - Then clean tests, shortest first, while they fit.
///
/// A test costs its `cost` (call + own setup seconds; a test with none costs
/// the candidates' median) plus, the first time a picked test needs them, its
/// module's and classes' fixture setup from `scope_costs`, once, and its
/// packages', once per worker. The session's (key `""`) comes off every
/// worker's budget up front. A test that doesn't fit is passed over, and
/// cheaper ones after it can still be picked.
#[allow(clippy::too_many_arguments)]
pub(super) fn budget_select(
    ids: &[String],
    cost: &HashMap<String, f64>,
    scope_costs: &HashMap<String, f64>,
    flakes: &HashMap<String, FlakeStats>,
    near: &HashMap<String, u8>,
    budget_secs: f64,
    workers: usize,
    include: impl Fn(u64) -> bool,
) -> BudgetPick {
    let included: Vec<u64> = (0..ids.len() as u64).filter(|&i| include(i)).collect();
    let mut pick = BudgetPick {
        candidates: included.len(),
        ..Default::default()
    };
    let mut known: Vec<f64> = included
        .iter()
        .filter_map(|&i| cost.get(&ids[i as usize]).copied())
        .collect();
    if known.is_empty() {
        pick.cold = !included.is_empty();
        pick.keep = included.into_iter().collect();
        return pick;
    }
    known.sort_by(f64::total_cmp);
    let median = known[known.len() / 2];
    let own = |i: u64| cost.get(&ids[i as usize]).copied().unwrap_or(median);
    let workers = workers.max(1) as f64;
    let session = scope_costs.get("").copied().unwrap_or(0.0);
    // Worker-seconds still free after the session setup, those spent, and the
    // scopes already paid for.
    struct Spend {
        left: f64,
        used: f64,
        paid: std::collections::HashSet<String>,
    }
    let mut st = Spend {
        left: (budget_secs - session) * workers,
        used: 0.0,
        paid: std::collections::HashSet::new(),
    };
    // The saved scopes `i` sets up besides the session, each with its cost in
    // worker-seconds: a package is set up on every worker that reaches it. A
    // package at the rootdir has the session's nodeid "", so it is costed
    // with the session.
    let scopes_of = |i: u64| -> Vec<(&str, f64)> {
        let id = ids[i as usize].as_str();
        let file = Path::new(crate::text::nodeid_file(id));
        let packages = file
            .ancestors()
            .skip(1)
            .filter_map(|dir| dir.to_str().filter(|d| !d.is_empty()))
            .map(|k| (k, workers));
        let nodes = id.match_indices("::").map(|(pos, _)| (&id[..pos], 1.0));
        packages
            .chain(nodes)
            .filter_map(|(k, per)| {
                scope_costs
                    .get_key_value(k)
                    .map(|(k, &c)| (k.as_str(), c * per))
            })
            .collect()
    };
    let added = |i: u64, paid: &std::collections::HashSet<String>| {
        own(i)
            + scopes_of(i)
                .iter()
                .filter(|(k, _)| !paid.contains(*k))
                .map(|(_, c)| c)
                .sum::<f64>()
    };
    let take = |i: u64, force: bool, st: &mut Spend, pick: &mut BudgetPick| {
        let c = added(i, &st.paid);
        if !force && c > st.left {
            return false;
        }
        st.left -= c;
        st.used += c;
        st.paid
            .extend(scopes_of(i).into_iter().map(|(k, _)| k.to_string()));
        pick.keep.insert(i);
        true
    };
    let class = suspects(ids, flakes, near, &included);
    let (changed, rest): (Vec<u64>, Vec<u64>) = included
        .into_iter()
        .partition(|&i| near_tier(near, &ids[i as usize]).is_some_and(|t| t <= NEAR_TEST));
    for i in changed {
        take(i, true, &mut st, &mut pick);
        pick.changed += 1;
    }
    let (mut ranked, mut clean): (Vec<u64>, Vec<u64>) =
        rest.into_iter().partition(|&i| class[i as usize].is_some());
    // Stable: ties keep collection order.
    ranked.sort_by(|&a, &b| {
        class[a as usize]
            .cmp(&class[b as usize])
            .then(own(a).total_cmp(&own(b)))
    });
    for i in ranked {
        if take(i, false, &mut st, &mut pick) {
            match class[i as usize] {
                Some(Suspect::Failed) => pick.failed += 1,
                Some(Suspect::Near(_)) => pick.near += 1,
                _ => pick.flaky += 1,
            }
        }
    }
    // Shortest first, counting the fixtures not yet paid for.
    let fill_key: HashMap<u64, f64> = clean.iter().map(|&i| (i, added(i, &st.paid))).collect();
    clean.sort_by(|a, b| fill_key[a].total_cmp(&fill_key[b]));
    for i in clean {
        if take(i, false, &mut st, &mut pick) {
            pick.fill += 1;
        }
    }
    pick.est_secs = session + st.used / workers;
    pick
}

#[cfg(test)]
mod tests;
