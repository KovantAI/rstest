//! Module/class/package/session fixture setup costs (`scope_costs.json`),
//! read by fixture-cost-aware dispatch and `--budget`.

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::cache;
use crate::reporting::report::Run;

/// Module/class fixture setup seconds per scope nodeid (one setup's mean),
/// for fixture-cost-aware dispatch. See `pool::dispatch::fixture_lead`.
pub(crate) const SCOPE_FILE: &str = "scope_costs.json";
const SCHEMA: u32 = 1;

/// `{"schema": 1, "scopes": {scope nodeid: seconds}}`.
#[derive(Serialize, Deserialize)]
struct Stored {
    schema: u32,
    scopes: HashMap<String, f64>,
}

impl cache::Versioned for Stored {
    const SCHEMA: u32 = SCHEMA;
    fn schema(&self) -> u32 {
        self.schema
    }
}

/// Merge this run's session/package/module/class fixture setup costs over the
/// previous ones: a scope this run set up takes its new mean, the rest keep
/// theirs (a `-k` run must not forget the suite).
// ponytail: never pruned; a renamed module leaves a dead key that matches nothing.
pub(crate) fn save_scope_costs(run: &Run) {
    if run.scope_costs.is_empty() {
        return;
    }
    cache::with_lock(|| {
        overlay_scope_costs_in(
            &cache::file(SCOPE_FILE),
            run.scope_cost_means().map(|(k, v)| (k.clone(), v)),
        )
    });
}

/// Write `costs` over the scope costs saved at `path` (new values win). Also
/// lands a `--cache-pull`'s merged costs. The caller holds the cache lock.
pub(crate) fn overlay_scope_costs_in(path: &Path, costs: impl IntoIterator<Item = (String, f64)>) {
    let mut scopes = load_scope_costs_from(path);
    scopes.extend(costs);
    let _ = cache::store_versioned(
        path,
        &Stored {
            schema: SCHEMA,
            scopes,
        },
    );
}

/// The saved session/package/module/class fixture setup costs (empty when none or unreadable).
pub(crate) fn load_scope_costs() -> HashMap<String, f64> {
    load_scope_costs_from(&cache::file(SCOPE_FILE))
}

pub(crate) fn load_scope_costs_from(path: &Path) -> HashMap<String, f64> {
    cache::load_versioned::<Stored>(path)
        .map(|s| s.scopes)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;
