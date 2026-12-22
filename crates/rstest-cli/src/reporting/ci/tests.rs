use super::*;

#[test]
fn gh_escaping_covers_command_metacharacters() {
    // message (data): only % \r \n are special
    assert_eq!(gh_data("a%b\nc\rd"), "a%25b%0Ac%0Dd");
    // property: also : and , so the key=value list can't be broken
    assert_eq!(gh_prop("pkg::test[a,b]"), "pkg%3A%3Atest[a%2Cb]");
    // % must escape first, or the other escapes' %XX would double-encode
    assert_eq!(gh_data("100%"), "100%25");
}

#[test]
fn azure_logissue_escaping() {
    // property value: ; and ] would break the command; newlines collapse
    assert_eq!(az_prop("a;b]c"), "a%3Bb%5Dc");
    // message keeps only the first line, trimmed
    assert_eq!(az_line("  first line  \nsecond\nthird"), "first line");
    assert_eq!(az_line(""), "");
}

#[test]
fn exception_line_is_first_line_of_last_e_block() {
    // Assertion with a message: the exception line heads the E block.
    let tb = "    def test_fail():\n>       assert x == 2, 'x mismatch'\nE       AssertionError: x mismatch\nE       assert 1 == 2\n\ntests/test_a.py:11: AssertionError";
    assert_eq!(exception_line(tb), "AssertionError: x mismatch");
    // Only the LAST block counts (chained exceptions render several).
    let chained = "E   KeyError: 'a'\n\nDuring handling...\n\nE   ValueError: b\nE    +  where";
    assert_eq!(exception_line(chained), "ValueError: b");
    // No E lines: first non-empty line, else the default.
    assert_eq!(exception_line("\n  short repr \nmore"), "short repr");
    assert_eq!(exception_line(""), "test failed");
}

#[test]
fn source_path_strips_nodeid_and_applies_prefix() {
    // The file is everything before `::`; a monorepo prefix is prepended.
    assert_eq!(source_path("a/b.py::test_x", &None), "a/b.py");
    assert_eq!(
        source_path("a/b.py::test_x", &Some("proj".into())),
        "proj/a/b.py"
    );
    // No `::` => the whole string is the path.
    assert_eq!(source_path("bare", &None), "bare");
}

#[test]
fn plural_suffix_only_past_one() {
    assert_eq!(plural(0), "");
    assert_eq!(plural(1), "");
    assert_eq!(plural(2), "s");
}

// Build a Run with a call-failed test (line + longrepr), a setup-failed test
// (no line, no longrepr), and a flaky-passed test, then drive both printers.
// Output goes to the captured test stdout; the point is to cover every
// branch (is_failed variants, lineno Some/None, longrepr Some/None, flaky).
fn report_of(
    nodeid: &str,
    when: &str,
    outcome: &str,
    lineno: Option<u64>,
    longrepr: Option<&str>,
) -> crate::proto::Report {
    crate::proto::Report {
        start: None,
        stop: None,
        nodeid: nodeid.into(),
        when: when.into(),
        outcome: outcome.into(),
        duration: 0.0,
        longrepr: longrepr.map(Into::into),
        wasxfail: false,
        skip_reason: None,
        cpu: None,
        wide_setup: None,
        thread_delta: None,
        fd_delta: None,
        sections: Vec::new(),
        lineno,
        subtest: false,
        crash: None,
        cause: None,
        xfail_reason: None,
        skip_location: None,
        network: Vec::new(),
        inputs: None,
        fixtures: None,
        marker_timeout: None,
        no_rerun: false,
        subtest_desc: None,
        subtest_shown: false,
        xleak: None,
    }
}

fn sample_run() -> report::Run {
    let mut run = report::Run::default();
    // call-failed with location + traceback
    run.record(
        Some(0),
        report_of(
            "a.py::test_call",
            "call",
            "failed",
            Some(41),
            Some("assert x\nframe"),
        ),
    );
    // setup-failed, no location, no longrepr => falls back to "test failed"
    run.record(
        Some(1),
        report_of("b.py::test_setup", "setup", "failed", None, None),
    );
    // a passing test that later flakes green
    run.record(
        Some(0),
        report_of("c.py::test_flk", "call", "passed", Some(9), None),
    );
    run.mark_flaky("c.py::test_flk".into(), 2);
    // a quarantined failure: still annotated, but as a warning
    run.record(
        Some(1),
        report_of("d.py::test_q", "call", "failed", Some(4), Some("flaky io")),
    );
    run.quarantine(|id| id == "d.py::test_q");
    run
}

#[test]
fn failures_sharing_a_cause_get_one_annotation() {
    let mut run = report::Run::default();
    for (i, id) in ["t/a.py::x", "t/b.py::y", "t/c.py::z"].iter().enumerate() {
        let mut r = report_of(
            id,
            "call",
            "failed",
            Some(3),
            Some("Traceback ...\nConnectionRefusedError"),
        );
        r.cause = Some(crate::proto::Cause {
            exc: "ConnectionRefusedError".into(),
            message: format!("port {}", 5000 + i),
            at: Some("app/db.py:12".into()),
        });
        run.record(Some(0), r);
    }
    // A failure with its own cause keeps its per-test annotation.
    run.record(
        Some(0),
        report_of(
            "t/d.py::w",
            "call",
            "failed",
            Some(7),
            Some("assert 1 == 2"),
        ),
    );
    let (mut sink, cap) = Sink::captured();
    print_annotations(&mut sink, &run, &Github, &Some("proj".into()), "");
    let out = cap.out();
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 2, "{out}");
    assert!(
        lines[0].starts_with(
            "::error file=proj/app/db.py,title=3 tests%2C one cause,line=12::\
                 3 tests failed with the same cause: ConnectionRefusedError: port 5000"
        ),
        "{}",
        lines[0]
    );
    assert!(lines[0].contains("t/c.py::z") && lines[0].contains("Example (t/a.py::x)"));
    assert!(lines[1].starts_with("::error file=proj/t/d.py,title=t/d.py%3A%3Aw,line=8::"));

    // Azure: one line per group, cause from the example's E line.
    let mut run = report::Run::default();
    for id in ["t/a.py::x", "t/b.py::y"] {
        let mut r = report_of(
            id,
            "call",
            "failed",
            Some(3),
            Some("    connect()\nE   ConnectionRefusedError: [Errno 111] refused"),
        );
        r.cause = Some(crate::proto::Cause {
            exc: "ConnectionRefusedError".into(),
            message: "[Errno 111] refused".into(),
            at: Some("app/db.py:12".into()),
        });
        run.record(Some(0), r);
    }
    let (mut sink, cap) = Sink::captured();
    print_annotations(&mut sink, &run, &Azure, &None, "");
    assert_eq!(
        cap.out().trim_end(),
        "##vso[task.logissue type=error;sourcepath=app/db.py;linenumber=12]\
             2 tests, one cause: ConnectionRefusedError: [Errno 111] refused"
    );
}

#[test]
fn github_annotations_emit_exact_lines() {
    let (mut sink, cap) = Sink::captured();
    print_annotations(&mut sink, &sample_run(), &Github, &None, "");
    let out = cap.out();
    let lines: Vec<&str> = out.lines().collect();
    // call-failed: file+title+line (0-based 41 -> 1-based 42), repr as data.
    assert_eq!(
        lines[0],
        "::error file=a.py,title=a.py%3A%3Atest_call,line=42::assert x%0Aframe"
    );
    // setup-failed: no lineno prop, longrepr absent -> "test failed".
    assert_eq!(
        lines[1],
        "::error file=b.py,title=b.py%3A%3Atest_setup::test failed"
    );
    // quarantined failure: a warning, never an error (the run stays green).
    assert_eq!(
        lines[2],
        "::warning file=d.py,title=d.py%3A%3Atest_q,line=5::quarantined (non-fatal): flaky io"
    );
    assert!(!out.contains("::error file=d.py"));
    // flaky warning last: green run, surfaced as a warning with rerun count.
    assert_eq!(
        lines[3],
        "::warning file=c.py,title=c.py%3A%3Atest_flk,line=10::flaky: passed only after 2 reruns"
    );
}

#[test]
fn azure_annotations_emit_exact_lines() {
    let (mut sink, cap) = Sink::captured();
    print_annotations(&mut sink, &sample_run(), &Azure, &None, "");
    let out = cap.out();
    let lines: Vec<&str> = out.lines().collect();
    // call-failed: type=error, linenumber 1-based; no `E   ` line in this
    // repr, so the crash message falls back to its first non-empty line.
    assert_eq!(
        lines[0],
        "##vso[task.logissue type=error;sourcepath=a.py;linenumber=42]a.py::test_call: assert x"
    );
    assert_eq!(
        lines[1],
        "##vso[task.logissue type=error;sourcepath=b.py]b.py::test_setup: test failed"
    );
    assert_eq!(
            lines[2],
            "##vso[task.logissue type=warning;sourcepath=d.py;linenumber=5]d.py::test_q: quarantined (non-fatal): flaky io"
        );
    assert_eq!(
            lines[3],
            "##vso[task.logissue type=warning;sourcepath=c.py;linenumber=10]c.py::test_flk: flaky, passed only after 2 reruns"
        );
}

// A traceback shaped like pytest's: the first line is source context, the
// crash line is the last `E   ` line.
const SETUP_TB: &str = "    @pytest.fixture\n    def broken():\n>       raise RuntimeError('setup boom')\nE       RuntimeError: setup boom\n\ntests/test_a.py:5: RuntimeError";

fn collect_error_run() -> report::Run {
    let mut run = report::Run::default();
    run.collect_error(
            "tests/test_c.py".into(),
            "ImportError while importing test module\nTraceback:\nE   ModuleNotFoundError: No module named 'nope'".into(),
        );
    run.collect_error("<orchestrator>".into(), "workers disagreed".into());
    run.record(
        Some(0),
        report_of(
            "tests/test_a.py::test_err",
            "setup",
            "failed",
            Some(6),
            Some(SETUP_TB),
        ),
    );
    run
}

#[test]
fn azure_issue_text_is_the_crash_line() {
    let (mut sink, cap) = Sink::captured();
    print_annotations(&mut sink, &collect_error_run(), &Azure, &None, "");
    let out = cap.out();
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(
            lines[0],
            "##vso[task.logissue type=error;sourcepath=tests/test_c.py]tests/test_c.py (collection error): ModuleNotFoundError: No module named 'nope'"
        );
    // A synthetic collector names no file: no sourcepath property.
    assert_eq!(
        lines[1],
        "##vso[task.logissue type=error]<orchestrator> (collection error): workers disagreed"
    );
    assert_eq!(
            lines[2],
            "##vso[task.logissue type=error;sourcepath=tests/test_a.py;linenumber=7]tests/test_a.py::test_err: RuntimeError: setup boom"
        );
}

#[test]
fn github_annotates_collect_errors_with_prefix() {
    let (mut sink, cap) = Sink::captured();
    print_annotations(
        &mut sink,
        &collect_error_run(),
        &Github,
        &Some("proj".into()),
        "",
    );
    let out = cap.out();
    let lines: Vec<&str> = out.lines().collect();
    assert!(
            lines[0].starts_with(
                "::error file=proj/tests/test_c.py,title=tests/test_c.py (collection error)::ImportError"
            ),
            "{}",
            lines[0]
        );
    assert!(lines[0].ends_with("No module named 'nope'"), "{}", lines[0]);
    assert_eq!(
        lines[1],
        "::error title=<orchestrator> (collection error)::workers disagreed"
    );
    assert!(lines[2].starts_with("::error file=proj/tests/test_a.py,"));
}

#[test]
fn repo_prefix_is_rootdir_below_repo() {
    let base = std::env::temp_dir().join(format!("rstest-ci-prefix-{}", std::process::id()));
    let proj = base.join("cw/proj");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::create_dir_all(base.join("cw/.git")).unwrap();
    let cw = base.join("cw");
    assert_eq!(repo_prefix(&proj, &cw).as_deref(), Some("proj"));
    // Same directory: no prefix. Outside the repo: no prefix.
    assert_eq!(repo_prefix(&cw, &cw), None);
    assert_eq!(repo_prefix(&base, &cw), None);
    // The git toplevel is the nearest ancestor holding `.git`.
    let canon = |p: &Path| p.canonicalize().unwrap();
    assert_eq!(repo_root(&proj).map(|r| canon(&r)), Some(canon(&cw)));
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn buildkite_annotate_is_noop_without_flaky() {
    // Empty flaky => early return before any env/agent interaction.
    buildkite_flaky_annotate(&mut Sink::captured().0, &report::Run::default());
}

#[cfg(unix)]
fn temp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "rstest-ci-{tag}-{}-{}",
        std::process::id(),
        crate::time::now_epoch_nanos()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d.canonicalize().unwrap()
}

/// One failing test at `a.py`, for checking the path prefix only.
#[cfg(unix)]
fn one_failure() -> report::Run {
    let mut run = report::Run::default();
    run.record(
        Some(0),
        report_of("a.py::t", "call", "failed", None, Some("boom")),
    );
    run
}

#[cfg(unix)]
#[test]
fn annotation_prefix_resolves_repo_root_from_ci_env_git_or_mono() {
    // `cache::init` anchors the rootdir for a real run; unset in unit
    // tests, so the cwd stands in for it.
    if crate::cache::rootdir().is_some() {
        return;
    }
    use crate::test_env::{remove_var, set_cwd, set_var};
    let held = crate::test_env::lock();
    let base = temp("prefix");
    let ws = base.join("ws");
    let proj = ws.join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    let _cwd = set_cwd(&held, &proj);
    let _mono = set_var(&held, "RSTEST_MONO_PROJECT", "mono");
    let _az = remove_var(&held, "BUILD_SOURCESDIRECTORY");

    // GITHUB_WORKSPACE holding the rootdir wins; the mono prefix is not
    // stacked on top.
    let gh = set_var(&held, "GITHUB_WORKSPACE", &ws);
    let (mut sink, cap) = Sink::captured();
    print_github_annotations(&mut sink, &one_failure());
    assert_eq!(
        cap.out(),
        "::error file=proj/a.py,title=a.py%3A%3At::boom\n"
    );
    drop(gh);

    // Azure's BUILD_SOURCESDIRECTORY plays the same role.
    let gh = remove_var(&held, "GITHUB_WORKSPACE");
    let az = set_var(&held, "BUILD_SOURCESDIRECTORY", &ws);
    let (mut sink, cap) = Sink::captured();
    print_azure_annotations(&mut sink, &one_failure());
    assert_eq!(
        cap.out(),
        "##vso[task.logissue type=error;sourcepath=proj/a.py]a.py::t: boom\n"
    );
    drop(az);

    // No CI root and no `.git` above: the monorepo prefix applies.
    let (mut sink, cap) = Sink::captured();
    print_github_annotations(&mut sink, &one_failure());
    assert_eq!(
        cap.out(),
        "::error file=mono/a.py,title=a.py%3A%3At::boom\n"
    );
    drop(gh);

    // A workspace that does not contain the rootdir is ignored; the git
    // toplevel is used instead.
    std::fs::create_dir_all(ws.join(".git")).unwrap();
    let _gh = set_var(&held, "GITHUB_WORKSPACE", base.join("elsewhere"));
    let (mut sink, cap) = Sink::captured();
    print_github_annotations(&mut sink, &one_failure());
    assert_eq!(
        cap.out(),
        "::error file=proj/a.py,title=a.py%3A%3At::boom\n"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn mono_prefix_ignores_empty_value() {
    use crate::test_env::{remove_var, set_var};
    let held = crate::test_env::lock();
    {
        let _m = set_var(&held, "RSTEST_MONO_PROJECT", "");
        assert_eq!(mono_prefix(), None);
    }
    {
        let _m = set_var(&held, "RSTEST_MONO_PROJECT", "pkg/a");
        assert_eq!(mono_prefix().as_deref(), Some("pkg/a"));
    }
    let _m = remove_var(&held, "RSTEST_MONO_PROJECT");
    assert_eq!(mono_prefix(), None);
}

/// `dir` ahead of the current PATH. Replacing PATH outright would hide
/// `git` from sibling tests that spawn it without the lock.
#[cfg(unix)]
fn path_with(dir: &Path) -> std::ffi::OsString {
    let rest = std::env::var_os("PATH").unwrap_or_default();
    std::env::join_paths(std::iter::once(dir.to_path_buf()).chain(std::env::split_paths(&rest)))
        .unwrap()
}

#[cfg(unix)]
fn flaky_run() -> report::Run {
    let mut run = report::Run::default();
    for (id, n) in [("a.py::one", 1), ("b.py::two", 3)] {
        run.record(Some(0), report_of(id, "call", "passed", None, None));
        run.mark_flaky(id.into(), n);
    }
    run
}

#[cfg(unix)]
#[test]
fn buildkite_pipes_a_flaky_markdown_annotation_to_the_agent() {
    use crate::test_env::{remove_var, set_var};
    let held = crate::test_env::lock();
    let dir = temp("bk");
    let got = dir.join("stdin.md");
    let args = dir.join("args.txt");
    crate::test_env::write_executable(
        &dir.join("buildkite-agent"),
        &format!(
            "#!/bin/sh\necho \"$@\" > '{}'\n/bin/cat > '{}'\n",
            args.display(),
            got.display()
        ),
    );
    let _path = set_var(&held, "PATH", path_with(&dir));

    // Off Buildkite: never runs the agent.
    {
        let _bk = remove_var(&held, "BUILDKITE");
        let (mut sink, cap) = Sink::captured();
        buildkite_flaky_annotate(&mut sink, &flaky_run());
        assert!(!got.exists());
        assert_eq!(cap.err(), "");
    }
    {
        let _bk = set_var(&held, "BUILDKITE", "");
        buildkite_flaky_annotate(&mut Sink::captured().0, &flaky_run());
        assert!(!got.exists(), "empty BUILDKITE means off");
    }

    let _bk = set_var(&held, "BUILDKITE", "true");
    let (mut sink, cap) = Sink::captured();
    buildkite_flaky_annotate(&mut sink, &flaky_run());
    assert_eq!(cap.err(), "");
    assert_eq!(
        std::fs::read_to_string(&args).unwrap(),
        "annotate --style warning --context rstest-flaky\n"
    );
    let md = std::fs::read_to_string(&got).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        md,
        "**Flaky tests** (passed only after reruns):\n\n\
             - `a.py::one` — 1 rerun\n\
             - `b.py::two` — 3 reruns\n"
    );
}

#[cfg(unix)]
#[test]
fn buildkite_missing_agent_warns_and_carries_on() {
    use crate::test_env::set_var;
    let held = crate::test_env::lock();
    // Only a non-executable stand-in on PATH: spawning fails.
    let empty = temp("bk-empty");
    std::fs::write(empty.join("buildkite-agent"), "").unwrap();
    let _path = set_var(&held, "PATH", path_with(&empty));
    // Sibling tests spawn `git` without the lock: it must stay on PATH.
    assert!(std::process::Command::new("git")
        .arg("--version")
        .output()
        .is_ok());
    let _bk = set_var(&held, "BUILDKITE", "1");
    let (mut sink, cap) = Sink::captured();
    buildkite_flaky_annotate(&mut sink, &flaky_run());
    let _ = std::fs::remove_dir_all(&empty);
    assert!(
        cap.err()
            .starts_with("rstest: skipping Buildkite flaky annotation (buildkite-agent: "),
        "{}",
        cap.err()
    );
}

#[test]
fn matrix_cell_tags_every_annotation_title_with_its_interpreter() {
    // One test failing on two interpreters must give two distinct
    // annotations, not one duplicated line.
    let (mut sink, cap) = Sink::captured();
    print_annotations(&mut sink, &sample_run(), &Github, &None, " [py3.12]");
    let out = cap.out();
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(
        lines[0],
        "::error file=a.py,title=a.py%3A%3Atest_call [py3.12],line=42::assert x%0Aframe"
    );
    assert!(
        lines[2].contains("title=d.py%3A%3Atest_q [py3.12]"),
        "{}",
        lines[2]
    );
    assert!(
        lines[3].contains("title=c.py%3A%3Atest_flk [py3.12]"),
        "{}",
        lines[3]
    );
    let (mut sink, cap) = Sink::captured();
    print_annotations(&mut sink, &collect_error_run(), &Azure, &None, " [py3.13t]");
    assert!(
        cap.out().contains("(collection error) [py3.13t]: "),
        "{}",
        cap.out()
    );
}
