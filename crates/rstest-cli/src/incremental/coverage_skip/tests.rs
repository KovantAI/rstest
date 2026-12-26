use super::*;
use crate::select::{CoverageFile, CoverageIndex, ModuleKey};

/// Line -> nodeids that covered it (test fixture shorthand).
pub(super) type LineSpec<'a> = (u32, &'a [&'a str]);

/// (file path, content hash, lines) for one file in a test index.
pub(super) type FileSpec<'a> = (&'a str, &'a str, &'a [LineSpec<'a>]);

pub(super) fn index(files: &[FileSpec]) -> CoverageIndex {
    let mut idx = CoverageIndex {
        shared_lines: Default::default(),
        schema: 0,
        files: HashMap::new(),
    };
    for (path, hash, lines) in files {
        let mut lm = HashMap::new();
        for (ln, ids) in *lines {
            lm.insert(*ln, ids.iter().map(|s| s.to_string()).collect());
        }
        idx.files.insert(
            (*path).to_string(),
            CoverageFile {
                module: None,
                hash: (*hash).to_string(),
                lines: lm,
            },
        );
    }
    idx
}

/// Baseline with `ids` green, each of their test files hashed to `tf_hash`
/// and recorded with an empty import closure.
pub(super) fn base(ids: &[&str], tf_hash: &str) -> Baseline {
    let green: HashSet<String> = ids.iter().map(|s| s.to_string()).collect();
    let test_file_hashes: HashMap<String, String> = green
        .iter()
        .map(|id| (test_file_of(id).to_string(), tf_hash.to_string()))
        .collect();
    let test_imports = test_file_hashes
        .keys()
        .map(|tf| (tf.clone(), Vec::new()))
        .collect();
    Baseline {
        green,
        test_file_hashes,
        test_imports,
        ..Baseline::default()
    }
}

#[test]
fn coverage_requested_detects_cov_flag_only() {
    assert!(coverage_requested(&["--cov=.".to_string()]));
    assert!(coverage_requested(&["--cov".to_string()]));
    assert!(!coverage_requested(&["-n".to_string(), "2".to_string()]));
    // Coverage sub-options alone don't enable coverage collection.
    assert!(!coverage_requested(&["--cov-report=".to_string()]));
    assert!(!coverage_requested(&["--cov-context=test".to_string()]));
}

pub(super) fn key(module: &str, a: &str, b: &str) -> ModuleKey {
    ModuleKey {
        hash: module.to_string(),
        keep: Vec::new(),
        defs: [
            ("a".to_string(), (2, 3, a.to_string())),
            ("b".to_string(), (6, 7, b.to_string())),
        ]
        .into(),
        // def a / 2-3 a's body / blank / def b / 6-7 b's body / blank / 9.
        code: vec![1, 2, 3, 5, 6, 7, 9],
    }
}

#[test]
fn a_docs_file_is_unread_only_while_nothing_could_have_read_it() {
    let mut seen = RecordedInputs::default();
    assert!(seen.unread("docs/guide.md"));
    seen.reads.insert("docs/guide.md".to_string());
    assert!(!seen.unread("docs/guide.md"), "opened");
    seen.dirs.insert("examples".to_string());
    assert!(
        seen.unread("examples/one.md"),
        "a listing sees names, not edits"
    );
    assert!(!seen.unlisted("examples/new.md"), "listed parent");
    assert!(!seen.unlisted("examples/sub/new.md"), "listed ancestor");
    assert!(seen.unlisted("CHANGELOG.md"));
    seen.dirs.insert(String::new());
    assert!(!seen.unlisted("CHANGELOG.md"), "root listed");
    assert!(seen.unread("CHANGELOG.md"), "root listed, edit unseen");
    let outside = RecordedInputs {
        spawned_outside: true,
        ..Default::default()
    };
    assert!(!outside.unread("CHANGELOG.md"), "spawned outside a call");
    assert!(!outside.unlisted("CHANGELOG.md"));
}
