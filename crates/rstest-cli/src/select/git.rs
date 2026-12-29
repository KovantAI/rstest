//! Git-side inputs to selection: PR/MR base detection and the changed-file /
//! changed-line diff extraction (plus the pure `git diff -U0` hunk parser).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::reporting::sink::Sink;

/// How a CI exposes the PR/MR base for the current job.
#[cfg_attr(test, derive(Debug, PartialEq))]
enum CiBase {
    /// A base branch NAME (GitHub/GitLab/Buildkite). Resolved against
    /// `origin/<name>` via merge-base - the PR fork point, not the base
    /// branch's post-fork commits.
    Branch { name: String, env: &'static str },
    /// An exact base SHA the CI already computed (GitLab's
    /// `CI_MERGE_REQUEST_DIFF_BASE_SHA` is the MR's diff base). Used
    /// directly - no merge-base call, and it survives a shallow clone.
    Sha { sha: String, env: &'static str },
}

/// Detect the PR/MR base from the CI environment, if any. Probed in a
/// fixed order; the first CI whose variable is set wins. Returns `None`
/// off-CI or outside a PR job (bare `--changed` keeps diffing vs HEAD).
fn detect_ci_base() -> Option<CiBase> {
    // GitHub Actions: pull_request jobs set the base branch name.
    if let Some(name) = nonempty("GITHUB_BASE_REF") {
        return Some(CiBase::Branch {
            name,
            env: "GITHUB_BASE_REF",
        });
    }
    // GitLab CI merge-request pipelines: prefer the exact diff-base SHA
    // GitLab already resolved (no merge-base call, shallow-clone safe),
    // falling back to the target branch name.
    if let Some(sha) = nonempty("CI_MERGE_REQUEST_DIFF_BASE_SHA") {
        return Some(CiBase::Sha {
            sha,
            env: "CI_MERGE_REQUEST_DIFF_BASE_SHA",
        });
    }
    if let Some(name) = nonempty("CI_MERGE_REQUEST_TARGET_BRANCH_NAME") {
        return Some(CiBase::Branch {
            name,
            env: "CI_MERGE_REQUEST_TARGET_BRANCH_NAME",
        });
    }
    // Buildkite: set only on PR builds; literal "false" when not a PR.
    if let Some(name) = nonempty("BUILDKITE_PULL_REQUEST_BASE_BRANCH") {
        return Some(CiBase::Branch {
            name,
            env: "BUILDKITE_PULL_REQUEST_BASE_BRANCH",
        });
    }
    None
}

/// A non-empty, non-`"false"` env var value (Buildkite writes the literal
/// `false` rather than clearing the variable off PR builds).
fn nonempty(key: &str) -> Option<String> {
    match std::env::var(key) {
        Ok(v) if !v.is_empty() && v != "false" => Some(v),
        _ => None,
    }
}

/// Run `git <args>` and return its stdout on success. A spawn failure is
/// contextualized; a non-zero exit is an error carrying the argv and git's
/// stderr. Callers wanting a bespoke hint wrap the error with `.with_context`.
pub(crate) fn git_stdout(args: &[&str]) -> Result<String> {
    git_stdout_in(Path::new("."), args)
}

/// [`git_stdout`], run with `dir` as git's working directory.
pub(crate) fn git_stdout_in(dir: &Path, args: &[&str]) -> Result<String> {
    git_bytes_in(dir, args).map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// [`git_stdout_in`] as raw bytes, for content that must not be lossily
/// decoded (file blobs that get hashed).
pub(crate) fn git_bytes_in(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .with_context(|| format!("running git {}", args.join(" ")))?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

/// The git work tree's top directory containing `dir`, or `None` outside git.
pub fn git_toplevel(dir: &Path) -> Option<PathBuf> {
    let out = git_stdout_in(dir, &["rev-parse", "--show-toplevel"]).ok()?;
    Some(PathBuf::from(out.trim()))
}

/// Resolve the `--changed` base rev, PR-aware. Bare `--changed` diffs vs HEAD,
/// which silently skips everything on a CI PR checkout; auto-target the merge-base
/// with the detected PR base. An unresolvable base is an error, not a HEAD fallback.
/// `flag` is the one that asked, for the messages.
pub fn resolve_base_rev(flag: &str, rev: &str, sink: &mut Sink) -> Result<String> {
    if rev != "HEAD" {
        return Ok(rev.to_string());
    }
    let (target, env) = match detect_ci_base() {
        // A CI-provided exact SHA is used verbatim; verify it's present so
        // a shallow clone fails loudly rather than skipping the whole suite.
        Some(CiBase::Sha { sha, env }) => {
            git_stdout(&[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{sha}^{{commit}}"),
            ])
            .with_context(|| {
                format!(
                    "{flag}: {env} is '{sha}' but that commit is not in the local \
                         clone — fetch it first (`git fetch origin {sha}`, or check out with \
                         full history)"
                )
            })?;
            sink.warn(&format!(
                "rstest: {flag} auto-targets MR base {} ({env})",
                &sha[..sha.len().min(12)]
            ));
            return Ok(sha);
        }
        Some(CiBase::Branch { name, env }) => (name, env),
        None => return Ok(rev.to_string()),
    };
    let remote = format!("origin/{target}");
    let sha = git_stdout(&["merge-base", &remote, "HEAD"]).with_context(|| {
        format!(
            "{flag}: {env} is '{target}' but `git merge-base {remote} HEAD` \
             failed — fetch the base branch first (actions/checkout: `fetch-depth: 0`, \
             or `git fetch origin {target}`)"
        )
    })?;
    let sha = sha.trim().to_string();
    sink.warn(&format!(
        "rstest: {flag} auto-targets PR base {remote} (merge-base {})",
        &sha[..sha.len().min(12)]
    ));
    Ok(sha)
}

/// The commit `rev` names, checked to exist in this clone.
pub(crate) fn commit_sha(rev: &str) -> Result<String> {
    git_stdout(&["rev-parse", "--verify", &format!("{rev}^{{commit}}")])
        .map(|sha| sha.trim().to_string())
}

/// The content at commit `sha` of the file `rel` (relative to `dir`), or
/// `None` when that commit does not have it.
pub(crate) fn file_at(dir: &Path, sha: &str, rel: &str) -> Option<String> {
    git_stdout_in(dir, &["show", &format!("{sha}:./{rel}")]).ok()
}

/// `git diff <flags> <base>` argv with the output pinned against user config:
/// an external diff tool, forced color or `diff.mnemonicPrefix` /
/// `diff.noprefix` would otherwise change what the parsers below read.
fn diff_args<'a>(flags: &[&'a str], base: &'a str) -> Vec<&'a str> {
    let pin = [
        "--no-ext-diff",
        "--no-color",
        "--src-prefix=a/",
        "--dst-prefix=b/",
    ];
    [&["diff"], flags, &pin, &[base]].concat()
}

/// The changed files under `dir` (the project rootdir, or a monorepo root),
/// as paths relative to it. Git runs IN `dir`, so the result is independent
/// of the directory rstest was started from.
pub fn changed_files_from_git(dir: &Path, rev: Option<&str>) -> Result<Vec<PathBuf>> {
    let mut files = BTreeSet::new();
    let diff_base = rev.unwrap_or("HEAD");
    // --relative: paths relative to `dir` and limited to its subtree - a
    // project below the git toplevel (a monorepo project child) must see
    // ITS files, not repo-rooted paths. --no-renames: a rename lists both
    // sides, so the old path's importers are still selected.
    let out = git_stdout_in(
        dir,
        &diff_args(&["--name-only", "--no-renames", "--relative"], diff_base),
    )?;
    for line in out.lines() {
        files.insert(PathBuf::from(line));
    }
    // Untracked files are changes too (ls-files is dir-relative by default).
    files.extend(untracked_files(dir)?);
    // Runner artifacts churn on every run and must not defeat selection
    // (users usually gitignore them, but don't rely on it).
    Ok(files
        .into_iter()
        .filter(|f| is_selectable_path(f))
        .collect())
}

/// A changed path that must not defeat selection: runner artifacts
/// (coverage data, caches) churn every run and are never test inputs.
fn is_selectable_path(f: &Path) -> bool {
    !f.components().any(|c| {
        matches!(
            c.as_os_str().to_str().unwrap_or(""),
            ".pytest_cache" | ".rstest_cache" | "__pycache__" | "htmlcov" | ".git"
        )
    }) && !f
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with(".coverage") || n == "coverage.xml")
}

/// An untracked tool artifact no stock `.gitignore` lists; left over, it
/// would stamp every run `-dirty` (see [`crate::incremental::checkout_dirty`]).
/// Untracked only: a project may commit one (a `.benchmarks/` baseline), and
/// an edit to that is a real change. The tool cache dirs match at any depth
/// (nobody keeps test data in a `.mypy_cache`); a coverage report only at the
/// top of `dir`, where the tool writes it, since `tests/data/coverage.json`
/// may be a fixture.
// ponytail: a monorepo project's own `pkg/coverage.json` still dirties the
// whole-checkout stamp; anchor to the project rootdir too if that bites.
fn is_untracked_artifact(f: &Path) -> bool {
    f.components().any(|c| {
        matches!(
            c.as_os_str().to_str().unwrap_or(""),
            ".hypothesis" | ".benchmarks" | ".mypy_cache" | ".ruff_cache"
        )
    }) || f
        .to_str()
        .is_some_and(|n| matches!(n, "coverage.json" | "coverage.lcov"))
}

/// `git ls-files --others` in `dir`, tool artifacts left out.
fn untracked_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let out = git_stdout_in(dir, &["ls-files", "--others", "--exclude-standard"])?;
    Ok(out
        .lines()
        .map(PathBuf::from)
        .filter(|f| !is_untracked_artifact(f))
        .collect())
}

/// What changed in one file, from `git diff -U0`. The coverage index is keyed by
/// pre-change (old-side) line numbers, so `old_ranges` holds old-side spans of
/// modified/deleted lines; `has_new_code` flags code the index can't vouch for.
#[derive(Debug, Default, PartialEq)]
pub struct FileChange {
    pub old_ranges: Vec<(u32, u32)>,
    pub has_new_code: bool,
}

pub type ChangedLines = BTreeMap<PathBuf, FileChange>;

/// The changed lines of every changed file under `dir` (the project rootdir),
/// keyed by path relative to it, like [`changed_files_from_git`].
pub fn changed_line_ranges(dir: &Path, rev: Option<&str>) -> Result<ChangedLines> {
    let diff_base = rev.unwrap_or("HEAD");
    // -U0: zero context lines, so every hunk's new-side range is exactly
    // the changed lines. --relative: paths relative to `dir` and limited to
    // it, matching changed_files_from_git.
    // --no-renames: a renamed file is its old path deleted plus its new path
    // added, so the old path reaches its importers and the new one is new code.
    let out = git_stdout_in(
        dir,
        &diff_args(&["-U0", "--no-renames", "--relative"], diff_base),
    )?;
    let mut map: ChangedLines = parse_diff_hunks(&out)
        .into_iter()
        .map(|(path, change)| (PathBuf::from(path), change))
        .collect();
    // `git diff -U0` emits no hunks for files without a line-diff (deletions,
    // renames, binary, mode-only), which still affect selection. Union the
    // authoritative `--name-only` set; hunk-parsed keys win, the rest fall back.
    let out = git_stdout_in(
        dir,
        &diff_args(&["--name-only", "--no-renames", "--relative"], diff_base),
    )?;
    for line in out.lines() {
        map.entry(PathBuf::from(line)).or_insert(FileChange {
            old_ranges: Vec::new(),
            has_new_code: true,
        });
    }
    // Untracked files are all-new code with no old-side lines: mark
    // has_new_code so the caller falls back to import-graph for them.
    for f in untracked_files(dir)? {
        map.entry(f).or_insert(FileChange {
            old_ranges: Vec::new(),
            has_new_code: true,
        });
    }
    map.retain(|f, _| is_selectable_path(f));
    Ok(map)
}

/// Parse `git diff -U0` output into (new-side path, FileChange). `/dev/null`
/// targets (deleted files) are dropped. Pure function over the diff text so it
/// is unit-testable.
fn parse_diff_hunks(diff: &str) -> Vec<(String, FileChange)> {
    let mut out: Vec<(String, FileChange)> = Vec::new();
    let mut cur: Option<(String, FileChange)> = None;
    // Only the header block before a file's first hunk names a file: under -U0 a
    // body line starting "++ " shows as "+++ " and must not be read as a header.
    // `diff --git` opens the header; `@@` sets `in_hunk`, only `diff --git` clears it.
    let mut in_hunk = false;
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            in_hunk = false;
        } else if !in_hunk {
            if let Some(rest) = line.strip_prefix("+++ ") {
                if let Some(c) = cur.take() {
                    out.push(c);
                }
                // `+++ b/path` (or `+++ /dev/null` for a deleted file).
                let path = rest.strip_prefix("b/").unwrap_or(rest);
                cur = (path != "/dev/null").then(|| (path.to_string(), FileChange::default()));
                continue;
            }
        }
        // A bare `@@` only ever starts a real hunk header - content lines are
        // prefixed with +/-/space, so this never collides with source.
        if line.starts_with("@@") {
            in_hunk = true;
            if let Some((_, change)) = cur.as_mut() {
                match parse_hunk_old_range(line) {
                    // Modified/deleted lines existed pre-change: look them up.
                    Some(Some(range)) => change.old_ranges.push(range),
                    // Pure insertion (`-a,0`): brand-new code, no old lines.
                    Some(None) => change.has_new_code = true,
                    None => {} // unparseable header - ignore
                }
            }
        }
    }
    if let Some(c) = cur.take() {
        out.push(c);
    }
    // Keep files that either touched old lines or added new code.
    out.into_iter()
        .filter(|(_, c)| !c.old_ranges.is_empty() || c.has_new_code)
        .collect()
}

/// From an `@@ -a,b +c,d @@` hunk header, the OLD-side `(start, end)` inclusive
/// range. `Some(Some(range))` = lines changed/removed; `Some(None)` = `-a,0` pure
/// insertion (no old lines); `None` = the header didn't parse.
fn parse_hunk_old_range(hunk: &str) -> Option<Option<(u32, u32)>> {
    // token after "@@": "-a" or "-a,b"
    let minus = hunk
        .split_whitespace()
        .nth(1)
        .filter(|t| t.starts_with('-'))?;
    let mut nums = minus.trim_start_matches('-').split(',');
    let start: u32 = nums.next()?.parse().ok()?;
    let count: u32 = match nums.next() {
        Some(c) => c.parse().ok()?,
        None => 1,
    };
    if count == 0 {
        return Some(None); // pure insertion at this point - no old-side lines
    }
    Some(Some((start, start + count - 1)))
}

/// Per-file NEW-side added/modified line numbers from `git diff -U0 <base>` —
/// the lines a diff-coverage gate checks for test coverage. cwd-relative paths
/// (git `--relative`) so they align with the coverage data's file keys.
pub fn changed_new_lines(rev: Option<&str>) -> Result<BTreeMap<PathBuf, Vec<u32>>> {
    let diff_base = rev.unwrap_or("HEAD");
    let out = git_stdout(&diff_args(&["-U0", "--relative"], diff_base))
        .with_context(|| format!("git diff -U0 {diff_base} failed (is this a git repository?)"))?;
    let mut map: BTreeMap<PathBuf, Vec<u32>> = BTreeMap::new();
    let mut cur: Option<PathBuf> = None;
    let mut in_hunk = false;
    for line in out.lines() {
        if line.starts_with("diff --git ") {
            in_hunk = false;
        } else if !in_hunk {
            if let Some(rest) = line.strip_prefix("+++ ") {
                let path = rest.strip_prefix("b/").unwrap_or(rest);
                cur = (path != "/dev/null").then(|| PathBuf::from(path));
                continue;
            }
        }
        if line.starts_with("@@") {
            in_hunk = true;
            if let (Some(p), Some((start, count))) = (cur.as_ref(), parse_hunk_new_range(line)) {
                let e = map.entry(p.clone()).or_default();
                e.extend(start..start + count);
            }
        }
    }
    Ok(map)
}

/// NEW-side `(start, count)` from `@@ -a,b +c,d @@`; `None` for a pure deletion
/// (`+c,0`, no new lines) or an unparseable header.
fn parse_hunk_new_range(hunk: &str) -> Option<(u32, u32)> {
    let plus = hunk.split_whitespace().find(|t| t.starts_with('+'))?;
    let mut nums = plus.trim_start_matches('+').split(',');
    let start: u32 = nums.next()?.parse().ok()?;
    let count: u32 = match nums.next() {
        Some(c) => c.parse().ok()?,
        None => 1,
    };
    (count > 0).then_some((start, count))
}

/// A commit in a suspect range (`git log <good>..<bad>`).
#[derive(serde::Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub(crate) struct SuspectCommit {
    /// Abbreviated commit hash.
    pub(crate) sha: String,
    /// Author name.
    pub(crate) author: String,
    /// First line of the commit message.
    pub(crate) subject: String,
}

/// A history commit without its `-dirty` marker: the sha git knows.
pub(crate) fn bare_sha(c: &str) -> &str {
    c.strip_suffix("-dirty").unwrap_or(c)
}

/// The commits that could have broken the test: `git log last..first`.
/// `None` when git fails (not a checkout, or a commit this clone lacks).
/// A `-dirty` marker is dropped: git only knows the bare sha.
pub(crate) fn suspects(
    last: &str,
    first: &str,
    git: impl Fn(&[&str]) -> Result<String>,
) -> Option<Vec<SuspectCommit>> {
    let range = format!("{}..{}", bare_sha(last), bare_sha(first));
    let out = git(&["log", "--format=%h%x1f%an%x1f%s", &range]).ok()?;
    Some(
        out.lines()
            .filter_map(|l| {
                let mut f = l.splitn(3, '\x1f');
                Some(SuspectCommit {
                    sha: f.next()?.to_string(),
                    author: f.next()?.to_string(),
                    subject: f.next()?.to_string(),
                })
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests;
