//! `xdist-removal-check --fix`: write the config fixes the check prints.
//!
//! Only the mechanical ones: xdist flags in the pytest config's `addopts`
//! (dropped, with `-n` / `--dist` carried over to `[tool.rstest]`),
//! `pytest-xdist` in `required_plugins`, and xdist's own ini keys. Source
//! findings, `PYTEST_ADDOPTS` and `--migrate-allow`ed findings are left as
//! reported. Edits keep the rest of the file byte-identical (comments, quoting,
//! spacing, line endings, permissions); the result is re-scanned and the
//! original bytes come back if any fixed finding survives.

use std::collections::BTreeSet;
use std::ops::Range;
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};

use super::xdist_removal::{
    scan_addopts_hits, scan_ini_keys, AddoptsEdit, AddoptsHit, RemovalFinding,
};
use crate::config::{self, ProjectConfig, RstestSettings};

/// One edit to a key of the pytest config section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Op {
    /// Drop the value's tokens at these indices (split as `config` splits it).
    DropAt(&'static str, Vec<usize>),
    /// Drop the value's tokens equal to one of these.
    DropEq(&'static str, Vec<String>),
    /// Remove the key.
    Remove(String),
}

/// What `--fix` did, for the report.
#[derive(Debug, Default)]
pub(super) struct FixReport {
    /// Per file, what changed.
    pub changes: Vec<String>,
    /// What was left as reported, and why.
    pub notes: Vec<String>,
}

/// A file to write: `before` is `None` for one `--fix` creates.
#[derive(Debug)]
pub(super) struct FileWrite {
    pub path: PathBuf,
    pub before: Option<String>,
    pub after: String,
}

/// Fix the config findings in place: plan, write, re-scan, roll back on a
/// mismatch (an `Err`, which the dispatcher reports as exit 2). Marks each
/// fixed finding `fixed`.
pub(super) fn fix_config(
    cwd: &Path,
    project: &ProjectConfig,
    settings: &RstestSettings,
    hits: &mut [AddoptsHit],
    ini: &mut [RemovalFinding],
    allowed: &dyn Fn(&str) -> bool,
    ini_name: &str,
) -> Result<FixReport> {
    let Some(inifile) = project.inifile.as_deref() else {
        return Ok(FixReport::default());
    };
    let before = config_keys(hits.iter().map(|h| &h.finding).chain(ini.iter()));
    let settings_file = config::settings_pyproject(cwd, &mut std::io::sink()).map(|(p, _)| p);
    let target = target(&project.rootdir, settings_file);
    let mut report = FixReport::default();
    let (ops, set) = plan(settings, &target, hits, ini, allowed, ini_name, &mut report);
    let writes = file_writes(inifile, &ops, &target, &set)?;
    if let (Target::Create(path), false) = (&target, set.is_empty()) {
        report.changes.push(format!(
            "created {} holding only [tool.rstest]",
            rel(&project.rootdir, path)
        ));
        if project.rootdir.join("setup.py").is_file() {
            report.notes.push(
                "with a pyproject.toml next to setup.py, pip now builds the project through \
                 PEP 517 (setuptools' legacy backend, with build isolation)"
                    .to_string(),
            );
        }
    }
    if let Target::File(path) | Target::Create(path) = &target {
        for (k, v) in &set {
            report.changes.push(format!(
                "{} [tool.rstest]: {k} = {}",
                rel(&project.rootdir, path),
                toml_value(k, v)
            ));
        }
    }
    let expected: Vec<_> = {
        let fixed = config_keys(
            hits.iter()
                .map(|h| &h.finding)
                .chain(ini.iter())
                .filter(|f| f.fixed),
        );
        multiset_minus(before, &fixed)
    };
    apply(&writes, || {
        let mut quiet = std::io::sink();
        let after = config::discover(cwd, &mut quiet);
        ensure!(
            after.inifile == project.inifile && after.rootdir == project.rootdir,
            "--fix moved pytest's config ({:?} in {} became {:?} in {})",
            project.inifile,
            project.rootdir.display(),
            after.inifile,
            after.rootdir.display()
        );
        let now = config::rstest_settings(cwd, &mut quiet);
        for (k, v) in &set {
            let got = match *k {
                "numprocesses" => now.numprocesses.as_deref(),
                _ => now.dist.as_deref(),
            };
            ensure!(
                got == Some(v.as_str()),
                "--fix wrote [tool.rstest] {k} = {v}, read back {got:?}"
            );
        }
        let left = config_keys(
            scan_addopts_hits(
                &after.addopts,
                &format!("{ini_name} addopts"),
                now.dist.as_deref(),
            )
            .iter()
            .map(|h| &h.finding)
            .chain(scan_ini_keys(&after.extra, ini_name).iter()),
        );
        ensure!(
            left == expected,
            "--fix left config findings {left:?}, expected {expected:?}"
        );
        Ok(())
    })
    .context("rstest xdist-removal-check --fix")?;
    Ok(report)
}

/// Where `[tool.rstest]` keys go.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Target {
    /// The pyproject `[tool.rstest]` is read from, inside the project.
    File(PathBuf),
    /// No pyproject anywhere up the tree: create this one, in rootdir.
    Create(PathBuf),
    /// Only one above rootdir (a monorepo root), or one that doesn't parse:
    /// a new pyproject would shadow it, so the keys are printed for the user
    /// to add.
    Manual(PathBuf),
}

/// `settings_file` is the pyproject [`config::rstest_settings`] reads.
pub(super) fn target(rootdir: &Path, settings_file: Option<PathBuf>) -> Target {
    match settings_file {
        Some(p) if p.parent().is_some_and(|d| d.starts_with(rootdir)) => Target::File(p),
        Some(p) => Target::Manual(p),
        None => {
            let p = rootdir.join("pyproject.toml");
            // There, but it didn't parse: never overwrite it.
            if p.exists() {
                Target::Manual(p)
            } else {
                Target::Create(p)
            }
        }
    }
}

/// The ops on the pytest section and the `[tool.rstest]` keys to set. Marks
/// what it fixes; notes what it leaves.
pub(super) fn plan(
    settings: &RstestSettings,
    target: &Target,
    hits: &mut [AddoptsHit],
    ini: &mut [RemovalFinding],
    allowed: &dyn Fn(&str) -> bool,
    ini_name: &str,
    report: &mut FixReport,
) -> (Vec<Op>, Vec<(&'static str, String)>) {
    let mut ops = Vec::new();
    let mut set: Vec<(&'static str, String)> = Vec::new();
    let has_n = hits
        .iter()
        .any(|h| matches!(h.edit, AddoptsEdit::Set("numprocesses", _)));
    let mut drop = Vec::new();
    let mut dropped = Vec::new();
    for h in hits.iter_mut().filter(|h| !allowed(&h.finding.location)) {
        let text = &h.finding.text;
        let wanted = match &h.edit {
            AddoptsEdit::Keep => continue,
            AddoptsEdit::Drop => None,
            AddoptsEdit::DistNo if has_n => None,
            // Serial, as under xdist (`accept_xdist_spellings`).
            AddoptsEdit::DistNo => Some(("numprocesses", "0".to_string())),
            AddoptsEdit::Set(k, v) => Some((*k, v.clone())),
        };
        if let Some((k, v)) = wanted {
            let have = set
                .iter()
                .find(|(sk, _)| *sk == k)
                .map(|(_, v)| v.clone())
                .or_else(|| match k {
                    "numprocesses" => settings.numprocesses.clone(),
                    _ => settings.dist.clone(),
                });
            match (have, target) {
                (Some(have), _) if have == v => {}
                (Some(have), _) => {
                    report.notes.push(format!(
                        "kept `{text}` in {ini_name} addopts: [tool.rstest] already has \
                         {k} = {}",
                        toml_value(k, &have)
                    ));
                    continue;
                }
                (None, Target::Manual(p)) => {
                    report.notes.push(format!(
                        "kept `{text}` in {ini_name} addopts: add `{k} = {}` under [tool.rstest] \
                         in {} by hand, then drop it (a new pyproject.toml here would shadow \
                         that one)",
                        toml_value(k, &v),
                        p.display()
                    ));
                    continue;
                }
                (None, _) => set.push((k, v)),
            }
        }
        drop.extend(h.tokens.clone());
        dropped.push(format!("`{text}`"));
        h.finding.fixed = true;
    }
    if !drop.is_empty() {
        ops.push(Op::DropAt("addopts", drop));
        report.changes.push(format!(
            "{ini_name} addopts: dropped {}",
            dropped.join(", ")
        ));
    }
    let mut plugins = Vec::new();
    for f in ini.iter_mut().filter(|f| !allowed(&f.location)) {
        match f.kind.as_str() {
            "required_plugin" => plugins.push(f.text.clone()),
            "ini_key" => {
                let key = f
                    .location
                    .rsplit(' ')
                    .next()
                    .unwrap_or_default()
                    .to_string();
                report.changes.push(format!("{ini_name}: removed `{key}`"));
                ops.push(Op::Remove(key));
            }
            _ => continue,
        }
        f.fixed = true;
    }
    if !plugins.is_empty() {
        report.changes.push(format!(
            "{ini_name} required_plugins: dropped {}",
            plugins
                .iter()
                .map(|p| format!("`{p}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        ops.push(Op::DropEq("required_plugins", plugins));
    }
    (ops, set)
}

/// The files to write, `ops` on the pytest section of `inifile` and `set`
/// in `[tool.rstest]` of the target (the same file or another one).
fn file_writes(
    inifile: &Path,
    ops: &[Op],
    target: &Target,
    set: &[(&'static str, String)],
) -> Result<Vec<FileWrite>> {
    let mut writes: Vec<FileWrite> = Vec::new();
    if !ops.is_empty() {
        let before = std::fs::read_to_string(inifile)
            .with_context(|| format!("reading {}", inifile.display()))?;
        writes.push(FileWrite {
            path: inifile.to_path_buf(),
            after: edit_section(inifile, &before, ops)?,
            before: Some(before),
        });
    }
    if let (Target::File(path) | Target::Create(path), false) = (target, set.is_empty()) {
        let i = match writes.iter().position(|w| w.path == *path) {
            Some(i) => i,
            None => {
                let before = std::fs::read_to_string(path).ok();
                writes.push(FileWrite {
                    path: path.clone(),
                    after: before.clone().unwrap_or_default(),
                    before,
                });
                writes.len() - 1
            }
        };
        writes[i].after = set_rstest(&writes[i].after, set)
            .with_context(|| format!("adding [tool.rstest] to {}", path.display()))?;
    }
    writes.retain(|w| w.before.as_deref() != Some(w.after.as_str()));
    Ok(writes)
}

/// Apply `ops` to the pytest section of `path` (its type from the name, as
/// `config::discover` reads it).
fn edit_section(path: &Path, text: &str, ops: &[Op]) -> Result<String> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    match name {
        "pytest.toml" | ".pytest.toml" => edit_toml(text, &["pytest"], ops),
        "pyproject.toml" => {
            let doc: toml::Value = toml::from_str(text)?;
            let native = doc
                .get("tool")
                .and_then(|t| t.get("pytest"))
                .and_then(|t| t.as_table())
                .is_some_and(|t| t.keys().any(|k| k != "ini_options"));
            if native {
                edit_toml(text, &["tool", "pytest"], ops)
            } else {
                edit_toml(text, &["tool", "pytest", "ini_options"], ops)
            }
        }
        "setup.cfg" => edit_ini(text, "tool:pytest", ops),
        _ => edit_ini(text, "pytest", ops),
    }
}

/// Write each file atomically, then `verify`. If a file changed since it was
/// read, write nothing; if a write or `verify` fails, put every original back.
pub(super) fn apply(writes: &[FileWrite], verify: impl FnOnce() -> Result<()>) -> Result<()> {
    for w in writes {
        let now = std::fs::read_to_string(&w.path).ok();
        ensure!(
            now == w.before,
            "{} changed while rstest was reading it; nothing written",
            w.path.display()
        );
    }
    let mut done: Vec<&FileWrite> = Vec::new();
    let result = writes
        .iter()
        .try_for_each(|w| {
            done.push(w);
            write_atomic(&w.path, &w.after)
        })
        .and_then(|()| verify());
    if let Err(e) = result {
        for w in done {
            let _ = match &w.before {
                Some(b) => write_atomic(&w.path, b),
                None => std::fs::remove_file(&w.path).map_err(Into::into),
            };
        }
        return Err(e.context("restored the original config files"));
    }
    Ok(())
}

/// Temp file in the same dir, the original's permissions, then rename.
fn write_atomic(path: &Path, text: &str) -> Result<()> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config");
    let tmp = path.with_file_name(format!(".{name}.rstest-fix.tmp"));
    let result = (|| -> Result<()> {
        std::fs::write(&tmp, text)?;
        if let Ok(meta) = std::fs::metadata(path) {
            std::fs::set_permissions(&tmp, meta.permissions())?;
        }
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.with_context(|| format!("writing {}", path.display()))
}

/// Delete the `ranges` of `s` (word spans), each with one run of adjacent
/// whitespace: the run after it, or before it at the end of the text.
pub(super) fn delete_spans(s: &str, ranges: &[Range<usize>]) -> String {
    let mut out = s.to_string();
    let mut ranges = ranges.to_vec();
    ranges.sort_by_key(|r| std::cmp::Reverse(r.start));
    for r in ranges {
        let after = out[r.end..].len() - out[r.end..].trim_start().len();
        let (start, end) = if after > 0 {
            (r.start, r.end + after)
        } else {
            let before = out[..r.start].len() - out[..r.start].trim_end().len();
            (r.start - before, r.end)
        };
        out.replace_range(start..end, "");
    }
    out
}

/// The indices of the words `op` drops among `words`.
fn dropped(op: &Op, words: &[&str]) -> BTreeSet<usize> {
    match op {
        Op::DropAt(_, idx) => idx.iter().copied().collect(),
        Op::DropEq(_, vals) => (0..words.len())
            .filter(|i| vals.iter().any(|v| v == words[*i]))
            .collect(),
        Op::Remove(_) => BTreeSet::new(),
    }
}

/// Edit a pytest TOML table (`table` is its key path). A string value has
/// words deleted in place; an array loses elements. A value left empty loses
/// its key.
pub(super) fn edit_toml(text: &str, table: &[&str], ops: &[Op]) -> Result<String> {
    let mut doc: toml_edit::DocumentMut = text.parse()?;
    let mut t: &mut dyn toml_edit::TableLike = doc.as_table_mut();
    for k in table {
        t = t
            .get_mut(k)
            .and_then(|i| i.as_table_like_mut())
            .with_context(|| format!("no [{}] table", table.join(".")))?;
    }
    for op in ops {
        let key = match op {
            Op::Remove(k) => {
                t.remove(k);
                continue;
            }
            Op::DropAt(k, _) | Op::DropEq(k, _) => *k,
        };
        let Some(value) = t.get_mut(key).and_then(|i| i.as_value_mut()) else {
            continue;
        };
        let empty = match value {
            toml_edit::Value::String(f) => {
                let s = f.value().clone();
                let spans = config::shell_split_spans(&s);
                let words: Vec<&str> = spans.iter().map(|(w, _)| w.as_str()).collect();
                let drop: Vec<Range<usize>> = dropped(op, &words)
                    .into_iter()
                    .filter_map(|i| spans.get(i).map(|(_, r)| r.clone()))
                    .collect();
                let new = delete_spans(&s, &drop);
                let empty = new.trim().is_empty();
                if !empty {
                    let mut nf = toml_edit::Formatted::new(new);
                    *nf.decor_mut() = f.decor().clone();
                    *f = nf;
                }
                empty
            }
            toml_edit::Value::Array(a) => {
                // `config` keeps only the string elements, so index those.
                let at: Vec<usize> = (0..a.len())
                    .filter(|i| a.get(*i).is_some_and(|v| v.is_str()))
                    .collect();
                let words: Vec<&str> = at.iter().filter_map(|i| a.get(*i)?.as_str()).collect();
                let drop: Vec<usize> = dropped(op, &words)
                    .into_iter()
                    .filter_map(|i| at.get(i).copied())
                    .collect();
                for i in drop.into_iter().rev() {
                    // The next element takes the removed one's place, spacing included.
                    let prefix = a.get(i).and_then(|v| v.decor().prefix().cloned());
                    a.remove(i);
                    if let (Some(next), Some(prefix)) = (a.get_mut(i), prefix) {
                        next.decor_mut().set_prefix(prefix);
                    }
                }
                a.is_empty()
            }
            _ => bail!(
                "`{key}` in [{}] is neither a string nor a list",
                table.join(".")
            ),
        };
        if empty {
            t.remove(key);
        }
    }
    Ok(doc.to_string())
}

/// Set `[tool.rstest]` keys in a pyproject (empty `text`: a new one).
pub(super) fn set_rstest(text: &str, set: &[(&str, String)]) -> Result<String> {
    let mut doc: toml_edit::DocumentMut = text.parse()?;
    let tool = doc
        .entry("tool")
        .or_insert_with(|| {
            let mut t = toml_edit::Table::new();
            t.set_implicit(true);
            toml_edit::Item::Table(t)
        })
        .as_table_like_mut()
        .context("`tool` is not a table")?;
    let rstest = tool
        .entry("rstest")
        .or_insert(toml_edit::Item::Table(toml_edit::Table::new()))
        .as_table_like_mut()
        .context("`tool.rstest` is not a table")?;
    for (k, v) in set {
        rstest.insert(k, toml_edit::Item::Value(toml_value(k, v)));
    }
    Ok(doc.to_string())
}

/// A `[tool.rstest]` value: a numeric worker count is an integer.
fn toml_value(key: &str, v: &str) -> toml_edit::Value {
    match v.parse::<i64>() {
        Ok(n) if key == "numprocesses" => n.into(),
        _ => v.into(),
    }
}

/// One `key = value` of an INI section with its place in the file.
struct IniEntry {
    section: String,
    key: String,
    /// The key line and the last line of its value.
    lines: Range<usize>,
    /// The value's fragments as `(line, byte range in the line)`: the text
    /// after the delimiter, then each indented continuation line.
    frags: Vec<(usize, Range<usize>)>,
}

/// [`config::ini_parse`] that keeps positions. Same rules: blank lines and
/// full-line comments don't end a value, the next un-indented key or header
/// does.
fn ini_entries(lines: &[&str]) -> Vec<IniEntry> {
    let mut out = Vec::new();
    let mut section: Option<String> = None;
    let mut open: Option<IniEntry> = None;
    for (idx, raw) in lines.iter().enumerate() {
        let line = raw.trim_end();
        let content = line.trim_start();
        let indented = line.starts_with([' ', '\t']);
        if content.is_empty() {
            continue;
        }
        if !indented {
            if let Some(name) = content.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                out.extend(open.take());
                section = Some(name.to_string());
                continue;
            }
        }
        let Some(sec) = &section else { continue };
        if content.starts_with(['#', ';']) {
            continue;
        }
        if indented {
            if let Some(e) = open.as_mut() {
                e.frags.push((idx, line.len() - content.len()..line.len()));
                e.lines.end = idx + 1;
                continue;
            }
        }
        out.extend(open.take());
        if let Some(p) = content.find(['=', ':']) {
            let off = line.len() - content.len();
            let value = &content[p + 1..];
            let start = off + p + 1 + (value.len() - value.trim_start().len());
            open = Some(IniEntry {
                section: sec.clone(),
                key: content[..p].trim().to_string(),
                lines: idx..idx + 1,
                frags: if start < line.len() {
                    vec![(idx, start..line.len())]
                } else {
                    Vec::new()
                },
            });
        }
    }
    out.extend(open);
    out
}

/// Edit one INI section by raw lines: line endings, comments and other keys
/// stay byte-identical. A value left empty loses its key (and its
/// continuation lines).
pub(super) fn edit_ini(text: &str, section: &str, ops: &[Op]) -> Result<String> {
    // Each line with its ending, so CRLF and the last newline survive.
    let raw: Vec<&str> = text.split_inclusive('\n').collect();
    let bodies: Vec<&str> = raw
        .iter()
        .map(|l| {
            l.strip_suffix('\n')
                .map_or(*l, |l| l.strip_suffix('\r').unwrap_or(l))
        })
        .collect();
    let entries = ini_entries(&bodies);
    let mut new: Vec<Option<String>> = bodies.iter().map(|b| Some(b.to_string())).collect();
    for op in ops {
        let key = match op {
            Op::Remove(k) => k.as_str(),
            Op::DropAt(k, _) | Op::DropEq(k, _) => k,
        };
        let Some(e) = entries
            .iter()
            .find(|e| e.section == section && e.key == key)
        else {
            continue;
        };
        if matches!(op, Op::Remove(_)) {
            new[e.lines.clone()].fill(None);
            continue;
        }
        // The value as `config` splits it: fragments joined by one space.
        let mut joined = String::new();
        let mut offsets = Vec::new();
        for (i, (line, r)) in e.frags.iter().enumerate() {
            if i > 0 {
                joined.push(' ');
            }
            offsets.push(joined.len());
            joined.push_str(&bodies[*line][r.clone()]);
        }
        let spans = config::shell_split_spans(&joined);
        let words: Vec<&str> = spans.iter().map(|(w, _)| w.as_str()).collect();
        let mut per_frag: Vec<Vec<Range<usize>>> = vec![Vec::new(); e.frags.len()];
        for i in dropped(op, &words) {
            let Some((_, r)) = spans.get(i) else { continue };
            let f = offsets.partition_point(|o| *o <= r.start) - 1;
            let len = e.frags[f].1.len();
            ensure!(
                r.end <= offsets[f] + len,
                "can't edit `{key}`: a quoted word spans two lines"
            );
            per_frag[f].push(r.start - offsets[f]..r.end - offsets[f]);
        }
        let texts: Vec<String> = e
            .frags
            .iter()
            .zip(&per_frag)
            .map(|((line, r), drop)| delete_spans(&bodies[*line][r.clone()], drop))
            .collect();
        if texts.iter().all(|t| t.trim().is_empty()) {
            new[e.lines.clone()].fill(None);
            continue;
        }
        for (((line, r), drop), t) in e.frags.iter().zip(&per_frag).zip(texts) {
            if drop.is_empty() {
                continue;
            }
            let body = bodies[*line];
            new[*line] = if !t.is_empty() {
                Some(format!("{}{t}{}", &body[..r.start], &body[r.end..]))
            } else if *line == e.lines.start {
                Some(body[..r.start].trim_end().to_string())
            } else {
                None
            };
        }
    }
    Ok(new
        .into_iter()
        .zip(raw.iter().zip(&bodies))
        .filter_map(|(n, (raw, body))| n.map(|n| n + &raw[body.len()..]))
        .collect())
}

/// `(kind, location, text)` of each finding, sorted: a multiset to compare.
fn config_keys<'a>(
    findings: impl Iterator<Item = &'a RemovalFinding>,
) -> Vec<(String, String, String)> {
    let mut v: Vec<_> = findings
        .map(|f| (f.kind.clone(), f.location.clone(), f.text.clone()))
        .collect();
    v.sort();
    v
}

fn multiset_minus<T: PartialEq>(mut all: Vec<T>, gone: &[T]) -> Vec<T> {
    for g in gone {
        if let Some(i) = all.iter().position(|a| a == g) {
            all.remove(i);
        }
    }
    all
}

fn rel(root: &Path, p: &Path) -> String {
    p.strip_prefix(root).unwrap_or(p).display().to_string()
}

#[cfg(test)]
mod tests;
