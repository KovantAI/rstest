//! The reader side of [`super::Snapshot`]: one typed view of a `--report-json`
//! document for every consumer (shard-verify, the MCP server, `migrate`'s
//! child runs, the monorepo merge). The pytest recorder
//! (`rstest_worker.recorder`) writes the same `tests` shape with its own
//! `meta`, so everything here is optional and defaults when absent.

use std::collections::BTreeMap;

use anyhow::{bail, Context, Result};
use serde::de::DeserializeOwned;
use serde::Deserialize;

use super::{FailureGroup, ShardFiles, REPORT_SCHEMA};

/// A parsed report-json document. `T` is the per-test entry: [`TestDoc`] to
/// read it, `serde_json::Value` to pass entries through untouched (merge).
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(bound = "T: DeserializeOwned")]
pub struct ReportDoc<T = TestDoc> {
    #[serde(default)]
    pub meta: DocMeta,
    #[serde(default)]
    pub tests: BTreeMap<String, T>,
    #[serde(default)]
    pub collect_errors: Vec<String>,
    #[serde(default)]
    pub collect_error_reprs: BTreeMap<String, String>,
    #[serde(default)]
    pub failure_groups: Vec<FailureGroup>,
}

#[derive(Debug, Default, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct DocMeta {
    pub schema: Option<u32>,
    pub exitstatus: Option<i32>,
    #[serde(default)]
    pub counts: BTreeMap<String, u64>,
    pub duration_seconds: Option<f64>,
    pub workers: Option<u64>,
    pub shard: Option<ShardDoc>,
    pub shard_files: Option<ShardFiles>,
    /// The entry-point plugins the workers loaded (`<name> <version>`).
    #[serde(default)]
    pub plugins: Vec<String>,
    /// The pytest recorder's versions; absent in rstest's reports.
    pub python: Option<String>,
    pub pytest: Option<String>,
}

/// `meta.shard`, as [`super::ShardJson`] writes it.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ShardDoc {
    pub k: usize,
    pub n: usize,
    pub collection_hash: String,
    pub collection_size: u64,
    #[serde(default)]
    pub budget_skipped: Vec<String>,
}

/// One test's entry, as [`super::TestEntry`] writes it (the fields readers use).
#[derive(Debug, Default, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct TestDoc {
    pub setup: Option<String>,
    pub call: Option<String>,
    pub teardown: Option<String>,
    pub duration: Option<f64>,
    pub cpu: Option<f64>,
    pub longrepr: Option<String>,
    pub lineno: Option<u64>,
    #[serde(default)]
    pub flaky: bool,
    #[serde(default)]
    pub crashed: bool,
    #[serde(default)]
    pub quarantined: bool,
}

impl<T: DeserializeOwned> ReportDoc<T> {
    /// Parse a report-json body. Refuses a document from a newer rstest
    /// (`meta.schema` above [`REPORT_SCHEMA`]): its fields may mean something
    /// this reader would get wrong without noticing.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let doc: Self =
            serde_json::from_slice(bytes).context("not an rstest report-json document")?;
        if let Some(schema) = doc.meta.schema.filter(|s| *s > REPORT_SCHEMA) {
            bail!(
                "report-json schema {schema} is newer than this rstest reads ({REPORT_SCHEMA}); \
                 use the rstest version that wrote it"
            );
        }
        Ok(doc)
    }

    pub fn read(path: &std::path::Path) -> Result<Self> {
        let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        Self::parse(&bytes).with_context(|| format!("parsing {}", path.display()))
    }
}

impl TestDoc {
    fn phases(&self) -> [(&'static str, Option<&str>); 3] {
        [
            ("setup", self.setup.as_deref()),
            ("call", self.call.as_deref()),
            ("teardown", self.teardown.as_deref()),
        ]
    }

    /// The phases that failed (or errored, in the pytest recorder's words).
    pub fn failed_phases(&self) -> Vec<&'static str> {
        self.phases()
            .into_iter()
            .filter(|(_, o)| matches!(o, Some("failed" | "error")))
            .map(|(p, _)| p)
            .collect()
    }

    /// Failed in any phase.
    pub fn is_fail(&self) -> bool {
        !self.failed_phases().is_empty()
    }

    /// Skipped (or xfailed) in some phase.
    pub fn is_skip(&self) -> bool {
        self.phases().iter().any(|(_, o)| *o == Some("skipped"))
    }
}

#[cfg(test)]
mod tests;
