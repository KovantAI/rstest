//! `rstest shard-verify`: prove a sharded run covered the whole suite.
//!
//! `--shard K/N` partitions the suite locally in each CI job with zero
//! coordination, so a divergent duration cache (or a differently-collected
//! suite) across jobs can silently drop or double-run tests and still exit 0.
//! Nothing detects that at runtime.
//!
//! This subcommand reconciles the per-shard `--report-json` files after the
//! matrix finishes. Each report written under `--shard` carries a `meta.shard`
//! block `{k, n, collection_hash, collection_size}`, plus `budget_skipped` when
//! `--budget` left part of the bucket out; the `tests` map is keyed by the
//! nodeids that shard actually ran. A shard's bucket is what it ran plus what
//! its budget skipped. Coverage is complete iff every shard agrees on one
//! collection and the union of the buckets equals that collection with no test
//! in two buckets.
//!
//! A `--collect lazy` shard never sees the full test list, so its report carries
//! `meta.shard_files` instead: the test files before the split (hash and count),
//! the ones it took, and how much of them it got through. Coverage is complete
//! iff every file is on exactly one shard and every shard collected all its
//! files and ran all it collected.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;

use crate::reporting::color::Palette;
use crate::reporting::report::{ReportDoc, ShardDoc, ShardFiles};
use crate::reporting::sink::Sink;
use anyhow::{Context, Result};

/// One loaded shard report: label (for messages), its shard meta, and its
/// bucket: the nodeids it ran plus those its `--budget` left out.
#[derive(Debug)]
struct Shard {
    label: String,
    /// For a lazy shard, the collection is the test files: their hash and count.
    meta: ShardDoc,
    ran: BTreeSet<String>,
    lazy: Option<LazyShard>,
}

#[derive(Debug)]
struct LazyShard {
    files: ShardFiles,
    /// Files (or nodeids) that failed to collect: what they hold is unknown.
    collect_errors: Vec<String>,
}

/// Parse one report-json body into a `Shard`. Fails if it is not valid JSON or
/// was not produced by a `--shard` run (no `meta.shard`). Pure (no IO) so the
/// parse + missing-stamp error paths are unit-tested directly.
fn parse_report(label: String, bytes: &[u8]) -> Result<Shard> {
    let doc: ReportDoc = ReportDoc::parse(bytes).with_context(|| format!("parsing {label}"))?;
    let lazy = doc.meta.shard_files.map(|files| LazyShard {
        files,
        // `<session: X>` errors come from a worker's shutdown, not from a file.
        collect_errors: doc
            .collect_errors
            .into_iter()
            .filter(|p| !p.starts_with("<session: "))
            .collect(),
    });
    let file_meta = lazy.as_ref().map(|l| ShardDoc {
        k: l.files.k,
        n: l.files.n,
        collection_hash: l.files.files_hash.clone(),
        collection_size: l.files.files_total,
        budget_skipped: Vec::new(),
    });
    let meta = doc.meta.shard.or(file_meta).ok_or_else(|| {
        anyhow::anyhow!(
            "{label}: no shard metadata. Run each shard with `--shard K/N --report-json`; \
             shard-verify needs the stamp those runs write \
             (rstest 0.17 and older write none under `--collect lazy`)"
        )
    })?;
    let mut ran: BTreeSet<String> = doc.tests.into_keys().collect();
    ran.extend(meta.budget_skipped.iter().cloned());
    Ok(Shard {
        label,
        meta,
        ran,
        lazy,
    })
}

/// Read + parse the per-shard reports. Fails loudly if a file is missing,
/// unparseable, or was not produced by a `--shard` run (no `meta.shard`).
fn load(reports: &[PathBuf]) -> Result<Vec<Shard>> {
    let mut shards = Vec::with_capacity(reports.len());
    for path in reports {
        let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        shards.push(parse_report(path.display().to_string(), &bytes)?);
    }
    Ok(shards)
}

/// The pure reconciliation: returns a list of human-readable problems (empty =
/// complete coverage). Split from IO/printing so it is unit-tested directly.
fn verify(shards: &[Shard]) -> Vec<String> {
    let mut errors = Vec::new();
    // Lazy and full collection split differently (files, tests), so a mix is
    // never one partition.
    if let Some(other) = shards
        .iter()
        .find(|s| s.lazy.is_some() != shards[0].lazy.is_some())
    {
        let (lazy, full) = if other.lazy.is_some() {
            (other, &shards[0])
        } else {
            (&shards[0], other)
        };
        return vec![format!(
            "{} used --collect lazy and {} full collection, which split the suite \
             differently. Run every shard with the same --collect.",
            lazy.label, full.label
        )];
    }
    let first = &shards[0].meta;
    let (ref_hash, ref_n, ref_size) = (&first.collection_hash, first.n, first.collection_size);

    // 1. Every shard must have partitioned the identical collection. A mismatch
    //    here is the divergent-cache / differently-collected failure.
    for s in shards {
        if &s.meta.collection_hash != ref_hash
            || s.meta.n != ref_n
            || s.meta.collection_size != ref_size
        {
            errors.push(format!(
                "{}: disagrees on the collection (its n/size/hash differ from {}). \
                 The shards were built from different test lists or duration caches, \
                 so their partition is not a valid split.",
                s.label, shards[0].label
            ));
        }
    }
    // A divergent collection makes the coverage counts below meaningless.
    if !errors.is_empty() {
        return errors;
    }

    // 2. The shard set must be exactly 1..=n, once each.
    let mut counts: HashMap<usize, usize> = HashMap::new();
    for s in shards {
        *counts.entry(s.meta.k).or_default() += 1;
    }
    for k in 1..=ref_n {
        match counts.get(&k) {
            None => errors.push(format!("missing shard {k}/{ref_n}")),
            Some(&c) if c > 1 => errors.push(format!("shard {k}/{ref_n} supplied {c} times")),
            _ => {}
        }
    }
    for &k in counts.keys() {
        if k == 0 || k > ref_n {
            errors.push(format!("shard {k}/{ref_n} is out of range"));
        }
    }

    // 3. Union of what ran: no test on two shards (overlap), and the union
    //    covers the whole collection (no drop). Lazy shards have no test total
    //    to compare with, so theirs is checked by file.
    let mut union: BTreeSet<&str> = BTreeSet::new();
    let mut overlap: BTreeSet<&str> = BTreeSet::new();
    for s in shards {
        for id in &s.ran {
            if !union.insert(id) {
                overlap.insert(id);
            }
        }
    }
    if !overlap.is_empty() {
        errors.push(format!(
            "{} test(s) ran on more than one shard{}",
            overlap.len(),
            sample(overlap.iter().copied()),
        ));
    }
    if shards[0].lazy.is_some() {
        verify_files(shards, ref_size, &mut errors);
    } else if (union.len() as u64) != ref_size {
        errors.push(format!(
            "shards ran {} of {} collected tests; {} were dropped (ran on no shard)",
            union.len(),
            ref_size,
            ref_size.saturating_sub(union.len() as u64),
        ));
    }
    errors
}

/// The lazy shards' own coverage check: every file on exactly one shard, and
/// every shard through all of its files and tests.
fn verify_files(shards: &[Shard], total: u64, errors: &mut Vec<String>) {
    let lazy = || shards.iter().filter_map(|s| Some((s, s.lazy.as_ref()?)));
    let mut assigned: BTreeSet<&str> = BTreeSet::new();
    let mut twice: BTreeSet<&str> = BTreeSet::new();
    for f in lazy().flat_map(|(_, l)| &l.files.files) {
        if !assigned.insert(f) {
            twice.insert(f);
        }
    }
    if !twice.is_empty() {
        errors.push(format!(
            "{} test file(s) were on more than one shard{}",
            twice.len(),
            sample(twice.iter().copied()),
        ));
    }
    if (assigned.len() as u64) != total {
        errors.push(format!(
            "shards took {} of {total} test files; {} were dropped (on no shard)",
            assigned.len(),
            total.saturating_sub(assigned.len() as u64),
        ));
    }
    for (s, l) in lazy() {
        if !l.collect_errors.is_empty() {
            errors.push(format!(
                "{}: {} collection error(s), so some tests are unknown{}",
                s.label,
                l.collect_errors.len(),
                sample(l.collect_errors.iter().map(String::as_str)),
            ));
        }
        if !l.files.uncollected.is_empty() {
            errors.push(format!(
                "{}: the run ended before collecting {} of its test files{}",
                s.label,
                l.files.uncollected.len(),
                sample(l.files.uncollected.iter().map(String::as_str)),
            ));
        }
        if (s.ran.len() as u64) != l.files.collected {
            errors.push(format!(
                "{}: reports {} tests but collected {}",
                s.label,
                s.ran.len(),
                l.files.collected,
            ));
        }
    }
}

/// Up to three example nodeids, for a problem message.
fn sample<'a>(ids: impl Iterator<Item = &'a str>) -> String {
    let shown: Vec<&str> = ids.take(3).collect();
    if shown.is_empty() {
        String::new()
    } else {
        format!(", e.g. {}", shown.join(", "))
    }
}

pub fn run_shard_verify(sink: &mut Sink, reports: &[PathBuf]) -> Result<i32> {
    let shards = load(reports)?;
    let pal = sink.palette();
    let errors = verify(&shards);
    if errors.is_empty() {
        let m = &shards[0].meta;
        let skipped: usize = shards.iter().map(|s| s.meta.budget_skipped.len()).sum();
        let budget = if skipped > 0 {
            format!("; {skipped} left out by --budget")
        } else {
            String::new()
        };
        let what = if shards[0].lazy.is_some() {
            let tests: usize = shards.iter().map(|s| s.ran.len()).sum();
            format!("{} test files, {tests} tests", m.collection_size)
        } else {
            format!("{} collected tests", m.collection_size)
        };
        sink.out_line(&format!(
            "{} shard-verify: {} shards cover all {what} (no drops, no overlap){budget}",
            pal.outcome("ok"),
            m.n,
        ));
        Ok(0)
    } else {
        report_failures(sink, pal, &errors);
        Ok(1)
    }
}

fn report_failures(sink: &mut Sink, pal: Palette, errors: &[String]) {
    sink.out_line(&format!(
        "{} shard-verify: coverage is INCOMPLETE",
        pal.outcome("FAILED")
    ));
    for e in errors {
        sink.warn(&format!("  - {e}"));
    }
}

#[cfg(test)]
mod tests;
