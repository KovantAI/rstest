use super::*;

fn v(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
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
fn path_args_skip_option_values_that_exist_on_disk() {
    // `src` exists: as a value it is not a selection, as a positional it is.
    // Absolute, because sibling tests change the CWD.
    let src = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
    let at_src = format!("@{src}");
    let args = v(&[
        "-k",
        src,
        "--ignore",
        src,
        "--cov",
        src,
        "-xk",
        src,
        "--tb=short",
        src,
    ]);
    assert_eq!(path_args(&args), vec![src]);
    assert_eq!(
        without_path_args(&args),
        v(&[
            "-k",
            src,
            "--ignore",
            src,
            "--cov",
            src,
            "-xk",
            src,
            "--tb=short"
        ])
    );
    // `--cov` without a value leaves the next positional alone.
    assert_eq!(path_args(&v(&["--cov", "-q", src])), vec![src]);
    // After `--` everything is positional.
    assert_eq!(path_args(&v(&["--", src])), vec![src]);
    // `@argsfile` counts by its file; a missing path isn't a selection.
    assert_eq!(
        path_args(&v(&[at_src.as_str(), "no/such/dir"])),
        vec![at_src.as_str()]
    );
    assert_eq!(without_path_args(&v(&[at_src.as_str(), "-q"])), v(&["-q"]));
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
fn passthrough_trigger_names_the_first_forcing_flag() {
    let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(passthrough_trigger(&args(&["-k", "x", "-s"])), Some("-s"));
    assert_eq!(
        passthrough_trigger(&args(&["--capture=no", "--pdb"])),
        Some("--capture=no")
    );
    assert_eq!(passthrough_trigger(&args(&["-q", "-x"])), None);
}

#[test]
fn coverage_requested_detects_cov_flag_only() {
    assert!(coverage_requested(&["--cov=.".to_string()]));
    assert!(coverage_requested(&["--cov".to_string()]));
    assert!(!coverage_requested(&["-n".to_string(), "2".to_string()]));
    // Coverage sub-options alone don't enable coverage collection.
    assert!(!coverage_requested(&["--cov-report=".to_string()]));
    assert!(!coverage_requested(&["--cov-context=test".to_string()]));
}

#[test]
fn coverage_args_keeps_only_coverage_shaping_flags() {
    assert_eq!(
        coverage_args(&v(&[
            "tests/",
            "--cov",
            "pkg",
            "-n",
            "2",
            "--cov=lib",
            "--cov-report=",
            "--cov-config",
            "rc.ini",
            "--cov-context=test",
            "--cov"
        ])),
        v(&[
            "--cov",
            "pkg",
            "--cov=lib",
            "--cov-config",
            "rc.ini",
            "--cov"
        ])
    );
}
