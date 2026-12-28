//! Guards which top-level module in `src/` may import which, where clippy has
//! no lint for it, so they can't all grow to depend on each other.
//!
//! A text scan, outside comments and `#[cfg(test)]` code.

use std::collections::BTreeSet;
use std::path::Path;

/// Every top-level module, lowest layer first. Each may only import modules
/// listed above it.
const LAYERS: &[&str] = &[
    "text",
    "session_args",
    "time",
    "cache",
    "scratch",
    "proto",
    "reporting",
    "replay",
    "timeline",
    "cost",
    "config",
    "collect",
    "scheduling",
    "discover",
    "cli",
    "select",
    "doctor",
    "triage",
    "migrate",
    "vendor",
    "mono",
    "incremental",
    "explain",
    "flaky",
    "skills",
    "mcp",
    "remote",
    "dashboard",
    "fleet",
    "shardverify",
    "run",
    "watch",
];

#[test]
fn modules_only_import_downwards() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let lib = std::fs::read_to_string(src.join("lib.rs")).unwrap();
    let declared = modules(&lib);
    let listed: BTreeSet<&str> = LAYERS.iter().copied().collect();
    assert_eq!(declared, listed, "modules in lib.rs vs LAYERS");

    let mut problems = Vec::new();
    for file in rust_files(&src) {
        let rel = file.strip_prefix(&src).unwrap().with_extension("");
        let mut path: Vec<&str> = rel.iter().map(|p| p.to_str().unwrap()).collect();
        // `lib.rs` and `main.rs` are the crate root; the rest is test code.
        if !declared.contains(path[0]) || path.contains(&"tests") {
            continue;
        }
        if path.last() == Some(&"mod") {
            path.pop();
        }
        let source = std::fs::read_to_string(&file).unwrap();
        for (line, import) in imports(&source, path.len()) {
            if let Some(problem) = violation(path[0], &import) {
                problems.push(format!("src/{}.rs:{line}: {problem}", rel.display()));
            }
        }
    }
    assert!(problems.is_empty(), "\n{}\n", problems.join("\n"));
}

/// Why `module` may not import `crate::<import>`, if it may not.
fn violation(module: &str, import: &str) -> Option<String> {
    let layer = |name: &str| LAYERS.iter().position(|m| *m == name);
    match layer(import) {
        // A glob, a `super::` chain, or a re-export at the crate root, which
        // would hide the module it comes from.
        None => Some(
            "write the path out as `crate::<module>::...`, so this test can read it".to_owned(),
        ),
        Some(i) if i > layer(module).unwrap() => Some(format!(
            "`{module}` may not import `{import}`, a higher layer. Move the shared code to a \
             lower module"
        )),
        Some(_) => None,
    }
}

#[test]
fn upward_and_unreadable_imports_are_violations() {
    let (low, high) = (LAYERS[0], LAYERS[LAYERS.len() - 1]);
    assert_eq!(violation(high, low), None);
    assert_eq!(violation(low, low), None);
    assert!(violation(low, high).unwrap().contains("a higher layer"));
    // A glob, a `super::` chain, and root re-exports (`crate::execute`).
    for import in ["", "super", "execute", "Cli"] {
        let problem = violation(high, import).unwrap();
        assert!(
            problem.contains("write the path out"),
            "{import}: {problem}"
        );
    }
}

#[test]
fn the_scan_reads_modules_outside_test_code() {
    let lib =
        "mod a; // why\n#[cfg(test)]\nmod b;\n/// Doc.\npub mod c;\npub(crate) mod d;\nuse x::y;\n";
    assert_eq!(modules(lib), BTreeSet::from(["a", "c", "d"]));
}

#[test]
fn the_scan_skips_comments_and_test_code() {
    let source = r#"
use crate::config::Config; // not crate::comment
//! [`crate::doc`]
#[cfg(test)]
use crate::test_import;
#[cfg(test)]
#[allow(dead_code)]
pub fn helper(
    a: u8,
) {
    crate::test_helper();
}
fn f() { crate::cache::a(crate::util::b()); $crate::mac!(); mycrate::x(); }
use crate::{one, two::{x, y}, three::z};
use crate::{
    four::{
        nested, deep::er,
    },
    five,
};
use crate::*;
use super::super::up;
#[cfg(test)]
mod tests {
    use crate::test_module;
}
"#;
    let got = |depth| -> Vec<String> { imports(source, depth).into_iter().map(|i| i.1).collect() };
    assert_eq!(
        got(3),
        ["config", "cache", "util", "one", "two", "three", "four", "five", ""]
    );
    assert_eq!(
        got(2),
        ["config", "cache", "util", "one", "two", "three", "four", "five", "", "super"]
    );
}

/// The modules `lib` declares, without `#[cfg(test)]` ones.
fn modules(lib: &str) -> BTreeSet<&str> {
    code_lines(lib)
        .into_iter()
        .filter_map(|(_, line)| {
            let (decl, _) = line.split_once(';')?;
            let (vis, name) = decl.split_once("mod ")?;
            matches!(vis, "" | "pub " | "pub(crate) ").then_some(name)
        })
        .collect()
}

/// The lines of `source` that hold code, with their line numbers: no blank
/// lines, comment lines or `#[cfg(test)]` items.
fn code_lines(source: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut lines = source.lines().enumerate();
    while let Some((n, line)) = lines.next() {
        let code = line.trim_start();
        if code.is_empty() || code.starts_with("//") {
            continue;
        }
        if !(code.starts_with("#[cfg(test)]") || code.starts_with("#[cfg(all(test")) {
            out.push((n + 1, code));
            continue;
        }
        let indent = line.len() - code.len();
        // Skip the item: up to the first line at its own indent that ends one.
        for (_, l) in lines.by_ref() {
            let item = l.trim_start();
            if l.len() - item.len() != indent || item.starts_with(['#', '/']) {
                continue;
            }
            // Test modules come last in a file (clippy checks), and a string
            // in one can hold a line that looks like its end.
            if item.contains("mod ") && item.ends_with('{') {
                return out;
            }
            if item.ends_with(['}', ';', ',']) {
                break;
            }
        }
    }
    out
}

/// The name after each `crate::` in `source`, with its line number; every name
/// of a `crate::{a, b::c}` group. Empty for a glob import, and `super` for a
/// `super::` chain long enough to reach the crate root from a module `depth`
/// levels below it.
fn imports(source: &str, depth: usize) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    // Brace depth inside a `crate::{` group, which can span lines.
    let mut group = 0;
    for (n, line) in code_lines(source) {
        let code = line.split(" //").next().unwrap();
        if group > 0 {
            group = group_names(code, group, n, &mut out);
        }
        for (i, found) in code.match_indices("crate::") {
            if code[..i].ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == '$') {
                continue;
            }
            let rest = &code[i + found.len()..];
            match rest.strip_prefix('{') {
                Some(names) => group = group_names(names, 1, n, &mut out),
                None => out.push((n, leading_name(rest))),
            }
        }
        if code.contains(&"super::".repeat(depth)) {
            out.push((n, "super".to_owned()));
        }
    }
    out
}

/// Pushes the first name of each path at the top level of a `crate::{` group,
/// from a line that starts `depth` braces deep. Returns the depth it ends at.
/// Relies on rustfmt: a path never wraps, so a line starts with a new one.
fn group_names(code: &str, mut depth: usize, n: usize, out: &mut Vec<(usize, String)>) -> usize {
    let mut path_start = true;
    for (i, c) in code.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                // The rest of the line is past the group.
                if depth == 0 {
                    break;
                }
            }
            ',' => path_start = true,
            c if depth == 1 && path_start && !c.is_whitespace() => {
                out.push((n, leading_name(&code[i..])));
                path_start = false;
            }
            _ => {}
        }
    }
    depth
}

fn leading_name(path: &str) -> String {
    path.chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect()
}

fn rust_files(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(rust_files(&path));
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
    out.sort();
    out
}
