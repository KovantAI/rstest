//! GitHub Actions artifact fetch through the `gh` CLI: list one run's
//! artifacts and download one by name. `gh` owns auth (and the repo, when no
//! URL names it: `gh` resolves `{owner}/{repo}` from the checkout), so rstest
//! adds no HTTP client. Shared by `rstest replay --ci` and fleet view's `gh:`
//! source.

use std::path::Path;

use anyhow::{bail, Result};

pub(crate) use super::cli::{CommandRunner, RealRunner};

/// One workflow run: its id and, when given as a URL, the `OWNER/REPO` it
/// belongs to (else `gh` picks the checkout's repo).
#[derive(Debug, PartialEq)]
pub(crate) struct Run {
    pub repo: Option<String>,
    pub id: String,
}

/// Parse a run id (`123`) or a run URL
/// (`https://github.com/o/r/actions/runs/123`, with any `/job/..`,
/// `/attempts/..` tail or query).
pub(crate) fn parse_run(s: &str) -> Result<Run> {
    let s = s.trim();
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(Run {
            repo: None,
            id: s.into(),
        });
    }
    let path = s
        .strip_prefix("https://github.com/")
        .or_else(|| s.strip_prefix("http://github.com/"))
        .or_else(|| s.strip_prefix("github.com/"));
    let parts: Vec<&str> = path
        .map(|p| p.split(['?', '#']).next().unwrap_or(p).split('/').collect())
        .unwrap_or_default();
    match parts.as_slice() {
        [owner, repo, "actions", "runs", id, ..]
            if !owner.is_empty()
                && !repo.is_empty()
                && !id.is_empty()
                && id.bytes().all(|b| b.is_ascii_digit()) =>
        {
            Ok(Run {
                repo: Some(format!("{owner}/{repo}")),
                id: (*id).into(),
            })
        }
        _ => bail!(
            "{s:?} is not a GitHub Actions run: pass the run id (from inside the repo's \
             checkout) or its URL, https://github.com/OWNER/REPO/actions/runs/ID"
        ),
    }
}

/// Names of the run's unexpired artifacts.
pub(crate) fn list_artifacts(runner: &dyn CommandRunner, run: &Run) -> Result<Vec<String>> {
    need_gh(runner)?;
    let repo = run.repo.as_deref().unwrap_or("{owner}/{repo}");
    let args = vec![
        "api".into(),
        "--paginate".into(),
        format!("repos/{repo}/actions/runs/{}/artifacts", run.id),
        "--jq".into(),
        ".artifacts[] | select(.expired | not) | .name".into(),
    ];
    let out = runner.run("gh", &args, None)?;
    if !out.success {
        bail!(
            "listing the artifacts of run {}: {}",
            run.id,
            out.stderr.trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect())
}

/// Download artifact `name` of `run`, unpacked into `dest` (created; files
/// already there are replaced: `gh` refuses to overwrite them).
pub(crate) fn download_artifact(
    runner: &dyn CommandRunner,
    run: &Run,
    name: &str,
    dest: &Path,
) -> Result<()> {
    need_gh(runner)?;
    let _ = std::fs::remove_dir_all(dest);
    let mut args = vec![
        "run".into(),
        "download".into(),
        run.id.clone(),
        "-n".into(),
        name.into(),
        "-D".into(),
        dest.to_string_lossy().into_owned(),
    ];
    if let Some(repo) = &run.repo {
        args.extend(["-R".into(), repo.clone()]);
    }
    let out = runner.run("gh", &args, None)?;
    if !out.success {
        bail!(
            "downloading artifact {name} of run {}: {}",
            run.id,
            out.stderr.trim()
        );
    }
    Ok(())
}

fn need_gh(runner: &dyn CommandRunner) -> Result<()> {
    if runner.program_exists("gh") {
        Ok(())
    } else {
        bail!(
            "fetching from GitHub Actions needs the `gh` CLI on PATH, logged in (`gh auth login`)"
        )
    }
}

#[cfg(test)]
pub(crate) mod tests;
