use super::super::try_cmd::TimedRun;
use super::{
    caveats, leg, loaded, names_plugin, no_verdict, not_loaded_note, note, plugin_name, row,
    shadowed, shadowed_note, verdict, PluginInfo, Verdict,
};
#[cfg(unix)]
use super::{probe, Probe};
use crate::reporting::sink::Sink;
use crate::triage::{Outcomes, Phase, Rec};

#[test]
fn verdict_follows_the_table() {
    assert_eq!(verdict(true, None, false), Verdict::Works);
    assert_eq!(verdict(true, None, true), Verdict::Caveat);
    assert_eq!(verdict(false, Some(true), false), Verdict::SerialOnly);
    assert_eq!(verdict(false, Some(true), true), Verdict::SerialOnly);
    assert_eq!(verdict(false, Some(false), false), Verdict::DiffersSerially);
}

#[test]
fn verdict_serializes_as_documented() {
    let s = |v| serde_json::to_string(&v).unwrap();
    assert_eq!(s(Verdict::Works), "\"works\"");
    assert_eq!(s(Verdict::Caveat), "\"caveat\"");
    assert_eq!(s(Verdict::SerialOnly), "\"n0\"");
    assert_eq!(s(Verdict::DiffersSerially), "\"differs-serially\"");
}

#[test]
fn row_escapes_pipes_and_dashes_unknown_cells() {
    let r = row("pytest-foo", Verdict::Works, "a | b");
    assert_eq!(r, "| – | pytest-foo | – | ✅ Works | V | a \\| b |");
    assert_eq!(r.matches(" | ").count(), 5, "six cells: {r}");
}

#[test]
fn note_names_the_pool_size_and_versions() {
    let n = note(
        Verdict::Works,
        212,
        "4",
        0,
        "Python 3.12.1, pytest 8.3.0",
        &[],
    );
    assert!(
        n.starts_with("Own suite: 212 tests identical to pytest at -n 4 (rstest "),
        "{n}"
    );
    assert!(n.ends_with(", Python 3.12.1, pytest 8.3.0)."), "{n}");
    let n = note(Verdict::SerialOnly, 10, "2", 3, "pytest", &[]);
    assert!(
        n.contains("3 of 10 tests differ from pytest at -n 2, identical at -n 0"),
        "{n}"
    );
}

#[test]
fn name_comes_from_pyproject_then_dir() {
    let py = "[project]\nname = \"pytest-foo\"\nversion = \"1\"\n";
    assert_eq!(plugin_name(Some(py), "checkout"), "pytest-foo");
    assert_eq!(plugin_name(Some("[tool.x]\n"), "checkout"), "checkout");
    assert_eq!(plugin_name(Some("not toml ["), "checkout"), "checkout");
    assert_eq!(plugin_name(None, "checkout"), "checkout");
}

#[test]
fn dead_master_match_is_the_plugin_label_normalized() {
    let line = "rstest: warning: pytest_foo 1.0 reads workerinput[\"k\"], which only an \
                xdist controller sets; ...";
    assert!(names_plugin(line, "pytest-foo"));
    assert!(names_plugin(line, "Pytest.Foo"));
    // Another plugin, a prefix of it, or a conftest is not this plugin.
    assert!(!names_plugin(line, "pytest-fo"));
    assert!(!names_plugin(line, "pytest-bar"));
    let conftest = "rstest: warning: conftest.py:3 runs only when there is no workerinput \
                    (the xdist controller); ...";
    assert!(!names_plugin(conftest, "pytest-foo"));
}

#[test]
fn every_verdict_has_its_table_mark() {
    let m = |v| row("p", v, "n");
    assert!(m(Verdict::Works).contains("| ✅ Works |"));
    assert!(m(Verdict::Caveat).contains("| ⚠️ Caveat |"));
    assert!(m(Verdict::SerialOnly).contains("| 🔶 `-n 0` |"));
    assert!(m(Verdict::DiffersSerially).contains("| ❓ Differs serially |"));
}

#[test]
fn note_covers_caveat_and_differs_serially() {
    let n = note(Verdict::Caveat, 5, "3", 0, "pytest 9", &caveats(true, &[]));
    assert!(
        n.starts_with("Own suite: 5 tests identical to pytest at -n 3, but it has code that runs only on an xdist controller; check that path by hand (rstest "),
        "{n}"
    );
    let n = note(Verdict::DiffersSerially, 7, "4", 2, "pytest 9", &[]);
    assert!(
        n.starts_with("Own suite: 2 of 7 tests differ from pytest at -n 4 and at -n 0 (a pytest version difference or an rstest bug; file an issue) (rstest "),
        "{n}"
    );
    assert!(n.ends_with(", pytest 9)."), "{n}");
}

fn tmpdir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("rstest-pc-unit-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn run(outcomes: Option<Outcomes>) -> TimedRun {
    TimedRun {
        outcomes,
        collect_errors: vec![],
        workers: None,
        versions: None,
        plugins: vec![],
        wall: 1.5,
        code: 0,
    }
}

#[test]
fn leg_counts_recorded_tests_and_zero_without_a_run() {
    let rec = Rec {
        phase: Phase::Pass,
        wall: 0.0,
        cpu: None,
        resource: None,
    };
    let out: Outcomes = [("a".into(), rec), ("b".into(), rec)].into();
    let l = leg("rstest", "4", &run(Some(out)), Some(1));
    assert_eq!(
        (l.label, l.n.as_str(), l.tests, l.wall, l.differ),
        ("rstest", "4", 2, 1.5, Some(1))
    );
    assert_eq!(leg("pytest", "–", &run(None), None).tests, 0);
}

#[test]
fn no_verdict_explains_removes_stale_json_and_exits_2() {
    let dir = tmpdir("nv");
    let json = dir.join("pc.json");
    std::fs::write(&json, "{}").unwrap();
    let (mut sink, cap) = Sink::captured();
    assert_eq!(no_verdict(&mut sink, Some(&json), "pytest ran no tests"), 2);
    assert!(!json.exists(), "stale JSON must be removed");
    let out = cap.out();
    assert!(
        out.starts_with("rstest plugin-check: no verdict: pytest ran no tests.\n"),
        "{out}"
    );
    assert!(out.contains("python -m pytest -q"), "{out}");
    // No JSON path, or one that doesn't exist: still a clean exit 2.
    assert_eq!(no_verdict(&mut sink, None, "x"), 2);
    assert_eq!(no_verdict(&mut sink, Some(&json), "x"), 2);
}

/// A fake interpreter: a shell script that prints `stdout` and records argv.
#[cfg(unix)]
fn fake_python(dir: &std::path::Path, stdout: &str) -> std::path::PathBuf {
    let p = dir.join("python");
    crate::test_env::write_executable(
        &p,
        &format!("#!/bin/sh\nprintf '%s\\n%s\\n' \"$3\" \"$4\" > \"$0.arg\"\ncat <<'EOF'\n{stdout}\nEOF\n"),
    );
    p
}

#[cfg(unix)]
#[test]
fn probe_reads_version_and_entry_points() {
    // The fake runs `cat` via PATH, which sibling tests swap under the lock.
    let _held = crate::test_env::lock();
    let dir = tmpdir("probe");
    let py = fake_python(
        &dir,
        r#"{"name": "pytest_foo", "version": "1.2.3", "eps": ["foo = pytest_foo.plugin"],
            "flags": ["--foo"], "terminal": ["FooReporter"]}"#,
    );
    let p = probe(&py, std::path::Path::new("/repo"), "pytest-foo");
    assert_eq!(
        p,
        Probe {
            name: Some("pytest_foo".into()),
            version: Some("1.2.3".into()),
            eps: vec!["foo = pytest_foo.plugin".into()],
            flags: vec!["--foo".into()],
            terminal: vec!["FooReporter".into()],
        }
    );
    let arg = std::fs::read_to_string(dir.join("python.arg")).unwrap();
    assert_eq!(
        arg.lines().collect::<Vec<_>>(),
        ["pytest-foo", "/repo"],
        "the dist name and the cwd are the script's argv[1] and argv[2]"
    );
}

#[cfg(unix)]
#[test]
fn probe_is_empty_when_not_installed_or_unreadable() {
    // The fake runs `cat` via PATH, which sibling tests swap under the lock.
    let _held = crate::test_env::lock();
    let dir = tmpdir("probe-empty");
    // Not installed: the script prints `{}`.
    assert_eq!(probe(&fake_python(&dir, "{}"), &dir, "x"), Probe::default());
    // Garbage on stdout.
    assert_eq!(
        probe(&fake_python(&dir, "Traceback"), &dir, "x"),
        Probe::default()
    );
    // No interpreter at all.
    assert_eq!(probe(&dir.join("missing"), &dir, "x"), Probe::default());
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[test]
fn shadowed_flags_are_the_ones_rstest_takes() {
    let flags = strings(&[
        "--timeout",
        "--html",
        "-n",
        "--reruns",
        // A plugin's own, a prefix of an rstest flag, and playwright's
        // `--output DIR`, which rstest forwards.
        "--timeout-method",
        "--my-flag",
        "--output",
    ]);
    assert_eq!(
        shadowed(&flags),
        strings(&["--timeout", "--html", "-n", "--reruns"])
    );
}

#[test]
fn shadowed_note_names_the_flags_and_the_way_around() {
    assert_eq!(shadowed_note(&[]), "");
    assert_eq!(
        shadowed_note(&strings(&["--html", "--timeout"])),
        " rstest owns `--html`, `--timeout` on its command line; pass the plugin's after `--`."
    );
}

#[test]
fn a_terminal_plugin_is_a_caveat_that_names_what_it_paints() {
    assert!(caveats(false, &[]).is_empty());
    let c = caveats(false, &strings(&["SugarTerminalReporter"]));
    assert_eq!(verdict(true, None, !c.is_empty()), Verdict::Caveat);
    let n = note(Verdict::Caveat, 5, "2", 0, "pytest 9", &c);
    assert!(
        n.starts_with(
            "Own suite: 5 tests identical to pytest at -n 2, but it paints the terminal \
             (SugarTerminalReporter), which shows only at -n 0 (rstest "
        ),
        "{n}"
    );
    assert_eq!(caveats(true, &strings(&["X"])).len(), 2);
}

#[test]
fn loaded_matches_the_distribution_name_only() {
    let plugins = strings(&["pytest_foo 1.0", "pytest-foo-extra 2"]);
    assert!(loaded(&plugins, "pytest-foo"));
    assert!(!loaded(&plugins, "pytest-fo"));
    assert!(!loaded(&[], "pytest-foo"));
}

#[test]
fn not_loaded_note_needs_an_entry_point_and_autoload() {
    let p = |eps: &[&str], loaded| PluginInfo {
        name: "pytest-foo".into(),
        entry_points: strings(eps),
        loaded,
        ..PluginInfo::default()
    };
    assert!(not_loaded_note(&p(&["foo = foo"], false), false)
        .unwrap()
        .contains("did not load pytest-foo"));
    assert_eq!(not_loaded_note(&p(&["foo = foo"], true), false), None);
    assert_eq!(not_loaded_note(&p(&["foo = foo"], false), true), None);
    assert_eq!(not_loaded_note(&p(&[], false), false), None);
}
