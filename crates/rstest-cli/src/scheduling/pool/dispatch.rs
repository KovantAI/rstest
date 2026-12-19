//! Dispatch queue and scheduling policy: build the ordered work queue from
//! the designated worker's id list (long-pole-first, affinity groups, shard
//! filter, shuffle) and hand out chunks. Pure scheduling; no worker I/O.

use std::collections::{HashSet, VecDeque};

use super::Dist;

/// Items per dispatch message (load mode). Contiguous ranges keep module
/// locality and cut protocol round-trips; sized so each worker sees ~16
/// refills.
pub(crate) fn chunk_size(total: usize, workers: usize) -> usize {
    (total / (workers * 16)).clamp(1, 64)
}

/// [`chunk_size`] for a `--dist load` run with no recorded duration for any
/// of its tests (a first run): ~256 refills per worker instead of ~16. With
/// costs unknown every chunk is a blind bet, and one that lands a file of slow
/// tests on one worker sets the wall time (aiohttp cold: its 34 proxy tests,
/// 153s, went out as one chunk to one worker; 150s against 67s warm). Smaller
/// chunks spread them, for a few more round-trips. Replaying the corpus'
/// recorded durations at `-n 8`: aiohttp 145s -> 58s, sqlalchemy 124s -> 46s,
/// fastapi 14s -> 6s, urllib3 17s -> 6s, none slower by more than ~0.5s.
pub(crate) fn cold_chunk_size(total: usize, workers: usize) -> usize {
    (total / (workers * 256)).clamp(1, 64)
}

/// Dispatch queue, built from the designated worker's id list.
pub(super) struct Dispatch {
    /// Items per dispatch outside the long-pole prefix: [`chunk_size`], or
    /// [`cold_chunk_size`] on a first run.
    pub(super) chunk: usize,
    /// Parallel-phase indices in dispatch order: cached long-poles first.
    pub(super) order: Vec<u64>,
    /// Length of the long-pole prefix (dispatched one at a time).
    pub(super) slow_count: usize,
    /// Unit end-positions inside that prefix when it holds fixture groups
    /// (see [`fixture_lead`]): each dispatch takes one whole unit. Empty: one
    /// item per dispatch.
    pub(super) lead_ends: Vec<usize>,
    /// What [`fixture_lead`] grouped, for the doctor.
    pub(super) fixture_groups: Vec<FixtureGroup>,
    /// What fail-fast pulled to the front (`None` under any other order).
    pub(super) failfast: Option<crate::scheduling::durations::FailFastLead>,
    /// Fail-fast co-failure partners by queue index (empty otherwise).
    pub(super) partners: std::collections::HashMap<u64, Vec<u64>>,
    pub(super) cursor: usize,
    /// Group end-positions in `order` (loadfile mode): a dispatch never
    /// splits a group.
    pub(super) group_ends: Option<Vec<usize>>,
    /// Items reclaimed from crashed workers; served before `order`.
    pub(super) requeued: VecDeque<u64>,
    /// @pytest.mark.serial items: run on the designate, exclusively,
    /// after all other workers are Done.
    pub(super) serial: VecDeque<u64>,
    pub(super) serial_active: bool,
}

/// A module or class whose tests [`fixture_lead`] kept together.
#[derive(Debug, Clone, PartialEq)]
pub struct FixtureGroup {
    /// The module's or class's nodeid.
    pub scope: String,
    pub tests: usize,
    /// Units it went out in (each set up once): 1 unless it was split.
    pub pieces: usize,
    /// One setup's recorded seconds.
    pub setup_seconds: f64,
    /// About how many workers plain chunked dispatch would have spread it
    /// over, each setting it up again.
    pub chunked_setups: usize,
}

pub(super) enum Take {
    Items(Vec<u64>),
    Exhausted,
}

impl Dispatch {
    /// The next take is a single long pole (head of `order`, nothing requeued
    /// ahead of it).
    pub(super) fn in_slow_zone(&self) -> bool {
        self.cursor < self.slow_count && self.requeued.is_empty()
    }

    /// `failed` just failed: move its co-failure partners that haven't gone
    /// out yet to the head of the queue, one dispatch each, so a second red
    /// from the same cause surfaces next. Returns how many moved.
    pub(super) fn promote(&mut self, failed: u64) -> usize {
        let Some(partners) = self.partners.remove(&failed) else {
            return 0;
        };
        let head = self.slow_count.max(self.cursor);
        let (mut lifted, mut rest) = (Vec::new(), Vec::new());
        let mut from_tail = 0;
        for (pos, &i) in self.order.iter().enumerate().skip(self.cursor) {
            if partners.contains(&i) {
                lifted.push(i);
                from_tail += usize::from(pos >= head);
            } else {
                rest.push(i);
            }
        }
        if lifted.is_empty() {
            return 0;
        }
        let moved = lifted.len();
        self.order.truncate(self.cursor);
        self.order.extend(lifted);
        self.order.extend(rest);
        self.slow_count = head + from_tail;
        moved
    }

    /// Parallel-phase items not yet handed out (queue remainder + requeued).
    pub(super) fn pending(&self) -> usize {
        self.order.len() - self.cursor + self.requeued.len()
    }

    pub(super) fn take(&mut self, want: usize, is_designate: bool) -> Take {
        let mut indices: Vec<u64> = Vec::new();
        while indices.len() < want {
            if let Some(i) = self.requeued.pop_front() {
                indices.push(i);
                continue;
            }
            if self.cursor < self.order.len() {
                match &self.group_ends {
                    None if self.cursor < self.slow_count && !self.lead_ends.is_empty() => {
                        // One lead unit per dispatch: a fixture group (or a
                        // long pole) goes to one worker whole.
                        if !indices.is_empty() {
                            break;
                        }
                        let end =
                            self.lead_ends[self.lead_ends.partition_point(|&e| e <= self.cursor)];
                        indices.extend_from_slice(&self.order[self.cursor..end]);
                        self.cursor = end;
                        break;
                    }
                    None => {
                        indices.push(self.order[self.cursor]);
                        self.cursor += 1;
                    }
                    Some(ends) => {
                        // Whole-file group: take it all, regardless of `want`.
                        if !indices.is_empty() {
                            break; // one group per dispatch
                        }
                        // First boundary STRICTLY past cursor (a boundary
                        // can equal cursor when a group just ended).
                        let end = match ends.binary_search(&self.cursor) {
                            Ok(pos) => ends[pos + 1],
                            Err(pos) => ends[pos],
                        };
                        indices.extend_from_slice(&self.order[self.cursor..end]);
                        self.cursor = end;
                    }
                }
                continue;
            }
            break;
        }
        if !indices.is_empty() {
            return Take::Items(indices);
        }
        if !self.serial.is_empty() && self.serial_active && is_designate {
            let n = want.max(1).min(self.serial.len());
            return Take::Items(self.serial.drain(..n).collect());
        }
        // Serial items not yet runnable (or not ours): exhausted FOR NOW.
        // Workers keep listening after their queue release, so the serial
        // phase reaches the designate later as ordinary run_items.
        Take::Exhausted
    }
}

/// SplitMix64: tiny, deterministic, platform-stable RNG for --shuffle.
/// The seed is printed for reproduction, so the permutation must be a
/// pure function of it: no std RandomState / platform variance.
struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

/// Seeded Fisher-Yates.
fn shuffle_slice<T>(v: &mut [T], seed: u64) {
    let mut rng = SplitMix64(seed);
    for i in (1..v.len()).rev() {
        let j = (rng.next() % (i as u64 + 1)) as usize;
        v.swap(i, j);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_dispatch(
    ids: &[String],
    serial: Vec<u64>,
    groups: std::collections::HashMap<String, String>,
    cache: &std::collections::HashMap<String, f64>,
    signals: &crate::scheduling::durations::FailFastSignals,
    scope_costs: &std::collections::HashMap<String, f64>,
    workers: usize,
    dist: Dist,
    order: super::Order,
    shuffle: Option<u64>,
    keep: Option<&HashSet<u64>>,
) -> Option<Dispatch> {
    // --shard filter: an index not in `keep` is deselected everywhere
    // (parallel order, serial phase, groups). None keeps everything.
    let kept = |i: &u64| keep.is_none_or(|k| k.contains(i));
    let serial: Vec<u64> = serial.into_iter().filter(|i| kept(i)).collect();
    let serial_set: HashSet<u64> = serial.iter().copied().collect();
    let parallel = || (0..ids.len() as u64).filter(|i| !serial_set.contains(i) && kept(i));

    let mut lead_ends = Vec::new();
    let mut fixture_groups = Vec::new();
    let mut failfast = None;
    let mut partners = std::collections::HashMap::new();
    let (order, slow_count, group_ends) = match dist {
        // Each mode has no dispatch queue (each worker is seeded with the
        // full suite), so there is nothing to build.
        Dist::Each => return None,
        Dist::Load => match order {
            // Shuffle defeats any lead order (see below), so it never groups.
            super::Order::Throughput if shuffle.is_none() && workers > 1 => {
                let parallel: Vec<u64> = parallel().collect();
                match fixture_lead(ids, &parallel, cache, scope_costs, workers) {
                    Some((order, ends, groups)) => {
                        let slow_count = ends.last().copied().unwrap_or(0);
                        lead_ends = ends;
                        fixture_groups = groups;
                        (order, slow_count, None)
                    }
                    None => throughput(ids, cache, &serial_set, &kept),
                }
            }
            super::Order::Throughput => throughput(ids, cache, &serial_set, &kept),
            // Fail-fast: suspects (failed, near a change, flaky) first, then
            // the throughput order. The single-dispatch prefix covers the
            // suspects AND the long poles, so reds spread across workers at
            // once and slow tests still don't pile onto one worker's chunk.
            super::Order::FailFast => {
                use crate::scheduling::durations::{failfast_order, SLOW_THRESHOLD_SECS};
                let (order, lead) = failfast_order(ids, cache, signals, |i| {
                    !serial_set.contains(&i) && kept(&i)
                });
                partners = partner_index(ids, &order, &signals.cofail);
                failfast = Some(lead);
                let lead = lead.len();
                let slow_count = lead
                    + order[lead..]
                        .iter()
                        .take_while(|&&i| {
                            cache
                                .get(&ids[i as usize])
                                .is_some_and(|&d| d >= SLOW_THRESHOLD_SECS)
                        })
                        .count();
                (order, slow_count, None)
            }
        },
        // Affinity modes: collection order, grouped by a key; a dispatch
        // never splits a group. Duration reordering is off; affinity is
        // the point.
        Dist::Loadfile | Dist::Loadscope => {
            let key = |i: u64| dist.group_key(&ids[i as usize]);
            let order: Vec<u64> = parallel().collect();
            let mut ends = Vec::new();
            for w in 1..order.len() {
                if key(order[w]) != key(order[w - 1]) {
                    ends.push(w);
                }
            }
            ends.push(order.len());
            (order, 0, Some(ends))
        }
        Dist::Loadgroup => {
            // Consolidate marked groups (possibly spanning files) into
            // contiguous units at the first member's position; unmarked
            // tests are singleton units (≈ load behavior).
            let mut units: Vec<Vec<u64>> = Vec::new();
            let mut unit_of: std::collections::HashMap<&str, usize> =
                std::collections::HashMap::new();
            for i in parallel() {
                match groups.get(&i.to_string()) {
                    Some(name) => match unit_of.get(name.as_str()) {
                        Some(&u) => units[u].push(i),
                        None => {
                            unit_of.insert(name.as_str(), units.len());
                            units.push(vec![i]);
                        }
                    },
                    None => units.push(vec![i]),
                }
            }
            let mut order = Vec::new();
            let mut ends = Vec::new();
            for unit in units {
                order.extend(unit);
                ends.push(order.len());
            }
            (order, 0, Some(ends))
        }
    };
    let (mut order, mut slow_count, mut group_ends, mut serial) =
        (order, slow_count, group_ends, serial);
    if let Some(seed) = shuffle {
        match group_ends.take() {
            // Affinity modes: shuffle GROUP order, keep each group's
            // internal order intact: in-group order is the affinity
            // contract (loadfile is the order-dependent-suite remedy).
            Some(ends) => {
                let mut units: Vec<&[u64]> = Vec::new();
                let mut start = 0;
                for &end in &ends {
                    units.push(&order[start..end]);
                    start = end;
                }
                shuffle_slice(&mut units, seed);
                let mut new_order = Vec::with_capacity(order.len());
                let mut new_ends = Vec::with_capacity(units.len());
                for unit in units {
                    new_order.extend_from_slice(unit);
                    new_ends.push(new_order.len());
                }
                order = new_order;
                group_ends = Some(new_ends);
            }
            // Load mode: the shuffle IS the order; duration-aware
            // long-pole-first sequencing is deliberately defeated.
            None => {
                shuffle_slice(&mut order, seed);
                slow_count = 0;
            }
        }
        // A different stream position for the serial phase, so it isn't
        // the same permutation pattern as the parallel one.
        shuffle_slice(&mut serial, seed.wrapping_add(1));
    }
    // A first run (no test of this run has a recorded duration): load mode's
    // order is plain collection order, so keep chunks small.
    let cold = matches!(dist, Dist::Load) && !ids.iter().any(|id| cache.contains_key(id));
    let chunk = if cold {
        cold_chunk_size(ids.len(), workers)
    } else {
        chunk_size(ids.len(), workers)
    };
    Some(Dispatch {
        chunk,
        order,
        slow_count,
        cursor: 0,
        group_ends,
        requeued: VecDeque::new(),
        serial: serial.into(),
        serial_active: false,
        lead_ends,
        fixture_groups,
        failfast,
        partners,
    })
}

/// [`crate::reporting::history::CoFail`] by queue index, over the tests this
/// run dispatches (`order`), for [`Dispatch::promote`].
fn partner_index(
    ids: &[String],
    order: &[u64],
    cofail: &crate::reporting::history::CoFail,
) -> std::collections::HashMap<u64, Vec<u64>> {
    if cofail.is_empty() {
        return std::collections::HashMap::new();
    }
    let mut at: std::collections::HashMap<&str, Vec<u64>> = std::collections::HashMap::new();
    for &i in order {
        at.entry(ids[i as usize].as_str()).or_default().push(i);
    }
    order
        .iter()
        .filter_map(|&i| {
            let p: Vec<u64> = cofail
                .get(&ids[i as usize])?
                .iter()
                .flat_map(|(b, _)| at.get(b.as_str()).into_iter().flatten().copied())
                .collect();
            (!p.is_empty()).then_some((i, p))
        })
        .collect()
}

/// `--dist load`'s throughput order: cached long poles first (longest first),
/// then the rest in collection order. Returns (order, slow_count, None).
fn throughput(
    ids: &[String],
    cache: &std::collections::HashMap<String, f64>,
    serial_set: &HashSet<u64>,
    kept: &impl Fn(&u64) -> bool,
) -> (Vec<u64>, usize, Option<Vec<usize>>) {
    let full = crate::scheduling::durations::dispatch_order(ids, cache);
    let order: Vec<u64> = full
        .into_iter()
        .filter(|i| !serial_set.contains(i) && kept(i))
        .collect();
    let slow_count = order
        .iter()
        .take_while(|&&i| {
            cache
                .get(&ids[i as usize])
                .is_some_and(|&d| d >= crate::scheduling::durations::SLOW_THRESHOLD_SECS)
        })
        .count();
    (order, slow_count, None)
}

/// A module or class whose module/class-scoped fixtures take at least this
/// long to set up keeps its tests on one worker.
pub(crate) const GROUP_MIN_SETUP_SECS: f64 = 0.5;

/// Fixture-cost-aware lead for `--dist load`. Chunked dispatch spreads a
/// module over several workers, and each one pays its module fixtures again.
/// Here the tests of every module (or class) whose fixture setup costs at
/// least [`GROUP_MIN_SETUP_SECS`] form one unit sent to one worker, split only
/// where a piece more saves more wall time than the setup it repeats. The units
/// and the remaining long poles lead the queue, biggest first; the rest
/// follows in collection order. Returns (order, unit ends, what was grouped),
/// or `None` when no scope is costly enough (the plain throughput order then
/// applies).
fn fixture_lead(
    ids: &[String],
    parallel: &[u64],
    cache: &std::collections::HashMap<String, f64>,
    scope_costs: &std::collections::HashMap<String, f64>,
    workers: usize,
) -> Option<(Vec<u64>, Vec<usize>, Vec<FixtureGroup>)> {
    use crate::scheduling::durations::SLOW_THRESHOLD_SECS;
    // The widest costly scope wins: a costly module groups its classes too.
    let scope_of = |id: &str| {
        id.match_indices("::").find_map(|(pos, _)| {
            scope_costs
                .get(&id[..pos])
                .filter(|&&c| c >= GROUP_MIN_SETUP_SECS)
                .map(|&c| (pos, c))
        })
    };
    let dur = |i: u64| cache.get(&ids[i as usize]).copied().unwrap_or(0.0);
    let mut groups: Vec<(f64, Vec<u64>, &str)> = Vec::new();
    let mut group_of: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    let mut rest = Vec::new();
    for &i in parallel {
        let id = ids[i as usize].as_str();
        match scope_of(id) {
            Some((pos, cost)) => {
                let g = *group_of.entry(&id[..pos]).or_insert_with(|| {
                    groups.push((cost, Vec::new(), &id[..pos]));
                    groups.len() - 1
                });
                groups[g].1.push(i);
            }
            None => rest.push(i),
        }
    }
    if groups.is_empty() {
        return None;
    }
    let total: f64 =
        parallel.iter().map(|&i| dur(i)).sum::<f64>() + groups.iter().map(|g| g.0).sum::<f64>();
    let pool = workers as f64;
    // (expected seconds, items): fixture groups, then the ungrouped long poles.
    let mut units: Vec<(f64, Vec<u64>)> = Vec::new();
    let mut grouped = Vec::new();
    let chunk = chunk_size(parallel.len(), workers);
    for (cost, members, scope) in groups {
        let calls: f64 = members.iter().map(|&i| dur(i)).sum();
        // Wall-time floor with the group in k pieces: its longest piece, or
        // the pool's average once each extra piece repeats the setup.
        let wall = |k: usize| (cost + calls / k as f64).max((total + (k - 1) as f64 * cost) / pool);
        // Another piece only when it saves more wall time than the setup it
        // repeats.
        let mut pieces = 1;
        while pieces < workers.min(members.len()) && wall(pieces) - wall(pieces + 1) > cost {
            pieces += 1;
        }
        // ponytail: pieces split by count; weight by duration if they come out uneven.
        let split = members.chunks(members.len().div_ceil(pieces));
        grouped.push(FixtureGroup {
            scope: scope.to_string(),
            tests: members.len(),
            pieces: split.len(),
            setup_seconds: cost,
            chunked_setups: members.len().div_ceil(chunk).min(workers),
        });
        for piece in split {
            units.push((
                cost + piece.iter().map(|&i| dur(i)).sum::<f64>(),
                piece.to_vec(),
            ));
        }
    }
    let mut tail = Vec::new();
    for i in rest {
        let d = dur(i);
        if d >= SLOW_THRESHOLD_SECS {
            units.push((d, vec![i]));
        } else {
            tail.push(i);
        }
    }
    units.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut order = Vec::with_capacity(parallel.len());
    let mut ends = Vec::with_capacity(units.len());
    for (_, unit) in units {
        order.extend(unit);
        ends.push(order.len());
    }
    order.extend(tail);
    Some((order, ends, grouped))
}

#[cfg(test)]
mod tests;
