//! CI sharding: partition the suite into `N` independent buckets and keep
//! bucket `K` (`--shard K/N`, K 1-based). Buckets are disjoint, their union
//! is the whole suite, and every job partitions the same list the same way.
//!
//! Balance uses the duration cache (`.rstest_cache/durations.json`) via LPT
//! bin-packing, so per-shard wall time stays even; untimed tests take the
//! average weight (a cold cache degrades to a round-robin count split).
//!
//! Deterministic: identical `(ids, cache, k, n)` yields the same bucket on
//! every machine, which is what lets N jobs partition without talking.
//! Restore the SAME duration cache on every job.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Parse a `K/N` shard spec: K 1-based, `1 <= K <= N`, `N >= 1`.
pub fn parse_shard(spec: &str) -> anyhow::Result<(usize, usize)> {
    let (k, n) = spec
        .split_once('/')
        .ok_or_else(|| anyhow::anyhow!("--shard must be K/N (e.g. 2/4), got '{spec}'"))?;
    let k: usize = k
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("--shard K must be a positive integer, got '{k}'"))?;
    let n: usize = n
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("--shard N must be a positive integer, got '{n}'"))?;
    if n == 0 {
        anyhow::bail!("--shard N must be >= 1");
    }
    if k == 0 || k > n {
        anyhow::bail!("--shard K must be in 1..={n}, got {k}");
    }
    Ok((k, n))
}

/// Floor on a cached test duration, in seconds. Every test costs some
/// per-test overhead (setup, reporting); without a floor a warm cache full of
/// `0.0` entries never moves the lightest bucket, so LPT piles every trivial
/// test into one shard.
const MIN_TEST_SECS: f64 = 0.005;

/// A cached duration as a balancing weight: at least [`MIN_TEST_SECS`], and
/// NaN-safe.
fn floored(secs: f64) -> f64 {
    if secs.is_nan() {
        MIN_TEST_SECS
    } else {
        secs.max(MIN_TEST_SECS)
    }
}

/// LPT assignment: bucket index (0-based) each item lands in. Heaviest first,
/// each to the currently-lightest bucket; ties break by fewest items, then
/// lowest index, so equal weights (cold cache, or all-zero weights) produce a
/// round-robin even split. Pure function of `weights`, so every machine
/// agrees.
fn lpt_assign(weights: &[f64], n: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..weights.len()).collect();
    order.sort_by(|&a, &b| weights[b].total_cmp(&weights[a]).then(a.cmp(&b)));
    let mut loads = vec![0.0f64; n];
    let mut counts = vec![0usize; n];
    let mut assign = vec![0usize; weights.len()];
    for i in order {
        let b = (0..n)
            .min_by(|&x, &y| {
                loads[x]
                    .total_cmp(&loads[y])
                    .then(counts[x].cmp(&counts[y]))
                    .then(x.cmp(&y))
            })
            .unwrap();
        loads[b] += weights[i].max(0.0);
        counts[b] += 1;
        assign[i] = b;
    }
    assign
}

/// Fill untimed tests with the average known weight so they don't all pile
/// into one bucket; a fully cold cache leaves every weight equal. Known
/// weights are floored at [`MIN_TEST_SECS`].
fn weights_from(ids: &[String], cache: &HashMap<String, f64>) -> Vec<f64> {
    let cache_weight = |id: &String| cache.get(id).copied().map(floored);
    let known: Vec<f64> = ids.iter().filter_map(cache_weight).collect();
    let avg = if known.is_empty() {
        1.0
    } else {
        known.iter().sum::<f64>() / known.len() as f64
    };
    ids.iter()
        .map(|id| cache_weight(id).unwrap_or(avg))
        .collect()
}

/// Indices of `ids` assigned to shard `k` of `n` (k 1-based), in collection
/// order. `n <= 1` keeps everything.
pub fn shard_indices(ids: &[String], cache: &HashMap<String, f64>, k: usize, n: usize) -> Vec<u64> {
    if n <= 1 {
        return (0..ids.len() as u64).collect();
    }
    let assign = lpt_assign(&weights_from(ids, cache), n);
    let mut out: Vec<u64> = assign
        .iter()
        .enumerate()
        .filter(|(_, &b)| b == k - 1)
        .map(|(i, _)| i as u64)
        .collect();
    out.sort_unstable();
    out
}

/// Indices of `ids` for shard `k` of `n`, partitioning at GROUP granularity
/// so an affinity group is never split across shards. Group weight = sum of
/// members' durations, LPT bin-packed; `keys[i] == None` is a singleton.
pub fn shard_groups(
    ids: &[String],
    keys: &[Option<String>],
    cache: &HashMap<String, f64>,
    k: usize,
    n: usize,
) -> Vec<u64> {
    if n <= 1 {
        return (0..ids.len() as u64).collect();
    }
    let weights = weights_from(ids, cache);
    // Collect groups in first-seen order; each keyless index is its own group.
    let mut order: Vec<String> = Vec::new();
    let mut members: HashMap<String, Vec<u64>> = HashMap::new();
    for (i, key) in keys.iter().enumerate() {
        let g = match key {
            Some(k) => k.clone(),
            None => format!("\0singleton\0{i}"),
        };
        members.entry(g.clone()).or_insert_with(|| {
            order.push(g.clone());
            Vec::new()
        });
        members.get_mut(&g).unwrap().push(i as u64);
    }
    let group_weights: Vec<f64> = order
        .iter()
        .map(|g| members[g].iter().map(|&i| weights[i as usize]).sum())
        .collect();
    let assign = lpt_assign(&group_weights, n);
    let mut out: Vec<u64> = order
        .iter()
        .zip(&assign)
        .filter(|(_, &b)| b == k - 1)
        .flat_map(|(g, _)| members[g].iter().copied())
        .collect();
    out.sort_unstable();
    out
}

/// Files assigned to shard `k` of `n` (k 1-based). Each file weighs the sum
/// of its tests' cached durations (the lazy pool shards at file grain).
/// Preserves the incoming file order within the kept bucket.
pub fn shard_files(
    files: &[PathBuf],
    cache: &HashMap<String, f64>,
    cwd: &Path,
    root: &Path,
    k: usize,
    n: usize,
) -> Vec<PathBuf> {
    if n <= 1 {
        return files.to_vec();
    }
    // Cache keys are nodeids relative to the rootdir; sum per file.
    // Sum in sorted-id order: HashMap iteration order is random per process
    // and float addition is not associative, so an unordered sum can differ
    // in the last bit between CI jobs and flip a near-tie in LPT, putting a
    // file in two shards or none.
    let mut entries: Vec<(&String, f64)> = cache.iter().map(|(id, &s)| (id, s)).collect();
    entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
    let mut totals: HashMap<String, f64> = HashMap::new();
    for (id, secs) in entries {
        let file = crate::text::nodeid_file(id);
        *totals.entry(file.to_string()).or_insert(0.0) += floored(secs);
    }
    let rel = |f: &Path| crate::scheduling::durations::file_key(f, cwd, root);
    let weights: Vec<f64> = {
        // Untimed files get the average known file weight.
        let known: Vec<f64> = files
            .iter()
            .filter_map(|f| totals.get(&rel(f)).copied())
            .collect();
        let avg = if known.is_empty() {
            1.0
        } else {
            known.iter().sum::<f64>() / known.len() as f64
        };
        files
            .iter()
            .map(|f| totals.get(&rel(f)).copied().unwrap_or(avg))
            .collect()
    };
    let assign = lpt_assign(&weights, n);
    files
        .iter()
        .zip(&assign)
        .filter(|(_, &b)| b == k - 1)
        .map(|(f, _)| f.clone())
        .collect()
}

/// `files` as sorted rootdir-relative keys, the same on every machine.
pub fn file_keys(files: &[impl AsRef<Path>], cwd: &Path, root: &Path) -> Vec<String> {
    let mut keys: Vec<String> = files
        .iter()
        .map(|f| crate::scheduling::durations::file_key(f.as_ref(), cwd, root))
        .collect();
    keys.sort_unstable();
    keys
}

/// sha256 of a [`file_keys`] list: lazy shards that agree on it split the same
/// files.
pub fn files_hash(keys: &[String]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for k in keys {
        h.update(k.as_bytes());
        h.update([0]);
    }
    crate::text::hex_encode(&h.finalize())
}

#[cfg(test)]
mod tests;
