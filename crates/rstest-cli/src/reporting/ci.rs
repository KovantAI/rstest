//! CI-native failure/flaky annotations: GitHub Actions `::error`/`::warning`
//! workflow commands, Azure `##vso[task.logissue]` commands, and Buildkite
//! flaky annotations, emitted from an aggregate Run at end-of-run.

use std::path::{Path, PathBuf};

use super::report;
use super::sink::Sink;

/// The `RSTEST_MONO_PROJECT` prefix (root-relative project path), set by the
/// monorepo parent so child annotations resolve from the repo root, not cwd.
fn mono_prefix() -> Option<String> {
    std::env::var("RSTEST_MONO_PROJECT")
        .ok()
        .filter(|p| !p.is_empty())
}

/// ` [py3.12]` when this run is one cell of a `--python` list (the parent
/// sets `RSTEST_MATRIX_LABEL`), so the same test failing on two interpreters
/// gives two annotations that tell them apart.
fn matrix_tag() -> String {
    std::env::var("RSTEST_MATRIX_LABEL")
        .ok()
        .filter(|l| !l.is_empty())
        .map(|l| format!(" [{l}]"))
        .unwrap_or_default()
}

/// The repo root CI resolves annotation paths from: `GITHUB_WORKSPACE`
/// (GitHub Actions) or `BUILD_SOURCESDIRECTORY` (Azure Pipelines) when it
/// contains `rootdir`, else the nearest ancestor of `rootdir` holding a `.git`
/// (the git toplevel), else `None`.
fn repo_root(rootdir: &Path) -> Option<PathBuf> {
    for var in ["GITHUB_WORKSPACE", "BUILD_SOURCESDIRECTORY"] {
        if let Some(ws) = std::env::var_os(var).filter(|v| !v.is_empty()) {
            let ws = PathBuf::from(ws);
            if crate::cache::relative_to(rootdir, &ws).is_some() {
                return Some(ws);
            }
        }
    }
    let canon = rootdir
        .canonicalize()
        .unwrap_or_else(|_| rootdir.to_path_buf());
    canon
        .ancestors()
        .find(|d| d.join(".git").exists())
        .map(Path::to_path_buf)
}

/// `rootdir`'s path below `repo` as a `/`-joined prefix; `None` when they are
/// the same directory or `rootdir` lies outside `repo`.
fn repo_prefix(rootdir: &Path, repo: &Path) -> Option<String> {
    let rel = crate::cache::relative_to(rootdir, repo)?;
    let parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// The prefix that turns a rootdir-relative nodeid path into a repo-relative
/// one. Nodeids hang off pytest's rootdir, but CI resolves annotation files
/// from the repo root, so a project in a subdirectory (`working-directory:`,
/// a monorepo child) needs its path below the repo root prepended. When the
/// repo root is known, that path is computed directly; it already covers a
/// monorepo child, so the `RSTEST_MONO_PROJECT` prefix is not added on top.
/// Otherwise the monorepo prefix (if any) applies, as before.
fn annotation_prefix() -> Option<String> {
    let rootdir = crate::cache::rootdir()
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok());
    if let Some(rootdir) = rootdir {
        if let Some(repo) = repo_root(&rootdir) {
            return repo_prefix(&rootdir, &repo);
        }
    }
    mono_prefix()
}

/// The source file of a nodeid (everything before `::`), prefixed with the
/// project's repo-relative path when present.
fn source_path(nodeid: &str, prefix: &Option<String>) -> String {
    let rel = crate::text::nodeid_file(nodeid);
    match prefix {
        Some(p) => format!("{p}/{rel}"),
        None => rel.to_string(),
    }
}

/// Plural suffix for a rerun count.
fn plural(n: u32) -> &'static str {
    if n > 1 {
        "s"
    } else {
        ""
    }
}

/// A CI backend's per-annotation line format. The failed/flaky iteration is
/// identical across backends (GitHub, Azure) — only the wire format differs —
/// so it lives once in [`print_annotations`] and each backend supplies just the
/// two line formatters. `file` is the already-prefixed source path; the backend
/// applies its own escaping. `lineno` is pytest's 0-based line (add 1 for the
/// 1-based CI convention).
trait Annotator {
    /// One error/issue line for a failed test; `msg` is its failure text
    /// (already defaulted to "test failed").
    fn error_line(&self, nodeid: &str, file: &str, lineno: Option<u64>, msg: &str) -> String;
    /// One warning line for a quarantined failure (`--quarantine`): the run
    /// stays green, so a red error annotation would contradict it, but the
    /// failure is still worth surfacing on the PR.
    fn quarantined_line(&self, nodeid: &str, file: &str, lineno: Option<u64>, msg: &str) -> String;
    /// One warning line for a flaky-passed test (green only after `attempts`).
    fn warning_line(&self, nodeid: &str, file: &str, lineno: Option<u64>, attempts: u32) -> String;
}

/// Drive an [`Annotator`] over a finished run: an error line per collection
/// error, then per failed test (a warning when it is quarantined), then a
/// warning line per flaky-passed test.
/// `prefix` (see [`annotation_prefix`]) turns rootdir-relative paths into
/// repo-relative ones.
fn print_annotations(
    sink: &mut Sink,
    run: &report::Run,
    a: &dyn Annotator,
    prefix: &Option<String>,
    tag: &str,
) {
    let prefix = prefix.clone();
    // A module that failed to import has no test entries, so without its own
    // line the CI system would never see it (the run exits 2, but nothing
    // points at the broken file). Synthetic `<...>` paths name no file.
    for (path, longrepr) in run.collect_errors() {
        let file = if path.starts_with('<') {
            String::new()
        } else {
            source_path(path, &prefix)
        };
        let title = format!("{path} (collection error){tag}");
        let msg = if longrepr.trim().is_empty() {
            "collection error"
        } else {
            longrepr.as_str()
        };
        sink.out_line(&a.error_line(&title, &file, None, msg));
    }
    // Failures sharing a cause get ONE annotation, on the project frame they
    // share: a broken dependency failing 38 tests would otherwise flood the
    // PR (and GitHub shows only the first few error annotations per step).
    let groups = run.failure_groups();
    let mut grouped = std::collections::HashSet::new();
    for g in &groups {
        let (file, lineno) = match g.at.as_deref().and_then(|at| at.rsplit_once(':')) {
            Some((path, line)) => (
                source_path(path, &prefix),
                line.parse::<u64>().ok().map(|l| l.saturating_sub(1)),
            ),
            None => (String::new(), None),
        };
        let cause = if g.message.is_empty() {
            g.exception.clone()
        } else {
            format!("{}: {}", g.exception, g.message)
        };
        let example = &g.nodeids[0];
        let traceback = run
            .tests()
            .get(example)
            .and_then(|e| e.longrepr.as_deref())
            .unwrap_or("");
        let msg = format!(
            "{} tests failed with the same cause: {cause}\n\n{}\n\nExample ({example}):\n{traceback}",
            g.count,
            g.nodeids.join("\n")
        );
        // Azure's single-line form is `<title>: <exception line>`, and the
        // exception line comes from the example's traceback, so the title
        // must not repeat it.
        let title = format!("{} tests, one cause{tag}", g.count);
        sink.out_line(&a.error_line(&title, &file, lineno, &msg));
        grouped.extend(g.nodeids.iter().cloned());
    }
    for (nodeid, entry) in run.tests() {
        if !entry.any_phase_failed() || grouped.contains(nodeid) {
            continue;
        }
        let file = source_path(nodeid, &prefix);
        let msg = entry.longrepr.as_deref().unwrap_or("test failed");
        let title = format!("{nodeid}{tag}");
        let line = if entry.quarantined {
            a.quarantined_line(&title, &file, entry.lineno, msg)
        } else {
            a.error_line(&title, &file, entry.lineno, msg)
        };
        sink.out_line(&line);
    }
    // Flaky-passed tests (green only after reruns) surface as warnings: the run
    // is green, but the flake is visible on the PR without opening the junit/log.
    for (nodeid, attempts) in &run.flaky {
        let Some(entry) = run.tests().get(nodeid) else {
            continue;
        };
        let file = source_path(nodeid, &prefix);
        let title = format!("{nodeid}{tag}");
        sink.out_line(&a.warning_line(&title, &file, entry.lineno, *attempts));
    }
}

/// GitHub Actions workflow commands: `::error file=,title=,line=::msg`.
struct Github;

impl Github {
    /// The shared `file=,title=[,line=]` property list for both error and
    /// warning lines.
    fn props(nodeid: &str, file: &str, lineno: Option<u64>) -> String {
        // A synthetic collector (`<...>`) names no file: omit `file=` so the
        // annotation lands on the run summary instead of a bogus path.
        let mut props = if file.is_empty() {
            format!("title={}", gh_prop(nodeid))
        } else {
            format!("file={},title={}", gh_prop(file), gh_prop(nodeid))
        };
        if let Some(l) = lineno {
            props.push_str(&format!(",line={}", l + 1));
        }
        props
    }
}

impl Annotator for Github {
    fn error_line(&self, nodeid: &str, file: &str, lineno: Option<u64>, msg: &str) -> String {
        format!(
            "::error {}::{}",
            Self::props(nodeid, file, lineno),
            gh_data(msg)
        )
    }

    fn quarantined_line(&self, nodeid: &str, file: &str, lineno: Option<u64>, msg: &str) -> String {
        format!(
            "::warning {}::quarantined (non-fatal): {}",
            Self::props(nodeid, file, lineno),
            gh_data(msg)
        )
    }

    fn warning_line(&self, nodeid: &str, file: &str, lineno: Option<u64>, attempts: u32) -> String {
        format!(
            "::warning {}::flaky: passed only after {attempts} rerun{}",
            Self::props(nodeid, file, lineno),
            plural(attempts)
        )
    }
}

/// Azure Pipelines logging commands: `##vso[task.logissue type=;sourcepath=;
/// linenumber=]nodeid: msg`, rendered as inline PR issues (same mapping as
/// GitHub). The message is the exception line (see [`exception_line`]), not
/// the first traceback line.
struct Azure;

impl Azure {
    /// The `type=<kind>;sourcepath=[;linenumber=]` property list.
    fn props(kind: &str, file: &str, lineno: Option<u64>) -> String {
        let mut props = format!("type={kind}");
        if !file.is_empty() {
            props.push_str(&format!(";sourcepath={}", az_prop(file)));
        }
        if let Some(l) = lineno {
            props.push_str(&format!(";linenumber={}", l + 1));
        }
        props
    }
}

impl Annotator for Azure {
    fn error_line(&self, nodeid: &str, file: &str, lineno: Option<u64>, msg: &str) -> String {
        format!(
            "##vso[task.logissue {}]{nodeid}: {}",
            Self::props("error", file, lineno),
            az_line(&exception_line(msg))
        )
    }

    fn quarantined_line(&self, nodeid: &str, file: &str, lineno: Option<u64>, msg: &str) -> String {
        format!(
            "##vso[task.logissue {}]{nodeid}: quarantined (non-fatal): {}",
            Self::props("warning", file, lineno),
            az_line(&exception_line(msg))
        )
    }

    fn warning_line(&self, nodeid: &str, file: &str, lineno: Option<u64>, attempts: u32) -> String {
        format!(
            "##vso[task.logissue {}]{nodeid}: flaky, passed only after {attempts} rerun{}",
            Self::props("warning", file, lineno),
            plural(attempts)
        )
    }
}

pub(crate) fn print_github_annotations(sink: &mut Sink, run: &report::Run) {
    print_annotations(sink, run, &Github, &annotation_prefix(), &matrix_tag());
}

pub(crate) fn print_azure_annotations(sink: &mut Sink, run: &report::Run) {
    print_annotations(sink, run, &Azure, &annotation_prefix(), &matrix_tag());
}

/// Azure logissue property value: `;` and `]` would end the property list /
/// command, newlines would split the log line.
fn az_prop(s: &str) -> String {
    az_line(s).replace(';', "%3B").replace(']', "%5D")
}

/// Collapse to the first line for a single-line Azure log message.
fn az_line(s: &str) -> String {
    s.lines().next().unwrap_or("").trim().to_string()
}

/// The exception line of a rendered pytest traceback: the first line of the
/// last run of `E ` lines (pytest's crash block, e.g. `AssertionError: x
/// mismatch` above `assert 1 == 2`), with the `E` marker stripped. A repr
/// without `E ` lines (`--tb=line`, a plain message) falls back to its first
/// non-empty line, then to "test failed".
fn exception_line(text: &str) -> String {
    let is_e = |l: &str| l == "E" || l.starts_with("E ");
    let lines: Vec<&str> = text.lines().collect();
    if let Some(last) = lines.iter().rposition(|l| is_e(l)) {
        let first = lines[..=last]
            .iter()
            .rposition(|l| !is_e(l))
            .map_or(0, |i| i + 1);
        let line = lines[first][1..].trim();
        if !line.is_empty() {
            return line.to_string();
        }
    }
    lines
        .iter()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
        .unwrap_or("test failed")
        .to_string()
}

/// Buildkite: surface flaky-passed tests as a `warning` annotation on the
/// build page, best-effort (a missing/failing `buildkite-agent` must not fail
/// the run). No-op off Buildkite or when nothing flaked.
pub(crate) fn buildkite_flaky_annotate(sink: &mut Sink, run: &report::Run) {
    if run.flaky.is_empty()
        || std::env::var("BUILDKITE")
            .ok()
            .filter(|v| !v.is_empty())
            .is_none()
    {
        return;
    }
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut md = String::from("**Flaky tests** (passed only after reruns):\n\n");
    for (nodeid, attempts) in &run.flaky {
        md.push_str(&format!(
            "- `{nodeid}` — {attempts} rerun{}\n",
            plural(*attempts)
        ));
    }
    let child = Command::new("buildkite-agent")
        .args([
            "annotate",
            "--style",
            "warning",
            "--context",
            "rstest-flaky",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            sink.warn(&format!(
                "rstest: skipping Buildkite flaky annotation (buildkite-agent: {e})"
            ));
            return;
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(md.as_bytes());
    }
    if let Err(e) = child.wait() {
        sink.warn(&format!("rstest: buildkite-agent annotate failed: {e}"));
    }
}

/// Escape a GitHub workflow-command message (the part after `::`).
fn gh_data(s: &str) -> String {
    s.replace('%', "%25")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}

/// Escape a workflow-command property value (stricter: `:` and `,` too).
fn gh_prop(s: &str) -> String {
    gh_data(s).replace(':', "%3A").replace(',', "%2C")
}

#[cfg(test)]
mod tests;
