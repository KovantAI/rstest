//! GitHub Actions artifact fetch through the `gh` CLI: list one run's
//! artifacts and download one by name. `gh` owns auth (and the repo, when no
//! URL names it: `gh` resolves `{owner}/{repo}` from the checkout), so rstest
//! adds no HTTP client. Shared by `rstest replay --ci` and fleet view's `gh:`
//! source.

use std::path::Path;

use anyhow::{bail, Result};

#[cfg(test)]
pub(crate) use super::cli::CliOutput;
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

/// Run `gh api ARGS...` and return stdout's non-empty lines.
fn api_lines(runner: &dyn CommandRunner, args: &[&str], what: &str) -> Result<Vec<String>> {
    need_gh(runner)?;
    let mut all = vec!["api".to_string()];
    all.extend(args.iter().map(|a| a.to_string()));
    let out = runner.run("gh", &all, None)?;
    if !out.success {
        bail!("{what}: {}", out.stderr.trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect())
}

/// `(OWNER/REPO, default branch)` of every unarchived repo of `owner`, an
/// org or, failing that, a user.
pub(crate) fn list_repos(runner: &dyn CommandRunner, owner: &str) -> Result<Vec<(String, String)>> {
    const JQ: &str = r#".[] | select(.archived | not) | "\(.full_name)\t\(.default_branch)""#;
    let what = format!("listing the repos of {owner}");
    let lines = api_lines(
        runner,
        &[
            "--paginate",
            &format!("orgs/{owner}/repos?per_page=100"),
            "--jq",
            JQ,
        ],
        &what,
    )
    .or_else(|_| {
        api_lines(
            runner,
            &[
                "--paginate",
                &format!("users/{owner}/repos?per_page=100"),
                "--jq",
                JQ,
            ],
            &what,
        )
    })?;
    Ok(lines
        .iter()
        .filter_map(|l| l.split_once('\t'))
        .map(|(r, b)| (r.to_string(), b.to_string()))
        .collect())
}

/// `repo`'s default branch.
pub(crate) fn default_branch(runner: &dyn CommandRunner, repo: &str) -> Result<String> {
    api_lines(
        runner,
        &[&format!("repos/{repo}"), "--jq", ".default_branch"],
        &format!("reading {repo}"),
    )?
    .into_iter()
    .next()
    .ok_or_else(|| anyhow::anyhow!("reading {repo}: no default branch"))
}

/// Ids of `repo`'s newest 100 `push` runs on `branch`: the trust filter, so a
/// pull request's (or a fork's) artifacts are never read.
pub(crate) fn push_runs(
    runner: &dyn CommandRunner,
    repo: &str,
    branch: &str,
) -> Result<std::collections::HashSet<String>> {
    Ok(api_lines(
        runner,
        &[
            "-X",
            "GET",
            &format!("repos/{repo}/actions/runs"),
            "-f",
            "event=push",
            "-f",
            &format!("branch={branch}"),
            "-f",
            "per_page=100",
            "--jq",
            ".workflow_runs[].id",
        ],
        &format!("listing the runs of {repo}"),
    )?
    .into_iter()
    .collect())
}

/// One unexpired artifact of a repo, named `prefix*`.
#[derive(Debug, PartialEq)]
pub(crate) struct Artifact {
    pub name: String,
    pub run: String,
}

/// `repo`'s unexpired artifacts named `prefix*`, newest first.
/// ponytail: pages through every artifact of the repo; filter by run if a
/// busy repo makes it slow.
pub(crate) fn repo_artifacts(
    runner: &dyn CommandRunner,
    repo: &str,
    prefix: &str,
) -> Result<Vec<Artifact>> {
    let jq = format!(
        r#".artifacts[] | select(.expired | not) | select(.name | startswith("{prefix}")) | "\(.name)\t\(.workflow_run.id)""#
    );
    Ok(api_lines(
        runner,
        &[
            "--paginate",
            &format!("repos/{repo}/actions/artifacts?per_page=100"),
            "--jq",
            &jq,
        ],
        &format!("listing the artifacts of {repo}"),
    )?
    .iter()
    .filter_map(|l| l.split_once('\t'))
    .map(|(n, r)| Artifact {
        name: n.into(),
        run: r.into(),
    })
    .collect())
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
