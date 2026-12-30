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
    assert_eq!(load_records(&path, "all"), None);

    let files = |secs| BTreeMap::from([("a_test.py".to_string(), cost(secs, secs, 1))]);
    save_to(&path, "all", files(1.0), false, &|_| None);
    save_to(&path, "-k one", files(2.0), false, &|_| None);
    assert_eq!(
        load_records(&path, "all").unwrap()["a_test.py"].cost.secs,
        1.0
    );
    assert_eq!(
        load_records(&path, "-k one").unwrap()["a_test.py"]
            .cost
            .secs,
        2.0
    );
    for i in 0..SELECTIONS_KEPT - 1 {
        save_to(&path, &format!("k{i}"), files(3.0), false, &|_| None);
    }
    assert_eq!(load_records(&path, "all"), None);
    assert!(load_records(&path, "-k one").is_some());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_test_lazy_collection_drops_from_an_unchanged_file_is_a_loss() {
    // pandas: test_setitem.py parametrizes over a dtype registry two other test
    // files add to when imported, so it has 253 tests alone and 255 after them.
    let dir = std::env::temp_dir().join(format!(
        "rstest-losses-{}-{}",
        std::process::id(),
        crate::time::now_epoch_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(SELECTED_FILES_FILE);
    let content = std::cell::RefCell::new("v1");
    let hash = |f: &str| (f != "gone.py").then(|| content.borrow().to_string());
    let save = |tests: &[(&str, usize)], lazy| {
        let files = tests
            .iter()
            .map(|&(f, n)| (f.to_string(), cost(1.0, 1.0, n)))
            .collect();
        save_to(&path, "all", files, lazy, &hash)
    };
    let loses = || any_loss(&load_records(&path, "all").unwrap(), &hash);

    assert!(save(&[("a.py", 255), ("b.py", 3), ("gone.py", 1)], false).is_empty());
    assert!(!loses());
    // Fewer in one file, none at all in another; a deleted file lost nothing.
    let loss = |file: &str, before, now| Loss {
        file: file.into(),
        before,
        now,
    };
    let losses = save(&[("a.py", 253)], true);
    assert_eq!(losses, [loss("a.py", 255, 253), loss("b.py", 3, 0)]);
    assert!(loses());
    // Said once, and kept even when lazy happens to find them again.
    assert!(save(&[("a.py", 255), ("b.py", 3)], true).is_empty());
    assert!(loses());
    // Full collection still finds them: the loss is lazy's.
    assert!(save(&[("a.py", 255), ("b.py", 3)], false).is_empty());
    assert!(loses());
    // Full finds no more than lazy did: something else dropped them.
    save(&[("a.py", 253)], false);
    assert!(!loses());

    // An edited file gets a new try, and its new count is no loss.
    save(&[("a.py", 255)], false);
    assert_eq!(save(&[("a.py", 253)], true).len(), 1);
    *content.borrow_mut() = "v2";
    assert!(!loses());
    assert!(save(&[("a.py", 200)], true).is_empty());
    assert!(!loses());
    let _ = std::fs::remove_dir_all(&dir);
}
