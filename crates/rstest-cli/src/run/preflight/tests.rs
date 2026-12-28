use super::{names_a_selection, reject_looponfail};

#[test]
fn an_argsfile_counts_as_an_explicit_selection() {
    let dir = std::env::temp_dir();
    let file = dir.join(format!("rstest-sel-{}.txt", std::process::id()));
    std::fs::write(&file, "t.py::a\n").unwrap();
    let at = |p: &std::path::Path| vec![format!("@{}", p.display())];
    let has_file = names_a_selection(&at(&file));
    let missing = names_a_selection(&at(&dir.join("rstest-no-such-argsfile.txt")));
    let _ = std::fs::remove_file(&file);
    assert!(has_file, "an existing @argsfile names tests");
    assert!(!missing, "a missing @argsfile names nothing");
    assert!(names_a_selection(&[dir.display().to_string()]));
    assert!(!names_a_selection(&["-k".into(), "smoke".into()]));
}

#[test]
fn looponfail_is_refused_in_every_spelling() {
    let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    for bad in [
        &["--looponfail"][..],
        &["-f"],
        &["-fv"],
        &["-vf"],
        &["tests/", "-f"],
    ] {
        let err = reject_looponfail(&args(bad)).unwrap_err().to_string();
        assert!(err.contains("--watch"), "{bad:?}: {err}");
    }
    // `f` as a value (-kf, -k f), a long flag, or after `--` is not the flag.
    for ok in [
        &["-kf"][..],
        &["-k", "f"],
        &["--ff"],
        &["--", "-f"],
        &["-v"],
    ] {
        assert!(reject_looponfail(&args(ok)).is_ok(), "{ok:?}");
    }
}

#[test]
fn deadline_secs_parses_and_refuses_watch_and_zero() {
    assert_eq!(super::deadline_secs("25m", false).unwrap(), 1500);
    assert_eq!(super::deadline_secs("90", false).unwrap(), 90);
    let err = |spec, watch| format!("{:#}", super::deadline_secs(spec, watch).unwrap_err());
    assert!(err("25m", true).contains("--watch"));
    assert!(err("0s", false).contains("more than 0"));
    assert!(err("soon", false).starts_with("--deadline: invalid duration"));
}
