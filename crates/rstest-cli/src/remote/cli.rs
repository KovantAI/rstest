//! Cloud-CLI transport: `s3://` via `aws`, `gs://` via `gcloud` / `gsutil`.

use anyhow::{Context, Result};

use super::Transport;

// ---- CliTransport: s3:// / gs:// via the cloud CLI --------------------------

/// A captured cloud-CLI invocation result. `success` is the process exit
/// status; `stdout` carries object bytes on a read; `stderr` is inspected to
/// tell a missing object from a real (auth/network) failure.
pub struct CliOutput {
    pub success: bool,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

/// Spawns cloud-CLI subprocesses. Behind a trait so `CliTransport` is
/// unit-testable without a real `aws`/`gcloud` binary or a real bucket.
pub trait CommandRunner {
    /// Run `program args...`, feeding `stdin` when present, and capture the
    /// result. An `Err` is reserved for the spawn itself failing; a non-zero
    /// exit is reported via `CliOutput::success == false`.
    fn run(&self, program: &str, args: &[String], stdin: Option<&[u8]>) -> Result<CliOutput>;
    /// Whether `program` resolves on `PATH` (cheap, no spawn).
    fn program_exists(&self, program: &str) -> bool;
}

/// Real runner over `std::process::Command`.
pub(crate) struct RealRunner;

impl CommandRunner for RealRunner {
    fn run(&self, program: &str, args: &[String], stdin: Option<&[u8]>) -> Result<CliOutput> {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            });
        let mut child = cmd
            .spawn()
            .with_context(|| format!("spawning `{program}`"))?;
        // Feed stdin on a separate thread so a child that writes to stdout
        // before draining stdin (a payload larger than the pipe buffer) can't
        // deadlock against a blocking write here. Dropping the handle at the
        // end signals EOF. A write error (e.g. the CLI exited early and closed
        // the pipe) surfaces via the child's exit status + stderr, so we don't
        // propagate it separately.
        let writer = stdin.map(|data| {
            let mut si = child.stdin.take().expect("stdin piped");
            let data = data.to_vec();
            std::thread::spawn(move || {
                let _ = si.write_all(&data);
            })
        });
        let out = child
            .wait_with_output()
            .with_context(|| format!("waiting for `{program}`"))?;
        if let Some(w) = writer {
            let _ = w.join();
        }
        Ok(CliOutput {
            success: out.status.success(),
            stdout: out.stdout,
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
    fn program_exists(&self, program: &str) -> bool {
        let Some(paths) = std::env::var_os("PATH") else {
            return false;
        };
        // On Windows the CLIs land as `aws.exe` / `gcloud.cmd` / `gsutil.cmd`, so
        // a bare-name probe would falsely report them absent; try each PATHEXT
        // suffix in addition to the bare name.
        let exts = program_extensions();
        std::env::split_paths(&paths).any(|dir| {
            exts.iter()
                .any(|ext| dir.join(format!("{program}{ext}")).is_file())
        })
    }
}

/// Executable-name suffixes to try when probing `PATH`. On Windows this is the
/// bare name plus each `PATHEXT` entry (`aws` also matches `aws.exe`); on other
/// platforms just the bare name.
fn program_extensions() -> Vec<String> {
    if cfg!(windows) {
        let raw = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
        let mut exts = vec![String::new()];
        exts.extend(
            raw.split(';')
                .filter(|e| !e.is_empty())
                .map(|e| e.to_string()),
        );
        exts
    } else {
        vec![String::new()]
    }
}

#[derive(Clone, Copy)]
enum CloudTool {
    Aws,
    Gcloud,
    Gsutil,
}

/// Object-store transport that drives the cloud CLI already installed and
/// authenticated on the runner (the same tool a hand-rolled `aws s3 sync` used).
/// No SDK, no async runtime — credentials come from the process environment.
pub struct CliTransport {
    tool: CloudTool,
    /// Bucket+prefix root, trailing slash trimmed (e.g. `s3://bucket/prefix`).
    root: String,
    runner: Box<dyn CommandRunner>,
}

/// A read either returned bytes or the object was absent.
enum ReadOutcome {
    Found(Vec<u8>),
    Missing,
}

/// Whether stderr means "no such object" rather than a real failure, across
/// `aws`/`gcloud`/`gsutil`. Compared case-insensitively. A connectivity /
/// auth / permission failure is never "object absent" — it's checked first so
/// its message (which may itself contain "not found") can't mask a real error
/// as a missing object and silently read as an empty cache.
fn looks_like_not_found(stderr: &str) -> bool {
    let s = stderr.to_ascii_lowercase();
    const HARD: &[&str] = &[
        "could not connect",
        "could not resolve",
        "connection",
        "timed out",
        "timeout",
        "unable to locate credentials",
        "access denied",
        "accessdenied",
        "forbidden",
        "unauthorized",
        "network",
    ];
    if HARD.iter().any(|m| s.contains(m)) {
        return false;
    }
    const MISSING: &[&str] = &[
        "nosuchkey",
        "not found",
        "does not exist",
        "matched no objects",
        "no url matched",
        "no urls matched",
    ];
    MISSING.iter().any(|m| s.contains(m))
}

impl CliTransport {
    /// Build from an `s3://` / `gs://` remote, probing for the needed CLI. For
    /// `gs://`, `gcloud storage` is preferred with a fallback to `gsutil`.
    pub fn for_remote(remote: &str) -> Result<Self> {
        Self::for_remote_with(remote, Box::new(RealRunner))
    }

    fn for_remote_with(remote: &str, runner: Box<dyn CommandRunner>) -> Result<Self> {
        let root = remote.trim_end_matches('/').to_string();
        if remote.starts_with("s3://") {
            if !runner.program_exists("aws") {
                anyhow::bail!("cache remote {remote} needs the `aws` CLI on PATH (authenticated)");
            }
            Ok(Self {
                tool: CloudTool::Aws,
                root,
                runner,
            })
        } else if remote.starts_with("gs://") {
            let tool = if runner.program_exists("gcloud") {
                CloudTool::Gcloud
            } else if runner.program_exists("gsutil") {
                CloudTool::Gsutil
            } else {
                anyhow::bail!(
                    "cache remote {remote} needs the `gcloud` or `gsutil` CLI on PATH (authenticated)"
                );
            };
            Ok(Self { tool, root, runner })
        } else {
            anyhow::bail!("CliTransport: unsupported remote {remote}");
        }
    }

    fn program(&self) -> &str {
        match self.tool {
            CloudTool::Aws => "aws",
            CloudTool::Gcloud => "gcloud",
            CloudTool::Gsutil => "gsutil",
        }
    }

    fn base_url(&self) -> String {
        format!("{}/base.json", self.root)
    }
    fn segment_url(&self, id: &str) -> String {
        format!("{}/segments/seg-{id}.json", self.root)
    }
    fn segments_prefix(&self) -> String {
        format!("{}/segments/", self.root)
    }

    fn owned(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }
    fn list_args(&self, prefix: &str) -> Vec<String> {
        match self.tool {
            CloudTool::Aws => Self::owned(&["s3", "ls", prefix]),
            CloudTool::Gcloud => Self::owned(&["storage", "ls", prefix]),
            CloudTool::Gsutil => Self::owned(&["ls", prefix]),
        }
    }
    fn read_args(&self, url: &str) -> Vec<String> {
        match self.tool {
            CloudTool::Aws => Self::owned(&["s3", "cp", url, "-"]),
            CloudTool::Gcloud => Self::owned(&["storage", "cat", url]),
            CloudTool::Gsutil => Self::owned(&["cat", url]),
        }
    }
    fn write_args(&self, url: &str) -> Vec<String> {
        match self.tool {
            CloudTool::Aws => Self::owned(&["s3", "cp", "-", url]),
            CloudTool::Gcloud => Self::owned(&["storage", "cp", "-", url]),
            CloudTool::Gsutil => Self::owned(&["cp", "-", url]),
        }
    }
    fn delete_args(&self, url: &str) -> Vec<String> {
        match self.tool {
            CloudTool::Aws => Self::owned(&["s3", "rm", url]),
            CloudTool::Gcloud => Self::owned(&["storage", "rm", url]),
            CloudTool::Gsutil => Self::owned(&["rm", url]),
        }
    }

    fn read_url(&self, url: &str) -> Result<ReadOutcome> {
        let out = self
            .runner
            .run(self.program(), &self.read_args(url), None)?;
        if out.success {
            Ok(ReadOutcome::Found(out.stdout))
        } else if looks_like_not_found(&out.stderr) {
            Ok(ReadOutcome::Missing)
        } else {
            anyhow::bail!("reading {url}: {}", out.stderr.trim())
        }
    }
    fn write_url(&self, url: &str, bytes: &[u8]) -> Result<()> {
        let out = self
            .runner
            .run(self.program(), &self.write_args(url), Some(bytes))?;
        if out.success {
            Ok(())
        } else {
            anyhow::bail!("writing {url}: {}", out.stderr.trim())
        }
    }
}

impl Transport for CliTransport {
    fn list_segment_ids(&self) -> Result<Vec<String>> {
        let prefix = self.segments_prefix();
        let out = self
            .runner
            .run(self.program(), &self.list_args(&prefix), None)?;
        if !out.success {
            // An empty prefix lists as either exit-0-empty or a not-found /
            // empty-stderr non-zero (aws `s3 ls` of an absent prefix); treat
            // both as "no segments yet". A real error carries stderr.
            let se = out.stderr.trim();
            if se.is_empty() || looks_like_not_found(se) {
                return Ok(Vec::new());
            }
            anyhow::bail!("listing {prefix}: {se}");
        }
        // Whitespace-tokenize the listing (aws `s3 ls` columns, gcloud/gsutil
        // full URLs) and keep only `seg-<id>.json` basenames — date/size/PRE
        // tokens never match the prefix filter.
        let text = String::from_utf8_lossy(&out.stdout);
        let mut ids = Vec::new();
        for tok in text.split_whitespace() {
            let name = tok.rsplit('/').next().unwrap_or(tok);
            if let Some(id) = name
                .strip_prefix("seg-")
                .and_then(|s| s.strip_suffix(".json"))
            {
                ids.push(id.to_string());
            }
        }
        Ok(ids)
    }
    fn read_segment(&self, id: &str) -> Result<Option<Vec<u8>>> {
        match self.read_url(&self.segment_url(id))? {
            ReadOutcome::Found(b) => Ok(Some(b)),
            ReadOutcome::Missing => Ok(None),
        }
    }
    fn read_base(&self) -> Result<Option<Vec<u8>>> {
        match self.read_url(&self.base_url())? {
            ReadOutcome::Found(b) => Ok(Some(b)),
            ReadOutcome::Missing => Ok(None),
        }
    }
    fn write_segment(&self, id: &str, bytes: &[u8]) -> Result<()> {
        self.write_url(&self.segment_url(id), bytes)
    }
    fn write_base(&self, bytes: &[u8]) -> Result<()> {
        self.write_url(&self.base_url(), bytes)
    }
    fn delete_segment(&self, id: &str) -> Result<()> {
        let url = self.segment_url(id);
        let out = self
            .runner
            .run(self.program(), &self.delete_args(&url), None)?;
        if out.success || looks_like_not_found(&out.stderr) {
            Ok(())
        } else {
            anyhow::bail!("deleting {url}: {}", out.stderr.trim())
        }
    }
}

#[cfg(test)]
mod tests;
