use clap::Parser;

use super::{add_quarantined, head_to_none, resolve_changed_base};
use crate::cli::Cli;
use crate::reporting::sink::Sink;

#[test]
fn head_to_none_maps_head_to_working_tree() {
    // HEAD is the "diff the working tree" sentinel => None for the git helpers.
    assert_eq!(head_to_none("HEAD"), None);
    assert_eq!(head_to_none("origin/main"), Some("origin/main"));
    assert_eq!(head_to_none("HEAD~3"), Some("HEAD~3"));
}

#[test]
fn resolve_changed_base_is_none_without_request() {
    // No --changed and no --changed-strict => no changed-selection, and
    // crucially no git shell-out (kept hermetic).
    assert!(
        resolve_changed_base(&Cli::parse_from(["rstest"]), &mut Sink::captured().0)
            .unwrap()
            .is_none()
    );
}

#[test]
fn quarantined_failures_join_the_selection_as_whole_files() {
    use crate::select::Selection;
    let root = std::env::temp_dir().join(format!("rstest-add-quarantined-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("test_q.py"), "").unwrap();
    let failed = ["test_q.py::test_a", "test_q.py::test_b", "gone.py::test_c"].map(String::from);
    let mut sink = Sink::captured().0;

    let mut sel = Selection::Tests(vec!["test_q.py::test_a".into(), "test_z.py".into()]);
    add_quarantined(&mut sel, &failed, &root, &mut sink);
    let Selection::Tests(tests) = &sel else {
        panic!("still a selection")
    };
    let want: Vec<std::path::PathBuf> = vec!["test_z.py".into(), "test_q.py".into()];
    assert_eq!(*tests, want);

    let mut full = Selection::FullRun("config".into());
    add_quarantined(&mut full, &failed, &root, &mut sink);
    assert!(matches!(full, Selection::FullRun(_)));
    std::fs::remove_dir_all(&root).ok();
}
