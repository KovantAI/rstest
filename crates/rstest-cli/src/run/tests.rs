use super::{
    attach_stream_json, check_require_baseline, custom_exit_status, emit_rundone, print_run_banner,
};
use crate::cli::Cli;
use crate::reporting::progress;
use crate::reporting::sink::Sink;
use crate::test_env;
use clap::Parser;

fn sv(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

#[test]
fn run_uid_is_uuid4_hex() {
    let a = super::new_run_uid();
    let b = super::new_run_uid();
    assert_ne!(a, b, "each run gets its own uid");
    for u in [&a, &b] {
        // No `{u}` in the messages: CodeQL flags printing a `*uid*` as
        // cleartext logging of sensitive data.
        assert!(u.len() == 32);
        assert!(u.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
        assert!(u.as_bytes()[12] == b'4', "uuid4 version nibble");
        assert!(b"89ab".contains(&u.as_bytes()[16]), "RFC 4122 variant");
    }
    assert_eq!(super::format_uuid4(0), "00000000000040008000000000000000");
    assert_eq!(
        super::format_uuid4(u128::MAX),
        "ffffffffffff4fffbfffffffffffffff"
    );
}

#[test]
fn custom_exit_status_applies_pytest_custom_exit_code_flags() {
    let failed = sv(&["--suppress-tests-failed-exit-code"]);
    let none = sv(&["--suppress-no-test-exit-code"]);
    assert_eq!(custom_exit_status(1, &failed), 0);
    assert_eq!(custom_exit_status(5, &none), 0);
    // Each flag rewrites only its own status.
    assert_eq!(custom_exit_status(5, &failed), 5);
    assert_eq!(custom_exit_status(1, &none), 1);
    // Usage, internal and interrupt statuses are never touched.
    for code in [2, 3, 4] {
        assert_eq!(
            custom_exit_status(
                code,
                &sv(&[
                    "--suppress-tests-failed-exit-code",
                    "--suppress-no-test-exit-code",
                ])
            ),
            code
        );
    }
    assert_eq!(custom_exit_status(1, &sv(&["-v"])), 1);
}

#[test]
fn require_baseline_accepts_the_baseline_the_regress_gate_uses() {
    // B11: an edited test file stales its scheduling timing (`load` prunes
    // it), but `--durations-regress` still compares against it, so
    // `--require-baseline` must not call that a cold cache.
    let held = test_env::lock();
    let dir = std::env::temp_dir().join(format!("rstest-require-baseline-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _env = test_env::set_var(&held, "RSTEST_CACHE", &dir);
    let cli = Cli::parse_from(["rstest", "--durations-regress", "2", "--require-baseline"]);
    // Cold: no durations.json at all.
    assert!(check_require_baseline(&cli, false).is_err());
    // Passthrough runs no gate, so there is nothing to require.
    assert!(check_require_baseline(&cli, true).is_ok());
    std::fs::write(
        dir.join("durations.json"),
        br#"{"schema":1,"tests":{"gone.py::t":{"secs":1.0,"src":"rstest-no-such-dir/gone.py","hash":"00"}}}"#,
    )
    .unwrap();
    assert!(crate::scheduling::durations::load().is_empty());
    assert!(check_require_baseline(&cli, false).is_ok());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn attach_stream_json_opens_file_and_streams_events() {
    // Happy path: the file opens, gets attached, and emitted NDJSON lands in
    // it (truncating whatever was there before).
    let path =
        std::env::temp_dir().join(format!("rstest-streamjson-{}.ndjson", std::process::id()));
    std::fs::write(&path, b"stale contents that must be truncated\n").unwrap();

    let (mut sink, captured) = Sink::captured();
    attach_stream_json(&mut sink, &path, false);
    // Open failure would warn to stderr; success must not.
    assert_eq!(captured.err(), "");
    sink.emit_event(serde_json::json!({"event": "sessionfinish"}));

    let written = std::fs::read_to_string(&path).unwrap();
    assert_eq!(written, "{\"event\":\"sessionfinish\"}\n");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn attach_stream_json_appends_for_later_watch_cycles() {
    let path = std::env::temp_dir().join(format!(
        "rstest-streamjson-append-{}.ndjson",
        std::process::id()
    ));
    std::fs::write(&path, b"{\"event\":\"rundone\",\"exitstatus\":0}\n").unwrap();
    let (mut sink, _captured) = Sink::captured();
    attach_stream_json(&mut sink, &path, true);
    sink.emit_event(serde_json::json!({"event": "sessionfinish"}));
    let written = std::fs::read_to_string(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    assert_eq!(
        written,
        "{\"event\":\"rundone\",\"exitstatus\":0}\n{\"event\":\"sessionfinish\"}\n"
    );
}

#[test]
fn rundone_goes_to_the_stream_and_to_stdout_only_under_output_json() {
    let rundone = "{\"event\":\"rundone\",\"exitstatus\":3}";
    let (mut sink, captured) = Sink::captured();
    let stream = sink.attach_captured_stream();
    emit_rundone(
        &Cli::parse_from(["rstest", "--output", "json"]),
        3,
        &mut sink,
    );
    assert_eq!(captured.out().trim(), rundone);
    assert_eq!(
        String::from_utf8(stream.lock().unwrap().clone())
            .unwrap()
            .trim(),
        rundone
    );

    let (mut sink, captured) = Sink::captured();
    let stream = sink.attach_captured_stream();
    emit_rundone(
        &Cli::parse_from(["rstest", "--output", "dots"]),
        3,
        &mut sink,
    );
    assert_eq!(captured.out(), "", "human stdout stays free of NDJSON");
    assert_eq!(
        String::from_utf8(stream.lock().unwrap().clone())
            .unwrap()
            .trim(),
        rundone
    );
}

#[test]
fn attach_stream_json_warns_when_open_fails() {
    // A path under a regular file can't be created => warn, no panic.
    let blocker =
        std::env::temp_dir().join(format!("rstest-streamjson-file-{}", std::process::id()));
    std::fs::write(&blocker, b"").unwrap();
    let path = blocker.join("out.ndjson");

    let (mut sink, captured) = Sink::captured();
    attach_stream_json(&mut sink, &path, false);

    let err = captured.err();
    assert!(err.contains("rstest: --stream-json"), "got: {err}");
    assert!(err.contains(&path.display().to_string()), "got: {err}");
    // Nothing was attached, so emitting is a no-op (no panic writing to a
    // closed/absent stream).
    sink.emit_event(serde_json::json!({"event": "sessionfinish"}));
}

#[test]
fn banner_names_single_worker_mode() {
    let (mut sink, cap) = Sink::captured();
    print_run_banner(progress::Mode::Dots, false, false, 0, &mut sink);
    let line = cap.out();
    assert!(line.contains("— single-worker mode"), "got {line}");
    assert!(!line.contains("pytest-exact"), "got {line}");
}
