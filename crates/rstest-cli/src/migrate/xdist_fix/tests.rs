use super::*;

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rstest-xfix-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d.canonicalize().unwrap()
}

fn write(dir: &Path, files: &[(&str, &str)]) {
    for (name, text) in files {
        let p = dir.join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
}

fn read(dir: &Path, name: &str) -> String {
    std::fs::read_to_string(dir.join(name)).unwrap()
}

/// The config half of `xdist-removal-check --fix` in `dir`, as the check runs
/// it: the report and the config findings, `fixed` set.
fn fix(dir: &Path, allow: &[&str]) -> Result<(FixReport, Vec<RemovalFinding>)> {
    let project = config::discover(dir, &mut std::io::sink());
    let settings = config::rstest_settings(dir, &mut std::io::sink());
    let ini_name = rel(&project.rootdir, project.inifile.as_deref().unwrap());
    let mut hits = scan_addopts_hits(
        &project.addopts,
        &format!("{ini_name} addopts"),
        settings.dist.as_deref(),
    );
    let mut ini = scan_ini_keys(&project.extra, &ini_name);
    let allowed = |l: &str| allow.iter().any(|a| l.contains(a));
    let report = fix_config(
        dir, &project, &settings, &mut hits, &mut ini, &allowed, &ini_name,
    )?;
    Ok((
        report,
        hits.into_iter().map(|h| h.finding).chain(ini).collect(),
    ))
}

#[test]
fn pytest_ini_multiline_addopts_and_a_new_pyproject() {
    let d = tmp("ini");
    write(
        &d,
        &[(
            "pytest.ini",
            "[pytest]\n# keep this comment\naddopts =\n    -ra  --strict-markers\n    \
             -n logical --dist=loadgroup\n    -p xdist.looponfail\nmarkers =\n    slow: slow \
             tests\n",
        )],
    );
    let before = config::discover(&d, &mut std::io::sink());
    let (report, findings) = fix(&d, &[]).unwrap();
    assert_eq!(
        read(&d, "pytest.ini"),
        "[pytest]\n# keep this comment\naddopts =\n    -ra  --strict-markers\nmarkers =\n    \
         slow: slow tests\n"
    );
    assert_eq!(
        read(&d, "pyproject.toml"),
        "[tool.rstest]\nnumprocesses = \"auto\"\ndist = \"loadgroup\"\n"
    );
    assert!(findings.iter().all(|f| f.fixed), "{findings:?}");
    assert!(
        report.changes.contains(
            &"pytest.ini addopts: dropped `-n logical`, `--dist=loadgroup`, `-p xdist.looponfail`"
                .to_string()
        ),
        "{report:?}"
    );
    assert!(report
        .changes
        .iter()
        .any(|c| c.starts_with("created pyproject.toml")));
    // The new pyproject has no [tool.pytest*]: pytest's config doesn't move.
    let after = config::discover(&d, &mut std::io::sink());
    assert_eq!(
        (after.rootdir, after.inifile),
        (before.rootdir, before.inifile)
    );
}

#[test]
fn tox_ini_and_setup_cfg_edit_only_the_pytest_section() {
    let d = tmp("tox");
    write(
        &d,
        &[(
            "tox.ini",
            "[tox]\nenvlist = py3\n\n[testenv]\ncommands = pytest -n 4\n\n[pytest]\naddopts = -n 4 -q\n\
             required_plugins = pytest-xdist>=3 pytest-timeout\n",
        )],
    );
    fix(&d, &[]).unwrap();
    assert_eq!(
        read(&d, "tox.ini"),
        "[tox]\nenvlist = py3\n\n[testenv]\ncommands = pytest -n 4\n\n[pytest]\naddopts = -q\n\
         required_plugins = pytest-timeout\n"
    );

    let d = tmp("setupcfg");
    write(
        &d,
        &[(
            "setup.cfg",
            "[metadata]\nname = x\n\n[tool:pytest]\naddopts = --tx popen\nrsyncdirs = src\n    \
             lib\nlooponfailroots: src\ntestpaths = tests\n",
        )],
    );
    fix(&d, &[]).unwrap();
    assert_eq!(
        read(&d, "setup.cfg"),
        "[metadata]\nname = x\n\n[tool:pytest]\ntestpaths = tests\n"
    );
    assert!(
        !d.join("pyproject.toml").exists(),
        "nothing to set, nothing created"
    );
}

#[test]
fn pyproject_ini_options_keeps_comments_and_other_keys() {
    let d = tmp("pyproject");
    write(
        &d,
        &[(
            "pyproject.toml",
            r#"[project]
name = "x"  # the name

[tool.pytest.ini_options]
# pytest settings
addopts = "-q -n 4 --dist loadscope"  # trailing
required_plugins = ["pytest-xdist>=3", "pytest-timeout"]
rsyncdirs = ["src"]
testpaths = ["tests"]

[tool.rstest]
reruns = 2
"#,
        )],
    );
    fix(&d, &[]).unwrap();
    assert_eq!(
        read(&d, "pyproject.toml"),
        r#"[project]
name = "x"  # the name

[tool.pytest.ini_options]
# pytest settings
addopts = "-q"  # trailing
required_plugins = ["pytest-timeout"]
testpaths = ["tests"]

[tool.rstest]
reruns = 2
numprocesses = 4
dist = "loadscope"
"#
    );
}

#[test]
fn native_toml_addopts_arrays() {
    let d = tmp("native");
    write(
        &d,
        &[(
            "pyproject.toml",
            "[tool.pytest]\nminversion = \"9.0\"\naddopts = [\n    \"-ra\",\n    \"-n\", \"4\",\n]\n",
        )],
    );
    fix(&d, &[]).unwrap();
    assert_eq!(
        read(&d, "pyproject.toml"),
        "[tool.pytest]\nminversion = \"9.0\"\naddopts = [\n    \"-ra\",\n]\n\n[tool.rstest]\nnumprocesses = 4\n"
    );

    let d = tmp("pytesttoml");
    write(
        &d,
        &[(
            "pytest.toml",
            "[pytest]\naddopts = [\"-p\", \"xdist\"]  # gone\nxfail_strict = true\n",
        )],
    );
    fix(&d, &[]).unwrap();
    assert_eq!(read(&d, "pytest.toml"), "[pytest]\nxfail_strict = true\n");
}

#[cfg(unix)]
#[test]
fn crlf_and_permissions_survive() {
    use std::os::unix::fs::PermissionsExt;
    let d = tmp("crlf");
    write(
        &d,
        &[(
            "pytest.ini",
            "[pytest]\r\naddopts = -q --dist load\r\nmarkers = a\r\n",
        )],
    );
    std::fs::set_permissions(d.join("pytest.ini"), std::fs::Permissions::from_mode(0o640)).unwrap();
    fix(&d, &[]).unwrap();
    assert_eq!(
        read(&d, "pytest.ini"),
        "[pytest]\r\naddopts = -q\r\nmarkers = a\r\n"
    );
    let mode = std::fs::metadata(d.join("pytest.ini"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o640);
}

#[test]
fn a_different_tool_rstest_value_keeps_the_token() {
    let d = tmp("conflict");
    write(
        &d,
        &[(
            "pyproject.toml",
            "[tool.pytest.ini_options]\naddopts = \"--dist loadgroup -n 4\"\n\n[tool.rstest]\ndist = \"loadfile\"\n",
        )],
    );
    let (report, findings) = fix(&d, &[]).unwrap();
    assert_eq!(
        read(&d, "pyproject.toml"),
        "[tool.pytest.ini_options]\naddopts = \"--dist loadgroup\"\n\n[tool.rstest]\ndist = \"loadfile\"\nnumprocesses = 4\n"
    );
    let kept: Vec<&str> = findings
        .iter()
        .filter(|f| !f.fixed)
        .map(|f| f.text.as_str())
        .collect();
    assert_eq!(kept, ["--dist loadgroup"]);
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.contains("already has dist = \"loadfile\"")),
        "{report:?}"
    );
}

#[test]
fn an_ancestor_pyproject_gets_no_shadowing_one() {
    let d = tmp("monorepo");
    write(
        &d,
        &[
            ("pyproject.toml", "[project]\nname = \"root\"\n"),
            ("svc/pytest.ini", "[pytest]\naddopts = -n 4 -p xdist\n"),
        ],
    );
    let svc = d.join("svc");
    let (report, findings) = fix(&svc, &[]).unwrap();
    assert!(!svc.join("pyproject.toml").exists());
    assert_eq!(read(&d, "pyproject.toml"), "[project]\nname = \"root\"\n");
    assert_eq!(read(&svc, "pytest.ini"), "[pytest]\naddopts = -n 4\n");
    let kept: Vec<&str> = findings
        .iter()
        .filter(|f| !f.fixed)
        .map(|f| f.text.as_str())
        .collect();
    assert_eq!(kept, ["-n 4"]);
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.contains("add `numprocesses = 4` under [tool.rstest]")),
        "{report:?}"
    );
}

#[test]
fn dist_no_means_serial_unless_n_is_there() {
    let d = tmp("distno");
    write(&d, &[("pytest.ini", "[pytest]\naddopts = --dist no\n")]);
    fix(&d, &[]).unwrap();
    assert_eq!(read(&d, "pytest.ini"), "[pytest]\n");
    assert_eq!(
        read(&d, "pyproject.toml"),
        "[tool.rstest]\nnumprocesses = 0\n"
    );

    let d = tmp("distno-n");
    write(
        &d,
        &[("pytest.ini", "[pytest]\naddopts = -n 4 --dist no\n")],
    );
    fix(&d, &[]).unwrap();
    assert_eq!(
        read(&d, "pyproject.toml"),
        "[tool.rstest]\nnumprocesses = 4\n"
    );
}

#[test]
fn allowed_findings_are_left_alone() {
    let d = tmp("allowed");
    let ini = "[pytest]\naddopts = -n 4\n";
    write(&d, &[("pytest.ini", ini)]);
    let (report, findings) = fix(&d, &["pytest.ini"]).unwrap();
    assert_eq!(read(&d, "pytest.ini"), ini);
    assert!(!d.join("pyproject.toml").exists());
    assert!(report.changes.is_empty() && findings.iter().all(|f| !f.fixed));
}

#[test]
fn a_second_fix_writes_nothing() {
    let d = tmp("twice");
    write(
        &d,
        &[("pytest.ini", "[pytest]\naddopts = -q -n 2 --tx popen\n")],
    );
    let (first, _) = fix(&d, &[]).unwrap();
    assert!(!first.changes.is_empty());
    let (ini, py) = (read(&d, "pytest.ini"), read(&d, "pyproject.toml"));
    let (second, findings) = fix(&d, &[]).unwrap();
    assert!(second.changes.is_empty(), "{second:?}");
    assert!(findings.is_empty());
    assert_eq!(
        (read(&d, "pytest.ini"), read(&d, "pyproject.toml")),
        (ini, py)
    );
}

#[test]
fn setup_py_gets_the_pep517_note() {
    let d = tmp("setuppy");
    write(
        &d,
        &[
            ("setup.py", "from setuptools import setup\nsetup()\n"),
            ("pytest.ini", "[pytest]\naddopts = -n 2\n"),
        ],
    );
    let (report, _) = fix(&d, &[]).unwrap();
    assert!(
        report.notes.iter().any(|n| n.contains("PEP 517")),
        "{report:?}"
    );
}

#[test]
fn a_failed_verify_restores_every_file() {
    let d = tmp("rollback");
    write(&d, &[("pytest.ini", "[pytest]\naddopts = -n 2\n")]);
    let writes = [
        FileWrite {
            path: d.join("pytest.ini"),
            before: Some("[pytest]\naddopts = -n 2\n".into()),
            after: "[pytest]\n".into(),
        },
        FileWrite {
            path: d.join("pyproject.toml"),
            before: None,
            after: "[tool.rstest]\nnumprocesses = 2\n".into(),
        },
    ];
    let err = apply(&writes, || {
        assert_eq!(
            read(&d, "pytest.ini"),
            "[pytest]\n",
            "written before verify"
        );
        bail!("injected")
    })
    .unwrap_err();
    assert!(format!("{err:#}").contains("injected"));
    assert_eq!(read(&d, "pytest.ini"), "[pytest]\naddopts = -n 2\n");
    assert!(!d.join("pyproject.toml").exists());
}

#[test]
fn a_file_changed_since_the_scan_is_not_written() {
    let d = tmp("raced");
    write(&d, &[("pytest.ini", "[pytest]\naddopts = -n 4\n")]);
    let writes = [FileWrite {
        path: d.join("pytest.ini"),
        before: Some("[pytest]\naddopts = -n 2\n".into()),
        after: "[pytest]\n".into(),
    }];
    assert!(apply(&writes, || Ok(())).is_err());
    assert_eq!(read(&d, "pytest.ini"), "[pytest]\naddopts = -n 4\n");
}

#[test]
fn delete_spans_takes_one_whitespace_run() {
    assert_eq!(delete_spans("-a -n 4 -b", &[3..5, 6..7]), "-a -b");
    assert_eq!(delete_spans("-a -n 4", &[3..5, 6..7]), "-a");
    assert_eq!(delete_spans("-n  4", &[0..2, 4..5]), "");
}
