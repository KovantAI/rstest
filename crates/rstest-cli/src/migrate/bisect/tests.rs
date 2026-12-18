use super::*;

fn ids(names: &[&str]) -> Vec<String> {
    names.iter().map(|s| s.to_string()).collect()
}

/// An oracle that never runs out of budget.
fn contains(needles: &'static [&'static str]) -> impl FnMut(&[String]) -> Result<Option<bool>> {
    move |s| Ok(Some(needles.iter().all(|n| s.iter().any(|x| x == n))))
}

#[test]
fn ddmin_finds_the_single_polluter() {
    // Interesting iff the subset contains "poison". ddmin must shrink a
    // 6-element predecessor list to exactly ["poison"].
    let preds = ids(&["a", "b", "poison", "c", "d", "e"]);
    let (out, capped) = ddmin(&preds, contains(&["poison"])).unwrap();
    assert_eq!(out, ids(&["poison"]));
    assert!(!capped);
}

#[test]
fn ddmin_keeps_an_interacting_pair() {
    // Interesting only when BOTH "p" and "q" are present (a two-test
    // interaction). ddmin can't drop either, so both survive.
    let preds = ids(&["p", "x", "y", "q", "z"]);
    let (out, _) = ddmin(&preds, contains(&["p", "q"])).unwrap();
    assert!(out.contains(&"p".to_string()) && out.contains(&"q".to_string()));
    // and it minimized away the irrelevant tests.
    assert!(!out.contains(&"x".to_string()));
}

#[test]
fn ddmin_single_element_is_returned_as_is() {
    let preds = ids(&["only"]);
    let (out, capped) = ddmin(&preds, |s| Ok(Some(!s.is_empty()))).unwrap();
    assert_eq!(out, ids(&["only"]));
    assert!(!capped);
}

#[test]
fn ddmin_propagates_oracle_errors() {
    let preds = ids(&["a", "b"]);
    let r = ddmin(&preds, |_| Err(anyhow::anyhow!("boom")));
    assert!(r.is_err());
}

#[test]
fn ddmin_propagates_errors_from_the_complement_pass() {
    // Subsets are never interesting on their own; the first complement
    // query errors. The error must surface, not be swallowed as "false".
    // 3 items: n=2 asks 2 subsets (no complements at two chunks), n=3
    // asks 3 singletons, then the first complement (call 6) errors.
    let preds = ids(&["a", "b", "c"]);
    let mut calls = 0;
    let r = ddmin(&preds, |_| {
        calls += 1;
        if calls > 5 {
            Err(anyhow::anyhow!("boom"))
        } else {
            Ok(Some(false))
        }
    });
    assert!(r.is_err());
    assert_eq!(calls, 6);
}

#[test]
fn ddmin_never_asks_the_same_set_twice_at_two_chunks() {
    // A pair split across the halves: at n=2 the complements equal the
    // halves already asked, so asking them again only burns budget.
    let preds = ids(&["p", "a", "b", "c", "q", "d"]);
    let mut asked: Vec<Vec<String>> = Vec::new();
    let mut oracle = contains(&["p", "q"]);
    let (out, _) = ddmin(&preds, |s| {
        asked.push(s.to_vec());
        oracle(s)
    })
    .unwrap();
    assert_eq!(out, ids(&["p", "q"]));
    // The first two asks are the halves; neither is re-asked right after.
    assert_eq!(asked[0], ids(&["p", "a", "b"]));
    assert_eq!(asked[1], ids(&["c", "q", "d"]));
    assert_ne!(asked[2], asked[1]);
    assert_ne!(asked[2], asked[0]);
}

#[test]
fn ddmin_empty_input_asks_nothing() {
    let (out, capped) = ddmin(&[], |_| panic!("oracle must not run")).unwrap();
    assert!(out.is_empty());
    assert!(!capped);
}

#[test]
fn ddmin_never_interesting_returns_the_input() {
    // Nothing smaller reproduces: ddmin stops at full granularity and
    // returns the set it started from, not flagged as capped.
    let preds = ids(&["a", "b", "c", "d"]);
    let (out, capped) = ddmin(&preds, |_| Ok(Some(false))).unwrap();
    assert_eq!(out, preds);
    assert!(!capped);
}

#[test]
fn ddmin_stops_at_once_when_the_budget_is_spent() {
    // The oracle narrows once, then runs dry. ddmin must return the
    // narrowed set flagged capped, and never ask again after `None`.
    let preds: Vec<String> = (0..16).map(|i| format!("t{i}")).collect();
    let mut calls = 0;
    let (out, capped) = ddmin(&preds, |_| {
        calls += 1;
        assert!(calls <= 2, "oracle asked after the budget ran out");
        Ok((calls == 1).then_some(true))
    })
    .unwrap();
    assert!(capped);
    assert_eq!(out, preds[..8].to_vec());
}

#[test]
fn ddmin_spending_the_last_run_on_a_finished_search_is_not_capped() {
    // Budget exactly large enough: the last run finishes the search, so
    // the budget hits 0 without ddmin ever seeing `None`. The result is
    // 1-minimal and must not be flagged capped.
    let preds = ids(&["a", "poison"]);
    let mut budget: u32 = 2;
    let mut oracle = contains(&["poison"]);
    let (out, capped) = ddmin(&preds, |s| {
        budget = budget.checked_sub(1).expect("asked past the budget");
        oracle(s)
    })
    .unwrap();
    assert_eq!(out, ids(&["poison"]));
    assert!(!capped);
    assert_eq!(budget, 0);
}

#[test]
fn ddmin_stops_when_the_budget_runs_out_in_the_complement_pass() {
    // 4 items: n=2 asks 2 halves, n=4 asks 4 singletons (all no), then the
    // first complement finds the budget spent. ddmin must stop right
    // there, capped, with the set it had.
    let preds = ids(&["a", "b", "c", "d"]);
    let mut calls = 0;
    let (out, capped) = ddmin(&preds, |_| {
        calls += 1;
        Ok(if calls <= 6 { Some(false) } else { None })
    })
    .unwrap();
    assert!(capped);
    assert_eq!(out, preds);
    assert_eq!(calls, 7, "no ask after the budget ran out");
}

#[test]
fn ddmin_finds_the_last_polluter_in_a_long_list() {
    let names: Vec<String> = (0..37).map(|i| format!("t{i}")).collect();
    let (out, _) = ddmin(&names, contains(&["t36"])).unwrap();
    assert_eq!(out, ids(&["t36"]));
}

#[test]
fn ddmin_pair_is_exactly_one_minimal() {
    let preds = ids(&["a", "p", "b", "c", "q", "d", "e"]);
    let (out, _) = ddmin(&preds, contains(&["p", "q"])).unwrap();
    assert_eq!(out, ids(&["p", "q"]));
}

#[test]
fn reproduces_with_no_budget_runs_nothing() {
    // budget 0 short-circuits before spawning a session, and leaves the
    // budget at 0 (no underflow).
    let pins = Pins {
        cache_root: PathBuf::from("/nonexistent"),
    };
    let mut r = Runner {
        python: Path::new("/nonexistent/python"),
        victim: "t::v",
        rootdir: Path::new("/nonexistent"),
        pins: &pins,
        pytest_args: &[],
        budget: 0,
    };
    assert_eq!(r.reproduces(&ids(&["t::a"])).unwrap(), None);
    assert_eq!(r.budget, 0);
}

fn rec(phase: Phase) -> super::super::Rec {
    super::super::Rec {
        phase,
        wall: 0.0,
        cpu: None,
        resource: None,
    }
}

#[test]
fn victim_failed_reads_the_victims_phase() {
    let mut out = Outcomes::new();
    out.insert("t::bad".into(), rec(Phase::Fail));
    out.insert("t::ok".into(), rec(Phase::Pass));
    assert!(victim_failed(&out, "t::bad").unwrap());
    assert!(!victim_failed(&out, "t::ok").unwrap());
}

#[test]
fn victim_missing_from_the_run_is_an_error_not_a_pass() {
    // A victim that never ran (an unresolvable id, a deselecting option)
    // must not read as "passes", or bisect reports a wrong verdict.
    let err = victim_failed(&Outcomes::new(), "t::gone").unwrap_err();
    assert!(err.to_string().contains("t::gone did not run"), "{err}");
}

#[test]
fn argsfile_lists_absolute_ids_one_per_line() {
    // A real absolute root: `/root` has no drive on Windows.
    let root = std::env::temp_dir();
    let body = argsfile_body(&root, &ids(&["tests/a.py::t[x y]", "b.py::C::m"]));
    let lines: Vec<&str> = body.lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[0].ends_with("tests/a.py::t[x y]"), "{body}");
    assert!(Path::new(lines[0].split("::").next().unwrap()).is_absolute());
    assert!(lines[1].ends_with("b.py::C::m"), "{body}");
}

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rstest-bisect-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("tests")).unwrap();
    std::fs::write(d.join("tests").join("test_a.py"), "").unwrap();
    strip_verbatim(d.canonicalize().unwrap())
}

#[test]
fn resolve_nodeid_exact_match() {
    let collected = ids(&["tests/test_a.py::t"]);
    let got = resolve_nodeid(
        "tests/test_a.py::t",
        &collected,
        Path::new("/x"),
        Path::new("/x"),
    );
    assert_eq!(got.as_deref(), Some("tests/test_a.py::t"));
}

#[test]
fn resolve_nodeid_rebases_a_cwd_relative_id() {
    let root = scratch("resolve");
    let collected = ids(&["tests/test_a.py::t[1]"]);
    let got = resolve_nodeid("test_a.py::t[1]", &collected, &root.join("tests"), &root);
    let miss = resolve_nodeid("test_a.py::other", &collected, &root.join("tests"), &root);
    let absent = resolve_nodeid("nope.py::t", &collected, &root.join("tests"), &root);
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(got.as_deref(), Some("tests/test_a.py::t[1]"));
    assert_eq!(miss, None);
    assert_eq!(absent, None);
}

#[test]
fn resolve_nodeid_prefers_the_cwd_relative_reading() {
    // From `tests/`, `test_a.py::t` is `tests/test_a.py::t` to pytest,
    // even when the rootdir holds its own `test_a.py::t`.
    let root = scratch("clash");
    std::fs::write(root.join("test_a.py"), "").unwrap();
    let collected = ids(&["test_a.py::t", "tests/test_a.py::t"]);
    let from_tests = resolve_nodeid("test_a.py::t", &collected, &root.join("tests"), &root);
    let from_root = resolve_nodeid("test_a.py::t", &collected, &root, &root);
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(from_tests.as_deref(), Some("tests/test_a.py::t"));
    assert_eq!(from_root.as_deref(), Some("test_a.py::t"));
}

#[test]
fn resolve_nodeid_outside_the_rootdir_is_not_found() {
    let root = scratch("outside");
    let collected = ids(&["tests/test_a.py::t"]);
    let got = resolve_nodeid(
        "test_a.py::t",
        &collected,
        &root.join("tests"),
        Path::new("/elsewhere"),
    );
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(got, None);
}

#[test]
fn shell_quote_leaves_safe_ids_and_quotes_the_rest() {
    assert_eq!(shell_quote("tests/a.py::t"), "tests/a.py::t");
    assert_eq!(shell_quote("-n"), "-n");
    assert_eq!(shell_quote("a.py::t[1-x]"), "'a.py::t[1-x]'");
    assert_eq!(shell_quote("a.py::t[x y]"), "'a.py::t[x y]'");
    assert_eq!(shell_quote("it's"), r"'it'\''s'");
    assert_eq!(shell_quote(""), "''");
}

#[test]
fn cwd_relative_rebases_ids_onto_the_invocation_dir() {
    let root = Path::new("/r");
    assert_eq!(cwd_relative(root, root, "a.py::t[1]"), "a.py::t[1]");
    assert_eq!(
        cwd_relative(Path::new("/r/tests/unit"), root, "tests/int/b.py::t"),
        "../int/b.py::t"
    );
    assert_eq!(
        cwd_relative(Path::new("/r/tests"), root, "tests/b.py::C::m"),
        "b.py::C::m"
    );
}

#[test]
fn cwd_relative_without_a_shared_root_stays_absolute() {
    // No component in common (another Windows drive; here a relative cwd
    // against an absolute rootdir): `..` can't bridge it, so the id keeps
    // the rootdir's absolute path.
    let root = std::env::temp_dir();
    let got = cwd_relative(Path::new("elsewhere"), &root, "t.py::x");
    assert_eq!(got, format!("{}::x", root.join("t.py").display()));
}

#[test]
fn repro_command_quotes_and_keeps_options_verbatim() {
    let root = Path::new("/r");
    let args = ids(&["-c", "sub/pytest.ini", "-p", "no:cacheprovider"]);
    let at_root = ReproCtx {
        cwd: root,
        rootdir: root,
        inifile: None,
        fresh_cache: false,
        lift_maxfail: false,
        python_flag: None,
        pytest_args: &[],
    };
    assert_eq!(
        repro_command(&at_root, &ids(&["a.py::p"]), "a.py::v[1]"),
        "rstest -n 0 --auto-quarantine=0 -p no:randomly a.py::p 'a.py::v[1]'"
    );
    // From a subdirectory: no `cd`, ids go cwd-relative, so a relative
    // option (`-c sub/pytest.ini`) still points where the user meant.
    let below = ReproCtx {
        cwd: Path::new("/r/tests/unit"),
        rootdir: root,
        inifile: Some(Path::new("/r/pytest.ini")),
        fresh_cache: false,
        lift_maxfail: false,
        python_flag: Some("/my venv/bin/python"),
        pytest_args: &args,
    };
    assert_eq!(
            repro_command(&below, &ids(&["tests/int/a.py::p"]), "tests/unit/v.py::v"),
            "rstest -n 0 --auto-quarantine=0 --python '/my venv/bin/python' -p no:randomly -c sub/pytest.ini \
             -p no:cacheprovider ../int/a.py::p v.py::v"
        );
}

#[test]
fn repro_command_pins_the_rootdir_under_a_nested_config() {
    let root = scratch("nested");
    std::fs::create_dir_all(root.join("pkg").join("tests")).unwrap();
    std::fs::write(root.join("pkg").join("pytest.ini"), "[pytest]\n").unwrap();
    let ini = root.join("pytest.ini");
    let ctx = ReproCtx {
        cwd: &root,
        rootdir: &root,
        inifile: Some(&ini),
        fresh_cache: false,
        lift_maxfail: false,
        python_flag: None,
        pytest_args: &[],
    };
    let nested = repro_command(&ctx, &[], "pkg/tests/test_v.py::v");
    let flat = repro_command(&ctx, &[], "tests/test_a.py::v");
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(
            nested,
            // Paths go through shell_quote: a Windows path (`C:\...`) is quoted.
            format!(
                "rstest -n 0 --auto-quarantine=0 -p no:randomly --rootdir {} -c {} pkg/tests/test_v.py::v",
                shell_quote(&root.display().to_string()),
                shell_quote(&ini.display().to_string())
            )
        );
    assert_eq!(
        flat,
        "rstest -n 0 --auto-quarantine=0 -p no:randomly tests/test_a.py::v"
    );
}

#[test]
fn repro_command_without_a_config_pins_an_empty_one() {
    // No config loaded, but a nested one would claim the victim: the
    // printed command can't point at bisect's deleted stand-in, so it uses
    // an always-present empty file and pins the conftest cutoff too.
    let root = scratch("noconfig");
    std::fs::create_dir_all(root.join("pkg")).unwrap();
    std::fs::write(root.join("pkg").join("pytest.ini"), "[pytest]\n").unwrap();
    let ctx = ReproCtx {
        cwd: &root,
        rootdir: &root,
        inifile: None,
        fresh_cache: false,
        lift_maxfail: false,
        python_flag: None,
        pytest_args: &[],
    };
    let cmd = repro_command(&ctx, &[], "pkg/test_v.py::v");
    let _ = std::fs::remove_dir_all(&root);
    let r = shell_quote(&root.display().to_string());
    assert_eq!(
            cmd,
            format!(
                "rstest -n 0 --auto-quarantine=0 -p no:randomly --rootdir {r} -c {NULL_CONFIG} --confcutdir {r} \
                 pkg/test_v.py::v"
            )
        );
}

#[test]
fn a_nearer_setup_py_counts_as_re_rooting() {
    // With no config file, pytest roots at the nearest setup.py above the
    // tests; one below the suite's rootdir would re-root a plain run.
    let root = scratch("setuppy");
    std::fs::write(root.join("tests").join("setup.py"), "").unwrap();
    let got = under_nested_config(&root, &root.join("tests").join("test_a.py"));
    let _ = std::fs::remove_dir_all(&root);
    assert!(got);
}

#[test]
fn under_nested_config_stops_at_the_rootdir() {
    let root = scratch("nestedstop");
    std::fs::write(root.join("pytest.ini"), "[pytest]\n").unwrap();
    // The rootdir's own config is not "nested".
    let got = under_nested_config(&root, &root.join("tests").join("test_a.py"));
    let _ = std::fs::remove_dir_all(&root);
    assert!(!got);
}

#[test]
fn child_pins_carry_rootdir_config_and_cutoff() {
    let pins = child_pins(Path::new("/r"), Path::new("/t/pytest.ini"), Path::new("/r"));
    assert_eq!(
        pins,
        ids(&[
            "--rootdir",
            "/r",
            "-c",
            "/t/pytest.ini",
            "--confcutdir",
            "/r",
        ])
    );
}

#[test]
fn session_pins_give_every_session_its_own_empty_cache() {
    let pins = Pins {
        cache_root: PathBuf::from("/w/cache"),
    };
    let a = pins.session(&ids(&["-k", "x"]));
    let b = pins.session(&[]);
    assert_eq!(&a[..3], &ids(&["-p", "no:randomly", "-o"])[..]);
    let prefix = format!("cache_dir={}", Path::new("/w/cache").join("s").display());
    assert!(a[3].starts_with(&prefix), "{a:?}");
    assert_eq!(&a[4..], &ids(&["-k", "x"])[..]);
    // A new directory per session, never `--cache-clear` (which needs
    // the cacheprovider loaded).
    assert_ne!(a[3], b[3]);
    assert!(!a.iter().any(|x| x == "--cache-clear"));
}

#[test]
fn only_cache_driven_flags_need_a_fresh_cache() {
    assert!(needs_fresh_cache(&ids(&["--ff"])));
    assert!(needs_fresh_cache(&ids(&["--maxfail", "--lf"])));
    assert!(!needs_fresh_cache(&ids(&["--maxfail"])));
    assert!(!needs_fresh_cache(&[]));
    for f in BLOCKING_ORDER_FLAGS {
        assert!(
            !needs_fresh_cache(&ids(&[f])),
            "{f} is refused, not refreshed"
        );
    }
}

#[test]
fn pinned_inifile_uses_the_loaded_config_or_a_blank_stand_in() {
    let work = workdir().unwrap();
    let real = pinned_inifile(Some("/r/pytest.ini"), &work.0).unwrap();
    assert_eq!(real, Path::new("/r/pytest.ini"));
    assert!(
        !work.0.join("config").exists(),
        "no stand-in when a config loaded"
    );
    let blank = pinned_inifile(None, &work.0).unwrap();
    assert_eq!(std::fs::read_to_string(&blank).unwrap(), "[pytest]\n");
    // Alone in its own directory.
    let siblings = std::fs::read_dir(blank.parent().unwrap()).unwrap().count();
    assert_eq!(siblings, 1);
    let dir = work.0.clone();
    drop(work);
    assert!(!dir.exists(), "the workdir goes on drop");
}

#[test]
fn an_empty_nested_pytest_ini_counts_as_re_rooting() {
    // pytest takes a pytest.ini as the config even with no [pytest]
    // section, so an empty one re-roots a plain run just the same.
    let root = scratch("emptyini");
    std::fs::write(root.join("tests").join("pytest.ini"), "").unwrap();
    let got = under_nested_config(&root, &root.join("tests").join("test_a.py"));
    let _ = std::fs::remove_dir_all(&root);
    assert!(got);
}

#[test]
fn repro_command_lifts_maxfail_after_the_users_args() {
    let root = Path::new("/r");
    let args = ids(&["-x"]);
    let ctx = ReproCtx {
        cwd: root,
        rootdir: root,
        inifile: None,
        fresh_cache: false,
        lift_maxfail: true,
        python_flag: None,
        pytest_args: &args,
    };
    // After the user's `-x`, so it wins (the last --maxfail does).
    assert_eq!(
        repro_command(&ctx, &ids(&["a.py::p"]), "a.py::v"),
        "rstest -n 0 --auto-quarantine=0 -p no:randomly -x --maxfail=0 a.py::p a.py::v"
    );
}

#[test]
fn repro_command_with_ff_gets_a_fresh_cache() {
    let root = Path::new("/r");
    let ctx = ReproCtx {
        cwd: root,
        rootdir: root,
        inifile: None,
        fresh_cache: true,
        lift_maxfail: false,
        python_flag: None,
        pytest_args: &[],
    };
    let cache = std::env::temp_dir().join("rstest-bisect-repro-cache");
    assert_eq!(
        repro_command(&ctx, &[], "a.py::v"),
        format!(
            "rstest -n 0 --auto-quarantine=0 -p no:randomly -o {} --cache-clear a.py::v",
            shell_quote(&format!("cache_dir={}", cache.display()))
        )
    );
}

#[test]
fn write_error_json_records_a_run_without_a_verdict() {
    let p = tmp_json("err");
    write_error_json(Some(&p), "t::v", "boom").unwrap();
    let doc = read(&p);
    assert_eq!(doc["nodeid"], "t::v");
    assert_eq!(doc["order_dependent"], false);
    assert_eq!(doc["culprits"], serde_json::json!([]));
    assert!(doc["reproduce_command"].is_null());
    assert_eq!(doc["error"], "boom");
    write_error_json(None, "t::v", "boom").unwrap();
}

fn tmp_json(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!("rstest-bisect-{tag}-{}.json", std::process::id()))
}

fn read(p: &Path) -> serde_json::Value {
    let doc = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
    let _ = std::fs::remove_file(p);
    doc
}

#[test]
fn write_json_without_a_path_is_a_noop() {
    write_json(
        None,
        "t::v",
        Path::new("/r"),
        Path::new("/r"),
        &ids(&["t::a"]),
        Some("x"),
    )
    .unwrap();
}

#[test]
fn write_json_order_dependent_doc() {
    let p = tmp_json("od");
    let cmd = "rstest -n 0 t::a t::b t::v";
    write_json(
        Some(&p),
        "t::v",
        Path::new("/r"),
        Path::new("/r/sub"),
        &ids(&["t::a", "t::b"]),
        Some(cmd),
    )
    .unwrap();
    let doc = read(&p);
    assert_eq!(doc["meta"]["kind"], "bisect");
    assert_eq!(doc["meta"]["runner"], "rstest");
    assert_eq!(doc["meta"]["schema"], 1);
    assert_eq!(doc["nodeid"], "t::v");
    assert_eq!(doc["rootdir"], "/r");
    assert_eq!(doc["cwd"], "/r/sub");
    assert_eq!(doc["order_dependent"], true);
    assert_eq!(doc["culprits"], serde_json::json!(["t::a", "t::b"]));
    assert_eq!(doc["reproduce_command"], cmd);
}

#[test]
fn write_json_not_order_dependent_has_null_command() {
    let p = tmp_json("nod");
    write_json(
        Some(&p),
        "t::v",
        Path::new("/r"),
        Path::new("/r"),
        &[],
        None,
    )
    .unwrap();
    let doc = read(&p);
    assert_eq!(doc["order_dependent"], false);
    assert_eq!(doc["culprits"], serde_json::json!([]));
    assert!(doc["reproduce_command"].is_null());
}

#[test]
fn write_json_unwritable_path_errors() {
    // Parent is a regular file: no directory can be created under it.
    let blocker = std::env::temp_dir().join(format!("rstest-bisect-file-{}", std::process::id()));
    std::fs::write(&blocker, b"").unwrap();
    let p = blocker.join("out.json");
    assert!(write_json(
        Some(&p),
        "t::v",
        Path::new("/r"),
        Path::new("/r"),
        &[],
        None
    )
    .is_err());
}

#[test]
fn report_single_culprit() {
    let (mut sink, cap) = Sink::captured();
    print_report(
        &mut sink,
        "t::v",
        &ids(&["t::a"]),
        "rstest -n 0 t::a t::v",
        false,
    );
    let out = cap.out();
    assert!(out.contains("victim:   t::v"), "{out}");
    assert!(out.contains("culprit: 1 predecessor test(s)"), "{out}");
    assert!(out.contains("    t::a\n"), "{out}");
    assert!(out.contains("    rstest -n 0 t::a t::v\n"), "{out}");
    assert!(!out.contains("run budget reached"), "{out}");
}

#[test]
fn report_plural_culprits_and_budget_cap() {
    let (mut sink, cap) = Sink::captured();
    print_report(&mut sink, "t::v", &ids(&["t::a", "t::b"]), "x", true);
    let out = cap.out();
    assert!(out.contains("culprits: 2 predecessor test(s)"), "{out}");
    assert!(out.contains("run budget reached"), "{out}");
}
