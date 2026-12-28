//! Splitting the worker budget across concurrently-running projects.

use std::path::Path;

/// Per-project worker shares honoring fixed pins: a project whose own
/// `[tool.rstest] numprocesses` is a number keeps it (clamped to budget;
/// 0/1 = single-worker exact mode). The rest split the remainder by weight.
pub fn plan_shares_with_fixed(
    costs: &[Option<f64>],
    fixed: &[Option<usize>],
    budget: usize,
) -> Vec<usize> {
    let n = costs.len();
    let fixed_spend: usize = fixed
        .iter()
        .flatten()
        // -n 0 still occupies one worker process
        .map(|&f| f.clamp(1, budget))
        .sum();
    let free_idx: Vec<usize> = (0..n).filter(|&i| fixed[i].is_none()).collect();
    let free_costs: Vec<Option<f64>> = free_idx.iter().map(|&i| costs[i]).collect();
    let free_budget = budget.saturating_sub(fixed_spend).max(free_idx.len());
    let free_shares = plan_shares(&free_costs, free_budget);
    let mut shares = vec![0usize; n];
    for (slot, &i) in free_idx.iter().enumerate() {
        shares[i] = free_shares[slot];
    }
    for i in 0..n {
        if let Some(f) = fixed[i] {
            shares[i] = f.min(budget);
        }
    }
    shares
}

/// A project's own `[tool.rstest] numprocesses`, when it is a NUMBER
/// ("auto" or absent leaves the planner in charge).
pub fn project_fixed_n(project: &Path) -> Option<usize> {
    // Quiet: the project's own child run reads the same pyproject and
    // reports any malformed or invalid [tool.rstest] itself.
    let settings = crate::config::rstest_settings(project, &mut std::io::sink());
    settings.numprocesses.as_deref()?.parse().ok()
}

/// Per-project worker shares for concurrent groups: weighted by each
/// project's cost ([`project_cost`]), minimum 1, summing to at most `budget`.
/// Unknown projects get the average known weight (first runs split evenly).
pub fn plan_shares(costs: &[Option<f64>], budget: usize) -> Vec<usize> {
    let n = costs.len();
    if n == 0 {
        return Vec::new();
    }
    let budget = budget.max(n); // every project gets at least one worker
    let known: Vec<f64> = costs.iter().flatten().copied().collect();
    let avg = if known.is_empty() {
        1.0
    } else {
        (known.iter().sum::<f64>() / known.len() as f64).max(0.001)
    };
    let weights: Vec<f64> = costs.iter().map(|c| c.unwrap_or(avg).max(0.001)).collect();
    let total: f64 = weights.iter().sum();
    // Reserve the 1-worker minimum for everyone, split the REST by weight:
    // floors can never overshoot the budget that way.
    let extra = budget - n;
    let mut shares: Vec<usize> = weights
        .iter()
        .map(|w| 1 + ((w / total) * extra as f64).floor() as usize)
        .collect();
    // Distribute the flooring remainder to the heaviest projects.
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| weights[b].total_cmp(&weights[a]));
    let mut remaining = budget - shares.iter().sum::<usize>().min(budget);
    for &i in order.iter().cycle().take(n * budget) {
        if remaining == 0 {
            break;
        }
        shares[i] += 1;
        remaining -= 1;
    }
    shares
}

/// A project's last-run cost for worker-share weighting. Prefers the recorded
/// whole-suite work (fixture setup/teardown included), falling back to the sum
/// of call durations for caches written before wall tracking existed. Weighting
/// by call time alone starves a fixture-bound project (near-zero call time, tens
/// of seconds of fixtures) to a single worker on the warm run. Weighting by the
/// wall swings: a big share makes the wall short, which makes the next share
/// small. `cache_dir` is the project's cache dir as its child run sees it (see
/// [`crate::cache::mono_override`]).
pub fn project_cost(cache_dir: &Path) -> Option<f64> {
    if let Some(work) = crate::scheduling::walls::load_work_in(cache_dir) {
        return Some(work);
    }
    crate::scheduling::durations::sum_secs_in(cache_dir)
}

#[cfg(test)]
mod tests;
