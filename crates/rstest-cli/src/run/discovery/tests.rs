use super::{
    build_tests, discovery_doc, discovery_rootdir, fold_collect_event, strip_verbatim, Collected,
};
use crate::proto;

#[test]
fn strip_verbatim_removes_windows_extended_prefix() {
    // The `\\?\` extended-length prefix is dropped so paths render as
    // editor-usable URIs; anything else is returned untouched.
    assert_eq!(
        strip_verbatim(r"\\?\C:\foo\bar".into()),
        std::path::PathBuf::from(r"C:\foo\bar")
    );
    assert_eq!(
        strip_verbatim("/home/u/proj".into()),
        std::path::PathBuf::from("/home/u/proj")
    );
    // A `?` that is not the exact prefix must not be stripped.
    assert_eq!(
        strip_verbatim("a/?b".into()),
        std::path::PathBuf::from("a/?b")
    );
}

fn collection_done(
    ids: Option<Vec<String>>,
    locations: Option<Vec<(String, Option<u64>)>>,
    marks: Option<Vec<Vec<String>>>,
    rootdir: Option<String>,
) -> proto::Event {
    proto::Event::CollectionDone {
        count: ids.as_ref().map(|v| v.len() as u64).unwrap_or(0),
        hash: String::new(),
        ids,
        locations,
        marks,
        serial: None,
        cache_dir: None,
        flaky: None,
        groups: None,
        chains: None,
        rootdir,
        args_source: None,
        root_args: None,
        inifile: None,
        order_flags: None,
        confcutdir: None,
        maxfail: None,
        deselected: 0,
        collect_seconds: None,
    }
}

#[test]
fn fold_collect_event_accumulates_payload_errors_and_ignores_rest() {
    let mut acc = Collected::default();

    // CollectionDone loads the designated worker's id+location+marker payload.
    assert_eq!(
        fold_collect_event(
            collection_done(
                Some(vec!["t.py::a".into()]),
                Some(vec![("t.py".into(), Some(3))]),
                Some(vec![vec!["slow".into()]]),
                Some("/repo".into()),
            ),
            &mut acc,
        ),
        None
    );
    assert_eq!(acc.ids, vec!["t.py::a".to_string()]);
    assert_eq!(acc.locations, vec![("t.py".to_string(), Some(3))]);
    assert_eq!(acc.marks, vec![vec!["slow".to_string()]]);
    assert_eq!(acc.rootdir.as_deref(), Some("/repo"));

    // An all-None CollectionDone (older worker sent no payload) leaves the
    // accumulators untouched — exercises the None branches.
    assert_eq!(
        fold_collect_event(collection_done(None, None, None, None), &mut acc),
        None
    );
    assert_eq!(acc.ids, vec!["t.py::a".to_string()]);
    assert_eq!(acc.locations, vec![("t.py".to_string(), Some(3))]);
    assert_eq!(acc.marks, vec![vec!["slow".to_string()]]);
    assert_eq!(acc.rootdir.as_deref(), Some("/repo"));

    // CollectError accumulates (path, longrepr).
    assert_eq!(
        fold_collect_event(
            proto::Event::CollectError {
                path: "bad.py".into(),
                longrepr: "boom".into(),
            },
            &mut acc,
        ),
        None
    );
    assert_eq!(
        acc.collect_errors,
        vec![("bad.py".to_string(), "boom".to_string())]
    );

    // A non-discovery event (collect-only emits no run events) is a no-op.
    assert_eq!(
        fold_collect_event(
            proto::Event::ItemStart {
                index: 0,
                timeout: None,
            },
            &mut acc,
        ),
        None
    );

    // Done terminates the loop with the exit status.
    assert_eq!(
        fold_collect_event(
            proto::Event::Done {
                exitstatus: 5,
                peak_rss: None,
                imported: vec![],
                sys_path: vec![],
                coverage: false,
                rewrite: vec![],
                env: vec![],
            },
            &mut acc
        ),
        Some(5)
    );
}

#[test]
fn discovery_rootdir_prefers_pytests_rootdir_over_cwd_discovery() {
    // B12: a project marked only by `setup.py`, run from `tests/`. rstest's
    // config discovery stops at the cwd, but pytest's rootdir is the parent,
    // and item locations (`tests/test_x.py`) are relative to that.
    let base = std::env::temp_dir().join(format!("rstest-disc-root-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("tests")).unwrap();
    std::fs::write(base.join("setup.py"), "").unwrap();
    std::fs::write(base.join("tests/test_x.py"), "def test_x(): pass").unwrap();
    let root = strip_verbatim(base.canonicalize().unwrap());

    let got = discovery_rootdir(Some(&base.to_string_lossy()), &base.join("tests"));
    assert_eq!(got, root);
    let tests = build_tests(
        &["tests/test_x.py::test_x".to_string()],
        &[("tests/test_x.py".to_string(), Some(0))],
        &[],
        &got,
    );
    assert!(
        std::path::Path::new(&tests[0].file).is_file(),
        "{}",
        tests[0].file
    );

    // A relative report still comes out absolute (anchored at the cwd).
    assert_eq!(discovery_rootdir(Some("."), &base), root);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn build_tests_maps_locations_markers_and_empty_files() {
    let rootdir = std::path::Path::new("/repo");
    let ids = vec!["t.py::a".to_string(), "t.py::b".to_string()];
    // First has a `./`-prefixed rel path + lineno + markers; second has an
    // empty file_rel (pytest gave no location) and no markers row.
    let locations = vec![("./t.py".to_string(), Some(10)), (String::new(), None)];
    let marks = vec![vec!["slow".to_string()]];

    let tests = build_tests(&ids, &locations, &marks, rootdir);
    assert_eq!(tests.len(), 2);

    assert_eq!(tests[0].nodeid, "t.py::a");
    // `./` stripped, joined onto the absolute rootdir.
    assert_eq!(
        tests[0].file,
        std::path::Path::new("/repo")
            .join("t.py")
            .to_string_lossy()
            .into_owned()
    );
    assert_eq!(tests[0].lineno, Some(10));
    assert_eq!(tests[0].markers[0], "slow");

    // Empty file_rel => empty file string; missing marks row => [].
    assert_eq!(tests[1].file, "");
    assert!(tests[1].lineno.is_none());
    assert!(tests[1].markers.is_empty());
}

#[test]
fn discovery_doc_carries_meta_tests_and_collect_errors() {
    let rootdir = std::path::Path::new("/repo");
    let ids = vec!["t.py::a".to_string()];
    let tests = build_tests(&ids, &[("t.py".to_string(), Some(3))], &[], rootdir);
    let errors = vec![("bad.py".to_string(), "ImportError: nope".to_string())];

    let doc = serde_json::to_value(discovery_doc(tests, &errors, rootdir)).unwrap();
    assert_eq!(doc["meta"]["kind"], "discovery");
    assert_eq!(doc["meta"]["runner"], "rstest");
    assert_eq!(doc["meta"]["schema"], 1);
    assert_eq!(doc["meta"]["count"], 1);
    assert_eq!(doc["meta"]["rootdir"], rootdir.to_string_lossy().as_ref());
    assert_eq!(doc["tests"][0]["nodeid"], "t.py::a");
    assert_eq!(
        doc["collect_errors"],
        serde_json::json!([{ "path": "bad.py", "longrepr": "ImportError: nope" }])
    );
}
