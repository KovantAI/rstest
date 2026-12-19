//! Reporting: turning the stream of worker reports into human- and
//! machine-readable output. The run/result model and JSON (`report`), merged
//! junitxml (`junit`), live progress line (`progress`), per-worker status
//! footer (`status`), the ANSI palette (`color`), cross-run flake history
//! (`flakes`), CI-platform annotations (`ci`: GitHub/Azure/Buildkite), and the
//! self-contained HTML report (`html`).

pub mod absorbed;
pub mod ci;
pub mod color;
pub mod fixture_uses;
pub mod flakes;
pub mod history;
pub mod html;
pub mod junit;
pub mod progress;
pub mod report;
pub mod sink;
pub mod status;

use std::path::Path;

use anyhow::Context;

/// Write a user-requested output file (`--junitxml`, `--report-json`, `--html`,
/// the doctor/migrate JSON docs). Creates missing parent directories the way
/// pytest does for `--junitxml`, so `test-results/junit.xml` works on a fresh
/// checkout, and names the path when the write still fails. Atomic, so a CI
/// step reading the report never sees a half-written file.
pub fn write_output(path: &Path, contents: impl AsRef<[u8]>) -> anyhow::Result<()> {
    crate::cache::write_atomic(path, contents.as_ref())
        .with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests;
