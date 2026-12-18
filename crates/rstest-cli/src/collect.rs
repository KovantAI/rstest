use std::path::{Path, PathBuf};

use anyhow::Result;
use ignore::WalkBuilder;

use crate::config::ProjectConfig;

/// Walk `paths` for test files per the project's `python_files` patterns.
///
/// Used for partitioning across workers (and `--collect-only`); semantic
/// collection (which tests live inside each file) stays with the vendored
/// core in the worker. Rule fidelity spec: research spike 1.
pub fn collect_test_files(paths: &[PathBuf], cfg: &ProjectConfig) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    walk_py_files(paths, cfg, |path| {
        // A file named on the command line is collected whatever its name,
        // as pytest does (`isinitpath` skips the `python_files` check).
        if is_test_file(path, cfg) || paths.iter().any(|p| p == path) {
            files.push(path.to_path_buf());
        }
        false
    })?;
    files.sort();
    files.dedup();
    Ok(files)
}

/// Whether the walk `collect_test_files` does sees any `.py` file at all,
/// test-named or not (a `--doctest-modules` suite has no `test_*.py`).
/// Stops at the first hit.
pub fn has_python_files(paths: &[PathBuf], cfg: &ProjectConfig) -> Result<bool> {
    let mut found = false;
    walk_py_files(paths, cfg, |_| {
        found = true;
        true
    })?;
    Ok(found)
}

/// Visit every `.py` file under the collection roots (explicit paths, else
/// `testpaths`, else rootdir). `visit` returns true to stop the walk early.
fn walk_py_files(
    paths: &[PathBuf],
    cfg: &ProjectConfig,
    mut visit: impl FnMut(&Path) -> bool,
) -> Result<()> {
    let roots: Vec<PathBuf> = if !paths.is_empty() {
        paths.to_vec()
    } else {
        // pytest globs each `testpaths` entry (recursive `**` too) and falls
        // back to the rootdir when none matches anything.
        let expanded: Vec<PathBuf> = cfg
            .testpaths
            .iter()
            .flat_map(|t| expand_glob(&cfg.rootdir, t))
            .collect();
        if expanded.is_empty() {
            vec![cfg.rootdir.clone()]
        } else {
            expanded
        }
    };
    let norecurse = norecursedirs(cfg);

    for root in &roots {
        if root.is_file() {
            if is_py(root) && visit(root) {
                return Ok(());
            }
            continue;
        }
        // pytest's own recursion rules, not ripgrep's: no hidden-file,
        // `.ignore` or `.gitignore` filtering. Directories below a root are
        // pruned by `norecursedirs` (whose default `.*` covers hidden dirs);
        // a root itself is never pruned, as pytest collects explicit args.
        let norecurse = norecurse.clone();
        let walker = WalkBuilder::new(root)
            .standard_filters(false)
            .filter_entry(move |e| {
                if e.file_name() == "__pycache__" {
                    return false;
                }
                if e.depth() == 0 || !e.file_type().is_some_and(|t| t.is_dir()) {
                    return true;
                }
                !is_virtualenv(e.path()) && !norecurse.iter().any(|p| fnmatch_ex(p, e.path()))
            })
            .build();
        for entry in walker {
            let entry = entry?;
            if entry.file_type().is_some_and(|t| t.is_file())
                && is_py(entry.path())
                && visit(entry.path())
            {
                return Ok(());
            }
        }
    }
    Ok(())
}

/// pytest's `norecursedirs` ini value, or its built-in default list.
fn norecursedirs(cfg: &ProjectConfig) -> Vec<String> {
    cfg.extra
        .iter()
        .find(|(k, _)| k == "norecursedirs")
        .map(|(_, v)| v.clone())
        .unwrap_or_else(|| {
            [
                "*.egg",
                ".*",
                "_darcs",
                "build",
                "CVS",
                "dist",
                "node_modules",
                "venv",
                "{arch}",
            ]
            .map(String::from)
            .to_vec()
        })
}

/// pytest's `fnmatch_ex`: a pattern without a path separator matches the
/// base name; one with a separator matches the whole path (`*/`-anchored).
fn fnmatch_ex(pattern: &str, path: &Path) -> bool {
    let pattern = pattern.replace('\\', "/");
    if !pattern.contains('/') {
        return path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| glob_match(&pattern, n));
    }
    let full = path.to_string_lossy().replace('\\', "/");
    let pattern = if path.is_absolute() && !pattern.starts_with('/') {
        format!("*/{pattern}")
    } else {
        pattern
    };
    glob_match(&pattern, &full)
}

/// Python's `glob.iglob(pattern, recursive=True)` relative to `base`, sorted:
/// `*`/`?` per path component (never matching a leading `.` unless the
/// component starts with one), `**` for zero or more directories. A pattern
/// without wildcards yields itself only when it exists.
pub(crate) fn expand_glob(base: &Path, pattern: &str) -> Vec<PathBuf> {
    use std::path::Component;
    let mut start = base.to_path_buf();
    let mut parts: Vec<&str> = Vec::new();
    for c in Path::new(pattern).components() {
        match c {
            // Absolute: drop `base` (joining an absolute path replaces it).
            Component::Prefix(_) | Component::RootDir => start.push(c.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => parts.push(".."),
            Component::Normal(p) => parts.extend(p.to_str()),
        }
    }
    let mut out = Vec::new();
    glob_rec(&start, &parts, &mut out);
    out.sort();
    out.dedup();
    out
}

fn glob_rec(dir: &Path, parts: &[&str], out: &mut Vec<PathBuf>) {
    let Some((part, rest)) = parts.split_first() else {
        if dir.exists() {
            out.push(dir.to_path_buf());
        }
        return;
    };
    if !part.contains(['*', '?']) {
        return glob_rec(&dir.join(part), rest, out);
    }
    let mut children: Vec<(String, bool)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            Some((name, e.path().is_dir()))
        })
        .filter(|(name, _)| !name.starts_with('.') || part.starts_with('.'))
        .collect();
    children.sort();
    if *part == "**" {
        // Zero directories, then each subdirectory recursively.
        glob_rec(dir, rest, out);
        for (name, is_dir) in children {
            if is_dir {
                glob_rec(&dir.join(name), parts, out);
            }
        }
        return;
    }
    for (name, is_dir) in children {
        if glob_match(part, &name) && (rest.is_empty() || is_dir) {
            glob_rec(&dir.join(name), rest, out);
        }
    }
}

fn is_py(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "py")
}

pub fn is_test_file(path: &Path, cfg: &ProjectConfig) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name.ends_with(".py") && cfg.python_files.iter().any(|pat| glob_match(pat, name))
}

/// fnmatch subset: `*` and `?` (pytest's python_files patterns use no more).
pub(crate) fn glob_match(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    fn rec(p: &[char], n: &[char]) -> bool {
        match (p.first(), n.first()) {
            (None, None) => true,
            (Some('*'), _) => rec(&p[1..], n) || (!n.is_empty() && rec(p, &n[1..])),
            (Some('?'), Some(_)) => rec(&p[1..], &n[1..]),
            (Some(c), Some(d)) if c == d => rec(&p[1..], &n[1..]),
            _ => false,
        }
    }
    rec(&p, &n)
}

fn is_virtualenv(path: &Path) -> bool {
    path.join("pyvenv.cfg").exists()
}

#[cfg(test)]
mod tests;
