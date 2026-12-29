use super::*;

fn sv(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| a.to_string()).collect()
}

/// A scope with no coverage config files: a bare `--cov` measures the cwd.
fn no_cfg() -> &'static Path {
    Path::new("/nonexistent/rstest-no-coverage-config")
}

fn sources(scope: &Path, args: &[&str]) -> Vec<String> {
    CovScope::resolve(scope, &sv(args)).sources
}

fn partial(scope: &Path, args: &[&str]) -> bool {
    CovScope::resolve(scope, &sv(args)).is_partial()
}

/// A fresh project dir holding `files` (relpath, body).
fn cfg_proj(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rstest-covcfg-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    for (rel, body) in files {
        std::fs::write(d.join(rel), body).unwrap();
    }
    d
}

#[test]
fn resolve_in_a_subdirectory_is_rootdir_relative() {
    let root = cfg_proj("subdir", &[]);
    std::fs::create_dir_all(root.join("app")).unwrap();
    std::fs::create_dir_all(root.join("tests/unit")).unwrap();
    let cwd = root.join("tests/unit");
    let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    // A package-name source measures the package wherever it lives, so a
    // run from the subdirectory agrees with one from the root.
    let pkg = CovScope::resolve_in(&root, &cwd, &args(&["--cov=app"]));
    let at_root = CovScope::resolve_in(&root, &root, &args(&["--cov=app"]));
    for rel in ["app/core.py", "tests/unit/test_u.py", "other.py"] {
        assert_eq!(
            pkg.measures(Path::new(rel)),
            at_root.measures(Path::new(rel)),
            "{rel}"
        );
    }
    assert!(pkg.measures(Path::new("app/core.py")));
    // `--cov=.` measures the cwd: from the subdirectory that is only its
    // subtree, so the rest of the project counts as unmeasured.
    let dot = CovScope::resolve_in(&root, &cwd, &args(&["--cov=."]));
    assert!(dot.is_partial());
    assert!(dot.measures(Path::new("tests/unit/test_u.py")));
    assert!(!dot.measures(Path::new("app/core.py")));
    // From the root it is the whole tree, as before.
    assert!(!CovScope::resolve_in(&root, &root, &args(&["--cov=."])).is_partial());
    // A cwd outside the root: nothing there is known to be measured.
    let outside = CovScope::resolve_in(&root.join("app"), &cwd, &args(&["--cov"]));
    assert!(outside.is_partial() && !outside.measures(Path::new("core.py")));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cli_sources_narrow_only_for_subtree_values() {
    let s = no_cfg();
    // Whole-tree scopes are not narrowed.
    for args in [
        &["--cov"][..],
        &["--cov=."],
        &["--cov=./"],
        &["--cov="],
        &["--cov=pkg", "--cov=."],
        &["--cov=pkg", "--cov"],
        &["--cov", "--cov=pkg"],
        &["--cov", "--cov-report="],
        &["--cov", "."],
        &["--cov-context=test"],
        &["-n", "2"],
    ] {
        assert!(!partial(s, args), "{args:?}");
    }
    assert_eq!(sources(s, &["--cov=pkg"]), vec!["pkg"]);
    assert_eq!(
        sources(s, &["--cov=pkg", "--cov=src/lib"]),
        vec!["pkg", "src/lib"]
    );
    // Space form: `--cov pkg` consumes `pkg` (nargs="?").
    assert_eq!(sources(s, &["--cov", "./pkg/", "-n"]), vec!["pkg"]);
}

#[test]
fn normalize_scope_strips_dot_slash_and_trailing_slash() {
    assert_eq!(normalize_scope("pkg"), "pkg");
    assert_eq!(normalize_scope("./pkg"), "pkg");
    assert_eq!(normalize_scope("pkg/"), "pkg");
    assert_eq!(normalize_scope("./src/pkg/"), "src/pkg");
    assert_eq!(normalize_scope(".//pkg"), "/pkg"); // only "./" prefixes peel
}

#[test]
fn scope_prefixes_cover_dotted_src_and_absolute_forms() {
    // Absolute on every OS: a Windows path needs a drive.
    let root = Path::new(if cfg!(windows) { r"C:\proj" } else { "/proj" });
    let abs = |v: &str| root.join(v).to_string_lossy().into_owned();
    let elsewhere = root.parent().unwrap().join("elsewhere").join("pkg");
    let p = |v: &str| scope_prefixes(root, v);
    assert_eq!(
        p("pkg"),
        vec![PathBuf::from("pkg"), PathBuf::from("src/pkg")]
    );
    assert_eq!(
        p("pkg.sub"),
        vec![
            PathBuf::from("pkg.sub"),
            PathBuf::from("pkg/sub"),
            PathBuf::from("src/pkg.sub"),
            PathBuf::from("src/pkg/sub"),
        ]
    );
    assert_eq!(p("src/pkg"), vec![PathBuf::from("src/pkg")]);
    assert_eq!(
        p(&abs("pkg")),
        vec![PathBuf::from("pkg"), PathBuf::from("src/pkg")]
    );
    assert!(p(&elsewhere.to_string_lossy()).is_empty());
    let dotted = p("pkg.mod");
    assert!(in_prefixes(Path::new("pkg/mod.py"), &dotted));
    assert!(!in_prefixes(Path::new("pkg/other.py"), &dotted));
    assert!(in_prefixes(Path::new("src/pkg/x.py"), &p("pkg")));
    assert!(!in_prefixes(Path::new("pkgx/x.py"), &p("pkg")));
}

#[test]
fn unmatched_sources_names_sources_that_resolve_to_nothing() {
    let scope = cfg_proj("unmatched", &[("single.py", "")]);
    std::fs::create_dir_all(scope.join("src/pkg")).unwrap();
    let cov = CovScope::from_sources(&scope, &["pkg", "single", "nope", "/elsewhere"]);
    assert_eq!(cov.unmatched_sources(&scope), vec!["nope", "/elsewhere"]);
}

#[test]
fn bare_cov_reads_source_from_coverage_config() {
    let d = cfg_proj(
        "rc",
        &[(
            ".coveragerc",
            "[run]\nsource =\n    pkg, lib\nsource_pkgs = api\n",
        )],
    );
    assert_eq!(sources(&d, &["--cov"]), vec!["pkg", "lib", "api"]);
    // An explicit --cov=<v> overrides the config source (pytest-cov CLI wins).
    assert_eq!(sources(&d, &["--cov=other"]), vec!["other"]);
    // A bare --cov next to a value makes pytest-cov's source None -> config.
    assert_eq!(
        sources(&d, &["--cov=other", "--cov"]),
        vec!["pkg", "lib", "api"]
    );
    let d = cfg_proj(
        "setupcfg",
        &[("setup.cfg", "[coverage:run]\nsource = pkg\n")],
    );
    assert_eq!(sources(&d, &["--cov"]), vec!["pkg"]);
    let d = cfg_proj("setupcfg-bare", &[("setup.cfg", "[run]\nsource = pkg\n")]);
    assert!(
        sources(&d, &["--cov"]).is_empty(),
        "[run] in setup.cfg is not coverage's"
    );
    let d = cfg_proj(
        "toml",
        &[(
            "pyproject.toml",
            "[tool.coverage.run]\nsource = [\"pkg\"]\n",
        )],
    );
    assert_eq!(sources(&d, &["--cov"]), vec!["pkg"]);
    let d = cfg_proj("rc-dot", &[(".coveragerc", "[run]\nsource = .\n")]);
    assert!(!partial(&d, &["--cov"]));
}

#[test]
fn coverage_config_lookup_follows_coverage_order() {
    // The first file coverage counts as read wins, even with no source.
    let d = cfg_proj(
        "order",
        &[
            (".coveragerc", "[report]\nshow_missing = true\n"),
            ("setup.cfg", "[coverage:run]\nsource = pkg\n"),
        ],
    );
    assert!(sources(&d, &["--cov"]).is_empty());
    let d = cfg_proj(
        "skip",
        &[
            ("setup.cfg", "[metadata]\nname = x\n"),
            ("tox.ini", "[coverage:run]\nsource = pkg\n"),
        ],
    );
    assert_eq!(sources(&d, &["--cov"]), vec!["pkg"]);
    let d = cfg_proj("named", &[("cov.ini", "[run]\nsource = pkg\n")]);
    assert_eq!(sources(&d, &["--cov", "--cov-config=cov.ini"]), vec!["pkg"]);
    assert_eq!(
        sources(&d, &["--cov-config", "cov.ini", "--cov"]),
        vec!["pkg"]
    );
    let d = cfg_proj(
        "last",
        &[(".coveragerc", "[run]\nsource = a\nsource = b\n")],
    );
    assert_eq!(sources(&d, &["--cov"]), vec!["b"]);
}

#[test]
fn omit_and_include_shrink_the_measured_set() {
    let d = cfg_proj(
        "omit",
        &[(
            ".coveragerc",
            "[run]\nomit =\n    scripts/*\n    */generated_*.py\n",
        )],
    );
    let cov = CovScope::resolve(&d, &sv(&["--cov=."]));
    assert!(cov.is_partial(), "omit makes a whole-tree run partial");
    assert!(!cov.measures(Path::new("scripts/util.py")));
    // Omit `*` crosses `/` (errs toward unmeasured).
    assert!(!cov.measures(Path::new("scripts/deep/util.py")));
    assert!(!cov.measures(Path::new("pkg/generated_pb.py")));
    assert!(cov.measures(Path::new("pkg/mod.py")));
    // Omit applies under a source too.
    let cov = CovScope::resolve(&d, &sv(&["--cov=scripts"]));
    assert!(!cov.measures(Path::new("scripts/util.py")));

    let d = cfg_proj("include", &[(".coveragerc", "[run]\ninclude = pkg/*\n")]);
    let cov = CovScope::resolve(&d, &sv(&["--cov"]));
    assert!(cov.is_partial());
    assert!(cov.measures(Path::new("pkg/mod.py")));
    // Include `*` does NOT cross `/` (errs toward unmeasured).
    assert!(!cov.measures(Path::new("pkg/sub/mod.py")));
    assert!(!cov.measures(Path::new("helper.py")));
    // Include is ignored once a source is set (coverage.py semantics).
    let cov = CovScope::resolve(&d, &sv(&["--cov=helper"]));
    assert!(cov.measures(Path::new("helper.py")));
}

#[test]
fn glob_to_regex_handles_double_star() {
    let re = Regex::new(&glob_to_regex("/p/**/gen.py", false)).unwrap();
    assert!(re.is_match("/p/gen.py"));
    assert!(re.is_match("/p/a/b/gen.py"));
    assert!(!re.is_match("/p/a/xgen.py"));
}

#[test]
fn glob_to_regex_handles_character_classes() {
    let m = |glob: &str, crosses: bool, path: &str| {
        Regex::new(&glob_to_regex(glob, crosses))
            .unwrap()
            .is_match(path)
    };
    assert!(m(
        "*/migrations/[0-9]*.py",
        true,
        "/p/app/migrations/0001_init.py"
    ));
    assert!(!m(
        "*/migrations/[0-9]*.py",
        true,
        "/p/app/migrations/helpers.py"
    ));
    assert!(m("/p/[!_]*.py", true, "/p/mod.py"));
    assert!(!m("/p/[!_]*.py", true, "/p/_private.py"));
    // A leading `]` is a literal member; an unclosed `[` is literal.
    assert!(m("/p/[]x].py", true, "/p/].py"));
    assert!(m("/p/[x.py", true, "/p/[x.py"));
    // Without star_crosses, a negated class never matches `/`.
    assert!(!m("/p[!x]q", false, "/p/q"));
    assert!(m("/p[!x]q", true, "/p/q"));
    // Regex-special members stay literal.
    assert!(m("/p/[\\^]", true, "/p/^"));
}

#[test]
fn omit_with_character_class_marks_files_unmeasured() {
    let d = cfg_proj(
        "omit-class",
        &[(".coveragerc", "[run]\nomit = */migrations/[0-9]*.py\n")],
    );
    let cov = CovScope::resolve(&d, &sv(&["--cov=."]));
    assert!(!cov.measures(Path::new("app/migrations/0001_init.py")));
    assert!(cov.measures(Path::new("app/migrations/helpers.py")));
}

#[test]
fn source_dirs_narrows_like_source() {
    let d = cfg_proj("srcdirs", &[(".coveragerc", "[run]\nsource_dirs = pkg\n")]);
    assert_eq!(sources(&d, &["--cov"]), vec!["pkg"]);
    let d = cfg_proj(
        "srcdirs-toml",
        &[(
            "pyproject.toml",
            "[tool.coverage.run]\nsource_dirs = [\"pkg\"]\n",
        )],
    );
    assert_eq!(sources(&d, &["--cov"]), vec!["pkg"]);
}

#[test]
fn measures_normalizes_backslash_separators() {
    // A Windows walk yields `scripts\util.py`; `omit = scripts/*` must still
    // match it, and a backslash pattern must match a slash path.
    let d = cfg_proj("backslash", &[(".coveragerc", "[run]\nomit = scripts/*\n")]);
    let cov = CovScope::resolve(&d, &sv(&["--cov=."]));
    assert!(!cov.measures(Path::new("scripts\\util.py")));
    assert!(cov.measures(Path::new("pkg\\mod.py")));
    let d = cfg_proj(
        "backslash-pat",
        &[(".coveragerc", "[run]\nomit = scripts\\*\n")],
    );
    let cov = CovScope::resolve(&d, &sv(&["--cov=."]));
    assert!(!cov.measures(Path::new("scripts/util.py")));
    // Sources match component-wise after normalization too.
    let cov = CovScope::from_sources(&d, &["pkg"]);
    assert!(cov.measures(Path::new("pkg\\mod.py")));
}

#[test]
fn src_guess_applies_only_without_a_real_directory() {
    // `./pkg` exists: coverage measures only it, so `src/pkg` is NOT
    // assumed measured. Without `./pkg`, the package may live in `src/`.
    let d = cfg_proj("src-guess", &[]);
    std::fs::create_dir_all(d.join("pkg")).unwrap();
    std::fs::create_dir_all(d.join("src/pkg")).unwrap();
    assert_eq!(scope_prefixes(&d, "pkg"), vec![PathBuf::from("pkg")]);
    let cov = CovScope::from_sources(&d, &["pkg"]);
    assert!(!cov.measures(Path::new("src/pkg/mod.py")));
    std::fs::remove_dir_all(d.join("pkg")).unwrap();
    assert_eq!(
        scope_prefixes(&d, "pkg"),
        vec![PathBuf::from("pkg"), PathBuf::from("src/pkg")]
    );
}

#[test]
fn windows_drive_patterns_are_absolute_and_case_rule_is_explicit() {
    assert!(is_absolute_pattern("C:/proj/scripts/*"));
    assert!(is_absolute_pattern("//server/share/*"));
    assert!(!is_absolute_pattern("scripts/*"));
    let globs = compile_globs_with("C:/proj", &sv(&["C:\\proj\\Scripts\\*"]), true, true);
    assert!(
        globs[0].is_match("C:/proj/scripts/util.py"),
        "drive path + case-insensitive"
    );
    let globs = compile_globs_with("/proj", &sv(&["Scripts/*"]), true, false);
    assert!(
        !globs[0].is_match("/proj/scripts/util.py"),
        "case-sensitive off Windows"
    );
}

#[test]
fn last_cov_config_wins() {
    let d = cfg_proj(
        "cfg-last",
        &[
            ("a.ini", "[run]\nsource = a\n"),
            ("b.ini", "[run]\nsource = b\n"),
        ],
    );
    assert_eq!(
        sources(
            &d,
            &["--cov-config=a.ini", "--cov", "--cov-config", "b.ini"]
        ),
        vec!["b"]
    );
}

#[test]
fn effective_args_prepend_ini_addopts_and_env() {
    let held = crate::test_env::lock();
    let d = cfg_proj(
        "addopts",
        &[("pytest.ini", "[pytest]\naddopts = --cov=pkg\n")],
    );
    let _env = crate::test_env::set_var(&held, "PYTEST_ADDOPTS", "-q --cov-config='my rc'");
    assert_eq!(
        effective_pytest_args(&d, &sv(&["-n", "2"])),
        vec!["--cov=pkg", "-q", "--cov-config=my rc", "-n", "2"]
    );
    let _env = crate::test_env::remove_var(&held, "PYTEST_ADDOPTS");
    assert_eq!(
        sources(
            &d,
            &effective_pytest_args(&d, &[])
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
        ),
        vec!["pkg"]
    );
}

#[test]
fn addopts_override_replaces_the_ini_addopts() {
    let held = crate::test_env::lock();
    let _env = crate::test_env::remove_var(&held, "PYTEST_ADDOPTS");
    let d = cfg_proj(
        "addopts-override",
        &[("pytest.ini", "[pytest]\naddopts = --cov-fail-under=99\n")],
    );
    for args in [
        &["-o", "addopts=-q"][..],
        &["-oaddopts=-q"],
        &["--override-ini=addopts=-q"],
        &[
            "-o",
            "addopts=-v",
            "-o",
            "xfail_strict=true",
            "-o",
            "addopts=-q",
        ],
    ] {
        let got = effective_pytest_args(&d, &sv(args));
        assert_eq!(got[0], "-q", "{args:?}");
        assert!(!got.iter().any(|a| a.contains("fail-under")), "{args:?}");
    }
    let got = effective_pytest_args(&d, &sv(&["-o", "xfail_strict=true"]));
    assert_eq!(got[0], "--cov-fail-under=99");
}
