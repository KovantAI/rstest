use super::*;

fn tmpdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rstest-cfg-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn default_python_files_match_pytest() {
    // BOTH patterns - undercounting silently caps -n auto.
    let cfg = ProjectConfig::default();
    assert_eq!(cfg.python_files, vec!["test_*.py", "*_test.py"]);
}

#[test]
fn settings_from_pyproject() {
    let d = tmpdir("settings");
    std::fs::write(
        d.join("pyproject.toml"),
        r#"
[tool.rstest]
numprocesses = 4
dist = "loadfile"
reruns = 2
worker-timeout = 120
deadline = "25m"
"#,
    )
    .unwrap();
    let s = rstest_settings(&d, &mut std::io::sink());
    assert_eq!(s.numprocesses.as_deref(), Some("4"));
    assert_eq!(s.dist.as_deref(), Some("loadfile"));
    assert_eq!(s.reruns, Some(2));
    assert_eq!(s.worker_timeout, Some(120));
    assert_eq!(s.deadline.as_deref(), Some("25m"));
}

#[test]
fn settings_deadline_takes_a_duration_or_seconds() {
    let read = |name: &str, value: &str| {
        let d = tmpdir(name);
        std::fs::write(
            d.join("pyproject.toml"),
            format!("[tool.rstest]\ndeadline = {value}\n"),
        )
        .unwrap();
        let mut err = Vec::new();
        let s = rstest_settings(&d, &mut err);
        (s.deadline, String::from_utf8_lossy(&err).into_owned())
    };
    assert_eq!(read("dl-secs", "1500").0.as_deref(), Some("1500"));
    assert_eq!(read("dl-str", "\" 90s \"").0.as_deref(), Some("90s"));
    for (name, bad) in [
        ("dl-zero", "0"),
        ("dl-word", "\"soon\""),
        ("dl-float", "1.5"),
    ] {
        let (got, err) = read(name, bad);
        assert_eq!(got, None, "{bad}");
        assert!(
            err.contains(&format!("ignoring [tool.rstest] deadline = {bad}")),
            "{err}"
        );
    }
}

#[test]
fn settings_shared_fixtures() {
    let d = tmpdir("shared-fixtures");
    std::fs::write(
        d.join("pyproject.toml"),
        "[tool.rstest]\nshared-fixtures = [\"docker_services\", \"broker\"]\n",
    )
    .unwrap();
    let mut err = Vec::new();
    let s = rstest_settings(&d, &mut err);
    assert!(err.is_empty(), "{}", String::from_utf8_lossy(&err));
    assert_eq!(s.shared_fixtures.unwrap(), ["docker_services", "broker"]);
    // `@docker` and `@testcontainers` are sets the worker expands; any other `@` name is a typo.
    std::fs::write(
        d.join("pyproject.toml"),
        "[tool.rstest]\nshared-fixtures = [\"@docker\", \"@testcontainers\", \"@celery\", \"broker\"]\n",
    )
    .unwrap();
    let mut err = Vec::new();
    let s = rstest_settings(&d, &mut err);
    assert_eq!(
        s.shared_fixtures.unwrap(),
        ["@docker", "@testcontainers", "broker"]
    );
    let err = String::from_utf8_lossy(&err);
    assert!(
        err.contains("entry \"@celery\"")
            && !err.contains("entry \"@docker\"")
            && !err.contains("entry \"@testcontainers\""),
        "{err}"
    );
    std::fs::write(
        d.join("pyproject.toml"),
        "[tool.rstest]\nshared-fixtures = \"docker_services\"\n",
    )
    .unwrap();
    let mut err = Vec::new();
    let s = rstest_settings(&d, &mut err);
    assert_eq!(s.shared_fixtures, None);
    assert!(
        String::from_utf8_lossy(&err).contains("shared-fixtures"),
        "{}",
        String::from_utf8_lossy(&err)
    );
}

#[test]
fn settings_network_keys() {
    let d = tmpdir("network-keys");
    std::fs::write(
        d.join("pyproject.toml"),
        "[tool.rstest]\nnetwork-allow = [\"postgres\", \"10.0.0.0/8\"]\n",
    )
    .unwrap();
    let mut err = Vec::new();
    let s = rstest_settings(&d, &mut err);
    assert!(err.is_empty(), "{}", String::from_utf8_lossy(&err));
    assert_eq!(s.network_allow.unwrap(), ["postgres", "10.0.0.0/8"]);
    // The blocking mode is gone (pytest-socket does it): its key is unknown.
    std::fs::write(
        d.join("pyproject.toml"),
        "[tool.rstest]\nblock-network = true\nnetwork-allow = \"postgres\"\n",
    )
    .unwrap();
    let mut err = Vec::new();
    let s = rstest_settings(&d, &mut err);
    let err = String::from_utf8_lossy(&err);
    assert_eq!(s.network_allow, None);
    assert!(
        err.contains("ignoring unknown [tool.rstest] key `block-network`"),
        "{err}"
    );
    assert!(
        err.contains("(expected a list of hostnames or CIDRs)"),
        "{err}"
    );
}

#[test]
fn settings_quarantine_keys() {
    let d = tmpdir("quarantine-keys");
    std::fs::write(
        d.join("pyproject.toml"),
        "[tool.rstest]\nquarantine = \"ci/quarantine.txt\"\nauto-quarantine = 0\n\
             auto-quarantine-max = 10\n",
    )
    .unwrap();
    let mut err = Vec::new();
    let s = rstest_settings(&d, &mut err);
    assert!(err.is_empty(), "{}", String::from_utf8_lossy(&err));
    // Relative to the pyproject's dir, not the cwd.
    assert_eq!(
        s.quarantine,
        Some(d.canonicalize().unwrap().join("ci/quarantine.txt"))
    );
    assert_eq!(s.auto_quarantine, Some(0));
    assert_eq!(s.auto_quarantine_max, Some(10));
    assert_eq!(auto_quarantine_at(&d, &mut err), 0);
    let bare = tmpdir("quarantine-default");
    assert_eq!(
        auto_quarantine_at(&bare, &mut err),
        crate::config::AUTO_QUARANTINE
    );

    std::fs::write(
        d.join("pyproject.toml"),
        "[tool.rstest]\nauto-quarantine-max = 101\nauto-quarantine = -1\n",
    )
    .unwrap();
    let mut err = Vec::new();
    let s = rstest_settings(&d, &mut err);
    let err = String::from_utf8_lossy(&err);
    assert_eq!((s.auto_quarantine, s.auto_quarantine_max), (None, None));
    assert!(
        err.contains("auto-quarantine-max = 101 (expected a percent from 0 to 100)"),
        "{err}"
    );
    assert!(err.contains("auto-quarantine = -1"), "{err}");
}

#[test]
fn settings_accept_auto_string() {
    let d = tmpdir("auto");
    std::fs::write(
        d.join("pyproject.toml"),
        "[tool.rstest]\nnumprocesses = \"auto\"\n",
    )
    .unwrap();
    assert_eq!(
        rstest_settings(&d, &mut std::io::sink())
            .numprocesses
            .as_deref(),
        Some("auto")
    );
}

#[test]
fn settings_reject_non_count_numprocesses_string() {
    // Regression: a string that is not `auto` or a count (`"four"`, `"4 "`)
    // used to pass through and abort the run with a bare
    // `Error: invalid digit found in string`. It is now ignored with a
    // warning, like every other invalid [tool.rstest] value.
    let d = tmpdir("np-string");
    std::fs::write(
        d.join("pyproject.toml"),
        "[tool.rstest]\nnumprocesses = \"4 \"\n",
    )
    .unwrap();
    let mut err = Vec::new();
    let s = rstest_settings(&d, &mut err);
    let err = String::from_utf8_lossy(&err);
    assert_eq!(s.numprocesses, None);
    assert!(
            err.contains(
                "ignoring [tool.rstest] numprocesses = \"4 \" (expected a non-negative integer or \"auto\")"
            ),
            "{err}"
        );
    std::fs::write(
        d.join("pyproject.toml"),
        "[tool.rstest]\nnumprocesses = \"8\"\n",
    )
    .unwrap();
    assert_eq!(
        rstest_settings(&d, &mut std::io::sink())
            .numprocesses
            .as_deref(),
        Some("8")
    );
}

#[test]
fn nearest_pyproject_is_the_boundary() {
    // A pyproject WITHOUT [tool.rstest] stops the ancestor walk -
    // a parent project's settings must not leak in.
    let parent = tmpdir("boundary");
    std::fs::write(parent.join("pyproject.toml"), "[tool.rstest]\nreruns = 9\n").unwrap();
    let child = parent.join("sub");
    std::fs::create_dir_all(&child).unwrap();
    std::fs::write(child.join("pyproject.toml"), "[project]\nname = \"x\"\n").unwrap();
    assert_eq!(rstest_settings(&child, &mut std::io::sink()).reruns, None);
}

#[test]
fn discover_reads_addopts_from_ini_and_pyproject() {
    let d = tmpdir("doctest-addopts-ini");
    std::fs::write(
        d.join("pytest.ini"),
        "[pytest]\naddopts =\n    -q\n    --doctest-modules\n",
    )
    .unwrap();
    assert_eq!(
        discover(&d, &mut std::io::sink()).addopts,
        vec!["-q", "--doctest-modules"]
    );
    let d = tmpdir("doctest-addopts-toml");
    std::fs::write(
        d.join("pyproject.toml"),
        "[tool.pytest.ini_options]\naddopts = \"-q --doctest-modules\"\n",
    )
    .unwrap();
    assert_eq!(
        discover(&d, &mut std::io::sink()).addopts,
        vec!["-q", "--doctest-modules"]
    );
}

#[test]
fn discover_reads_pytest_ini_python_files() {
    let d = tmpdir("ini");
    std::fs::write(
        d.join("pytest.ini"),
        "[pytest]\npython_files = check_*.py\ntestpaths = tests\n",
    )
    .unwrap();
    let cfg = discover(&d, &mut std::io::sink());
    assert_eq!(cfg.python_files, vec!["check_*.py"]);
    assert_eq!(cfg.testpaths, vec!["tests"]);
    assert_eq!(cfg.rootdir, d.canonicalize().unwrap());
}

#[test]
fn discover_reads_pyproject_ini_options_with_string_and_list() {
    // pytest.ini absent (first probe) => the probe loop `continue`s to
    // pyproject.toml. python_files as a SPACE-STRING exercises the string
    // arm of toml_str_list; testpaths as a list exercises the array arm.
    let d = tmpdir("pyproj-ini");
    std::fs::write(
            d.join("pyproject.toml"),
            "[tool.pytest.ini_options]\npython_files = \"check_*.py chk_*.py\"\ntestpaths = [\"a\", \"b\"]\n",
        )
        .unwrap();
    let cfg = discover(&d, &mut std::io::sink());
    assert_eq!(cfg.python_files, vec!["check_*.py", "chk_*.py"]);
    assert_eq!(cfg.testpaths, vec!["a", "b"]);
}

#[test]
fn discover_reads_tox_ini_and_setup_cfg() {
    // tox.ini uses [pytest]; setup.cfg uses [tool:pytest].
    let t = tmpdir("tox");
    std::fs::write(t.join("tox.ini"), "[pytest]\npython_files = tox_*.py\n").unwrap();
    assert_eq!(
        discover(&t, &mut std::io::sink()).python_files,
        vec!["tox_*.py"]
    );

    let s = tmpdir("setupcfg");
    std::fs::write(
        s.join("setup.cfg"),
        "[tool:pytest]\npython_files = cfg_*.py\n",
    )
    .unwrap();
    assert_eq!(
        discover(&s, &mut std::io::sink()).python_files,
        vec!["cfg_*.py"]
    );
}

#[test]
fn discover_bare_dir_falls_back_to_default() {
    // No config file up the ancestry => built-in default (both patterns).
    let d = tmpdir("bare");
    let cfg = discover(&d, &mut std::io::sink());
    assert_eq!(cfg.python_files, vec!["test_*.py", "*_test.py"]);
}

#[test]
fn has_pytest_config_detects_section() {
    let yes = tmpdir("has-yes");
    std::fs::write(yes.join("pytest.ini"), "[pytest]\n").unwrap();
    assert!(has_pytest_config(&yes, &mut std::io::sink()));

    // A pyproject with no pytest section is not a pytest config boundary.
    let no = tmpdir("has-no");
    std::fs::write(no.join("pyproject.toml"), "[project]\nname = \"x\"\n").unwrap();
    assert!(!has_pytest_config(&no, &mut std::io::sink()));
}

#[test]
fn ini_skips_comments_and_unknown_keys() {
    let d = tmpdir("ini-comments");
    std::fs::write(
        d.join("pytest.ini"),
        "[pytest]\n# a comment\n; also a comment\nunknown = whatever\npython_files = k_*.py\n",
    )
    .unwrap();
    let cfg = discover(&d, &mut std::io::sink());
    assert_eq!(cfg.python_files, vec!["k_*.py"]);
}

#[test]
fn settings_projects_and_non_integer_numprocesses() {
    let d = tmpdir("projects");
    std::fs::write(
            d.join("pyproject.toml"),
            "[tool.rstest]\nnumprocesses = 1.5\nprojects = [\"pkg_a\", \"pkg_b\"]\ncollect = \"lazy\"\noutput = \"bar\"\n",
        )
        .unwrap();
    let s = rstest_settings(&d, &mut std::io::sink());
    // A float is neither Integer nor String => None.
    assert_eq!(s.numprocesses, None);
    assert_eq!(s.projects, Some(vec!["pkg_a".into(), "pkg_b".into()]));
    assert_eq!(s.collect.as_deref(), Some("lazy"));
    assert_eq!(s.output.as_deref(), Some("bar"));
}

#[test]
fn settings_reject_negative_ints() {
    // A `-1`/`-5`/`-3` typo must not wrap to a near-infinite budget or
    // survive as a literal string; each falls back to None.
    let d = tmpdir("neg-ints");
    std::fs::write(
        d.join("pyproject.toml"),
        "[tool.rstest]\nreruns = -1\nworker-timeout = -5\nnumprocesses = -3\n",
    )
    .unwrap();
    let s = rstest_settings(&d, &mut std::io::sink());
    assert_eq!(s.reruns, None);
    assert_eq!(s.worker_timeout, None);
    assert_eq!(s.numprocesses, None);
}

#[test]
fn ini_reads_multiline_and_colon_values() {
    // configparser indented multi-line form + `:` delimiter.
    let d = tmpdir("ini-multiline");
    std::fs::write(
            d.join("pytest.ini"),
            "[pytest]\ntestpaths =\n    tests\n    integration\npython_files:\n    check_*.py\n    chk_*.py\n",
        )
        .unwrap();
    let cfg = discover(&d, &mut std::io::sink());
    assert_eq!(cfg.testpaths, vec!["tests", "integration"]);
    assert_eq!(cfg.python_files, vec!["check_*.py", "chk_*.py"]);
}

#[test]
fn discover_malformed_pyproject_falls_back_to_default() {
    // Malformed pyproject reached via discover() exercises parse_pyproject's
    // toml error arm (distinct from rstest_settings' own parse). pytest.ini
    // absent => probe loop falls through to pyproject.toml => None => default.
    let d = tmpdir("discover-bad-toml");
    std::fs::write(d.join("pyproject.toml"), "not [[[ valid = toml").unwrap();
    // The diagnostic routes through the passed writer (a Sink's stderr in
    // production), not a raw eprintln! — capture and assert it here.
    let mut err = Vec::new();
    let cfg = discover(&d, &mut err);
    assert_eq!(cfg.python_files, vec!["test_*.py", "*_test.py"]);
    assert_eq!(cfg.testpaths, Vec::<String>::new());
    assert!(
        String::from_utf8_lossy(&err).contains("ignoring malformed"),
        "expected the malformed-config note on the writer: {err:?}"
    );
}

#[test]
fn ini_empty_value_and_section_header_close() {
    // `testpaths =` with no values opens an empty key; the `[other]` header
    // closes it via the section-header path, and apply() drops the empty
    // vec (leaving testpaths at its default) rather than clobbering it.
    let d = tmpdir("ini-empty-close");
    std::fs::write(
        d.join("pytest.ini"),
        "[pytest]\ntestpaths =\n[other]\npython_files = x_*.py\n",
    )
    .unwrap();
    let cfg = discover(&d, &mut std::io::sink());
    // Empty testpaths not applied => stays default (empty).
    assert_eq!(cfg.testpaths, Vec::<String>::new());
    // python_files lives in [other], not [pytest] => default retained.
    assert_eq!(cfg.python_files, vec!["test_*.py", "*_test.py"]);
}

#[test]
fn addopts_read_from_ini_and_pyproject() {
    let d = tmpdir("addopts-ini");
    std::fs::write(
        d.join("pytest.ini"),
        "[pytest]\naddopts =\n    --cov=pkg\n    -k 'a or b'\n",
    )
    .unwrap();
    let cfg = discover(&d, &mut std::io::sink());
    assert_eq!(cfg.addopts, vec!["--cov=pkg", "-k", "a or b"]);
    let d = tmpdir("addopts-toml-str");
    std::fs::write(
        d.join("pyproject.toml"),
        "[tool.pytest.ini_options]\naddopts = \"--cov=pkg -q\"\n",
    )
    .unwrap();
    assert_eq!(
        discover(&d, &mut std::io::sink()).addopts,
        vec!["--cov=pkg", "-q"]
    );
    let d = tmpdir("addopts-toml-list");
    std::fs::write(
        d.join("pyproject.toml"),
        "[tool.pytest.ini_options]\naddopts = [\"--cov=my pkg\"]\n",
    )
    .unwrap();
    assert_eq!(
        discover(&d, &mut std::io::sink()).addopts,
        vec!["--cov=my pkg"]
    );
}

#[test]
fn shell_split_follows_shlex() {
    assert_eq!(shell_split("  a  b\tc "), vec!["a", "b", "c"]);
    assert_eq!(shell_split("-k 'x or y'"), vec!["-k", "x or y"]);
    assert_eq!(shell_split(r#"--m="a \"b\"" c"#), vec![r#"--m=a "b""#, "c"]);
    assert_eq!(shell_split(r"a\ b"), vec!["a b"]);
    assert_eq!(shell_split("''"), vec![""]);
    assert!(shell_split("   ").is_empty());
}

#[test]
fn shell_split_spans_cover_each_word_with_its_quotes() {
    let s = r#"-n4 --dist=loadfile -k 'x or y' --m="a \"b\"" a\ b -- é '' -p xdist"#;
    let spans = shell_split_spans(s);
    // Same words as `shell_split`, and each range is the word's raw text.
    let words: Vec<String> = spans.iter().map(|(w, _)| w.clone()).collect();
    assert_eq!(words, shell_split(s));
    let raw: Vec<&str> = spans.iter().map(|(_, r)| &s[r.clone()]).collect();
    assert_eq!(
        raw,
        [
            "-n4",
            "--dist=loadfile",
            "-k",
            "'x or y'",
            r#"--m="a \"b\"""#,
            r"a\ b",
            "--",
            "é",
            "''",
            "-p",
            "xdist",
        ]
    );
    assert!(shell_split_spans(" \t ").is_empty());
}

#[test]
fn ini_blank_lines_do_not_truncate_multiline_value() {
    // Regression: configparser keeps blank lines inside a value
    // (empty_lines_in_values=True). A blank line right after `key =`
    // (before the first indented value) OR between continuation lines
    // must NOT drop the indented values. The value ends only at the
    // next un-indented key/section/EOF.
    let d = tmpdir("ini-blank-lines");
    std::fs::write(
        d.join("pytest.ini"),
        "[pytest]\ntestpaths =\n\n    tests\n\n    integration\npython_files = y_*.py\n",
    )
    .unwrap();
    let cfg = discover(&d, &mut std::io::sink());
    assert_eq!(cfg.testpaths, vec!["tests", "integration"]);
    assert_eq!(cfg.python_files, vec!["y_*.py"]);
}

#[test]
fn settings_bad_toml_falls_back_to_default() {
    // Unparseable pyproject => skipped; with none valid up-tree => default.
    let d = tmpdir("bad-toml");
    std::fs::write(d.join("pyproject.toml"), "this is : not = valid toml [[[").unwrap();
    let mut err = Vec::new();
    let s = rstest_settings(&d, &mut err);
    assert_eq!(s.numprocesses, None);
    assert_eq!(s.reruns, None);
    assert!(
        String::from_utf8_lossy(&err).contains("ignoring malformed"),
        "expected the malformed-config note on the writer: {err:?}"
    );
}

#[test]
fn settings_warn_on_unknown_keys_with_kebab_hint() {
    let d = tmpdir("unknown-keys");
    std::fs::write(
        d.join("pyproject.toml"),
        "[tool.rstest]\nworker_timeout = 30\nbogus = 1\nreruns = 1\n",
    )
    .unwrap();
    let mut err = Vec::new();
    let s = rstest_settings(&d, &mut err);
    let err = String::from_utf8_lossy(&err);
    assert_eq!(s.reruns, Some(1));
    // The snake_case spelling is ignored, not silently accepted.
    assert_eq!(s.worker_timeout, None);
    assert!(
        err.contains(
            "ignoring unknown [tool.rstest] key `worker_timeout` (did you mean `worker-timeout`?)"
        ),
        "{err}"
    );
    assert!(err.contains("key `bogus`\n"), "{err}");
    assert!(err.contains("pyproject.toml"), "{err}");
}

#[test]
fn settings_warn_on_wrong_types_and_negatives() {
    let d = tmpdir("bad-values");
    std::fs::write(
        d.join("pyproject.toml"),
        "[tool.rstest]\nreruns = \"2\"\nworker-timeout = 1.5\nnumprocesses = -3\n\
             reruns-only-known-flaky = \"yes\"\ndist = 1\nprojects = [\"a\", 2]\n\
             fail-on-leak = 1\n",
    )
    .unwrap();
    let mut err = Vec::new();
    let s = rstest_settings(&d, &mut err);
    let err = String::from_utf8_lossy(&err);
    assert_eq!(s.reruns, None);
    assert_eq!(s.worker_timeout, None);
    assert_eq!(s.numprocesses, None);
    assert_eq!(s.reruns_only_known_flaky, None);
    assert_eq!(s.dist, None);
    assert_eq!(s.projects, None);
    assert_eq!(s.fail_on_leak, None);
    for want in [
        "ignoring [tool.rstest] reruns = \"2\" (expected a non-negative integer)",
        "ignoring [tool.rstest] worker-timeout = 1.5 (expected a non-negative integer)",
        "ignoring [tool.rstest] numprocesses = -3 (expected a non-negative integer or \"auto\")",
        "ignoring [tool.rstest] reruns-only-known-flaky = \"yes\" (expected true or false)",
        "ignoring [tool.rstest] dist = 1 (expected a string)",
        "ignoring [tool.rstest] projects = [\"a\", 2] (expected a list of glob strings)",
        "ignoring [tool.rstest] fail-on-leak = 1 (expected true or false)",
    ] {
        assert!(err.contains(want), "missing {want:?} in {err}");
    }
}

#[test]
fn settings_warnings_are_emitted_once() {
    // --watch re-reads the settings every cycle; the note must not repeat.
    let d = tmpdir("warn-once");
    std::fs::write(d.join("pyproject.toml"), "[tool.rstest]\nnope = 1\n").unwrap();
    let mut first = Vec::new();
    rstest_settings(&d, &mut first);
    let mut second = Vec::new();
    rstest_settings(&d, &mut second);
    assert!(String::from_utf8_lossy(&first).contains("`nope`"));
    assert!(second.is_empty(), "{:?}", String::from_utf8_lossy(&second));
}

#[test]
fn valid_settings_emit_no_warning() {
    let d = tmpdir("valid-quiet");
    std::fs::write(
        d.join("pyproject.toml"),
        "[tool.rstest]\nnumprocesses = \"auto\"\ndist = \"load\"\nreruns = 0\n\
             reruns-only-known-flaky = true\nworker-timeout = 300\ncollect = \"full\"\n\
             order = \"throughput\"\noutput = \"dots\"\nprojects = [\"libs/*\"]\n\
             fail-on-leak = true\nxleak-strict = true\nxleak = [\"tests/red_team/*\"]\n",
    )
    .unwrap();
    let mut err = Vec::new();
    let s = rstest_settings(&d, &mut err);
    assert!(err.is_empty(), "{:?}", String::from_utf8_lossy(&err));
    assert_eq!(s.fail_on_leak, Some(true));
    assert_eq!(s.xleak_strict, Some(true));
    assert_eq!(s.xleak, Some(vec!["tests/red_team/*".to_string()]));
}

#[test]
fn discover_reads_pytest_toml_first() {
    // pytest 9 probe order: pytest.toml beats pytest.ini in the same dir.
    let d = tmpdir("pytest-toml");
    std::fs::write(
        d.join("pytest.toml"),
        "[pytest]\npython_files = [\"t_*.py\"]\ntestpaths = [\"tests\"]\n",
    )
    .unwrap();
    std::fs::write(d.join("pytest.ini"), "[pytest]\npython_files = ini_*.py\n").unwrap();
    let cfg = discover(&d, &mut std::io::sink());
    assert_eq!(cfg.python_files, vec!["t_*.py"]);
    assert_eq!(cfg.testpaths, vec!["tests"]);
    assert!(has_pytest_config(&d, &mut std::io::sink()));
}

#[test]
fn discover_dot_files_and_empty_sources() {
    // .pytest.toml is the source even without a [pytest] table, so it
    // shadows the pyproject below it in probe order.
    let t = tmpdir("dot-pytest-toml");
    std::fs::write(t.join(".pytest.toml"), "").unwrap();
    std::fs::write(
        t.join("pyproject.toml"),
        "[tool.pytest.ini_options]\npython_files = \"p_*.py\"\n",
    )
    .unwrap();
    assert_eq!(
        discover(&t, &mut std::io::sink()).python_files,
        vec!["test_*.py", "*_test.py"]
    );
    // .pytest.ini with [pytest] is read; pytest.ini without it still counts.
    let i = tmpdir("dot-pytest-ini");
    std::fs::write(i.join(".pytest.ini"), "[pytest]\npython_files = d_*.py\n").unwrap();
    assert_eq!(
        discover(&i, &mut std::io::sink()).python_files,
        vec!["d_*.py"]
    );
    let e = tmpdir("empty-pytest-ini");
    std::fs::write(e.join("pytest.ini"), "[other]\n").unwrap();
    assert!(has_pytest_config(&e, &mut std::io::sink()));
}

#[test]
fn discover_reads_native_tool_pytest_table() {
    // pytest 9 native TOML mode: [tool.pytest] keys outside ini_options.
    let d = tmpdir("tool-pytest");
    std::fs::write(
        d.join("pyproject.toml"),
        "[tool.pytest]\npython_files = [\"n_*.py\"]\ntestpaths = [\"src\"]\n",
    )
    .unwrap();
    let cfg = discover(&d, &mut std::io::sink());
    assert_eq!(cfg.python_files, vec!["n_*.py"]);
    assert_eq!(cfg.testpaths, vec!["src"]);
    // A bare [tool.pytest] (no keys) is no pytest config, like pytest.
    let bare = tmpdir("tool-pytest-bare");
    std::fs::write(bare.join("pyproject.toml"), "[tool.pytest]\n").unwrap();
    assert!(!has_pytest_config(&bare, &mut std::io::sink()));
    // An empty [tool.pytest.ini_options] still marks the config source.
    let empty = tmpdir("ini-options-empty");
    std::fs::write(empty.join("pyproject.toml"), "[tool.pytest.ini_options]\n").unwrap();
    assert!(has_pytest_config(&empty, &mut std::io::sink()));
}

fn sv(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| a.to_string()).collect()
}

#[test]
fn rootdir_is_the_config_dir_from_the_args_common_ancestor() {
    let root = tmpdir("rootdir-ini");
    std::fs::create_dir_all(root.join("tests/unit")).unwrap();
    std::fs::write(root.join("tests/unit/test_a.py"), "").unwrap();
    std::fs::write(root.join("pyproject.toml"), "[tool.pytest.ini_options]\n").unwrap();
    let unit = root.join("tests/unit");
    // From a subdirectory with no args, and from the root with a path arg.
    assert_eq!(rootdir(&unit, &[]), root);
    assert_eq!(rootdir(&root, &sv(&["tests/unit/test_a.py::test_a"])), root);
    assert_eq!(rootdir(&root, &sv(&["-k", "tests"])), root);
    // --rootdir and -c win, as in pytest.
    assert_eq!(
        rootdir(&root, &sv(&["--rootdir=tests"])),
        root.join("tests")
    );
    assert_eq!(
        rootdir(&root, &sv(&["--rootdir", "tests"])),
        root.join("tests")
    );
    assert_eq!(rootdir(&root, &sv(&["-c", "tests/unit/x.ini"])), unit);
}

#[test]
fn rootdir_reads_pytest_addopts_and_argsfiles_like_pytest() {
    // pytest puts PYTEST_ADDOPTS ahead of argv before it settles the
    // rootdir, so a `--rootdir` there moves it; the argv alone does not.
    let held = crate::test_env::lock();
    let root = tmpdir("rootdir-addopts");
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(root.join("pytest.ini"), "").unwrap();
    let args = sv(&["tests"]);
    {
        let _v = crate::test_env::set_var(&held, "PYTEST_ADDOPTS", "--rootdir=tests");
        assert_eq!(
            rootdir(&root, &session_args(&root, &args)),
            root.join("tests")
        );
    }
    let _v = crate::test_env::remove_var(&held, "PYTEST_ADDOPTS");
    assert_eq!(rootdir(&root, &session_args(&root, &args)), root);
    // An `@argsfile` is expanded first, its `--rootdir` included.
    std::fs::write(root.join("args.txt"), "--rootdir=tests\ntests\n").unwrap();
    assert_eq!(
        rootdir(&root, &session_args(&root, &sv(&["@args.txt"]))),
        root.join("tests")
    );
}

#[test]
fn rootdir_falls_back_like_pytest() {
    // A bare pyproject.toml (no [tool.pytest]) anchors rootdir (pytest 8.1+).
    let bare = tmpdir("rootdir-bare");
    std::fs::create_dir_all(bare.join("sub")).unwrap();
    std::fs::write(bare.join("pyproject.toml"), "[project]\nname = 'x'\n").unwrap();
    assert_eq!(rootdir(&bare.join("sub"), &[]), bare);
    // setup.py next.
    let setup = tmpdir("rootdir-setup");
    std::fs::create_dir_all(setup.join("sub")).unwrap();
    std::fs::write(setup.join("setup.py"), "").unwrap();
    assert_eq!(rootdir(&setup.join("sub"), &[]), setup);
    // Nothing: the common ancestor of the invocation dir and the args.
    let none = tmpdir("rootdir-none");
    std::fs::create_dir_all(none.join("a/b")).unwrap();
    assert_eq!(rootdir(&none, &sv(&["a/b"])), none);
    assert_eq!(rootdir(&none.join("a"), &[]), none.join("a"));
}

#[test]
fn common_ancestor_and_normalize() {
    let base = Path::new("/r");
    let paths = [PathBuf::from("/r/a/b"), PathBuf::from("/r/a/c")];
    // Non-existent paths count as files: their parent is the dir.
    assert_eq!(common_ancestor(base, &paths), PathBuf::from("/r/a"));
    assert_eq!(common_ancestor(base, &[]), PathBuf::from("/r"));
    assert_eq!(normalize(Path::new("/r/./a/../b")), PathBuf::from("/r/b"));
}
