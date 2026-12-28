//! GitLab CI job-artifact fetch through the `glab` CLI, for fleet view's
//! `gl:` source: a group's projects, their default-branch push pipelines'
//! artifact archives, and the segments inside one. `glab` owns auth and the
//! host (`GITLAB_HOST` for a self-managed instance).

use std::io::Read as _;
use std::path::Path;

use anyhow::{bail, Context as _, Result};
use serde_json::Value;

use super::cli::CommandRunner;
use super::gh::Artifact;

/// Percent-encode one path segment or query value (`group/project` is a
/// single segment to GitLab's API).
fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Run `glab api ARGS...` and return its raw stdout.
fn api(runner: &dyn CommandRunner, args: &[&str], what: &str) -> Result<Vec<u8>> {
    let mut all = vec!["api".to_string()];
    all.extend(args.iter().map(|a| a.to_string()));
    let out = runner.run("glab", &all, None)?;
    if !out.success {
        bail!("{what}: {}", out.stderr.trim());
    }
    Ok(out.stdout)
}

/// Every item of a paginated listing. `glab` prints one JSON array per page,
/// back to back.
fn api_items(runner: &dyn CommandRunner, path: &str, what: &str) -> Result<Vec<Value>> {
    let raw = api(runner, &["--paginate", path], what)?;
    let mut items = Vec::new();
    for page in serde_json::Deserializer::from_slice(&raw).into_iter::<Vec<Value>>() {
        items.extend(page.with_context(|| format!("{what}: unexpected `glab api` output"))?);
    }
    Ok(items)
}

/// `(path, default branch)` of what `target` names: the project itself, else
/// every unarchived project of the group (subgroups included) or, for a
/// single name, the user. Projects without a repository or with CI/CD off are
/// left out of a listing.
pub(crate) fn list_projects(
    runner: &dyn CommandRunner,
    target: &str,
) -> Result<Vec<(String, String)>> {
    // Groups nest, so `a/b` may be a project or a subgroup: ask.
    let nested = target.contains('/');
    if nested {
        let what = format!("reading {target}");
        if let Ok(raw) = api(runner, &[&format!("projects/{}", enc(target))], &what) {
            let p: Value = serde_json::from_slice(&raw)
                .with_context(|| format!("{what}: unexpected `glab api` output"))?;
            let branch = p["default_branch"]
                .as_str()
                .with_context(|| format!("{what}: no default branch"))?;
            return Ok(vec![(target.to_string(), branch.to_string())]);
        }
    }
    let what = format!("listing the projects of {target}");
    let id = enc(target);
    let group = api_items(
        runner,
        &format!(
            "groups/{id}/projects?include_subgroups=true&with_shared=false&archived=false&per_page=100"
        ),
        &what,
    );
    let items = if nested {
        group?
    } else {
        group.or_else(|_| {
            api_items(
                runner,
                &format!("users/{id}/projects?archived=false&per_page=100"),
                &what,
            )
        })?
    };
    Ok(items
        .iter()
        .filter(|p| p["builds_access_level"] != "disabled")
        .filter_map(|p| {
            Some((
                p["path_with_namespace"].as_str()?.to_string(),
                p["default_branch"].as_str()?.to_string(),
            ))
        })
        .collect())
}

/// The downloadable artifact archives named `prefix*` of `project`'s newest
/// `n` `push` pipelines on `branch`, newest first; `run` is the job id. Merge
/// request, fork and tag pipelines are never read.
/// ponytail: one call per pipeline, so a pipeline that uploaded nothing still
/// uses up one of the `n`; page further back if path-filtered jobs need it.
pub(crate) fn push_artifacts(
    runner: &dyn CommandRunner,
    project: &str,
    branch: &str,
    prefix: &str,
    n: usize,
) -> Result<Vec<Artifact>> {
    let id = enc(project);
    let what = format!("listing the pipelines of {project}");
    let raw = api(
        runner,
        &[&format!(
            "projects/{id}/pipelines?source=push&ref={}&per_page={n}",
            enc(branch)
        )],
        &what,
    )?;
    let pipelines: Vec<Value> = serde_json::from_slice(&raw)
        .with_context(|| format!("{what}: unexpected `glab api` output"))?;
    let mut arts = Vec::new();
    for pid in pipelines.iter().filter_map(|p| p["id"].as_u64()) {
        let jobs = api_items(
            runner,
            &format!("projects/{id}/pipelines/{pid}/jobs?per_page=100"),
            &format!("listing the jobs of {project} pipeline {pid}"),
        )?;
        arts.extend(jobs.iter().filter_map(|j| {
            // `ref=` also matches a tag named like the branch. The
            // `artifacts_file` key is there only while it is downloadable.
            let name = j["artifacts_file"]["filename"].as_str()?;
            (j["tag"] != true && name.starts_with(prefix)).then_some(())?;
            Some(Artifact {
                name: name.to_string(),
                run: j["id"].as_u64()?.to_string(),
            })
        }));
    }
    Ok(arts)
}

/// Download job `art.run`'s artifact archive and write the segments in it
/// (`seg-*.json`, at any depth) flat into `dest`.
pub(crate) fn download_segments(
    runner: &dyn CommandRunner,
    project: &str,
    art: &Artifact,
    dest: &Path,
) -> Result<()> {
    let what = format!("downloading artifact {} of job {}", art.name, art.run);
    let path = format!("projects/{}/jobs/{}/artifacts", enc(project), art.run);
    let zip = api(runner, &[&path], &what)?;
    std::fs::create_dir_all(dest)?;
    for (name, bytes) in unzip_segments(&zip).with_context(|| what)? {
        std::fs::write(dest.join(name), bytes)?;
    }
    Ok(())
}

/// `(file name, contents)` of the `seg-*.json` files in a zip archive. Only
/// the last path component is kept, so no entry can name a path outside the
/// caller's directory.
/// ponytail: no zip64 (archives past 4 GB or 65535 files are an error); take
/// the `zip` crate if one shows up.
fn unzip_segments(z: &[u8]) -> Result<Vec<(String, Vec<u8>)>> {
    let bytes = |at: usize, len: usize| -> Result<&[u8]> {
        at.checked_add(len)
            .and_then(|end| z.get(at..end))
            .context("not a readable zip archive")
    };
    let u16_at = |at: usize| -> Result<usize> {
        let b = bytes(at, 2)?;
        Ok(usize::from(u16::from_le_bytes([b[0], b[1]])))
    };
    let u32_at = |at: usize| -> Result<usize> { Ok(u16_at(at)? | (u16_at(at + 2)? << 16)) };

    let end = z
        .windows(4)
        .rposition(|w| w == b"PK\x05\x06")
        .context("not a zip archive")?;
    let mut at = u32_at(end + 16)?;
    let mut out = Vec::new();
    for _ in 0..u16_at(end + 10)? {
        if bytes(at, 4)? != b"PK\x01\x02" {
            bail!("not a readable zip archive");
        }
        let (method, packed, size) = (u16_at(at + 10)?, u32_at(at + 20)?, u32_at(at + 24)?);
        let (name_len, extra, comment) = (u16_at(at + 28)?, u16_at(at + 30)?, u16_at(at + 32)?);
        let local = u32_at(at + 42)?;
        let path = String::from_utf8_lossy(bytes(at + 46, name_len)?);
        at += 46 + name_len + extra + comment;
        let name = path.rsplit(['/', '\\']).next().unwrap_or_default();
        if !name.starts_with("seg-") || !name.ends_with(".json") || name.contains(':') {
            continue;
        }
        let data = bytes(
            local + 30 + u16_at(local + 26)? + u16_at(local + 28)?,
            packed,
        )?;
        let mut raw = Vec::new();
        match method {
            0 => raw.extend_from_slice(data),
            8 => {
                flate2::read::DeflateDecoder::new(data)
                    .take(size as u64 + 1)
                    .read_to_end(&mut raw)
                    .with_context(|| format!("unpacking {name}"))?;
            }
            m => bail!("{name}: unsupported zip compression method {m}"),
        }
        if raw.len() != size {
            bail!("{name}: corrupt zip entry");
        }
        out.push((name.to_string(), raw));
    }
    Ok(out)
}

#[cfg(test)]
pub(crate) mod tests;
