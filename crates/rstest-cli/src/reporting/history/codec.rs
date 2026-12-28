//! The history file's msgpack format: the packed columns, their serde impls
//! and the schema versions this build reads.

use std::collections::{HashMap, VecDeque};

use serde::{Deserialize, Serialize};

use super::{Entry, FixtureTiming, History, RunCost, RunMeta};

/// Bump on any change a released build can't read. 1: one msgpack value per
/// entry field. 2: columns ([`Packed`]); a 1 file converts on read. 3: each
/// run carries its fixture times ([`RunMeta::fixtures`]); a 2 file reads as
/// is (runs without fixture times), but a schema-2 build can't read a 3 one.
/// 4: each run carries its cost ([`RunMeta::cost`]); a 2 or 3 file reads as
/// is (runs without cost).
pub(super) const SCHEMA: u32 = 4;

/// The on-disk layout (schema 2, plus fixture times in 3 and run cost in 4):
/// columns, not one msgpack value per entry field. Test ids once, then every
/// entry's fields as flat little-endian byte blobs (msgpack `bin`), each decoded with one copy. On a 193k-test, 50-run
/// history that is ~10M entries: per-value parsing was most of a read.
#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
pub(super) struct Packed {
    schema: u32,
    runs: Vec<RunMeta>,
    ids: Vec<String>,
    /// Per test: how many entries it has (u32).
    lens: Blob,
    /// Per entry: the index of its run in `runs` (u32).
    run: Blob,
    /// Per entry: the [`Entry::outcome`] byte.
    outcome: Blob,
    /// Per entry: call seconds (f32), NaN when the call phase never ran.
    call: Blob,
    /// Per entry: setup seconds (f32).
    setup: Blob,
    /// Schema 3: every fixture id and scope in [`Packed::fixtures`], once.
    #[serde(default)]
    fixture_names: Vec<String>,
    /// Schema 3: per run, its [`RunMeta::fixtures`] as (id index, scope
    /// index into `fixture_names`, count, setup, teardown). A history of
    /// thousands of fixtures over 50 runs would otherwise repeat every name
    /// per run.
    #[serde(default)]
    fixtures: Vec<Vec<PackedFixture>>,
}

type PackedFixture = (u32, u32, u32, f32, f32);

/// A [`RunMeta`] as the history file writes it: its fixtures go in
/// [`Packed::fixtures`], so `fixtures` here is always empty. Same fields,
/// same order, so it reads back as a `RunMeta` with no fixtures.
#[derive(Serialize)]
struct RunOut<'a> {
    seq: u64,
    id: &'a str,
    epoch: u64,
    commit: Option<&'a str>,
    env: &'a str,
    fixtures: [(); 0],
    cost: Option<&'a RunCost>,
}

/// Bytes as a msgpack `bin`, not an array of numbers.
#[derive(Default)]
struct Blob(Vec<u8>);

impl Serialize for Blob {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(&self.0)
    }
}

impl<'de> Deserialize<'de> for Blob {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl serde::de::Visitor<'_> for V {
            type Value = Blob;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("bytes")
            }
            fn visit_bytes<E>(self, v: &[u8]) -> Result<Blob, E> {
                Ok(Blob(v.to_vec()))
            }
            fn visit_byte_buf<E>(self, v: Vec<u8>) -> Result<Blob, E> {
                Ok(Blob(v))
            }
        }
        d.deserialize_byte_buf(V)
    }
}

/// [`Packed`] as written: borrows the history's ids and runs.
#[derive(Serialize)]
struct PackedOut<'a> {
    schema: u32,
    runs: Vec<RunOut<'a>>,
    ids: Vec<&'a str>,
    lens: Blob,
    run: Blob,
    outcome: Blob,
    call: Blob,
    setup: Blob,
    fixture_names: Vec<&'a str>,
    fixtures: Vec<Vec<PackedFixture>>,
}

impl Serialize for History {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        // `append` and `merged` keep runs in `seq` order, so a binary search
        // finds an entry's run: ~10M hash lookups were most of an encode.
        let sorted = self.runs.windows(2).all(|w| w[0].seq < w[1].seq);
        let by_seq: HashMap<u64, usize> = if sorted {
            HashMap::new()
        } else {
            self.runs
                .iter()
                .enumerate()
                .map(|(i, r)| (r.seq, i))
                .collect()
        };
        let index = |seq: u64| -> Option<u32> {
            let i = if sorted {
                self.runs.binary_search_by_key(&seq, |r| r.seq).ok()
            } else {
                by_seq.get(&seq).copied()
            };
            i.map(|i| i as u32)
        };
        let n: usize = self.tests.values().map(VecDeque::len).sum();
        let mut names: Vec<&str> = Vec::new();
        let mut name_ix: HashMap<&str, u32> = HashMap::new();
        let mut fixtures: Vec<Vec<PackedFixture>> = Vec::with_capacity(self.runs.len());
        for r in &self.runs {
            let mut row = Vec::with_capacity(r.fixtures.len());
            for f in &r.fixtures {
                let [id, scope] = [f.id.as_str(), f.scope.as_str()].map(|name| {
                    *name_ix.entry(name).or_insert_with(|| {
                        names.push(name);
                        (names.len() - 1) as u32
                    })
                });
                row.push((id, scope, f.count, f.setup, f.teardown));
            }
            fixtures.push(row);
        }
        let mut p = PackedOut {
            schema: self.schema,
            runs: self
                .runs
                .iter()
                .map(|r| RunOut {
                    seq: r.seq,
                    id: &r.id,
                    epoch: r.epoch,
                    commit: r.commit.as_deref(),
                    env: &r.env,
                    fixtures: [],
                    cost: r.cost.as_ref(),
                })
                .collect(),
            ids: Vec::with_capacity(self.tests.len()),
            lens: Blob(Vec::with_capacity(self.tests.len() * 4)),
            run: Blob(Vec::with_capacity(n * 4)),
            outcome: Blob(Vec::with_capacity(n)),
            call: Blob(Vec::with_capacity(n * 4)),
            setup: Blob(Vec::with_capacity(n * 4)),
            fixture_names: names,
            fixtures,
        };
        for (id, series) in &self.tests {
            let mut len = 0u32;
            // An entry whose run is gone has no context to show; drop it
            // (append and age keep runs and entries in step, so none are).
            for (e, i) in series.iter().filter_map(|e| index(e.run).map(|i| (e, i))) {
                p.run.0.extend(i.to_le_bytes());
                p.outcome.0.push(e.outcome);
                p.call.0.extend(e.call.unwrap_or(f32::NAN).to_le_bytes());
                p.setup.0.extend(e.setup.to_le_bytes());
                len += 1;
            }
            p.ids.push(id);
            p.lens.0.extend(len.to_le_bytes());
        }
        p.serialize(s)
    }
}

impl TryFrom<Packed> for History {
    type Error = String;

    fn try_from(mut p: Packed) -> Result<Self, String> {
        if !p.fixtures.is_empty() {
            if p.fixtures.len() != p.runs.len() {
                return Err("history fixtures disagree with its runs".into());
            }
            let names = std::mem::take(&mut p.fixture_names);
            let name = |i: u32| {
                names
                    .get(i as usize)
                    .cloned()
                    .ok_or("history fixture points past its names")
            };
            for (meta, fx) in p.runs.iter_mut().zip(std::mem::take(&mut p.fixtures)) {
                meta.fixtures = fx
                    .into_iter()
                    .map(|(id, scope, count, setup, teardown)| {
                        Ok(FixtureTiming {
                            id: name(id)?,
                            scope: name(scope)?,
                            count,
                            setup,
                            teardown,
                        })
                    })
                    .collect::<Result<_, &str>>()?;
            }
        }
        let words = |b: &Blob| -> Vec<[u8; 4]> {
            b.0.chunks_exact(4).map(|c| c.try_into().unwrap()).collect()
        };
        let (lens, run, call, setup) = (
            words(&p.lens),
            words(&p.run),
            words(&p.call),
            words(&p.setup),
        );
        let n = p.outcome.0.len();
        let total: usize = lens.iter().map(|l| u32::from_le_bytes(*l) as usize).sum();
        if lens.len() != p.ids.len()
            || p.lens.0.len() != 4 * p.ids.len()
            || total != n
            || [&p.run, &p.call, &p.setup]
                .iter()
                .any(|b| b.0.len() != 4 * n)
        {
            return Err("history columns disagree in length".into());
        }
        let mut tests = HashMap::with_capacity(p.ids.len());
        let mut at = 0;
        for (id, len) in p.ids.into_iter().zip(&lens) {
            let len = u32::from_le_bytes(*len) as usize;
            let mut series = VecDeque::with_capacity(len);
            for k in at..at + len {
                let r = u32::from_le_bytes(run[k]) as usize;
                let meta = p.runs.get(r).ok_or("history entry points past its runs")?;
                let c = f32::from_le_bytes(call[k]);
                series.push_back(Entry {
                    run: meta.seq,
                    outcome: p.outcome.0[k],
                    call: (!c.is_nan()).then_some(c),
                    setup: f32::from_le_bytes(setup[k]),
                });
            }
            at += len;
            tests.insert(id, series);
        }
        Ok(History {
            schema: p.schema,
            runs: p.runs,
            tests,
        })
    }
}

/// Schema 1: what released builds up to 0.10 wrote.
#[derive(Deserialize)]
struct V1 {
    // Read for its position: arrays (`to_vec`) are positional.
    #[allow(dead_code)]
    schema: u32,
    runs: Vec<RunMeta>,
    tests: HashMap<String, VecDeque<Entry>>,
}

/// Decode a msgpack history, either struct encoding. `Ok(None)` is a
/// well-formed history of another schema: unreadable here, but not damage.
/// An older schema's fields may not decode at all, so on an error only its
/// schema number is peeked at.
pub fn from_msgpack(raw: &[u8]) -> Result<Option<History>, rmp_serde::decode::Error> {
    match rmp_serde::from_slice::<History>(raw) {
        // Schema 2 is 3 without fixture times, 3 is 4 without run cost:
        // both read as is.
        Ok(mut h) if h.schema == 2 || h.schema == 3 => {
            h.schema = SCHEMA;
            Ok(Some(h))
        }
        Ok(h) => Ok((h.schema == SCHEMA).then_some(h)),
        Err(e) => match msgpack_schema(raw) {
            // Converted once: the next record writes it back as schema 2.
            Some(1) => rmp_serde::from_slice::<V1>(raw).map(|v| {
                Some(History {
                    schema: SCHEMA,
                    runs: v.runs,
                    tests: v.tests,
                })
            }),
            Some(s) if s != u64::from(SCHEMA) => Ok(None),
            _ => Err(e),
        },
    }
}

/// Whether a msgpack history was written by a newer build: data this one
/// can't read, but must not overwrite either.
pub fn from_newer_build(raw: &[u8]) -> bool {
    msgpack_schema(raw).is_some_and(|s| s > u64::from(SCHEMA))
}

/// The `schema` of a msgpack history, either struct encoding, of any layout:
/// the first field (`to_vec`) or the `schema` key (`to_vec_named`), every
/// other value skipped unread.
fn msgpack_schema(raw: &[u8]) -> Option<u64> {
    use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};
    struct Schema(Option<u64>);
    impl<'de> Deserialize<'de> for Schema {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = Schema;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("a history")
                }
                fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Schema, A::Error> {
                    let schema = a.next_element::<u64>().ok().flatten();
                    while a.next_element::<IgnoredAny>()?.is_some() {}
                    Ok(Schema(schema))
                }
                fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Schema, A::Error> {
                    let mut schema = None;
                    while let Some(k) = a.next_key::<String>()? {
                        if k == "schema" {
                            schema = a.next_value::<u64>().ok();
                        } else {
                            a.next_value::<IgnoredAny>()?;
                        }
                    }
                    Ok(Schema(schema))
                }
            }
            d.deserialize_any(V)
        }
    }
    rmp_serde::from_slice::<Schema>(raw).ok()?.0
}

#[cfg(test)]
mod tests;
