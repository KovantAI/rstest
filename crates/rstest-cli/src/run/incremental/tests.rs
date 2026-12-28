use super::{incremental_config, resolve_budget, warn_incremental_conflicts};

fn sv(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

#[test]
fn incremental_config_threads_cov_scope() {
    // Wiring guard for resolve_incremental's config seam: under a narrowed
    // --cov — on the CLI or only in the ini addopts — the fingerprint MUST
    // fold unmeasured first-party source. If the scope is ever dropped,
    // editing coverage-invisible code would not move the fp -> a silent
    // false-green.
    let scope = std::env::temp_dir().join(format!("rstest-wiring-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scope);
    std::fs::create_dir_all(scope.join("pkg")).unwrap();
    std::fs::create_dir_all(scope.join("other")).unwrap();
    std::fs::write(scope.join("pkg/mod.py"), b"x = 1\n").unwrap();
    std::fs::write(scope.join("other/mod.py"), b"y = 1\n").unwrap();
    let fp = |args: &[&str]| incremental_config(&scope, &scope, &sv(args)).1.fp;

    // Under --cov=pkg, editing out-of-scope other/mod.py MUST move the fp.
    let before = fp(&["--cov=pkg"]);
    std::fs::write(scope.join("other/mod.py"), b"y = 2\n").unwrap();
    assert_ne!(
        before,
        fp(&["--cov=pkg"]),
        "out-of-scope edit must bust under --cov=pkg"
    );

    // Sanity: no --cov does NOT fold out-of-scope source, so the same edit
    // leaves the fp stable — proving the difference above is scoping.
    let wt = fp(&[]);
    std::fs::write(scope.join("other/mod.py"), b"y = 3\n").unwrap();
    assert_eq!(wt, fp(&[]), "no --cov: out-of-scope source is not folded");

    // --cov=pkg only in the ini addopts narrows just the same.
    std::fs::write(scope.join("pytest.ini"), b"[pytest]\naddopts = --cov=pkg\n").unwrap();
    let (cov, _) = incremental_config(&scope, &scope, &sv(&[]));
    assert_eq!(cov.sources, vec!["pkg"], "addopts --cov must be seen");
    let before = fp(&[]);
    std::fs::write(scope.join("other/mod.py"), b"y = 4\n").unwrap();
    assert_ne!(before, fp(&[]), "addopts-only --cov=pkg must fold other/");

    // A later run WITHOUT --cov reuses the recorded scope of the run that
    // wrote the index: other/ still folds. With nothing recorded, the
    // index's scope is unknown and the state says so.
    std::fs::remove_file(scope.join("pytest.ini")).unwrap();
    let (_, state) = incremental_config(&scope, &scope, &sv(&[]));
    assert_eq!(state.index_cov_args, None, "nothing recorded yet");
    let (_, cov_run) = incremental_config(&scope, &scope, &sv(&["--cov=pkg"]));
    crate::incremental::coverage_skip::record(
        &scope,
        &cov_run,
        Default::default(),
        Default::default(),
        &Default::default(),
        None,
        &Default::default(),
    );
    let (cov, plain) = incremental_config(&scope, &scope, &sv(&[]));
    assert_eq!(plain.index_cov_args, Some(sv(&["--cov=pkg"])));
    assert_eq!(cov.sources, vec!["pkg"]);
    std::fs::write(scope.join("other/mod.py"), b"y = 5\n").unwrap();
    assert_ne!(plain.fp, fp(&[]), "no-cov run still folds other/");
    let _ = std::fs::remove_dir_all(&scope);
}

#[test]
fn resolve_budget_parses_and_refuses_what_it_cannot_pick_from() {
    let ok = |spec| resolve_budget(Some(spec), true, false, "load");
    assert_eq!(resolve_budget(None, false, true, "each").unwrap(), None);
    assert_eq!(ok("90s").unwrap(), Some(90));
    assert_eq!(ok("5m").unwrap(), Some(300));
    assert_eq!(ok("45").unwrap(), Some(45));
    let err = |r: anyhow::Result<Option<u64>>| r.unwrap_err().to_string();
    assert!(err(ok("soon")).starts_with("--budget: invalid duration"));
    assert!(err(ok("0s")).contains("more than 0s"));
    let r = resolve_budget(Some("90s"), false, false, "load");
    assert!(err(r).contains("needs the parallel pool"));
    assert!(err(resolve_budget(Some("90s"), true, true, "load")).contains("--collect lazy"));
    assert!(err(resolve_budget(Some("90s"), true, false, "each")).contains("--dist each"));
    // Affinity modes still dispatch tests: allowed.
    assert!(resolve_budget(Some("90s"), true, false, "loadfile").is_ok());
}

#[test]
fn warn_incremental_conflicts_picks_the_first_applicable_note() {
    let note = |inc, sg, ch, active| {
        let mut buf = Vec::new();
        warn_incremental_conflicts(&mut buf, inc, sg, ch, active);
        String::from_utf8(buf).unwrap()
    };
    // --since-green wins first.
    assert!(note(true, true, true, false).contains("--since-green takes precedence"));
    // Then --changed.
    assert!(note(true, false, true, false).contains("--changed owns selection"));
    // Then the not-active fallback.
    assert!(note(true, false, false, false).contains("needs the parallel pool"));
    // Active + no conflict => silent; --incremental off => silent.
    assert!(note(true, false, false, true).is_empty());
    assert!(note(false, true, true, false).is_empty());
}
