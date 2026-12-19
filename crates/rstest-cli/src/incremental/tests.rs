use super::*;

fn tmp(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("rstest-incr-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

const FP: &str = "fp-A";

/// Takes the held lock: it spawns `git`, which resolves through PATH that
/// a sibling test may be shimming.
fn git(_held: &crate::test_env::Held, dir: &Path, args: &[&str]) {
    let ok = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?}");
}

#[test]
fn checkout_dirty_sees_edits_outside_the_rootdir() {
    let held = crate::test_env::lock();
    // Config in tests/, code in src/: the rootdir is tests/.
    let repo = tmp("checkout-dirty");
    std::fs::create_dir_all(repo.join("tests")).unwrap();
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join("tests").join("pytest.ini"), "[pytest]\n").unwrap();
    std::fs::write(repo.join("src").join("m.py"), "x = 1\n").unwrap();
    git(&held, &repo, &["init", "-q"]);
    git(&held, &repo, &["add", "."]);
    git(&held, &repo, &["commit", "-qm", "init"]);
    let tests = repo.join("tests");
    assert!(!checkout_dirty(&tests, &[]));
    std::fs::write(repo.join("src").join("m.py"), "x = 2\n").unwrap();
    assert!(!tree_dirty(&tests, &[]), "rootdir-scoped, by design");
    assert!(checkout_dirty(&tests, &[]));
    std::fs::remove_dir_all(&repo).ok();
}

#[test]
fn untracked_tool_artifacts_leave_the_tree_clean() {
    let held = crate::test_env::lock();
    // `--cov-report=json|lcov` and Hypothesis leave these untracked; the
    // stock Python .gitignore misses them. Counting them would stamp every
    // later run -dirty and freeze the since-green baseline for good.
    let repo = tmp("artifacts-clean");
    std::fs::write(repo.join("pytest.ini"), "[pytest]\n").unwrap();
    git(&held, &repo, &["init", "-q"]);
    git(&held, &repo, &["add", "."]);
    git(&held, &repo, &["commit", "-qm", "init"]);
    std::fs::write(repo.join("coverage.json"), "{}").unwrap();
    std::fs::write(repo.join("coverage.lcov"), "").unwrap();
    for d in [
        ".hypothesis/examples",
        ".benchmarks",
        ".mypy_cache",
        ".ruff_cache",
    ] {
        std::fs::create_dir_all(repo.join(d)).unwrap();
        std::fs::write(repo.join(d).join("x"), "x").unwrap();
    }
    assert!(!checkout_dirty(&repo, &[]));
    assert!(!tree_dirty(&repo, &[]));
    // A real untracked file still counts.
    std::fs::write(repo.join("conftest.py"), "").unwrap();
    assert!(checkout_dirty(&repo, &[]));
    std::fs::remove_dir_all(&repo).ok();
}

#[test]
fn custom_cache_dir_inside_the_checkout_leaves_the_tree_clean() {
    let held = crate::test_env::lock();
    let repo = tmp("custom-cache");
    std::fs::write(repo.join("pytest.ini"), "[pytest]\n").unwrap();
    git(&held, &repo, &["init", "-q"]);
    git(&held, &repo, &["add", "."]);
    git(&held, &repo, &["commit", "-qm", "init"]);
    let cache = repo.join("rstest-cache");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(cache.join("history.msgpack"), "x").unwrap();
    {
        let _env = crate::test_env::set_var(&held, "RSTEST_CACHE", &cache);
        assert!(!checkout_dirty(&repo, &[]));
        assert!(!tree_dirty(&repo, &[]));
        // A real untracked file still counts.
        std::fs::write(repo.join("conftest.py"), "").unwrap();
        assert!(checkout_dirty(&repo, &[]));
    }
    // A cache at the checkout root (`RSTEST_CACHE=.`) or above it would
    // hide every edit: it is not excluded.
    for c in [repo.clone(), repo.parent().unwrap().to_path_buf()] {
        let _env = crate::test_env::set_var(&held, "RSTEST_CACHE", &c);
        assert!(checkout_dirty(&repo, &[]), "{c:?}");
        assert!(tree_dirty(&repo, &[]), "{c:?}");
    }
    std::fs::remove_dir_all(&repo).ok();
}

#[test]
fn untracked_fixture_named_like_a_coverage_report_is_a_change() {
    let held = crate::test_env::lock();
    // Only the tool's own top-level report is an artifact; a new fixture
    // deeper down is a change, for the dirty stamp and `--changed` alike.
    let repo = tmp("artifacts-fixture");
    std::fs::write(repo.join("pytest.ini"), "[pytest]\n").unwrap();
    git(&held, &repo, &["init", "-q"]);
    git(&held, &repo, &["add", "."]);
    git(&held, &repo, &["commit", "-qm", "init"]);
    std::fs::create_dir_all(repo.join("tests").join("data")).unwrap();
    std::fs::write(repo.join("tests").join("data").join("coverage.json"), "{}").unwrap();
    assert!(checkout_dirty(&repo, &[]));
    assert!(tree_dirty(&repo, &[]));
    let changed = crate::select::changed_files_from_git(&repo, None).unwrap();
    assert_eq!(changed, vec![PathBuf::from("tests/data/coverage.json")]);
    std::fs::remove_dir_all(&repo).ok();
}

#[test]
fn committed_tool_artifact_names_are_real_changes() {
    let held = crate::test_env::lock();
    // A committed benchmark baseline or coverage.json fixture: editing it
    // is a change, whatever its name.
    let repo = tmp("artifacts-tracked");
    std::fs::write(repo.join("pytest.ini"), "[pytest]\n").unwrap();
    std::fs::create_dir_all(repo.join(".benchmarks")).unwrap();
    std::fs::write(repo.join(".benchmarks").join("base.json"), "{}").unwrap();
    std::fs::write(repo.join("coverage.json"), "{}").unwrap();
    git(&held, &repo, &["init", "-q"]);
    git(&held, &repo, &["add", "-f", "."]);
    git(&held, &repo, &["commit", "-qm", "init"]);
    assert!(!checkout_dirty(&repo, &[]));
    std::fs::write(repo.join(".benchmarks").join("base.json"), "{\"x\":1}").unwrap();
    assert!(checkout_dirty(&repo, &[]));
    assert!(tree_dirty(&repo, &[]));
    git(&held, &repo, &["checkout", "--", "."]);
    std::fs::write(repo.join("coverage.json"), "{\"x\":1}").unwrap();
    assert!(checkout_dirty(&repo, &[]));
    std::fs::remove_dir_all(&repo).ok();
}

#[test]
fn green_baseline_advances_only_on_a_clean_tree() {
    let held = crate::test_env::lock();
    let repo = tmp("green-if-clean");
    std::fs::write(repo.join("pytest.ini"), "[pytest]\n").unwrap();
    git(&held, &repo, &["init", "-q"]);
    git(&held, &repo, &["add", "."]);
    git(&held, &repo, &["commit", "-qm", "init"]);
    // The run's own untracked report doesn't dirty the tree.
    std::fs::write(repo.join("report.xml"), "<x/>").unwrap();
    let outputs = [Path::new("report.xml")];
    assert!(record_green_if_clean(&repo, &outputs, "sha1", FP));
    assert_eq!(baseline(&repo, FP).as_deref(), Some("sha1"));
    assert!(!record_green_if_clean(&repo, &[], "sha2", FP));
    std::fs::write(repo.join("pytest.ini"), "[pytest]\nx=1\n").unwrap();
    assert!(!record_green_if_clean(&repo, &outputs, "sha3", FP));
    assert_eq!(baseline(&repo, FP).as_deref(), Some("sha1"));
    std::fs::remove_dir_all(&repo).ok();
}

#[test]
fn hex_encode_pads_and_orders() {
    assert_eq!(hex_encode(&[]), "");
    assert_eq!(hex_encode(&[0x00]), "00");
    assert_eq!(hex_encode(&[0x0f]), "0f");
    assert_eq!(hex_encode(&[0xff]), "ff");
    assert_eq!(hex_encode(&[0xde, 0xad, 0xbe, 0xef]), "deadbeef");
}

#[test]
fn hex_encode_matches_sha256_empty() {
    // Known SHA-256 of the empty input — guards the digest→hex path.
    let mut h = Sha256::new();
    h.update(b"");
    assert_eq!(
        hex_encode(&h.finalize()),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
}

#[test]
fn baseline_absent_before_any_green_run() {
    let scope = tmp("absent");
    assert_eq!(baseline(&scope, FP), None);
}

#[test]
fn record_then_read_round_trips() {
    let scope = tmp("round");
    record_green(&scope, "abc123", FP);
    assert_eq!(baseline(&scope, FP).as_deref(), Some("abc123"));
    // A later green run overwrites the baseline.
    record_green(&scope, "def456", FP);
    assert_eq!(baseline(&scope, FP).as_deref(), Some("def456"));
}

#[test]
fn fingerprint_mismatch_busts_the_baseline() {
    // An environment change (dependency upgrade) shifts the fingerprint;
    // the stored sha must NOT be reused — the caller runs everything.
    let scope = tmp("fp");
    record_green(&scope, "abc123", "fp-A");
    assert_eq!(baseline(&scope, "fp-A").as_deref(), Some("abc123"));
    assert_eq!(baseline(&scope, "fp-B"), None, "changed env must bust");
}

#[test]
fn schema_mismatch_reads_as_absent() {
    let scope = tmp("schema");
    let path = cache::file_in(&scope, FILE);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, br#"{"schema":999,"sha":"abc","fingerprint":"fp-A"}"#).unwrap();
    assert_eq!(baseline(&scope, FP), None);
}

#[test]
fn empty_sha_reads_as_absent() {
    let scope = tmp("empty");
    record_green(&scope, "", FP);
    assert_eq!(baseline(&scope, FP), None);
}

#[test]
fn env_fingerprint_ignores_interpreter_mtime() {
    // Rewriting the interpreter with identical content (same size, new
    // mtime) must NOT move the fingerprint — a venv rebuild is not an
    // environment change.
    let scope = tmp("mtime");
    let py = scope.join("python");
    std::fs::write(&py, b"#!fake\n").unwrap();
    let before = env_fingerprint(&scope, &py);
    std::fs::write(&py, b"#!fake\n").unwrap();
    assert_eq!(before, env_fingerprint(&scope, &py));
}

#[test]
fn env_fingerprint_reflects_interpreter_and_lockfiles() {
    let scope = tmp("envfp");
    let py = scope.join("python");
    std::fs::write(&py, b"#!fake\n").unwrap();
    let base = env_fingerprint(&scope, &py);
    // Same inputs -> stable.
    assert_eq!(base, env_fingerprint(&scope, &py));
    // A lockfile change moves the fingerprint.
    std::fs::write(scope.join("uv.lock"), b"a = 1\n").unwrap();
    let with_lock = env_fingerprint(&scope, &py);
    assert_ne!(base, with_lock, "adding a lockfile must change the fp");
    std::fs::write(scope.join("uv.lock"), b"a = 2\n").unwrap();
    assert_ne!(
        with_lock,
        env_fingerprint(&scope, &py),
        "editing lock changes fp"
    );
}

#[test]
fn env_fingerprint_ignores_interpreter_path() {
    // The SAME interpreter content at two different paths (a relocated venv,
    // a different checkout dir, CI-vs-local) must yield the SAME fingerprint:
    // the path is not an environment change, and keying on it forced a
    // spurious full run on every relocation.
    let scope = tmp("path");
    let a = scope.join("venv-a").join("python");
    let b = scope.join("venv-b").join("python");
    std::fs::create_dir_all(a.parent().unwrap()).unwrap();
    std::fs::create_dir_all(b.parent().unwrap()).unwrap();
    std::fs::write(&a, b"#!fake\n").unwrap();
    std::fs::write(&b, b"#!fake\n").unwrap();
    assert_eq!(env_fingerprint(&scope, &a), env_fingerprint(&scope, &b));
}

/// Build a venv layout `<root>/bin/python` + `<root>/lib/python3.X/site-packages`
/// and return (python path, site-packages dir).
fn fake_venv(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let root = tmp(name);
    let py = root.join("bin").join("python");
    std::fs::create_dir_all(py.parent().unwrap()).unwrap();
    std::fs::write(&py, b"#!fake\n").unwrap();
    let sp = root.join("lib").join("python3.12").join("site-packages");
    std::fs::create_dir_all(&sp).unwrap();
    (py, sp)
}

/// Install a distribution: write `<site-packages>/<name>.dist-info/RECORD`.
fn install(sp: &Path, dist_info: &str, record: &[u8]) {
    let d = sp.join(dist_info);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("RECORD"), record).unwrap();
}

#[test]
fn env_fingerprint_reflects_dist_info_records() {
    // An in-place `pip install -U` touches no lockfile but rewrites a
    // dist-info RECORD (new version dir, new file hashes). The fingerprint
    // must move so the baseline busts.
    let scope = tmp("distinfo");
    let (py, sp) = fake_venv("distinfo-venv");
    let before = env_fingerprint(&scope, &py);
    install(
        &sp,
        "acme-1.0.dist-info",
        b"acme/__init__.py,sha256=aaa,10\n",
    );
    let installed = env_fingerprint(&scope, &py);
    assert_ne!(before, installed, "installing a dist must move the fp");
    // Upgrade in place: new version dir + new RECORD content.
    std::fs::remove_dir_all(sp.join("acme-1.0.dist-info")).unwrap();
    install(
        &sp,
        "acme-2.0.dist-info",
        b"acme/__init__.py,sha256=bbb,12\n",
    );
    let upgraded = env_fingerprint(&scope, &py);
    assert_ne!(installed, upgraded, "upgrading a dist must move the fp");
}

#[test]
fn env_fingerprint_dist_info_is_path_independent() {
    // The SAME installed set at two venv locations yields the SAME fingerprint:
    // dist-info is keyed by dir NAME, not absolute path (relocation is benign).
    let scope = tmp("distinfo-path");
    let (py_a, sp_a) = fake_venv("distinfo-venv-a");
    let (py_b, sp_b) = fake_venv("distinfo-venv-b");
    install(
        &sp_a,
        "acme-1.0.dist-info",
        b"acme/__init__.py,sha256=aaa,10\n",
    );
    install(
        &sp_b,
        "acme-1.0.dist-info",
        b"acme/__init__.py,sha256=aaa,10\n",
    );
    assert_eq!(
        env_fingerprint(&scope, &py_a),
        env_fingerprint(&scope, &py_b)
    );
}

#[test]
fn env_change_busts_a_recorded_baseline() {
    // Composition guard: env_fingerprint and the baseline gate must compose —
    // a baseline stamped with the fingerprint is refused once the environment
    // changes. Install a dist in place (no lockfile edit) -> the recomputed
    // fingerprint differs -> baseline() returns None -> the caller runs
    // everything and re-establishes.
    let scope = tmp("compose");
    let (py, sp) = fake_venv("compose-venv");
    let fp1 = env_fingerprint(&scope, &py);
    record_green(&scope, "commit1", &fp1);
    assert_eq!(baseline(&scope, &fp1).as_deref(), Some("commit1"));
    install(
        &sp,
        "acme-1.0.dist-info",
        b"acme/__init__.py,sha256=aaa,10\n",
    );
    let fp2 = env_fingerprint(&scope, &py);
    assert_ne!(fp1, fp2, "in-place install must move the fingerprint");
    assert_eq!(
        baseline(&scope, &fp2),
        None,
        "changed env must bust the stored baseline"
    );
}

#[test]
fn env_fingerprint_reflects_legacy_egg_installs() {
    // setuptools-era installs leave no dist-info: an `*.egg-info` (dir or
    // file) or a develop-mode `*.egg-link` must move the fingerprint too.
    let scope = tmp("egginfo");
    let (py, sp) = fake_venv("egginfo-venv");
    let base = env_fingerprint(&scope, &py);
    std::fs::create_dir_all(sp.join("old-1.0-py3.12.egg-info")).unwrap();
    std::fs::write(
        sp.join("old-1.0-py3.12.egg-info/PKG-INFO"),
        b"Version: 1.0\n",
    )
    .unwrap();
    let dir_egg = env_fingerprint(&scope, &py);
    assert_ne!(base, dir_egg, "egg-info dir must move the fp");
    std::fs::write(sp.join("flat-2.0.egg-info"), b"Version: 2.0\n").unwrap();
    let file_egg = env_fingerprint(&scope, &py);
    assert_ne!(dir_egg, file_egg, "egg-info file must move the fp");
    std::fs::write(sp.join("dev.egg-link"), b"/src/dev\n.\n").unwrap();
    assert_ne!(
        file_egg,
        env_fingerprint(&scope, &py),
        "egg-link must move the fp"
    );
}

#[test]
fn file_url_path_decodes_pip_urls() {
    assert_eq!(
        file_url_path("file:///home/me/my%20proj"),
        Some(PathBuf::from("/home/me/my proj"))
    );
    assert_eq!(
        file_url_path("file://localhost/srv/p"),
        Some(PathBuf::from("/srv/p"))
    );
    assert_eq!(
        file_url_path("file:///a/100%"),
        Some(PathBuf::from("/a/100%"))
    );
    assert_eq!(file_url_path("file://host/share"), None);
    assert_eq!(file_url_path("https://example.com/x"), None);
    let drive = file_url_path("file:///C:/proj").unwrap();
    if cfg!(windows) {
        assert_eq!(drive, PathBuf::from("C:/proj"));
    } else {
        assert_eq!(drive, PathBuf::from("/C:/proj"));
    }
}

#[test]
fn first_party_dist_version_bump_keeps_the_fingerprint() {
    // An editable (or in-project local) install renamed by a git-derived
    // version bump must NOT move the fp; a third-party bump still must.
    let scope = tmp("firstparty");
    let (py, sp) = fake_venv("firstparty-venv");
    let editable = |sp: &Path, dist: &str| {
        install(sp, dist, b"proj/__init__.py,,\n");
        std::fs::write(
            sp.join(dist).join("direct_url.json"),
            br#"{"url": "file:///elsewhere/proj", "dir_info": {"editable": true}}"#,
        )
        .unwrap();
    };
    editable(&sp, "proj-0.1.dev3+g1111111.dist-info");
    let before = env_fingerprint(&scope, &py);
    std::fs::remove_dir_all(sp.join("proj-0.1.dev3+g1111111.dist-info")).unwrap();
    editable(&sp, "proj-0.1.dev12+g2222222222.dist-info");
    assert_eq!(
        before,
        env_fingerprint(&scope, &py),
        "editable version bump"
    );
    // A non-editable local install from inside the project counts too.
    let local = sp.join("local-1.0.dist-info");
    install(&sp, "local-1.0.dist-info", b"x\n");
    // pip's form: forward slashes, `file:///C:/...` on Windows.
    let url = format!(
        r#"{{"url": "file:///{}", "dir_info": {{}}}}"#,
        scope
            .display()
            .to_string()
            .replace('\\', "/")
            .trim_start_matches('/')
    );
    std::fs::write(local.join("direct_url.json"), url).unwrap();
    assert!(is_first_party_dist(&scope, &local));
    // A third-party dist keeps its version in the fp.
    install(&sp, "acme-1.0.dist-info", b"acme,,\n");
    let with_acme = env_fingerprint(&scope, &py);
    std::fs::remove_dir_all(sp.join("acme-1.0.dist-info")).unwrap();
    install(&sp, "acme-1.1.dist-info", b"acme,,\n");
    assert_ne!(with_acme, env_fingerprint(&scope, &py), "third-party bump");
}

#[test]
fn site_packages_dirs_absent_for_bare_interpreter() {
    // A path with no venv layout (no lib/python*/site-packages) yields no
    // dirs — the residual system-interpreter gap, handled without panicking.
    let scope = tmp("bare");
    let py = scope.join("python");
    std::fs::write(&py, b"#!fake\n").unwrap();
    assert!(site_packages_dirs(&py).is_empty());
}

#[test]
fn head_sha_reads_a_commit_in_this_repo() {
    let _held = crate::test_env::lock();
    // The test process runs inside the rstest git checkout, so `git rev-parse
    // HEAD` succeeds: a non-empty 40-char lowercase-hex sha.
    let sha = head_sha().expect("HEAD sha inside the repo");
    assert_eq!(sha.len(), 40, "sha={sha}");
    assert!(sha.bytes().all(|b| b.is_ascii_hexdigit()), "sha={sha}");
}

#[test]
fn installed_packages_and_python_version_from_the_venv() {
    let venv = tmp("pkgs");
    let sp = venv.join("lib/python3.12/site-packages");
    std::fs::create_dir_all(&sp).unwrap();
    std::fs::create_dir_all(venv.join("bin")).unwrap();
    std::fs::write(
        venv.join("pyvenv.cfg"),
        "home = /usr/bin\nversion_info = 3.12.4.final.0\n",
    )
    .unwrap();
    for d in [
        "httpx-0.28.1.dist-info",
        "Typing_Extensions-4.12.2.dist-info",
        "pytz-2024.1-py3.12.egg-info",
    ] {
        std::fs::create_dir_all(sp.join(d)).unwrap();
    }
    // The project's own editable install is left out.
    let mine = sp.join("myproj-0.1.dev3.dist-info");
    std::fs::create_dir_all(&mine).unwrap();
    std::fs::write(
        mine.join("direct_url.json"),
        r#"{"url": "file:///anywhere", "dir_info": {"editable": true}}"#,
    )
    .unwrap();
    std::fs::create_dir_all(sp.join("not_a_dist")).unwrap();
    let python = venv.join("bin/python");
    let pkgs = installed_packages(&venv, &python);
    let got: Vec<(&str, &str)> = pkgs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    assert_eq!(
        got,
        [
            ("httpx", "0.28.1"),
            ("pytz", "2024.1"),
            ("typing-extensions", "4.12.2")
        ]
    );
    assert_eq!(python_version(&python).as_deref(), Some("3.12.4.final.0"));
    // No venv: nothing, not an error.
    assert!(installed_packages(&venv, std::path::Path::new("python")).is_empty());
    assert_eq!(python_version(std::path::Path::new("/python")), None);
    let _ = std::fs::remove_dir_all(&venv);
}

#[test]
fn dist_names_normalize_per_pep_503() {
    assert_eq!(
        normalize_dist_name("Typing_Extensions"),
        "typing-extensions"
    );
    assert_eq!(normalize_dist_name("zope.interface"), "zope-interface");
    assert_eq!(normalize_dist_name("a__b--c"), "a-b-c");
}
