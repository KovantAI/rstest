//! `rstest install-skills`: copy the bundled agent skills into a project.
//!
//! The skills (`migrate-to-rstest`, `rstest-triage`) live in
//! `plugins/rstest/skills/` and ship two ways: as a Claude Code plugin served
//! from the repo's marketplace, and embedded in this binary. The embedded copy
//! is what this subcommand writes, so a `pip install rstest` user gets skills
//! that name exactly the flags and subcommands of the binary they installed.
//! Run-less and interpreter-free, like `explain` / `shard-verify`.
//!
//! Default target is `.claude/skills/` under the current directory (Claude
//! Code's project skills, committed so teammates get them too); `--user` writes
//! `~/.claude/skills/`, `--agents` writes `.agents/skills/` (Codex and other
//! Agent Skills readers), and `--dir` names any directory. An installed skill
//! whose files differ from the bundled copy is left alone unless `--force`;
//! `--force` overwrites the shipped files but never deletes files the user
//! added to a skill directory.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::reporting::sink::Sink;

/// One shipped file: `(skill, path relative to the skill dir, contents)`.
type SkillFile = (&'static str, &'static str, &'static [u8]);

macro_rules! skill_file {
    ($skill:literal, $path:literal) => {
        (
            $skill,
            $path,
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../plugins/rstest/skills/",
                $skill,
                "/",
                $path
            )),
        )
    };
}

/// Every file the skills need at runtime. `evals/` is skill-development only
/// and stays out. `bundle_matches_plugin_dir` (test) fails if this list drifts
/// from `plugins/rstest/skills/`.
const FILES: &[SkillFile] = &[
    skill_file!("migrate-to-rstest", "SKILL.md"),
    skill_file!("migrate-to-rstest", "references/doctor-playbook.md"),
    skill_file!("migrate-to-rstest", "references/fix-playbook.md"),
    skill_file!("migrate-to-rstest", "references/flag-map.md"),
    skill_file!("rstest-triage", "SKILL.md"),
    skill_file!("rstest-triage", "references/commands.md"),
    skill_file!("rstest-triage", "scripts/journal_bisect.py"),
];

/// Where `install-skills` writes, from its flags (`--dir` wins, then `--user`,
/// then `--agents`; the default is the project's `.claude/skills/`).
pub fn target_dir(dir: Option<&Path>, user: bool, agents: bool) -> Result<PathBuf> {
    if let Some(dir) = dir {
        return Ok(dir.to_path_buf());
    }
    let sub = if agents { ".agents" } else { ".claude" };
    let base = if user {
        home_dir().context("cannot locate the home directory (HOME / USERPROFILE unset)")?
    } else {
        std::env::current_dir()?
    };
    Ok(base.join(sub).join("skills"))
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// Names of the bundled skills, in install order.
fn skill_names() -> Vec<&'static str> {
    let mut names: Vec<&str> = FILES.iter().map(|(s, _, _)| *s).collect();
    names.dedup();
    names
}

/// State of one skill under the target directory.
#[derive(Debug, PartialEq, Eq)]
enum Status {
    Missing,
    UpToDate,
    Differs,
}

fn status(target: &Path, skill: &str) -> Status {
    let root = target.join(skill);
    if !root.exists() {
        return Status::Missing;
    }
    let same = FILES
        .iter()
        .filter(|(s, _, _)| *s == skill)
        .all(|(_, rel, body)| std::fs::read(root.join(rel)).is_ok_and(|on_disk| on_disk == *body));
    if same {
        Status::UpToDate
    } else {
        Status::Differs
    }
}

/// Install the bundled skills into `target`. Returns the exit code: 0 when
/// every skill is installed or already up to date, 1 when one was skipped
/// because it differs and `--force` was not given.
/// How to register `rstest mcp` with Claude Code; the same server the plugin's
/// `.mcp.json` declares.
const MCP_ADD: &str = "claude mcp add rstest -- rstest mcp";

pub fn run_install(sink: &mut Sink, target: &Path, force: bool) -> Result<i32> {
    if target.exists() && !target.is_dir() {
        bail!("{} exists and is not a directory", target.display());
    }
    let version = env!("CARGO_PKG_VERSION");
    let mut skipped = 0;
    for skill in skill_names() {
        let root = target.join(skill);
        let verb = match status(target, skill) {
            Status::UpToDate => {
                sink.out_line(&format!("  {skill}: up to date"));
                continue;
            }
            Status::Differs if !force => {
                sink.out_line(&format!(
                    "  {skill}: differs from the rstest {version} copy, left alone \
                     (--force to overwrite)"
                ));
                skipped += 1;
                continue;
            }
            Status::Differs => "updated",
            Status::Missing => "installed",
        };
        for (_, rel, body) in FILES.iter().filter(|(s, _, _)| *s == skill) {
            let path = root.join(rel);
            crate::cache::write_atomic(&path, body)
                .with_context(|| format!("writing {}", path.display()))?;
        }
        sink.out_line(&format!("  {skill}: {verb}"));
    }
    sink.out_line(&format!(
        "rstest {version} skills in {}. Claude Code picks up project and user \
         skills live; if they don't show up, start a new session.",
        target.display()
    ));
    // The plugin registers the MCP server through its `.mcp.json`; a skills-only
    // install does not, so say how.
    sink.out_line(&format!(
        "The skills use rstest's MCP tools when connected: {MCP_ADD}"
    ));
    Ok(if skipped > 0 { 1 } else { 0 })
}

#[cfg(test)]
mod tests;
