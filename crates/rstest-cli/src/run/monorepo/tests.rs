use super::{
    build_child_args, child_output, refuse_single_project_flags, report_part_path,
    resolve_mono_shuffle, resolve_report_out, spawn_child_stream, validate_monorepo_flags,
    verdict_label, ChildSpec,
};
use std::path::{Path, PathBuf};

#[test]
fn report_part_path_names_a_json_file_for_slug() {
    let p = report_part_path("collect", "testuid");
    let name = p.file_name().unwrap().to_string_lossy().into_owned();
    assert!(name.starts_with("mono-"));
    assert_eq!(p.parent(), Some(crate::scratch::dir().as_path()));
    assert!(name.contains("collect"));
    assert!(name.ends_with(".json"));
}

#[test]
fn validate_monorepo_flags_rejects_watch_and_unmergeable_streams() {
    // The allowed shape: no watch, a mergeable/streaming-agnostic output.
    assert!(validate_monorepo_flags(false, None).is_ok());
    assert!(validate_monorepo_flags(false, Some("bar")).is_ok());
    // --watch needs a single project.
    assert!(validate_monorepo_flags(true, None)
        .unwrap_err()
        .to_string()
        .contains("--watch at a monorepo root"));
    // json/tap can't be merged across projects.
    assert!(validate_monorepo_flags(false, Some("json"))
        .unwrap_err()
        .to_string()
        .contains("--output json"));
    assert!(validate_monorepo_flags(false, Some("tap"))
        .unwrap_err()
        .to_string()
        .contains("--output tap"));
}

fn root_cli(extra: &[&str]) -> crate::cli::Cli {
    use clap::Parser;
    let mut argv = vec!["rstest"];
    argv.extend_from_slice(extra);
    crate::cli::Cli::parse_from(argv)
}

#[test]
fn refuse_single_project_flags_names_each_unsupported_flag() {
    assert!(refuse_single_project_flags(&root_cli(&[])).is_ok());
    for (argv, want) in [
        (&["--debug"][..], "--debug needs a single pytest session"),
        (
            &["--shard", "1/2"][..],
            "--shard is not supported at a monorepo root",
        ),
        (
            &["--cov-diff-fail-under", "80"][..],
            "--cov-diff-fail-under/--cov-diff-json",
        ),
        (
            &["--cov-diff-json", "d.json"][..],
            "--cov-diff-fail-under/--cov-diff-json",
        ),
        (
            &["--stream-json", "s.ndjson"][..],
            "--stream-json is not supported",
        ),
        (&["--since-green"][..], "--since-green is not supported"),
    ] {
        let err = refuse_single_project_flags(&root_cli(argv)).unwrap_err();
        assert!(err.to_string().contains(want), "{argv:?}: {err}");
    }
    // An explicit --changed disables --since-green, as in a single project.
    assert!(refuse_single_project_flags(&root_cli(&["--since-green", "--changed"])).is_ok());
}

#[test]
fn resolve_mono_shuffle_pins_one_seed() {
    let mut sink = crate::reporting::sink::Sink::captured().0;
    assert_eq!(resolve_mono_shuffle(None, &mut sink).unwrap(), None);
    assert_eq!(
        resolve_mono_shuffle(Some("7"), &mut sink)
            .unwrap()
            .as_deref(),
        Some("7")
    );
    let seed = resolve_mono_shuffle(Some("random"), &mut sink)
        .unwrap()
        .unwrap();
    assert!(seed.parse::<u64>().is_ok(), "{seed}");
    assert!(resolve_mono_shuffle(Some("x"), &mut sink).is_err());
}

// A minimal spec with everything off; tests flip on just what they exercise.
fn bare_spec<'a>(
    root: &'a Path,
    slug: &'a str,
    only_rerun: &'a [String],
    fail_on: &'a [String],
) -> ChildSpec<'a> {
    ChildSpec {
        share: 3,
        root,
        slug,
        run_uid: "uid",
        cli_python: None,
        project_python: None,
        dist: None,
        order: None,
        output: None,
        reruns: None,
        quarantine: None,
        auto_quarantine: None,
        auto_quarantine_max: None,
        only_rerun,
        worker_timeout: None,
        doctor: false,
        changed: None,
        junitxml: None,
        report_json: false,
        doctor_json: None,
        doctor_md: None,
        doctor_fail_on: fail_on,
        timeout: None,
        html: None,
        fail_on_leak: false,
        xleak: &[],
        instrument_workers: false,
        reruns_only_known_flaky: false,
        collect: None,
        shuffle: None,
        durations_regress: None,
        require_baseline: false,
        incremental: false,
        fork_pool: None,
        shard: None,
    }
}

// Adjacent (flag, value) lookup in the arg vector.
fn val_after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

#[test]
fn build_child_args_emits_share_and_nothing_else_when_bare() {
    let root = Path::new("/repo");
    let args = build_child_args(&bare_spec(root, "libs-a", &[], &[]));
    assert_eq!(args, vec!["-n".to_string(), "3".to_string()]);
}

#[test]
fn build_child_args_translates_every_root_flag() {
    let root = Path::new("/repo");
    let only = vec!["reA".to_string(), "reB".to_string()];
    let fail = vec!["p95<1.0".to_string()];
    let junit = PathBuf::from("out.xml");
    let dj = PathBuf::from("d.json");
    let dm = PathBuf::from("d.md");
    // Nonexistent quarantine path: canonicalize fails, the raw path is the
    // fallback (both the call and the unwrap_or branch execute).
    let quar = PathBuf::from("/nope/quarantine.txt");
    let mut spec = bare_spec(root, "libs-a", &only, &fail);
    spec.cli_python = Some("/venv/bin/python");
    spec.project_python = Some(PathBuf::from("/proj/.venv/bin/python"));
    spec.dist = Some("loadscope");
    spec.order = Some("fail-fast");
    spec.output = Some("github");
    spec.reruns = Some(2);
    spec.quarantine = Some(&quar);
    spec.auto_quarantine = Some(4);
    spec.auto_quarantine_max = Some(10);
    spec.worker_timeout = Some(30);
    spec.doctor = true;
    spec.changed = Some(("HEAD~2", true));
    spec.junitxml = Some(&junit);
    spec.report_json = true;
    spec.doctor_json = Some(&dj);
    spec.doctor_md = Some(&dm);
    let html = PathBuf::from("out/report.html");
    spec.timeout = Some(2.5);
    spec.html = Some(&html);
    spec.fail_on_leak = true;
    let xleak = vec!["tests/a/*".to_string()];
    spec.xleak = &xleak;
    spec.instrument_workers = true;
    spec.reruns_only_known_flaky = true;
    spec.collect = Some("lazy");
    spec.shuffle = Some("42");
    spec.durations_regress = Some(2.0);
    spec.require_baseline = true;
    spec.incremental = true;
    spec.fork_pool = Some(crate::scheduling::warm::ForkPool::App);

    let args = build_child_args(&spec);

    assert_eq!(&args[0..2], &["-n".to_string(), "3".to_string()]);
    // Explicit --python wins over the project venv.
    assert_eq!(val_after(&args, "--python"), Some("/venv/bin/python"));
    assert_eq!(val_after(&args, "--dist"), Some("loadscope"));
    assert_eq!(val_after(&args, "--order"), Some("fail-fast"));
    assert_eq!(val_after(&args, "--output"), Some("github"));
    assert_eq!(val_after(&args, "--reruns"), Some("2"));
    assert_eq!(
        val_after(&args, "--quarantine"),
        Some("/nope/quarantine.txt")
    );
    assert!(args.iter().any(|a| a == "--auto-quarantine=4"));
    assert_eq!(val_after(&args, "--auto-quarantine-max"), Some("10"));
    assert_eq!(val_after(&args, "--worker-timeout"), Some("30"));
    assert!(args.iter().any(|a| a == "--doctor"));
    assert!(args.iter().any(|a| a == "--changed=HEAD~2"));
    assert!(args.iter().any(|a| a == "--changed-strict"));
    // Output paths anchor at the root with the slug suffix.
    assert!(val_after(&args, "--junitxml").unwrap().contains("libs-a"));
    assert!(val_after(&args, "--report-json")
        .unwrap()
        .contains("libs-a"));
    assert!(val_after(&args, "--doctor-json")
        .unwrap()
        .contains("libs-a"));
    assert!(val_after(&args, "--doctor-md").unwrap().contains("libs-a"));
    // Repeated flags: one per pattern / condition.
    let rerun_vals: Vec<&String> = args
        .iter()
        .enumerate()
        .filter(|(i, a)| *a == "--only-rerun" && i + 1 < args.len())
        .map(|(i, _)| &args[i + 1])
        .collect();
    assert_eq!(rerun_vals, vec!["reA", "reB"]);
    assert_eq!(val_after(&args, "--doctor-fail-on"), Some("p95<1.0"));
    assert_eq!(val_after(&args, "--timeout"), Some("2.5"));
    assert_eq!(
        val_after(&args, "--html").map(PathBuf::from),
        Some(root.join("out/report.libs-a.html"))
    );
    assert_eq!(val_after(&args, "--collect"), Some("lazy"));
    assert_eq!(val_after(&args, "--durations-regress"), Some("2"));
    assert_eq!(val_after(&args, "--xleak"), Some("tests/a/*"));
    for flag in [
        "--fail-on-leak",
        "--require-baseline",
        "--instrument-workers",
        "--reruns-only-known-flaky",
        "--incremental",
        "--shuffle=42",
        "--fork-pool=app",
    ] {
        assert!(args.iter().any(|a| a == flag), "missing {flag}: {args:?}");
    }
}

#[test]
fn build_child_args_falls_back_to_project_venv() {
    let root = Path::new("/repo");
    let mut spec = bare_spec(root, "libs-a", &[], &[]);
    // No explicit --python => the project-local venv is used.
    spec.project_python = Some(PathBuf::from("/proj/.venv/bin/python"));
    let args = build_child_args(&spec);
    assert_eq!(val_after(&args, "--python"), Some("/proj/.venv/bin/python"));
}

#[test]
fn build_child_args_omits_changed_for_dependent_projects() {
    let root = Path::new("/repo");
    // A dependent (changed: None) runs its full suite: no --changed passed.
    let args = build_child_args(&bare_spec(root, "libs-a", &[], &[]));
    assert!(!args.iter().any(|a| a.starts_with("--changed")));
}

#[test]
fn build_child_args_passes_changed_without_strict() {
    let root = Path::new("/repo");
    let mut spec = bare_spec(root, "libs-a", &[], &[]);
    // Directly-changed but not --changed-strict: rev travels, strict flag
    // does not.
    spec.changed = Some(("HEAD~1", false));
    let args = build_child_args(&spec);
    assert!(args.iter().any(|a| a == "--changed=HEAD~1"));
    assert!(!args.iter().any(|a| a == "--changed-strict"));
}

#[test]
fn child_output_concatenates_stdout_stderr_on_success() {
    // A wait error is the Err arm; success is the Ok arm. Construct a real
    // Output via a trivially-successful command (unix: `sh -c`).
    #[cfg(unix)]
    {
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", "printf OUT; printf ERR >&2; exit 0"])
            .output();
        let (text, code) = child_output(out);
        assert_eq!(code, 0);
        assert!(text.contains("OUT") && text.contains("ERR"), "got {text}");
    }
}

#[test]
#[cfg(unix)]
fn spawn_child_stream_streams_a_successful_child() {
    // A real, portable, fast success: streams output + exit code onto the
    // channel and reports launched.
    let mut cmd = std::process::Command::new("/bin/sh");
    cmd.args(["-c", "printf hello; exit 0"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let (tx, rx) = std::sync::mpsc::channel();
    assert!(spawn_child_stream(cmd, 2, "libs-a", &tx, &mut Vec::new()));
    drop(tx);
    let (i, out, code) = rx.recv().unwrap();
    assert_eq!((i, code), (2, 0));
    assert!(out.contains("hello"), "got {out}");
}

#[test]
fn child_output_reports_wait_error_as_exit_3() {
    let (out, code) = child_output(Err(std::io::Error::other("broke")));
    assert_eq!(code, 3);
    assert!(out.contains("wait failed: broke"), "got {out}");
}

#[test]
fn spawn_child_stream_reports_launch_failure_on_the_channel() {
    // A binary that cannot exist => spawn fails, project still summarized.
    let cmd = std::process::Command::new("/nonexistent/rstest-child-xyz");
    let (tx, rx) = std::sync::mpsc::channel();
    let launched = spawn_child_stream(cmd, 7, "libs-a", &tx, &mut Vec::new());
    assert!(!launched);
    drop(tx);
    let (i, out, code) = rx.recv().unwrap();
    assert_eq!((i, code), (7, 3));
    assert!(out.contains("launch failed"), "got {out}");
}

#[test]
fn verdict_label_maps_exit_codes() {
    assert_eq!(verdict_label(0), "ok");
    assert_eq!(verdict_label(5), "no tests");
    assert_eq!(verdict_label(1), "FAILED (exit 1)");
    assert_eq!(verdict_label(3), "FAILED (exit 3)");
}

#[test]
fn resolve_report_out_anchors_relative_paths_at_root() {
    let root = Path::new("/repo");
    // Relative => joined onto the invocation root.
    assert_eq!(
        resolve_report_out(Path::new("report.json"), root),
        PathBuf::from("/repo/report.json")
    );
    // Absolute => used verbatim.
    let abs = if cfg!(windows) {
        PathBuf::from(r"C:\out\report.json")
    } else {
        PathBuf::from("/out/report.json")
    };
    assert_eq!(resolve_report_out(&abs, root), abs);
}

#[test]
fn write_merged_report_warns_when_the_write_fails() {
    // An out path under a regular file makes merge_reports fail to write;
    // the helper warns (to the buffer) rather than panicking.
    let meta = crate::reporting::report::RunMeta {
        exitstatus: 0,
        duration_seconds: 0.0,
        started_at_epoch: 0,
        workers: 1,
        argv: vec![],
        warm: None,
        shard: None,
    };
    let blocker = std::env::temp_dir().join(format!("rstest-merged-file-{}", std::process::id()));
    std::fs::write(&blocker, b"").unwrap();
    let out = &blocker.join("merged.json");
    let parts = vec![("libs-a".to_string(), None, Some(0), false)];
    let mut buf = Vec::new();
    super::write_merged_report(&mut buf, &parts, &meta, "projects", out);
    assert!(String::from_utf8(buf)
        .unwrap()
        .contains("failed to write merged report"));
}

#[test]
fn write_merged_report_succeeds_and_removes_parts() {
    let meta = crate::reporting::report::RunMeta {
        exitstatus: 0,
        duration_seconds: 0.0,
        started_at_epoch: 0,
        workers: 1,
        argv: vec![],
        warm: None,
        shard: None,
    };
    // A real (writable) out and a temp part that exists: merge succeeds and
    // the part is cleaned up afterward.
    let dir = std::env::temp_dir();
    let part = dir.join(format!("rstest-mono-part-{}.json", std::process::id()));
    std::fs::write(&part, b"{}").unwrap();
    let out = dir.join(format!("rstest-mono-merged-{}.json", std::process::id()));
    let parts = vec![("libs-a".to_string(), Some(part.clone()), Some(0), false)];
    let mut buf = Vec::new();
    super::write_merged_report(&mut buf, &parts, &meta, "projects", &out);
    assert!(
        buf.is_empty(),
        "unexpected warning: {:?}",
        String::from_utf8(buf)
    );
    assert!(out.exists(), "merged report not written");
    assert!(!part.exists(), "temp part not cleaned up");
    std::fs::remove_file(&out).ok();
}

#[test]
fn matrix_child_gets_its_interpreter_shard_and_labelled_outputs() {
    let cli = root_cli(&[
        "--python",
        "3.10,3.12",
        "--junitxml",
        "out/junit.xml",
        "--shard",
        "2/3",
    ]);
    let root = Path::new("/repo");
    let spec = ChildSpec {
        cli_python: Some("/envs/312/bin/python"),
        ..ChildSpec::from_cli(&cli, 2, root, "py3.12", "uid", None)
    };
    let a = build_child_args(&spec);
    assert_eq!(val_after(&a, "--python"), Some("/envs/312/bin/python"));
    assert_eq!(val_after(&a, "--shard"), Some("2/3"));
    assert_eq!(val_after(&a, "-n"), Some("2"));
    assert_eq!(
        val_after(&a, "--junitxml").map(PathBuf::from),
        Some(root.join("out/junit.py3.12.xml"))
    );
}
