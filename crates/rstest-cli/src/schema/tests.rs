use super::*;
use std::path::{Path, PathBuf};

/// Repo root, from this crate's manifest dir (`crates/rstest-cli`).
fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root resolves")
}

/// Compare (or, with `bless`, write) `files` under `root`, and flag any file
/// in `root/OUT_DIR` no output produces: leftovers from a renamed/removed
/// output would otherwise keep being published. Returns the stale/orphaned
/// repo-relative paths (always empty after a bless). Line endings are
/// normalized so a CRLF checkout (Windows `core.autocrlf`) still matches.
fn sync(root: &Path, files: &[GeneratedFile], bless: bool) -> Vec<String> {
    let mut stale = Vec::new();
    for f in files {
        let path = root.join(&f.rel_path);
        if bless {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &f.contents).unwrap();
            continue;
        }
        let current = std::fs::read_to_string(&path).unwrap_or_default();
        if current.replace("\r\n", "\n") != f.contents {
            stale.push(f.rel_path.clone());
        }
    }
    let Ok(entries) = std::fs::read_dir(root.join(OUT_DIR)) else {
        return stale;
    };
    for entry in entries {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        // Only files shaped like our artifacts can be orphans; leave
        // dotfiles (`.DS_Store`), editor/merge leftovers and dirs alone.
        let artifact_like = name.ends_with(".schema.json") || name.ends_with(".md");
        if name.starts_with('.') || !artifact_like || !entry.file_type().unwrap().is_file() {
            continue;
        }
        let rel = format!("{OUT_DIR}/{name}");
        if files.iter().any(|f| f.rel_path == rel) {
            continue;
        }
        if bless {
            std::fs::remove_file(root.join(&rel)).unwrap();
        } else {
            stale.push(rel);
        }
    }
    stale
}

/// The committed schema artifacts must equal what the current Rust types
/// generate. Regenerate (bless) with:
///   `RSTEST_BLESS_SCHEMAS=1 cargo test -p rstest-cli schema`
#[test]
fn generated_schemas_match_committed() {
    let bless = std::env::var_os("RSTEST_BLESS_SCHEMAS").is_some();
    let stale = sync(&repo_root(), &generated_files(), bless);
    assert!(
        stale.is_empty(),
        "schema docs are stale or orphaned: {stale:?}\n\
             regenerate with: RSTEST_BLESS_SCHEMAS=1 cargo test -p rstest-cli schema"
    );
}

/// Every field in a published schema table explains itself. The
/// Description column comes from the field's `///` doc comment; doctor
/// report fields such as `fixtures` and `wait_pct` shipped with none.
#[test]
fn every_schema_field_has_a_description() {
    let undocumented: Vec<String> = generated_files()
        .iter()
        .filter(|f| f.rel_path.ends_with(".md"))
        .flat_map(|f| {
            f.contents
                .lines()
                .filter(|l| l.starts_with("| `") && l.trim_end().ends_with("|  |"))
                .map(move |l| format!("{}: {l}", f.rel_path))
        })
        .collect();
    assert!(
        undocumented.is_empty(),
        "schema fields with no `///` doc comment:\n{}",
        undocumented.join("\n")
    );
}

#[test]
fn sync_reports_missing_stale_and_orphaned_files_and_bless_fixes_them() {
    let root = std::env::temp_dir().join(format!("rstest-schema-sync-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let file = |name: &str, contents: &str| GeneratedFile {
        rel_path: format!("{OUT_DIR}/{name}"),
        contents: contents.to_string(),
    };
    let files = [file("a.md", "a\nb\n"), file("a.schema.json", "{}\n")];
    let dir = root.join(OUT_DIR);

    // Nothing on disk yet (no OUT_DIR at all): every artifact is missing.
    assert_eq!(sync(&root, &files, false).len(), 2);

    // Bless writes them; a normal run is then clean.
    assert!(sync(&root, &files, true).is_empty());
    assert!(sync(&root, &files, false).is_empty());

    // A CRLF checkout of the same content still matches.
    std::fs::write(dir.join("a.md"), "a\r\nb\r\n").unwrap();
    assert!(sync(&root, &files, false).is_empty());

    // Drifted content is stale; an unexpected file is orphaned.
    std::fs::write(dir.join("a.schema.json"), "{\"x\":1}\n").unwrap();
    std::fs::write(dir.join("old.md"), "gone\n").unwrap();
    assert_eq!(
        sync(&root, &files, false),
        [
            format!("{OUT_DIR}/a.schema.json"),
            format!("{OUT_DIR}/old.md")
        ]
    );

    // Non-artifacts are neither orphans nor deleted by bless: dotfiles,
    // other extensions, and directories (even artifact-named ones).
    std::fs::write(dir.join(".DS_Store"), "").unwrap();
    std::fs::write(dir.join(".a.md.swp"), "").unwrap();
    std::fs::write(dir.join("a.md.orig"), "").unwrap();
    std::fs::create_dir_all(dir.join("examples.md")).unwrap();

    // Bless rewrites the stale file and deletes the orphan.
    assert!(sync(&root, &files, true).is_empty());
    assert!(!dir.join("old.md").exists());
    for keep in [".DS_Store", ".a.md.swp", "a.md.orig", "examples.md"] {
        assert!(dir.join(keep).exists(), "{keep} should survive bless");
    }
    assert!(sync(&root, &files, false).is_empty());

    let _ = std::fs::remove_dir_all(&root);
}

fn label(v: serde_json::Value) -> String {
    type_label(&v)
}

#[test]
fn type_label_covers_every_schema_shape() {
    use serde_json::json;
    assert_eq!(label(json!(true)), "any");
    assert_eq!(label(json!({"$ref": "#/definitions/Foo"})), "Foo");
    assert_eq!(
        label(json!({"anyOf": [{"$ref": "#/definitions/Foo"}, {"type": "null"}]})),
        "Foo or null"
    );
    assert_eq!(
        label(json!({"oneOf": [{"type": "integer"}, {"type": "string"}]})),
        "integer or string"
    );
    // An empty union falls through to the declared instance type.
    assert_eq!(label(json!({"allOf": [], "type": "boolean"})), "boolean");
    assert_eq!(label(json!({"type": ["number", "null"]})), "number or null");
    assert_eq!(
        label(json!({"type": "array", "items": {"type": "string"}})),
        "array of string"
    );
    // Tuple-style items: labelled by the first element.
    assert_eq!(
        label(json!({"type": "array", "items": [{"type": "integer"}, {"type": "string"}]})),
        "array of integer"
    );
    assert_eq!(label(json!({"type": "array", "items": []})), "array");
    assert_eq!(label(json!({"type": "array"})), "array");
    assert_eq!(
        label(json!({"type": "object", "additionalProperties": {"type": "number"}})),
        "object of number"
    );
    assert_eq!(label(json!({"type": "object"})), "object");
    // No instance type: a bare map, or nothing at all.
    assert_eq!(
        label(json!({"additionalProperties": {"type": "boolean"}})),
        "object of boolean"
    );
    assert_eq!(label(json!({"properties": {"x": {}}})), "object");
    assert_eq!(label(json!({})), "object");
}

fn obj(v: serde_json::Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        other => panic!("not an object: {other}"),
    }
}

#[test]
fn description_folds_whitespace_escapes_pipes_and_drops_blank() {
    use serde_json::json;
    assert_eq!(
        description(&obj(json!({"description": "a\n   b | c"}))).as_deref(),
        Some("a b \\| c")
    );
    assert_eq!(description(&obj(json!({"description": " \n "}))), None);
    assert_eq!(description(&Map::new()), None);
}

#[test]
fn render_object_handles_non_object_empty_map_and_bool_fields() {
    use serde_json::json;

    // No object keywords: heading, source and description only.
    let mut s = String::new();
    render_object(
        &mut s,
        "##",
        "Scalar",
        "`src`",
        &obj(json!({"description": "A value."})),
    );
    assert_eq!(s, "## Scalar\n\nSource: `src`\n\nA value.\n\n\n");

    // An object with neither properties nor a value shape renders no table.
    let mut s = String::new();
    render_object(&mut s, "###", "Empty", "", &obj(json!({"properties": {}})));
    assert_eq!(s, "### Empty\n\n");

    // A `true` (any) property: typed `any`, no description.
    let loose = obj(json!({"properties": {"anything": true}, "required": ["anything"]}));
    let mut s = String::new();
    render_object(&mut s, "###", "Loose", "", &loose);
    assert!(s.contains("| `anything` | any | yes |  |"), "{s}");
}

#[test]
fn headings_are_unique_across_the_embedded_page() {
    // Every partial lands on one page (output-schemas.md), so a repeated
    // heading would give two sections the same, order-dependent anchor.
    let mut seen = HashSet::new();
    for f in generated_files()
        .iter()
        .filter(|f| f.rel_path.ends_with(".md"))
    {
        for h in f.contents.lines().filter(|l| l.starts_with('#')) {
            assert!(seen.insert(h.to_string()), "duplicate heading {h:?}");
        }
    }
}

#[test]
fn every_output_produces_two_artifacts() {
    // One .schema.json + one .md per output; names are unique.
    let files = generated_files();
    assert_eq!(files.len(), outputs().len() * 2);
    let json = files
        .iter()
        .filter(|f| f.rel_path.ends_with(".schema.json"))
        .count();
    assert_eq!(json, outputs().len());
}
