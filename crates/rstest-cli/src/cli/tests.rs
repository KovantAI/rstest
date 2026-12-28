use super::*;

fn v(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

#[test]
fn output_routes_by_value() {
    // One of rstest's styles: owned.
    for args in [&["--output", "json"][..], &["--output=tap"][..]] {
        let (own, session) = split_args(v(args));
        assert!(session.is_empty(), "{args:?} leaked to the session");
        let cli = Cli::try_parse_from(own).unwrap();
        assert!(cli.output.is_some());
    }
    // Anything else is a plugin's `--output` (pytest-playwright): forwarded.
    let (own, session) = split_args(v(&["-n", "2", "--output", "artifacts", "t.py"]));
    assert_eq!(own, v(&["rstest", "-n", "2"]));
    assert_eq!(session, v(&["--output", "artifacts", "t.py"]));
    let (own, session) = split_args(v(&["--output=test-results"]));
    assert_eq!(own, v(&["rstest"]));
    assert_eq!(session, v(&["--output=test-results"]));
    // A bare trailing `--output` stays rstest's (clap reports the missing value).
    let (own, _) = split_args(v(&["--output"]));
    assert_eq!(own, v(&["rstest", "--output"]));
    assert_eq!(forwarded_output(&v(&["-x", "--output", "a"])), Some("a"));
    assert_eq!(forwarded_output(&v(&["--output=b"])), Some("b"));
    assert_eq!(forwarded_output(&v(&["-x"])), None);
}

#[test]
fn junit_xml_alias_is_owned_like_junitxml() {
    // pytest spells it both ways; forwarding the alias to every worker
    // would bring back the shared-file clobbering the interception avoids.
    for args in [&["--junit-xml", "o.xml"][..], &["--junit-xml=o.xml"][..]] {
        let (own, session) = split_args(v(args));
        assert!(session.is_empty(), "{args:?} leaked to the session");
        let cli = Cli::try_parse_from(own).unwrap();
        assert_eq!(cli.junitxml.as_deref(), Some(std::path::Path::new("o.xml")));
    }
}

#[test]
fn durations_forms() {
    assert_eq!(parse_durations(&v(&[])), None);
    assert_eq!(parse_durations(&v(&["--durations=10"])), Some((10, 0.005)));
    assert_eq!(parse_durations(&v(&["--durations", "3"])), Some((3, 0.005)));
    assert_eq!(parse_durations(&v(&["--durations=0"])), Some((0, 0.005)));
    assert_eq!(
        parse_durations(&v(&["--durations=5", "--durations-min=0.1"])),
        Some((5, 0.1))
    );
    // min alone does nothing (pytest needs --durations to render)
    assert_eq!(parse_durations(&v(&["--durations-min=0.1"])), None);
}

#[test]
fn shard_verify_routes_all_positionals_to_clap() {
    // Report paths after `shard-verify` are clap positionals, not forwarded
    // pytest args (shard-verify runs no session).
    let (own, session) = split_args(v(&["shard-verify", "a.json", "b.json"]));
    assert_eq!(own, v(&["rstest", "shard-verify", "a.json", "b.json"]));
    assert!(session.is_empty(), "session={session:?}");
}

#[test]
fn run_outputs_lists_every_report_path_given() {
    use clap::Parser;
    let cli = Cli::parse_from(["rstest"]);
    assert!(cli.run_outputs().is_empty());
    let paths = [
        "--report-json=a",
        "--doctor-json=b",
        "--doctor-md=c",
        "--junitxml=d",
        "--html=e",
        "--cov-diff-json=f",
        "--stream-json=g",
    ];
    let cli = Cli::parse_from(std::iter::once("rstest").chain(paths));
    let got: Vec<_> = cli
        .run_outputs()
        .iter()
        .map(|p| p.to_str().unwrap())
        .collect();
    assert_eq!(got, ["a", "b", "c", "d", "e", "f", "g"]);
}

#[test]
fn replay_routes_run_id_and_journal_to_clap() {
    use clap::Parser;
    // `replay` builds no session from argv: the run-id positional and
    // `--journal` are clap tokens, nothing forwards to pytest.
    let (own, session) = split_args(v(&["replay", "myrun", "--journal", "ci.json"]));
    assert_eq!(
        own,
        v(&["rstest", "replay", "myrun", "--journal", "ci.json"])
    );
    assert!(session.is_empty(), "session={session:?}");
    let cli = Cli::parse_from(&own);
    assert!(matches!(
        cli.command,
        Some(Command::Replay { run_id: Some(ref r), journal: Some(ref j), ci: None, .. })
            if r == "myrun" && j == std::path::Path::new("ci.json")
    ));
    // Bare `replay` => replay the latest local run.
    let (own, _) = split_args(v(&["replay"]));
    assert!(matches!(
        Cli::parse_from(&own).command,
        Some(Command::Replay {
            run_id: None,
            journal: None,
            ci: None,
            leg: None
        })
    ));
    // `--ci RUN --leg NAME` are clap's too; `--ci` excludes a local source.
    let (own, session) = split_args(v(&["replay", "--ci", "123", "--leg", "py3.12"]));
    assert!(session.is_empty(), "session={session:?}");
    assert!(matches!(
        Cli::parse_from(&own).command,
        Some(Command::Replay { ci: Some(ref c), leg: Some(ref l), .. })
            if c == "123" && l == "py3.12"
    ));
    for bad in [
        &["replay", "--ci", "1", "--journal", "x.json"][..],
        &["replay", "myrun", "--ci", "1"],
        &["replay", "--leg", "py3.12"],
    ] {
        let (own, _) = split_args(v(bad));
        assert!(Cli::try_parse_from(&own).is_err(), "{bad:?} must not parse");
    }
}

#[test]
fn explain_routes_nodeid_and_json_to_clap() {
    use clap::Parser;
    // `explain` runs no session: the nodeid positional and `--json` are clap
    // tokens, not forwarded to pytest, even though the nodeid is a non-flag.
    let (own, session) = split_args(v(&["explain", "t/x.py::test_a", "--json"]));
    assert_eq!(own, v(&["rstest", "explain", "t/x.py::test_a", "--json"]));
    assert!(session.is_empty(), "session={session:?}");
    let cli = Cli::parse_from(&own);
    assert!(matches!(
        cli.command,
        Some(Command::Explain { ref nodeid, json: true }) if nodeid == "t/x.py::test_a"
    ));
}

#[test]
fn flaky_routes_its_flags_to_clap() {
    use clap::Parser;
    // `--top` is in no flag table: without `flaky` consuming its tail it
    // would leak to a pytest session.
    let (own, session) = split_args(v(&["flaky", "--top", "5", "--json"]));
    assert_eq!(own, v(&["rstest", "flaky", "--top", "5", "--json"]));
    assert!(session.is_empty(), "session={session:?}");
    let cli = Cli::parse_from(&own);
    assert!(matches!(
        cli.command,
        Some(Command::Flaky { top: 5, json: true })
    ));
    let cli = Cli::parse_from(v(&["rstest", "flaky"]));
    assert!(matches!(
        cli.command,
        Some(Command::Flaky {
            top: 20,
            json: false
        })
    ));
}

#[test]
fn report_routes_out_to_clap() {
    use clap::Parser;
    // `--out` is in no flag table: `report` consumes its tail.
    let (own, session) = split_args(v(&["report", "--out", "r.html"]));
    assert_eq!(own, v(&["rstest", "report", "--out", "r.html"]));
    assert!(session.is_empty(), "session={session:?}");
    let cli = Cli::parse_from(&own);
    assert!(matches!(
        cli.command,
        Some(Command::Report { out: Some(ref p), .. }) if p == std::path::Path::new("r.html")
    ));
}

#[test]
fn bisect_routes_the_nodeid_to_clap() {
    // The nodeid contains `::` and `[param]`; it must reach clap as the
    // positional, not be forwarded to a (nonexistent) pytest session.
    let (own, session) = split_args(v(&[
        "bisect",
        "tests/test_a.py::test_v[1-x]",
        "--bisect-json",
        "out.json",
    ]));
    assert_eq!(
        own,
        v(&[
            "rstest",
            "bisect",
            "tests/test_a.py::test_v[1-x]",
            "--bisect-json",
            "out.json",
        ])
    );
    assert!(session.is_empty(), "session={session:?}");
}

#[test]
fn bisect_keeps_pytest_args_after_double_dash_for_clap() {
    // `--` after `bisect` must not trigger the forward-everything-to-the-
    // session rule: the pytest args belong to bisect's own positional.
    let argv = ["bisect", "t.py::v", "--", "-p", "no:randomly", "-o", "x=1"];
    let (own, session) = split_args(v(&argv));
    assert!(session.is_empty(), "session={session:?}");
    let cli = Cli::try_parse_from(own).unwrap();
    assert_eq!(
        bisect_parts(&cli),
        Some(("t.py::v", v(&["-p", "no:randomly", "-o", "x=1"])))
    );
}

/// The `bisect` subcommand's (nodeid, pytest args), or `None` for any other
/// command line.
fn bisect_parts(cli: &Cli) -> Option<(&str, Vec<String>)> {
    match &cli.command {
        Some(Command::Bisect {
            nodeid,
            pytest_args,
        }) => Some((nodeid.as_str(), pytest_args.clone())),
        _ => None,
    }
}

#[test]
fn bisect_parses_nodeid_and_json_path() {
    let cli = Cli::try_parse_from(v(&[
        "rstest",
        "bisect",
        "t.py::test_v",
        "--bisect-json",
        "b.json",
    ]))
    .unwrap();
    assert_eq!(bisect_parts(&cli), Some(("t.py::test_v", vec![])));
    // Any other command line is not a bisect.
    assert_eq!(bisect_parts(&Cli::parse_from(["rstest"])), None);
    assert_eq!(
        cli.bisect_json.as_deref(),
        Some(std::path::Path::new("b.json"))
    );

    // The nodeid is required.
    assert!(Cli::try_parse_from(v(&["rstest", "bisect"])).is_err());
}

#[test]
fn xdist_spellings_map_to_rstest_modes() {
    let parse = |args: &[&str]| {
        let mut cli = Cli::try_parse_from(v(args)).unwrap();
        cli.accept_xdist_spellings();
        (cli.numprocesses, cli.dist)
    };
    let s = |x: &str| Some(x.to_string());
    assert_eq!(parse(&["rstest", "-n", "logical"]).0, s("auto"));
    assert_eq!(parse(&["rstest", "-nlogical"]).0, s("auto"));
    assert_eq!(parse(&["rstest", "--dist", "worksteal"]), (None, s("load")));
    // xdist: `--dist no` alone is no distribution; with -n it is `load`.
    assert_eq!(parse(&["rstest", "--dist=no"]), (s("0"), s("load")));
    assert_eq!(
        parse(&["rstest", "-n", "4", "--dist", "no"]),
        (s("4"), s("load"))
    );
    assert_eq!(
        parse(&["rstest", "--dist", "loadfile"]),
        (None, s("loadfile"))
    );
}

#[test]
fn numprocesses_rejects_non_count_at_parse_time() {
    // Regression: `-n abc` used to parse fine and later die with a bare
    // `Error: invalid digit found in string` (no flag, no value named).
    for good in ["auto", "0", "4", "16"] {
        let cli = Cli::try_parse_from(v(&["rstest", "-n", good])).unwrap();
        assert_eq!(cli.numprocesses.as_deref(), Some(good));
    }
    for bad in ["abc", "2 ", "4.0", "", "physical"] {
        let err = Cli::try_parse_from(v(&["rstest", "-n", bad]))
            .expect_err(bad)
            .to_string();
        assert!(err.contains("-n"), "{bad:?}: {err}");
        assert!(
            err.contains("non-negative integer or \"auto\""),
            "{bad:?}: {err}"
        );
    }
    // The long and attached forms go through the same validator.
    assert!(Cli::try_parse_from(v(&["rstest", "--numprocesses=x"])).is_err());
    assert!(Cli::try_parse_from(v(&["rstest", "-nx"])).is_err());
}

#[test]
fn maxfail_forms() {
    assert_eq!(parse_maxfail(&v(&["-x"])), Some(1));
    assert_eq!(parse_maxfail(&v(&["--exitfirst"])), Some(1));
    assert_eq!(parse_maxfail(&v(&["--maxfail", "3"])), Some(3));
    assert_eq!(parse_maxfail(&v(&["--maxfail=7"])), Some(7));
    // maxfail=0 means "no limit" in pytest.
    assert_eq!(parse_maxfail(&v(&["--maxfail=0"])), None);
    assert_eq!(parse_maxfail(&v(&["-k", "x"])), None);
    // Clustered, either position; `-x` after a value flag is its value.
    assert_eq!(parse_maxfail(&v(&["-xv"])), Some(1));
    assert_eq!(parse_maxfail(&v(&["-vx"])), Some(1));
    assert_eq!(parse_maxfail(&v(&["-kx"])), None);
    assert_eq!(parse_maxfail(&v(&["-rx"])), None);
}

#[test]
fn short_switches_expand_clusters_up_to_a_value_flag() {
    assert_eq!(short_switches("-sv"), vec!['s', 'v']);
    assert_eq!(short_switches("-xrA"), vec!['x', 'r']);
    assert_eq!(short_switches("-ksmoke"), vec!['k']);
    assert!(short_switches("--verbose").is_empty());
    assert!(short_switches("tests/").is_empty());
    assert!(short_switches("-").is_empty());
}

#[test]
fn passthrough_sees_clustered_s_and_two_token_capture() {
    for args in [
        &["-sv"][..],
        &["-vs"],
        &["-xsv"],
        &["--capture", "no"],
        &["--capture=no"],
    ] {
        assert!(
            needs_passthrough_io(&v(args)),
            "{args:?} should force passthrough"
        );
    }
    // `-rs` / `-ks`: `s` is the value of `-r` / `-k`.
    for args in [&["-v"][..], &["-rs"], &["-ks"]] {
        assert!(
            !needs_passthrough_io(&v(args)),
            "{args:?} must not force passthrough"
        );
    }
}

#[test]
fn path_args_skip_option_values_that_exist_on_disk() {
    // `src` exists (cwd is the crate dir under cargo test): as a value it
    // is not a selection, as a positional it is.
    let args = v(&[
        "-k",
        "src",
        "--ignore",
        "src",
        "--cov",
        "src",
        "-xk",
        "src",
        "--tb=short",
        "src",
    ]);
    assert_eq!(path_args(&args), vec!["src"]);
    assert_eq!(
        without_path_args(&args),
        v(&[
            "-k",
            "src",
            "--ignore",
            "src",
            "--cov",
            "src",
            "-xk",
            "src",
            "--tb=short"
        ])
    );
    // `--cov` without a value leaves the next positional alone.
    assert_eq!(path_args(&v(&["--cov", "-q", "src"])), vec!["src"]);
    // After `--` everything is positional.
    assert_eq!(path_args(&v(&["--", "src"])), vec!["src"]);
    // `@argsfile` counts by its file; a missing path isn't a selection.
    assert_eq!(path_args(&v(&["@src", "no/such/dir"])), vec!["@src"]);
    assert_eq!(without_path_args(&v(&["@src", "-q"])), v(&["-q"]));
}

#[test]
fn single_process_plugin_flags_force_passthrough() {
    for flag in [
        "--dead-fixtures",
        "--find-dependencies",
        "--snapshot-update",
        "--force-regen",
        "--mpl-generate-path=baseline",
        "--mpl-generate-hash-library=h.json",
    ] {
        assert!(needs_passthrough_io(&v(&["-q", flag])), "{flag}");
    }
    // Two-token value form, and no prefix false positive.
    assert!(needs_passthrough_io(&v(&[
        "--mpl-generate-path",
        "baseline"
    ])));
    assert!(!needs_passthrough_io(&v(&["--mpl-generate-pathx"])));
    assert!(!needs_passthrough_io(&v(&["--mpl"])));
}

#[test]
fn passthrough_flags() {
    assert!(needs_passthrough_io(&v(&["--co"])));
    assert!(needs_passthrough_io(&v(&["-s"])));
    assert!(needs_passthrough_io(&v(&["--pdb"])));
    assert!(needs_passthrough_io(&v(&["--capture=tee-sys"])));
    // Stepwise is sequential: route it to the single-session path so the
    // vendored stepwise plugin owns resume/stop and its cache round-trips.
    assert!(needs_passthrough_io(&v(&["--sw"])));
    assert!(needs_passthrough_io(&v(&["--stepwise"])));
    assert!(needs_passthrough_io(&v(&["--sw-skip"])));
    assert!(needs_passthrough_io(&v(&["--stepwise-skip"])));
    assert!(needs_passthrough_io(&v(&["--sw-reset"])));
    assert!(needs_passthrough_io(&v(&["--stepwise-reset"])));
    assert!(!needs_passthrough_io(&v(&["-k", "x", "-v"])));
}

#[test]
fn owned_flags_come_from_clap() {
    // Built from the clap tree, so every flag and subcommand is in. Spot
    // checks for the parts that are a choice, not a copy.
    let o = owned();
    let has = |v: &Vec<String>, t: &str| v.iter().any(|x| x == t);
    assert!(has(&o.required, "-n") && has(&o.required, "--numprocesses"));
    assert!(has(&o.required, "--junit-xml"), "aliases count");
    assert!(has(&o.switch, "--help") && has(&o.switch, "-V"));
    assert!(has(&o.optional, "--changed"));
    // A subcommand that routes its tokens through the tables brings its own.
    assert!(has(&o.required, "--keep-last") && has(&o.required, "--max-age"));
    // Not `--fix` (a pytest plugin's outside two subcommands), nor the flags
    // of subcommands that take every later token themselves.
    for t in [
        "--fix",
        "--journal",
        "--ci",
        "--leg",
        "--json",
        "--top",
        "--out",
        "--force",
    ] {
        assert!(
            !has(&o.switch, t) && !has(&o.optional, t) && !has(&o.required, t),
            "{t} must stay pytest's at the top level"
        );
    }
    assert!(has(&o.subcommands, "cache-compact") && has(&o.subcommands, "mcp"));
    let (own, session) = split_args(v(&["--fix", "--top", "3", "-n", "2"]));
    assert_eq!(own, v(&["rstest", "-n", "2"]));
    assert_eq!(session, v(&["--fix", "--top", "3"]));
}

#[test]
fn split_owns_rstest_flags_and_forwards_the_rest() {
    let (own, session) = split_args(v(&[
        "-n", "4", "--dist", "loadfile", "tests/", "-k", "smoke", "-x",
    ]));
    assert_eq!(own, v(&["rstest", "-n", "4", "--dist", "loadfile"]));
    assert_eq!(session, v(&["tests/", "-k", "smoke", "-x"]));
}

#[test]
fn split_owns_attached_short_numprocesses() {
    // Attached `-n4` and `-n=4` are rstest's, not forwarded to pytest.
    let (own, session) = split_args(v(&["-n4", "tests/"]));
    assert_eq!(own, v(&["rstest", "-n4"]));
    assert_eq!(session, v(&["tests/"]));

    let (own, session) = split_args(v(&["-n=4", "tests/"]));
    assert_eq!(own, v(&["rstest", "-n=4"]));
    assert_eq!(session, v(&["tests/"]));
}

#[test]
fn split_forwards_pytest_collect_flags() {
    let (own, session) = split_args(v(&["--collect-only", "--co"]));
    assert_eq!(own, v(&["rstest"]));
    assert_eq!(session, v(&["--collect-only", "--co"]));
}

#[test]
fn split_double_dash_forwards_everything() {
    let (own, session) = split_args(v(&["--", "-n", "9", "--doctor"]));
    assert_eq!(own, v(&["rstest"]));
    assert_eq!(session, v(&["-n", "9", "--doctor"]));
}

#[test]
fn split_equals_forms() {
    let (own, session) = split_args(v(&["--reruns=2", "--junitxml=o.xml", "-v"]));
    assert_eq!(own, v(&["rstest", "--reruns=2", "--junitxml=o.xml"]));
    assert_eq!(session, v(&["-v"]));
}

#[test]
fn split_owns_leading_subcommand_and_its_global_flags() {
    // A leading subcommand token is rstest-owned; its paired global flag
    // rides along, and pytest args after it still forward to the session.
    let (own, session) = split_args(v(&[
        "migrate-check",
        "--migrate-check-json",
        "o.json",
        "-k",
        "foo",
        "tests/",
    ]));
    assert_eq!(
        own,
        v(&["rstest", "migrate-check", "--migrate-check-json", "o.json"])
    );
    assert_eq!(session, v(&["-k", "foo", "tests/"]));
}

#[test]
fn split_only_recognizes_subcommand_as_leading_token() {
    // `try` after a positional is a pytest path, not the subcommand.
    let (own, session) = split_args(v(&["tests/", "try"]));
    assert_eq!(own, v(&["rstest"]));
    assert_eq!(session, v(&["tests/", "try"]));
    // ... and so is a flag's value (`-k try` is a keyword expression).
    let (own, session) = split_args(v(&["-k", "try"]));
    assert_eq!(own, v(&["rstest"]));
    assert_eq!(session, v(&["-k", "try"]));
}

#[test]
fn split_accepts_options_before_the_subcommand() {
    use clap::Parser;
    // A pytest switch before the subcommand still forwards to the session.
    let (own, session) = split_args(v(&["-q", "try", "-k", "foo"]));
    assert_eq!(own, v(&["rstest", "try"]));
    assert_eq!(session, v(&["-q", "-k", "foo"]));
    assert_eq!(Cli::parse_from(&own).command, Some(Command::Try));
    // rstest's own options (with values) before it stay owned; clap takes
    // parent options before the subcommand token.
    let (own, session) = split_args(v(&[
        "--python",
        "py3",
        "-n",
        "2",
        "--dist=load",
        "migrate-check",
        "--migrate-check-json",
        "o.json",
    ]));
    assert_eq!(
        own,
        v(&[
            "rstest",
            "--python",
            "py3",
            "-n",
            "2",
            "--dist=load",
            "migrate-check",
            "--migrate-check-json",
            "o.json"
        ])
    );
    assert!(session.is_empty(), "session={session:?}");
    let cli = Cli::parse_from(&own);
    assert_eq!(cli.command, Some(Command::MigrateCheck { fix: false }));
    assert_eq!(cli.python.as_deref(), Some("py3"));
    // A consume-all subcommand still takes everything after it.
    let (own, _) = split_args(v(&["-vv", "explain", "t.py::test_a"]));
    assert_eq!(own, v(&["rstest", "explain", "t.py::test_a"]));
}

#[test]
fn fix_belongs_to_xdist_removal_check_and_is_forwarded_elsewhere() {
    let (own, session) = split_args(v(&["xdist-removal-check", "-q", "--fix", "--xdist-trial"]));
    assert_eq!(
        own,
        v(&["rstest", "xdist-removal-check", "--fix", "--xdist-trial"])
    );
    assert_eq!(session, v(&["-q"]));
    let cli = Cli::parse_from(&own);
    assert_eq!(cli.command, Some(Command::XdistRemovalCheck { fix: true }));
    // migrate-check takes it too, to say where the fixes are.
    let (own, _) = split_args(v(&["migrate-check", "--fix"]));
    assert_eq!(
        Cli::parse_from(&own).command,
        Some(Command::MigrateCheck { fix: true })
    );
    // A plain run, another subcommand or after `--`: a pytest plugin's flag.
    let (_, session) = split_args(v(&["--fix", "tests/"]));
    assert_eq!(session, v(&["--fix", "tests/"]));
    let (_, session) = split_args(v(&["try", "--fix"]));
    assert_eq!(session, v(&["--fix"]));
    let (_, session) = split_args(v(&["xdist-removal-check", "--", "--fix"]));
    assert_eq!(session, v(&["--fix"]));
}

#[test]
fn docs_never_call_a_selected_subcommand_a_test_path() {
    // Regression: cli-commands.md, exit-codes.md and replay.md said a
    // subcommand is recognized only as the first argument, so
    // `rstest --python X try` would run `try` as a test path. The parser
    // selects it (see `subcommand_index`). Every documented
    // `rstest ... <subcommand>` example the parser treats as the
    // subcommand must not be described as a test path / plain run.
    let wrong = regex::Regex::new(
            r"(?i)test path|plain test run|normal test run|no longer recognized|only as the first argument",
        )
        .unwrap();
    let mut bad = Vec::new();
    for (page, text) in crate::doc_pages::pages() {
        for sentence in crate::doc_pages::sentences(&text) {
            let selects_late = crate::doc_pages::code_spans(&sentence)
                .iter()
                .filter_map(|span| span.strip_prefix("rstest "))
                .any(|cmd| {
                    let argv: Vec<String> = cmd.split_whitespace().map(String::from).collect();
                    subcommand_index(&argv).is_some_and(|i| i > 0)
                });
            if selects_late && wrong.is_match(&sentence) {
                bad.push(format!("{page}: {sentence}"));
            }
        }
    }
    assert!(
        bad.is_empty(),
        "docs describe a subcommand the parser selects as a test path:\n{}",
        bad.join("\n")
    );
    // The example the docs now give parses as documented.
    let (own, session) = split_args(v(&["--python", "X", "try"]));
    assert!(session.is_empty(), "session={session:?}");
    let cli = Cli::parse_from(&own);
    assert_eq!(cli.command, Some(Command::Try));
    assert_eq!(cli.python.as_deref(), Some("X"));
}

#[test]
fn docs_never_mention_a_hidden_flag() {
    // Regression: concepts/monorepo.md listed the internal
    // `--instrument-workers` (hidden from --help) as a user-facing flag.
    // Hidden flags are plumbing between rstest processes, not interface.
    use clap::CommandFactory;
    fn hidden(cmd: &clap::Command, out: &mut Vec<String>) {
        out.extend(
            cmd.get_arguments()
                .filter(|a| a.is_hide_set())
                .filter_map(|a| a.get_long().map(|l| format!("--{l}"))),
        );
        for sub in cmd.get_subcommands() {
            hidden(sub, out);
        }
    }
    let mut flags = Vec::new();
    hidden(&Cli::command(), &mut flags);
    assert!(flags.contains(&"--instrument-workers".to_string()));
    let mut bad = Vec::new();
    for (page, text) in crate::doc_pages::pages() {
        for flag in &flags {
            let pat = format!(r"{}(?:[^a-z0-9-]|$)", regex::escape(flag));
            if regex::Regex::new(&pat).unwrap().is_match(&text) {
                bad.push(format!("{page}: {flag}"));
            }
        }
    }
    assert!(
        bad.is_empty(),
        "hidden flags documented:\n{}",
        bad.join("\n")
    );
}

#[test]
fn every_visible_flag_is_documented() {
    // The reference pages were complete only by hand: a new flag could
    // ship with nothing in docs/reference/ to say it exists (replay's
    // --journal was only ever shown inside an example). Run flags belong
    // in cli.md; a subcommand's flags, including the global ones only
    // subcommands read, in cli-commands.md. Each is written as inline
    // code (`--flag`, `--flag=VALUE`, `-n, --flag`, ...).
    use clap::CommandFactory;
    fn visible(cmd: &clap::Command, global: bool) -> Vec<String> {
        cmd.get_arguments()
            .filter(|a| !a.is_hide_set() && a.is_global_set() == global)
            .flat_map(|a| {
                let aliases = a.get_visible_aliases().unwrap_or_default();
                a.get_long().into_iter().chain(aliases)
            })
            .map(|l| format!("--{l}"))
            .collect()
    }
    let page = |name: &str| {
        crate::doc_pages::pages()
            .into_iter()
            .find(|(p, _)| p == name)
            .unwrap_or_else(|| panic!("{name} not found"))
            .1
    };
    let documented = |text: &str, flag: &str| {
        let pat = format!(r"`(?:-[a-zA-Z], )?{}(?:[^a-z0-9-]|$)", regex::escape(flag));
        regex::Regex::new(&pat).unwrap().is_match(text)
    };
    let cli = Cli::command();
    let run_flags = visible(&cli, false);
    assert!(run_flags.contains(&"--doctor".to_string()));
    let (cli_md, commands_md) = (
        page("docs/reference/cli.md"),
        page("docs/reference/cli-commands.md"),
    );
    let mut missing: Vec<String> = run_flags
        .iter()
        .filter(|f| !documented(&cli_md, f))
        .map(|f| format!("docs/reference/cli.md: {f}"))
        .collect();
    for flag in visible(&cli, true) {
        if !documented(&commands_md, &flag) {
            missing.push(format!("docs/reference/cli-commands.md: {flag}"));
        }
    }
    for sub in cli.get_subcommands() {
        for flag in visible(sub, false) {
            if !documented(&commands_md, &flag) {
                missing.push(format!(
                    "docs/reference/cli-commands.md: {} {flag}",
                    sub.get_name()
                ));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "flags in --help with no reference entry:\n{}",
        missing.join("\n")
    );
}

#[test]
fn misplaced_subcommand_is_a_clear_usage_error() {
    // Selected subcommands and flag values are not misplaced.
    assert_eq!(misplaced_subcommand(&v(&["-q", "try"])), None);
    assert_eq!(misplaced_subcommand(&v(&["try", "tests/"])), None);
    assert_eq!(misplaced_subcommand(&v(&["-k", "try"])), None);
    assert_eq!(misplaced_subcommand(&v(&["-x", "--", "a", "try"])), None);
    // After an option with a value, or a path: explain the order.
    let msg = misplaced_subcommand(&v(&["-k", "foo", "try"])).unwrap();
    assert!(msg.contains("subcommands must come first"), "{msg}");
    assert!(misplaced_subcommand(&v(&["tests/", "audit"])).is_some());
}

#[test]
fn detached_auto_quarantine_value_is_a_usage_error() {
    let msg = detached_auto_quarantine(&v(&["--auto-quarantine", "0", "tests/"])).unwrap();
    assert!(msg.contains("`--auto-quarantine=0`"), "{msg}");
    for ok in [
        &["--auto-quarantine=0", "tests/"][..],
        &["--auto-quarantine", "tests/"],
        &["--", "--auto-quarantine", "0"],
        &["-k", "0"],
    ] {
        assert_eq!(detached_auto_quarantine(&v(ok)), None, "{ok:?}");
    }
}

#[test]
fn leading_subcommand_shadowing_a_path_warns() {
    let dir = std::env::temp_dir().join(format!("rstest-shadow-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    assert_eq!(shadowed_path(&dir, &v(&["flaky"])), None);
    std::fs::create_dir(dir.join("flaky")).unwrap();
    let msg = shadowed_path(&dir, &v(&["flaky"])).unwrap();
    assert!(msg.contains("write `./flaky`"), "{msg}");
    // Not leading, or escaped: no subcommand selected, nothing shadowed.
    assert_eq!(shadowed_path(&dir, &v(&["-q", "flaky"])), None);
    assert_eq!(shadowed_path(&dir, &v(&["./flaky"])), None);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn pytest_switch_clusters_are_value_less_only() {
    for s in ["-q", "-vv", "-xs", "--quiet", "--lf"] {
        assert!(is_pytest_switch(s), "{s}");
    }
    for s in ["-k", "-m", "-p", "-rA", "-", "--tb", "-qk"] {
        assert!(!is_pytest_switch(s), "{s}");
    }
}

#[test]
fn clap_parses_leading_subcommand() {
    use clap::Parser;
    let (own, _) = split_args(v(&["verify-vendor"]));
    assert_eq!(Cli::parse_from(&own).command, Some(Command::VerifyVendor));
    // Default (no subcommand) => a normal run.
    assert_eq!(Cli::parse_from(["rstest"]).command, None);
}

#[test]
fn cache_compact_retention_flags_are_owned_not_forwarded() {
    use clap::Parser;
    // Regression: --keep-last / --max-age are value flags; the pre-scan must
    // keep them on the rstest side (space AND =-joined), not forward them to
    // the session, or clap never sees them and the policy silently no-ops.
    let (own, session) = split_args(v(&[
        "cache-compact",
        "--keep-last",
        "200",
        "--max-age=30d",
        "--cache-remote",
        "./rc",
    ]));
    assert!(
        session.is_empty(),
        "nothing should forward, got {session:?}"
    );
    let cli = Cli::parse_from(&own);
    assert!(matches!(
        cli.command,
        Some(Command::CacheCompact {
            keep_last: Some(200),
            max_age: Some(ref d),
        }) if d == "30d"
    ));
}

#[test]
fn fork_pool_takes_an_optional_mode() {
    use crate::scheduling::warm::ForkPool;
    let parse = |args: &[&str]| {
        let (own, session) = split_args(v(args));
        (Cli::try_parse_from(own).map(|c| c.fork_pool), session)
    };
    assert_eq!(
        parse(&["--fork-pool", "tests/"]).0.unwrap(),
        Some(ForkPool::Core)
    );
    // The next token is a path, never the mode.
    assert_eq!(parse(&["--fork-pool", "tests/"]).1, v(&["tests/"]));
    assert_eq!(
        parse(&["--fork-pool=core"]).0.unwrap(),
        Some(ForkPool::Core)
    );
    assert_eq!(parse(&["--fork-pool=app"]).0.unwrap(), Some(ForkPool::App));
    assert_eq!(parse(&[]).0.unwrap(), None);
    assert!(parse(&["--fork-pool=bogus"]).0.is_err());
}

#[test]
fn warn_on_dead_master_path_is_an_owned_flag() {
    let v = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let (own, session) = split_args(v(&["--warn-on-dead-master-path", "tests/"]));
    assert_eq!(own, v(&["rstest", "--warn-on-dead-master-path"]));
    assert_eq!(session, v(&["tests/"]));
    assert!(Cli::parse_from(&own).warn_on_dead_master_path);
    assert!(!Cli::parse_from(["rstest"]).warn_on_dead_master_path);
}

#[test]
fn instrument_workers_is_a_hidden_owned_flag() {
    use clap::{CommandFactory, Parser};
    // Owned by clap (never forwarded to pytest) and parsed as a switch.
    let (own, session) = split_args(v(&["--instrument-workers", "tests/"]));
    assert_eq!(own, v(&["rstest", "--instrument-workers"]));
    assert_eq!(session, v(&["tests/"]));
    assert!(Cli::parse_from(&own).instrument_workers);
    assert!(!Cli::parse_from(["rstest"]).instrument_workers);
    // Internal plumbing for a parent rstest: kept out of --help.
    let cmd = Cli::command();
    let arg = cmd
        .get_arguments()
        .find(|a| a.get_long() == Some("instrument-workers"))
        .unwrap();
    assert!(arg.is_hide_set());
}

#[test]
fn split_owns_doctor_md() {
    let (own, session) = split_args(v(&["--doctor-md", "d.md", "--doctor-md=e.md", "-v"]));
    assert_eq!(
        own,
        v(&["rstest", "--doctor-md", "d.md", "--doctor-md=e.md"])
    );
    assert_eq!(session, v(&["-v"]));
}

#[test]
fn split_owns_debug_and_stream_json() {
    // --debug is optional-value (bare consumes nothing, =PORT inline); it
    // must never eat the following path. --stream-json takes a value.
    let (own, session) = split_args(v(&["--debug", "tests/"]));
    assert_eq!(own, v(&["rstest", "--debug"]));
    assert_eq!(session, v(&["tests/"]));

    let (own, session) = split_args(v(&["--debug=5678", "tests/"]));
    assert_eq!(own, v(&["rstest", "--debug=5678"]));
    assert_eq!(session, v(&["tests/"]));

    let (own, session) = split_args(v(&["--stream-json", "out.ndjson", "-k", "x"]));
    assert_eq!(own, v(&["rstest", "--stream-json", "out.ndjson"]));
    assert_eq!(session, v(&["-k", "x"]));
}

#[test]
fn clap_parses_debug_and_stream_json() {
    use clap::Parser;
    let (own, _) = split_args(v(&["--debug=5678", "--stream-json", "o.ndjson"]));
    let cli = Cli::parse_from(&own);
    assert_eq!(cli.debug.as_deref(), Some("5678"));
    assert_eq!(
        cli.stream_json.as_deref(),
        Some(std::path::Path::new("o.ndjson"))
    );
    // Bare --debug falls back to the default port.
    let (own, _) = split_args(v(&["--debug"]));
    assert_eq!(Cli::parse_from(&own).debug.as_deref(), Some("5678"));
}

#[test]
fn split_owns_doctor_fail_on() {
    // Both spaced and =-joined forms are rstest-owned; the value (which
    // contains a `<`/`>`) must not leak into the pytest session args.
    let (own, session) = split_args(v(&[
        "--doctor-fail-on",
        "parallel_efficiency<30",
        "--doctor-fail-on=wait_pct>50",
        "tests/",
    ]));
    assert_eq!(
        own,
        v(&[
            "rstest",
            "--doctor-fail-on",
            "parallel_efficiency<30",
            "--doctor-fail-on=wait_pct>50",
        ])
    );
    assert_eq!(session, v(&["tests/"]));
}

#[test]
fn help_json_matches_the_split_tables() {
    // `--help-json` is what tools filter subcommand args with, so its arity
    // must agree with how rstest itself splits argv.
    let doc = flags_doc();
    assert!(!doc.flags.is_empty());
    for f in &doc.flags {
        let spellings = [&f.long, &f.short].into_iter().flatten().chain(&f.aliases);
        for tok in spellings {
            let o = owned();
            let want = if o.switch.contains(tok) {
                Value::None
            } else if o.optional.contains(tok) {
                Value::Optional
            } else {
                assert!(o.required.contains(tok), "{tok} in no table");
                Value::Required
            };
            assert_eq!(f.value, want, "{tok}");
        }
    }
    let flag = |l: &str| {
        doc.flags
            .iter()
            .find(|f| f.long.as_deref() == Some(l))
            .unwrap()
    };
    // Run flags are refused after a subcommand; paired/shared ones aren't.
    assert_eq!(flag("--numprocesses").short.as_deref(), Some("-n"));
    assert!(!flag("--numprocesses").global);
    assert!(flag("--python").global);
    assert!(flag("--help-json").long.is_some());
    assert_eq!(flag("--junitxml").aliases, ["--junit-xml"]);
    let compact = doc
        .subcommands
        .iter()
        .find(|s| s.name == "cache-compact")
        .unwrap();
    let names: Vec<_> = compact
        .flags
        .iter()
        .filter_map(|f| f.long.as_deref())
        .collect();
    assert!(names.contains(&"--keep-last") && names.contains(&"--python"));
    assert!(!names.contains(&"--numprocesses"));
}

#[test]
fn help_json_is_routed_to_clap() {
    let (own, session) = split_args(v(&["--help-json"]));
    assert!(session.is_empty());
    assert!(Cli::try_parse_from(own).unwrap().help_json);
}

#[test]
fn help_json_subcommand_lists_are_what_clap_accepts() {
    // A tool drops a top-level flag missing from the subcommand's list, so
    // each list must be exactly what parses after that subcommand.
    let doc = flags_doc();
    for sub in &doc.subcommands {
        for f in &doc.flags {
            let listed = sub
                .flags
                .iter()
                .any(|g| g.long == f.long && g.short == f.short);
            let spellings = [&f.long, &f.short].into_iter().flatten().chain(&f.aliases);
            for tok in spellings {
                let mut argv = vec![sub.name.clone(), tok.clone()];
                if f.value == Value::Required {
                    // `--output` with a non-style value is a plugin's, forwarded.
                    argv.push(if tok == "--output" { "dots" } else { "1" }.into());
                }
                let (own, _) = split_args(argv);
                let unknown = Cli::try_parse_from(own)
                    .is_err_and(|e| e.kind() == clap::error::ErrorKind::UnknownArgument);
                assert_eq!(!unknown, listed, "{} {tok}", sub.name);
            }
        }
    }
}

#[test]
fn plugin_check_is_a_subcommand_with_an_owned_json_flag() {
    use clap::Parser;
    let (own, session) = split_args(v(&[
        "plugin-check",
        "--plugin-check-json",
        "out.json",
        "-k",
        "foo",
        "tests/",
    ]));
    assert_eq!(
        own,
        v(&["rstest", "plugin-check", "--plugin-check-json", "out.json"])
    );
    assert_eq!(session, v(&["-k", "foo", "tests/"]));
    let cli = Cli::parse_from(&own);
    assert_eq!(cli.command, Some(Command::PluginCheck));
    assert_eq!(cli.plugin_check_json, Some(PathBuf::from("out.json")));
}

#[test]
fn apply_settings_flag_beats_setting_beats_default() {
    use crate::config::RstestSettings;
    let s = RstestSettings {
        numprocesses: Some("3".into()),
        dist: Some("loadfile".into()),
        reruns: Some(2),
        reruns_only_known_flaky: Some(true),
        worker_timeout: Some(30),
        deadline: Some("25m".into()),
        collect: Some("lazy".into()),
        order: Some("fail-fast".into()),
        output: Some("github".into()),
        quarantine: Some("/p/q.txt".into()),
        auto_quarantine: Some(4),
        auto_quarantine_max: Some(10),
        network_allow: Some(vec!["redis".into()]),
        shared_fixtures: Some(vec!["db".into()]),
        fail_on_leak: Some(true),
        xleak_strict: Some(true),
        xleak: Some(vec!["cfg/*".into()]),
        projects: Some(vec!["libs/*".into()]),
    };
    // No flags: every setting lands.
    let mut c = Cli::parse_from(["rstest"]);
    c.apply_settings(&s);
    assert_eq!(c.numprocesses.as_deref(), Some("3"));
    assert_eq!(c.dist.as_deref(), Some("loadfile"));
    assert_eq!((c.reruns, c.worker_timeout), (Some(2), Some(30)));
    assert_eq!(c.deadline.as_deref(), Some("25m"));
    assert_eq!(c.collect.as_deref(), Some("lazy"));
    assert_eq!(c.order.as_deref(), Some("fail-fast"));
    assert_eq!(c.output.as_deref(), Some("github"));
    assert_eq!(
        c.quarantine.as_deref(),
        Some(std::path::Path::new("/p/q.txt"))
    );
    assert_eq!(
        (c.auto_quarantine, c.auto_quarantine_max),
        (Some(4), Some(10))
    );
    assert!(c.reruns_only_known_flaky && c.fail_on_leak);
    assert_eq!(c.xleak, vec!["cfg/*"]);
    assert!(c.config.order_from_config && c.config.xleak_strict);
    assert_eq!(c.config.network_allow, vec!["redis"]);
    assert_eq!(c.config.shared_fixtures, vec!["db"]);

    // Flags win; list flags add to the setting's list.
    let mut c = Cli::parse_from([
        "rstest",
        "-n",
        "8",
        "--dist",
        "load",
        "--reruns",
        "0",
        "--order",
        "throughput",
        "--output",
        "dots",
        "--collect",
        "full",
        "--deadline",
        "5m",
        "--xleak",
        "cli/*",
    ]);
    c.apply_settings(&s);
    assert_eq!(c.numprocesses.as_deref(), Some("8"));
    assert_eq!(c.dist.as_deref(), Some("load"));
    assert_eq!(c.reruns, Some(0));
    assert_eq!(c.order.as_deref(), Some("throughput"));
    assert!(!c.config.order_from_config);
    assert_eq!(c.output.as_deref(), Some("dots"));
    assert_eq!(c.collect.as_deref(), Some("full"));
    assert_eq!(c.deadline.as_deref(), Some("5m"));
    assert_eq!(c.xleak, vec!["cli/*", "cfg/*"]);

    // The deadline setting bounds one CI run: never under --watch.
    let mut c = Cli::parse_from(["rstest", "--watch"]);
    c.apply_settings(&s);
    assert_eq!(c.deadline, None);
}

#[test]
fn report_fleet_takes_many_specs_and_out() {
    use clap::Parser;
    let (own, session) = split_args(v(&[
        "report",
        "--fleet",
        "a=./x",
        "s3://b/core",
        "--json",
        "--out",
        "f.html",
    ]));
    assert!(session.is_empty(), "session={session:?}");
    let cli = Cli::parse_from(&own);
    assert!(matches!(
        cli.command,
        Some(Command::Report { fleet: Some(ref fleet), json: true, out: Some(_), .. }) if fleet == &v(&["a=./x", "s3://b/core"])
    ));
    // Bare `--fleet`: the GitHub owner default, distinct from no `--fleet`.
    let bare = Cli::parse_from(["rstest", "report", "--fleet", "--sort", "regress"]);
    assert!(matches!(
        bare.command,
        Some(Command::Report { fleet: Some(ref f), sort: Some(ref s), .. }) if f.is_empty() && s == "regress"
    ));
    let plain = Cli::parse_from(["rstest", "report"]);
    assert!(matches!(
        plain.command,
        Some(Command::Report { fleet: None, .. })
    ));
    for bad in [
        &["rstest", "report", "--sort", "regress"][..],
        &["rstest", "report", "--fleet", "--sort", "fastest"],
        &["rstest", "report", "--fleet", "a", "--cost"],
        &["rstest", "report", "--fleet", "a", "--timeline"],
        &["rstest", "report", "--cost", "--out", "r.html"],
    ] {
        assert!(
            Cli::try_parse_from(bad).is_err(),
            "{bad:?} should not parse"
        );
    }
}

#[test]
fn passthrough_trigger_names_the_first_forcing_flag() {
    let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(
        crate::cli::passthrough_trigger(&args(&["-k", "x", "-s"])),
        Some("-s")
    );
    assert_eq!(
        crate::cli::passthrough_trigger(&args(&["--capture=no", "--pdb"])),
        Some("--capture=no")
    );
    assert_eq!(crate::cli::passthrough_trigger(&args(&["-q", "-x"])), None);
}
