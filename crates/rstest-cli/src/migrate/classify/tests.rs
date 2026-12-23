use super::*;

#[test]
fn classify_by_pattern() {
    assert!(matches!(
        classify("<obj at 0x10ae4e660>-(10+0j)"),
        Kind::Address
    ));
    assert!(matches!(
        classify("efc8cccd-21d0-45ee-a84e-5b9e5f2ce0fd"),
        Kind::Uuid
    ));
    assert!(matches!(classify("06-14-2026 11:56:59"), Kind::Time));
    assert!(matches!(classify("plain-label-2"), Kind::Other));
}

#[test]
fn will_bail_only_address_and_uuid() {
    assert!(Kind::Address.will_bail());
    assert!(Kind::Uuid.will_bail());
    assert!(!Kind::Time.will_bail()); // stable enough within a run
    assert!(!Kind::Other.will_bail());
}

#[test]
fn split_param_uses_first_bracket_through_nested_repr() {
    // A param repr can contain brackets; the site is everything before the
    // FIRST '['. rfind would split inside the repr and lose the address.
    let nid = "test_any.py::test_x[MyModel({ class: Py(0x0000000a1e2c4010), defs: [] })]";
    let (site, param) = split_param(nid);
    assert_eq!(site, "test_any.py::test_x");
    assert!(param.contains("0x0000000a1e2c4010"));
    assert!(matches!(classify(param), Kind::Address));
}

#[test]
fn split_param_no_brackets() {
    let (site, param) = split_param("a.py::test_plain");
    assert_eq!(site, "a.py::test_plain");
    assert_eq!(param, "");
}

fn outcomes(files: &[&str]) -> Outcomes {
    files
        .iter()
        .map(|f| {
            let rec = crate::triage::Rec {
                phase: Phase::Pass,
                wall: 0.0,
                cpu: None,
                resource: None,
            };
            (format!("{f}::test_x"), rec)
        })
        .collect()
}

#[test]
fn loadfile_selection_widens_when_too_few_failing_files() {
    let scoped = vec!["/root/a.py".to_string(), "--rootdir=/root".to_string()];
    let args = vec!["-k".to_string(), "x".to_string()];
    let four = outcomes(&["a.py", "b.py", "c.py", "d.py"]);
    // One failing file of four: loadfile scoped to it alone is a serial
    // run, so it runs beside the whole selection (with -x lifted).
    let (sel, n) = loadfile_selection(scoped.clone(), 1, &four, &args);
    assert_eq!(n, 4);
    assert_eq!(sel, vec!["-k", "x", MAXFAIL_LIFT]);
    // Two failing files: still one busy worker (two dispatches per seed).
    assert_eq!(loadfile_selection(scoped.clone(), 2, &four, &args).1, 4);
    // Three can run two at once: keep the cheap scoped run.
    let (sel, n) = loadfile_selection(scoped.clone(), 3, &four, &args);
    assert_eq!((sel, n), (scoped.clone(), 3));
    // Nothing more to add: the suite is just the failing files.
    let two = outcomes(&["a.py", "b.py"]);
    let (sel, n) = loadfile_selection(scoped.clone(), 2, &two, &args);
    assert_eq!((sel, n), (scoped, 2));
}

#[test]
fn decide_covers_every_branch() {
    // (serial1, serial2, loadfile, wait_bound) -> verdict
    // fails both serial repeats -> not a parallelism issue.
    assert_eq!(
        decide(true, true, false, true, false, false),
        Verdict::NotParallel
    );
    assert_eq!(
        decide(true, true, false, false, false, false),
        Verdict::NotParallel
    );
    // serial repeats disagree -> intrinsic flake (either order).
    assert_eq!(
        decide(true, false, false, true, false, false),
        Verdict::IntrinsicFlake
    );
    assert_eq!(
        decide(false, true, false, false, true, false),
        Verdict::IntrinsicFlake
    );
    // passes serial, passes loadfile -> order dependency (cross-file).
    assert_eq!(
        decide(false, false, false, false, false, false),
        Verdict::OrderDependency
    );
    // passes serial, fails loadfile, wait-bound -> wall-clock.
    assert_eq!(
        decide(false, false, false, true, true, false),
        Verdict::WallClock
    );
    // passes serial, fails loadfile, NOT wait-bound -> isolation.
    assert_eq!(
        decide(false, false, false, true, false, false),
        Verdict::Isolation
    );
    // passes serial and loadfile, but alone in its file -> a cross-file
    // race (loadfile can't reorder a lone test); only that branch changes.
    assert_eq!(
        decide(false, false, false, false, false, true),
        Verdict::Race
    );
    assert_eq!(
        decide(false, false, false, true, false, true),
        Verdict::Isolation
    );
    assert_eq!(
        decide(true, true, false, false, false, true),
        Verdict::NotParallel
    );
}

#[test]
fn decide_whole_suite_serial_failure_is_not_parallel() {
    // Passes the scoped serial runs but fails the whole selection
    // serially: plain pytest fails it too, whatever the parallel signals.
    for (lf, wait, alone) in [
        (false, false, false),
        (true, false, false),
        (true, true, true),
    ] {
        assert_eq!(
            decide(false, false, true, lf, wait, alone),
            Verdict::NotParallel
        );
    }
    // Scoped serial disagreement still reads as a flake.
    assert_eq!(
        decide(true, false, true, false, false, false),
        Verdict::IntrinsicFlake
    );
}

#[test]
fn decide_wait_bound_only_splits_the_loadfile_failure() {
    // wait_bound must not override the serial/order branches - it only
    // distinguishes WallClock from Isolation once load+loadfile both fail.
    assert_eq!(
        decide(true, true, false, true, true, false),
        Verdict::NotParallel
    );
    assert_eq!(
        decide(false, false, false, false, true, false),
        Verdict::OrderDependency
    );
}

#[test]
fn kind_label_and_fix_distinct_per_variant() {
    // Every Kind has its own label and a non-empty, address/uuid-specific fix.
    for k in [Kind::Address, Kind::Uuid, Kind::Time, Kind::Other] {
        assert!(!k.label().is_empty());
        assert!(!k.fix().is_empty());
    }
    assert_eq!(Kind::Address.label(), "address");
    assert_eq!(Kind::Uuid.label(), "uuid");
    assert_eq!(Kind::Time.label(), "time");
    assert_eq!(Kind::Other.label(), "other");
    // The address fix names repr()/address; the uuid fix names uuid.
    assert!(Kind::Address.fix().contains("repr"));
    assert!(Kind::Uuid.fix().contains("uuid"));
    assert!(Kind::Time.fix().contains("clock"));
    // Labels are all distinct.
    let labels = [
        Kind::Address.label(),
        Kind::Uuid.label(),
        Kind::Time.label(),
        Kind::Other.label(),
    ];
    let unique: std::collections::HashSet<_> = labels.iter().collect();
    assert_eq!(unique.len(), 4);
}

#[test]
fn verdict_title_and_advice_present_for_every_variant() {
    let all = [
        Verdict::NotParallel,
        Verdict::IntrinsicFlake,
        Verdict::OrderDependency,
        Verdict::WallClock,
        Verdict::Isolation,
        Verdict::Race,
        Verdict::Inconclusive,
    ];
    for v in all {
        assert!(!v.title().is_empty());
        let (why, fix) = v.advice();
        assert!(!why.is_empty());
        assert!(!fix.is_empty());
    }
    // Titles are all distinct (they key the by-verdict grouping in check.rs).
    let titles: std::collections::HashSet<_> = all.iter().map(|v| v.title()).collect();
    assert_eq!(titles.len(), 7);
    // Spot-check the semantics carried in the advice text.
    assert!(Verdict::NotParallel.advice().0.contains("-n 0"));
    assert!(Verdict::WallClock.advice().0.contains("wait-bound"));
    assert!(Verdict::Inconclusive.advice().1.contains("migrate-check"));
}

fn collected(rootdir: Option<&str>) -> crate::triage::Collected {
    crate::triage::Collected {
        ids: Vec::new(),
        rootdir: rootdir.map(String::from),
        args_source: None,
        root_args: Vec::new(),
        inifile: None,
        order_flags: Vec::new(),
        confcutdir: None,
    }
}

#[test]
fn scoped_selection_without_a_rootdir_keeps_bare_paths() {
    // A failed collection, or one that reported no rootdir, leaves the
    // paths as-is and adds no pins (best effort; misses go INCONCLUSIVE).
    let files = ["a.py", "b.py"];
    let work = workdir().unwrap();
    for c in [None, Some(collected(None))] {
        let scoped = scoped_selection(&files, c.as_ref(), work.path()).unwrap();
        assert_eq!(scoped, ["a.py", "b.py"]);
    }
}

#[test]
fn scoped_selection_anchors_at_the_rootdir_and_pins_it() {
    let files = ["tests/a.py"];
    let work = workdir().unwrap();
    let root = work.path().join("root");
    let c = collected(Some(root.to_str().unwrap()));
    let scoped = scoped_selection(&files, Some(&c), work.path()).unwrap();
    assert_eq!(scoped[0], root.join("tests/a.py").display().to_string());
    // Followed by the same pins bisect uses; the cutoff defaults to the rootdir.
    let ini = pinned_inifile(None, work.path()).unwrap();
    assert_eq!(scoped[1..], child_pins(&root, &ini, &root)[..]);
}

#[test]
fn split_param_ends_with_bracket_but_no_open_is_left_whole() {
    // Defensive: a trailing ']' with no '[' isn't a param site - return whole.
    let (site, param) = split_param("weird]");
    assert_eq!(site, "weird]");
    assert_eq!(param, "");
}
