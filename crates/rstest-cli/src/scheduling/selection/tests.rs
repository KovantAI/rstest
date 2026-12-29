use super::*;

fn cost(secs: f64, longest: f64, tests: usize) -> FileCost {
    FileCost {
        secs,
        longest,
        tests,
    }
}

#[test]
fn file_costs_leave_out_deselected_tests_that_share_a_file() {
    // agent-library (2026-12-29): the default run selects 10 tests of a file
    // whose 20 deselected ones are cached at 1,662s. Narrowed by file alone,
    // those 1,662s counted for every default run.
    let durations = HashMap::from([
        ("bench_test.py::fast".to_string(), 0.5),
        ("bench_test.py::opt_in".to_string(), 1_662.0),
        ("a_test.py::t1".to_string(), 1.0),
        ("a_test.py::t2".to_string(), 2.0),
        ("only_opt_in_test.py::t".to_string(), 90.0),
    ]);
    let all = file_costs(&durations, None);
    assert_eq!(all["a_test.py"], cost(3.0, 2.0, 2));
    assert_eq!(all["bench_test.py"], cost(1_662.5, 1_662.0, 2));
    assert_eq!(all.len(), 3);

    let selected = FileCosts::from([
        ("bench_test.py".to_string(), cost(0.5, 0.5, 1)),
        ("a_test.py".to_string(), cost(3.0, 2.0, 2)),
        // Edited or deleted since: the duration cache dropped it.
        ("gone_test.py".to_string(), cost(7.0, 7.0, 1)),
    ]);
    let run = file_costs(&durations, Some(&selected));
    assert_eq!(run["bench_test.py"], cost(0.5, 0.5, 1));
    assert_eq!(run["a_test.py"], cost(3.0, 2.0, 2));
    assert_eq!(run.len(), 2);
}

#[test]
fn selections_are_kept_apart_and_the_oldest_drops_out() {
    let dir = std::env::temp_dir().join(format!(
        "rstest-selection-{}-{}",
        std::process::id(),
        crate::time::now_epoch_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(SELECTED_FILES_FILE);
    // The unversioned list older versions wrote reads as unrecorded.
    std::fs::write(&path, r#"[["all",["a_test.py"]]]"#).unwrap();
    assert_eq!(load_from(&path, "all"), None);

    let files = |secs| BTreeMap::from([("a_test.py".to_string(), cost(secs, secs, 1))]);
    save_to(&path, "all", files(1.0));
    save_to(&path, "-k one", files(2.0));
    assert_eq!(load_from(&path, "all").unwrap()["a_test.py"].secs, 1.0);
    assert_eq!(load_from(&path, "-k one").unwrap()["a_test.py"].secs, 2.0);
    for i in 0..SELECTIONS_KEPT - 1 {
        save_to(&path, &format!("k{i}"), files(3.0));
    }
    assert_eq!(load_from(&path, "all"), None);
    assert!(load_from(&path, "-k one").is_some());
    let _ = std::fs::remove_dir_all(&dir);
}
