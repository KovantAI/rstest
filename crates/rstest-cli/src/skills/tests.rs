use super::*;

fn plugin_skills_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/rstest/skills")
}

fn walk(dir: &Path, base: &Path, out: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            walk(&path, base, out);
        } else {
            let rel = path.strip_prefix(base).unwrap();
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}

#[test]
fn bundle_matches_plugin_dir() {
    // Every shipped file is embedded, and nothing is embedded that the
    // plugin no longer ships. evals/ and eval scratch workspaces are
    // skill-development only.
    let base = plugin_skills_dir();
    let mut on_disk = Vec::new();
    for entry in std::fs::read_dir(&base).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() && !name.ends_with("-workspace") {
            walk(&path, &base, &mut on_disk);
        }
    }
    on_disk.retain(|p| !p.split('/').nth(1).is_some_and(|d| d == "evals"));
    on_disk.retain(|p| !p.ends_with(".DS_Store"));
    on_disk.sort();
    let mut embedded: Vec<String> = FILES
        .iter()
        .map(|(s, rel, _)| format!("{s}/{rel}"))
        .collect();
    embedded.sort();
    assert_eq!(embedded, on_disk, "update FILES in skills.rs");
}

#[test]
fn agent_skills_page_names_every_subcommand_a_skill_runs() {
    // The migrate skill gained an `xdist-removal-check` step in 0.11.0
    // while docs/guides/agent-skills.md still described the old flow.
    use clap::CommandFactory;
    let page = crate::doc_pages::pages()
        .into_iter()
        .find(|(p, _)| p == "docs/guides/agent-skills.md")
        .expect("agent-skills.md not found")
        .1;
    let subs: Vec<String> = crate::cli::Cli::command()
        .get_subcommands()
        .map(|c| c.get_name().to_string())
        .collect();
    let mut missing = Vec::new();
    for (skill, rel, bytes) in FILES {
        if *rel != "SKILL.md" {
            continue;
        }
        let text = std::str::from_utf8(bytes).unwrap();
        for sub in &subs {
            let run = regex::Regex::new(&format!(r"rstest {}\b", regex::escape(sub))).unwrap();
            if run.is_match(text) && !page.contains(&format!("`{sub}")) {
                missing.push(format!("{skill}: {sub}"));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "subcommands a skill runs that docs/guides/agent-skills.md doesn't name: {missing:?}"
    );
}

#[test]
fn plugin_version_matches_package() {
    // Claude Code only ships a plugin update when `version` changes, so it
    // must be bumped with every release.
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../plugins/rstest/.claude-plugin/plugin.json");
    let doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(manifest).unwrap()).unwrap();
    assert_eq!(
        doc["version"].as_str(),
        Some(env!("CARGO_PKG_VERSION")),
        "bump `version` in plugins/rstest/.claude-plugin/plugin.json"
    );
}

#[test]
fn install_points_at_the_same_mcp_server_as_the_plugin() {
    let dir = tempdir();
    let (mut sink, cap) = Sink::captured();
    run_install(&mut sink, &dir, false).unwrap();
    assert!(cap.out().contains(MCP_ADD), "{}", cap.out());
    // The hint and the plugin's `.mcp.json` must launch the same command.
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/rstest/.mcp.json");
    let doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(manifest).unwrap()).unwrap();
    let server = &doc["mcpServers"]["rstest"];
    let mut launch = vec![server["command"].as_str().unwrap().to_string()];
    launch.extend(
        server["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap().to_string()),
    );
    assert_eq!(MCP_ADD.split_once(" -- ").unwrap().1, launch.join(" "));
}

#[test]
fn install_writes_then_reports_up_to_date() {
    let dir = tempdir();
    let (mut sink, _) = Sink::captured();
    assert_eq!(run_install(&mut sink, &dir, false).unwrap(), 0);
    for (skill, rel, body) in FILES {
        assert_eq!(std::fs::read(dir.join(skill).join(rel)).unwrap(), *body);
    }
    for skill in skill_names() {
        assert_eq!(status(&dir, skill), Status::UpToDate);
    }
    assert_eq!(run_install(&mut sink, &dir, false).unwrap(), 0);
}

#[test]
fn edited_skill_is_kept_unless_forced() {
    let dir = tempdir();
    let (mut sink, _) = Sink::captured();
    run_install(&mut sink, &dir, false).unwrap();
    let skill_md = dir.join("rstest-triage/SKILL.md");
    let extra = dir.join("rstest-triage/notes.md");
    std::fs::write(&skill_md, "local edit").unwrap();
    std::fs::write(&extra, "mine").unwrap();

    assert_eq!(run_install(&mut sink, &dir, false).unwrap(), 1);
    assert_eq!(std::fs::read_to_string(&skill_md).unwrap(), "local edit");

    assert_eq!(run_install(&mut sink, &dir, true).unwrap(), 0);
    assert_eq!(status(&dir, "rstest-triage"), Status::UpToDate);
    // --force overwrites shipped files only; the user's own file survives.
    assert_eq!(std::fs::read_to_string(&extra).unwrap(), "mine");
}

#[test]
fn target_dir_precedence() {
    let explicit = Path::new("/some/where");
    assert_eq!(target_dir(Some(explicit), true, true).unwrap(), explicit);
    let cwd = std::env::current_dir().unwrap();
    assert_eq!(
        target_dir(None, false, false).unwrap(),
        cwd.join(".claude/skills")
    );
    assert_eq!(
        target_dir(None, false, true).unwrap(),
        cwd.join(".agents/skills")
    );
}

fn tempdir() -> PathBuf {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "rstest-skills-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
