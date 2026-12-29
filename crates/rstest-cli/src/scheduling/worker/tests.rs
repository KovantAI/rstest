use super::env::{build_worker_command, WorkerEnv};
use super::stderr::{
    format_death_detail, forward_stderr, StartupStderr, STDERR_TAIL_LINES, STDERR_TAIL_LINE_BYTES,
};
use super::transport::Endpoint;
use super::{transport, EventReader};
use super::{LimitedReader, Stdio};
use crate::proto;
use serde::Deserialize;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::io;
use std::io::{BufReader, Cursor, Read};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::sync::Mutex;

/// The budget is a hard ceiling: once exhausted, reads fail instead of
/// draining the underlying source (which is what bounds decode work).
#[test]
fn limited_reader_stops_at_budget() {
    let budget = Arc::new(AtomicUsize::new(10));
    let mut r = LimitedReader {
        inner: Cursor::new(vec![0u8; 1000]),
        budget: Arc::clone(&budget),
        #[cfg(unix)]
        abandon: None,
    };
    let mut sink = Vec::new();
    // read_to_end surfaces the cap as an error after exactly 10 bytes.
    let err = r.read_to_end(&mut sink).unwrap_err();
    assert_eq!(sink.len(), 10);
    assert_eq!(budget.load(Ordering::Relaxed), 0);
    assert!(
        err.to_string().contains("RSTEST_MAX_MESSAGE_BYTES"),
        "{err}"
    );
}

/// Decode an event through the same LimitedReader path recv() uses: a frame
/// larger than the budget is rejected fast, never read to completion.
#[test]
fn oversized_event_is_rejected_not_read_to_completion() {
    // A legit-but-large event: a Stopped with 50k unrun indices.
    let big = proto::Event::Stopped {
        unrun: (0..50_000u64).collect(),
    };
    let bytes = rmp_serde::encode::to_vec_named(&big).unwrap();
    assert!(bytes.len() > 1024, "frame should be large: {}", bytes.len());

    let decode_with = |cap: usize| {
        let budget = Arc::new(AtomicUsize::new(cap));
        let reader = LimitedReader {
            inner: Cursor::new(bytes.clone()),
            budget,
            #[cfg(unix)]
            abandon: None,
        };
        let mut de = rmp_serde::Deserializer::new(BufReader::new(reader));
        proto::Event::deserialize(&mut de)
    };

    // Tiny cap trips before the frame is fully read.
    assert!(decode_with(64).is_err());
    // Ample cap decodes the exact same bytes fine.
    assert!(decode_with(bytes.len() + 1).is_ok());
}

/// A quiet baseline WorkerEnv (no doctor / timeout / debug / stream).
#[test]
fn forward_stderr_copies_bytes_and_keeps_a_bounded_tail() {
    let long = "x".repeat(STDERR_TAIL_LINE_BYTES + 50);
    let mut input = String::new();
    for i in 0..STDERR_TAIL_LINES + 3 {
        input.push_str(&format!("line {i}\n\n"));
    }
    input.push_str(&long);
    input.push_str("\nno trailing newline");
    let tail = Mutex::new(VecDeque::new());
    let mut out = Vec::new();
    forward_stderr(io::Cursor::new(input.clone()), &mut out, &tail, None);
    // Everything is forwarded verbatim, blank lines included.
    assert_eq!(out, input.as_bytes());
    let tail: Vec<String> = tail.into_inner().unwrap().into();
    assert_eq!(tail.len(), STDERR_TAIL_LINES, "{tail:?}");
    // Blank lines are skipped, the oldest dropped, long lines cut.
    assert!(tail.iter().all(|l| !l.trim().is_empty()));
    assert_eq!(tail.last().unwrap(), "no trailing newline");
    assert_eq!(tail[tail.len() - 2].len(), STDERR_TAIL_LINE_BYTES);
    assert!(!tail.iter().any(|l| l == "line 0"));
}

#[test]
fn identical_startup_stderr_from_a_pool_prints_once() {
    let seen = super::stderr::SeenStartupStderr::default();
    let err = "ERROR: usage: rstest [options]\nrstest: error: unrecognized arguments: --x\n";
    let mut out = Vec::new();
    for _ in 0..3 {
        let startup = StartupStderr::new(Arc::clone(&seen));
        let tail = Mutex::new(VecDeque::new());
        forward_stderr(io::Cursor::new(err), &mut out, &tail, Some(&startup));
        // The tail still sees every line, for death_detail.
        assert_eq!(tail.into_inner().unwrap().len(), 2);
    }
    assert_eq!(String::from_utf8(out).unwrap(), err);

    // A worker whose startup text differs still prints its own.
    let startup = StartupStderr::new(Arc::clone(&seen));
    let mut out = Vec::new();
    let tail = Mutex::new(VecDeque::new());
    forward_stderr(
        io::Cursor::new("other error\n"),
        &mut out,
        &tail,
        Some(&startup),
    );
    assert_eq!(out, b"other error\n");
}

#[test]
fn startup_stderr_goes_live_once_tests_run_and_is_never_deduped_after() {
    let seen = super::stderr::SeenStartupStderr::default();
    let mut out = Vec::new();
    for _ in 0..2 {
        let startup = StartupStderr::new(Arc::clone(&seen));
        startup.forward(b"held\n", &mut out);
        assert!(out.is_empty() || out.ends_with(b"live\n"));
        // Running tests: what was held prints verbatim, then lines go
        // straight through, and nothing is left for EOF to dedupe.
        startup.release(&mut out);
        startup.forward(b"live\n", &mut out);
        startup.finish(&mut out);
        assert!(!startup.holding());
    }
    assert_eq!(String::from_utf8(out).unwrap(), "held\nlive\nheld\nlive\n");
}

#[test]
fn startup_stderr_past_the_hold_cap_is_printed_and_goes_live() {
    let startup = StartupStderr::new(super::stderr::SeenStartupStderr::default());
    let mut out = Vec::new();
    let big = vec![b'x'; super::stderr::STARTUP_HOLD_BYTES + 1];
    startup.forward(&big, &mut out);
    assert_eq!(out.len(), big.len());
    assert!(!startup.holding());
    startup.forward(b"next\n", &mut out);
    assert!(out.ends_with(b"next\n"));
}

#[test]
fn only_test_activity_ends_startup() {
    assert!(StartupStderr::ends_startup(&proto::Event::ItemStart {
        index: 0,
        timeout: None,
    }));
    assert!(StartupStderr::ends_startup(&proto::Event::ItemDone {
        index: 0
    }));
    // A collection_done rides even a "not found" usage error (pytest sends
    // it from a finally), and done ends every failed startup.
    assert!(!StartupStderr::ends_startup(&proto::Event::Done {
        exitstatus: 4,
        peak_rss: None,
        imported: vec![],
        sys_path: vec![],
        coverage: false,
        rewrite: vec![],
        env: vec![],
    }));
}

#[test]
fn format_death_detail_renders_status_and_tail() {
    assert_eq!(format_death_detail(None, &[], false), "");
    let tail = vec![
        "Traceback".to_string(),
        "ModuleNotFoundError: x".to_string(),
    ];
    assert_eq!(
        format_death_detail(None, &tail, false),
        "\n  last lines of its stderr:\n    Traceback\n    ModuleNotFoundError: x"
    );
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        use std::process::ExitStatus;
        // Raw wait statuses: exit code 2 is 2 << 8; signal 9 is 9.
        let exited = ExitStatus::from_raw(2 << 8);
        assert_eq!(
            format_death_detail(Some(exited), &[], false),
            "\n  exited with code 2"
        );
        let killed = ExitStatus::from_raw(9);
        // A SIGKILL nobody here sent: name the likely OOM kill.
        assert_eq!(
            format_death_detail(Some(killed), &[], false),
            "\n  killed by signal 9 (SIGKILL: likely the out-of-memory killer; lower -n, \
                 or let -n auto size the pool by memory)"
        );
        // The watchdog's own kill: no OOM guess.
        assert_eq!(
            format_death_detail(Some(killed), &[], true),
            "\n  killed by signal 9"
        );
        // Another signal is never called an OOM kill.
        assert_eq!(
            format_death_detail(Some(ExitStatus::from_raw(15)), &[], false),
            "\n  killed by signal 15"
        );
    }
}

#[test]
fn eof_before_and_after_the_first_event_reads_as_an_exit() {
    let pipe = transport::pipe().expect("pipe");
    let mut reader = EventReader::new(
        transport::into_file(pipe.read.into_raw()),
        Arc::new(AtomicBool::new(false)),
    );
    drop(pipe.write);
    let err = format!("{:#}", reader.recv().unwrap_err());
    assert_eq!(err, "exited during startup, before sending any event");
    reader.received = true;
    let err = format!("{:#}", reader.recv().unwrap_err());
    assert_eq!(err, "its event pipe closed (the process exited)");
}

/// A killed worker's pipe can stay open (a process its test forked holds
/// the write end): once abandoned, the blocked reader returns an exit
/// instead of waiting for that process.
#[cfg(unix)]
#[test]
fn an_abandoned_reader_returns_while_the_write_end_is_still_open() {
    let pipe = transport::pipe().expect("pipe");
    let abandoned = Arc::new(AtomicBool::new(false));
    let mut reader = EventReader::new(
        transport::into_file(pipe.read.into_raw()),
        Arc::clone(&abandoned),
    );
    reader.received = true;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(format!("{:#}", reader.recv().unwrap_err()));
    });
    assert!(rx
        .recv_timeout(std::time::Duration::from_millis(500))
        .is_err());
    abandoned.store(true, Ordering::Relaxed);
    let err = rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("reader still blocked after abandon");
    assert_eq!(err, "its event pipe closed (the process exited)");
    drop(pipe.write); // held open until here, as the leftover process would
}

/// The read end is non-blocking: an empty pipe waits (no busy loop, no
/// spurious EOF) until the worker writes, and frames batched into one
/// write (a test's reports and its `item_done`) decode one by one.
#[cfg(unix)]
#[test]
fn a_nonblocking_reader_waits_for_data_and_splits_batched_frames() {
    use std::io::Write;
    let pipe = transport::pipe().expect("pipe");
    let mut reader = EventReader::new(
        transport::into_file(pipe.read.into_raw()),
        Arc::new(AtomicBool::new(false)),
    );
    let mut w = transport::into_file(pipe.write.into_raw());
    let frame = |i: u64| {
        rmp_serde::to_vec_named(&serde_json::json!({"kind": "item_done", "payload": {"index": i}}))
            .unwrap()
    };
    let batch = [frame(1), frame(2)].concat();
    let writer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        w.write_all(&batch).unwrap();
        w
    });
    for want in [1, 2] {
        match reader.recv().expect("event") {
            proto::Event::ItemDone { index } => assert_eq!(index, want),
            other => panic!("unexpected {other:?}"),
        }
    }
    drop(writer.join().unwrap()); // EOF at a frame boundary: the worker left
    assert!(reader.recv().is_err());
}

/// `recv_batch` returns every frame of one worker write together, does not
/// wait for frames not yet written (the pipe stays open), and stops at
/// `Done` even with bytes behind it.
#[cfg(unix)]
#[test]
fn recv_batch_takes_what_one_write_sent_and_stops_at_done() {
    use std::io::Write;
    let pipe = transport::pipe().expect("pipe");
    let mut reader = EventReader::new(
        transport::into_file(pipe.read.into_raw()),
        Arc::new(AtomicBool::new(false)),
    );
    let mut w = transport::into_file(pipe.write.into_raw());
    let frame = |v: serde_json::Value| rmp_serde::to_vec_named(&v).unwrap();
    let done = |i: u64| frame(serde_json::json!({"kind": "item_done", "payload": {"index": i}}));
    let indices = |batch: Vec<anyhow::Result<proto::Event>>| -> Vec<u64> {
        batch
            .into_iter()
            .map(|e| match e.expect("event") {
                proto::Event::ItemDone { index } => index,
                other => panic!("unexpected {other:?}"),
            })
            .collect()
    };

    w.write_all(&[done(1), done(2), done(3)].concat()).unwrap();
    assert_eq!(indices(reader.recv_batch()), [1, 2, 3]);
    w.write_all(&done(4)).unwrap();
    assert_eq!(indices(reader.recv_batch()), [4]);

    let session_done = frame(serde_json::json!({"kind": "done", "payload": {"exitstatus": 0}}));
    w.write_all(&[done(5), session_done, done(6)].concat())
        .unwrap();
    let batch = reader.recv_batch();
    assert_eq!(batch.len(), 2);
    assert!(matches!(
        batch[1],
        Ok(proto::Event::Done { exitstatus: 0, .. })
    ));
}

/// A worker that dies at startup (here: a fake interpreter that prints an
/// error and exits 3) is reported with its exit code and its stderr.
#[cfg(unix)]
#[test]
fn a_worker_that_dies_at_startup_names_its_error() {
    let dir = std::env::temp_dir().join(format!("rstest-dead-worker-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let fake = dir.join("python");
    crate::test_env::write_executable(
        &fake,
        "#!/bin/sh\necho 'Traceback (most recent call last):' >&2\n\
             echo \"ModuleNotFoundError: No module named 'exceptiongroup'\" >&2\nexit 3\n",
    );
    let mut worker = Worker::spawn(&fake, None, &base_env()).expect("spawn");
    let err = format!("{:#}", worker.recv().unwrap_err());
    worker.reap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        err.starts_with("exited during startup, before sending any event"),
        "{err}"
    );
    assert!(err.contains("exited with code 3"), "{err}");
    assert!(err.contains("No module named 'exceptiongroup'"), "{err}");
}

#[test]
fn network_guard_env_reaches_the_worker() {
    let envs = |network: Option<super::env::NetworkGuard>| {
        let mut cmd = Command::new("true");
        super::env::apply_network_env(
            &mut cmd,
            &WorkerEnv {
                network,
                ..base_env()
            },
        );
        cmd.get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect::<std::collections::HashMap<_, _>>()
    };
    assert!(envs(None).is_empty());
    let e = envs(Some(super::env::NetworkGuard {
        allow: vec!["postgres".into(), "10.0.0.0/8".into()],
    }));
    assert_eq!(e["RSTEST_NETWORK"].as_deref(), Some("record"));
    assert_eq!(
        e["RSTEST_NETWORK_ALLOW"].as_deref(),
        Some("postgres\n10.0.0.0/8")
    );
    // Never inherited from the caller's environment.
    assert!(super::env::INTERNAL_ENV.contains(&"RSTEST_NETWORK"));
    assert!(super::env::INTERNAL_ENV.contains(&"RSTEST_NETWORK_ALLOW"));
}

#[test]
fn shared_fixtures_env_reaches_the_worker() {
    let env_of = |names: Vec<String>| {
        let mut cmd = Command::new("true");
        super::env::apply_shared_fixtures_env(
            &mut cmd,
            &WorkerEnv {
                shared_fixtures: names,
                ..base_env()
            },
        );
        cmd.get_envs()
            .find(|(k, _)| *k == "RSTEST_SHARED_FIXTURES")
            .map(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
    };
    // Removed when empty: the fork-pool zygote does not clear INTERNAL_ENV.
    assert_eq!(env_of(Vec::new()), Some(None));
    assert_eq!(
        env_of(vec!["stack".into(), "broker".into()]),
        Some(Some("stack\nbroker".into()))
    );
    assert!(super::env::INTERNAL_ENV.contains(&"RSTEST_SHARED_FIXTURES"));
}

#[test]
fn every_internal_env_var_is_documented() {
    // RSTEST_AUTO_QUARANTINE{,_MAX} shipped with environment.md crediting
    // their payload to RSTEST_QUARANTINE. Every variable rstest sets on a
    // worker is named in the reference page as inline code.
    let page = crate::doc_pages::pages()
        .into_iter()
        .find(|(p, _)| p == "docs/reference/environment.md")
        .expect("environment.md not found")
        .1;
    let missing: Vec<&str> = super::env::INTERNAL_ENV
        .iter()
        .copied()
        .filter(|v| !page.contains(&format!("`{v}`")))
        .collect();
    assert!(
        missing.is_empty(),
        "worker env vars missing from docs/reference/environment.md: {missing:?}"
    );
}

#[test]
fn child_run_env_vars_are_documented() {
    // RSTEST_MATRIX_LABEL shipped undocumented: the INTERNAL_ENV check above
    // only covers worker vars, not the ones a parent rstest sets on a child
    // run (matrix cell, monorepo project), which tests also inherit.
    let page = crate::doc_pages::pages()
        .into_iter()
        .find(|(p, _)| p == "docs/reference/environment.md")
        .expect("environment.md not found")
        .1;
    for v in ["RSTEST_MATRIX_LABEL", "RSTEST_MONO_PROJECT"] {
        assert!(
            page.contains(&format!("`{v}`")),
            "{v} missing from docs/reference/environment.md"
        );
    }
}

pub(super) fn base_env() -> WorkerEnv {
    WorkerEnv {
        run_uid: "uid-1".into(),
        doctor: false,
        timeout: None,
        leakcheck: false,
        warm: None,
        dead_master_scan: false,
        track_inputs: false,
        send_ids: false,
        debug_port: None,
        stream_output: false,
        junitxml: None,
        reruns: false,
        quarantine: None,
        network: None,
        shared_fixtures: Vec::new(),
        report_spool: None,
        controller_input: None,
    }
}

fn args_of(c: &Command) -> Vec<String> {
    c.get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
}

fn envs_of(c: &Command) -> HashMap<String, String> {
    c.get_envs()
        .filter_map(|(k, v)| {
            v.map(|v| {
                (
                    k.to_string_lossy().into_owned(),
                    v.to_string_lossy().into_owned(),
                )
            })
        })
        .collect()
}

#[test]
fn workers_are_told_the_orchestrator_version() {
    // Both spawn paths: a worker refuses a different rstest version.
    let cmd = build_worker_command(Path::new("python3"), None, Stdio::Null, &base_env(), 3, 4);
    assert_eq!(
        envs_of(&cmd)[super::env::ORCHESTRATOR_VERSION_ENV],
        env!("CARGO_PKG_VERSION")
    );
    #[cfg(unix)]
    {
        let mut zygote = Command::new("python3");
        super::env::apply_shared_worker_env(&mut zygote, 2, &base_env());
        assert_eq!(
            envs_of(&zygote)[super::env::ORCHESTRATOR_VERSION_ENV],
            env!("CARGO_PKG_VERSION")
        );
    }
}

#[test]
fn worker_version_file_matches_the_cargo_version() {
    // A release bump that misses python/rstest_worker/_version.py would
    // make every worker refuse the new orchestrator.
    let src = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../python/rstest_worker/_version.py"
    ));
    let want = format!("__version__ = \"{}\"", env!("CARGO_PKG_VERSION"));
    assert!(src.contains(&want), "_version.py must hold {want}");
}

#[test]
fn build_command_default_run_has_no_debug_or_stream_env() {
    let cmd = build_worker_command(Path::new("python3"), None, Stdio::Null, &base_env(), 3, 4);
    // Plain argv: no `-X frozen_modules=off`, the two fds passed through.
    assert_eq!(args_of(&cmd), ["-m", "rstest_worker", "3", "4"]);
    let envs = envs_of(&cmd);
    assert_eq!(envs["RSTEST_RUN_UID"], "uid-1");
    // Lone worker, send_ids false → "0".
    assert_eq!(envs["RSTEST_SEND_IDS"], "0");
    for absent in [
        "RSTEST_DEBUGPY_PORT",
        "RSTEST_STREAM_OUTPUT",
        "RSTEST_DOCTOR",
        "RSTEST_TIMEOUT",
        "RSTEST_LEAKCHECK",
        "RSTEST_DEAD_MASTER_SCAN",
        "RSTEST_WORKER_ID",
    ] {
        assert!(!envs.contains_key(absent), "unexpected {absent}");
    }
}

#[test]
fn build_command_debug_prepends_frozen_modules_and_sets_port() {
    let mut env = base_env();
    env.debug_port = Some("5678".into());
    let cmd = build_worker_command(Path::new("python3"), None, Stdio::Inherit, &env, 3, 4);
    // The interpreter flag must precede `-m`.
    assert_eq!(
        args_of(&cmd),
        ["-X", "frozen_modules=off", "-m", "rstest_worker", "3", "4"]
    );
    assert_eq!(envs_of(&cmd)["RSTEST_DEBUGPY_PORT"], "5678");
}

#[test]
fn build_command_stream_output_sets_env() {
    let mut env = base_env();
    env.stream_output = true;
    let cmd = build_worker_command(Path::new("python3"), None, Stdio::Null, &env, 3, 4);
    assert_eq!(envs_of(&cmd)["RSTEST_STREAM_OUTPUT"], "1");
    // Still no debug flag when only streaming.
    assert!(!args_of(&cmd).contains(&"-X".to_string()));
}

#[test]
fn build_command_doctor_timeout_leakcheck_envs() {
    let mut env = base_env();
    env.doctor = true;
    env.timeout = Some(1.5);
    env.leakcheck = true;
    env.dead_master_scan = true;
    let cmd = build_worker_command(Path::new("python3"), None, Stdio::Null, &env, 3, 4);
    let envs = envs_of(&cmd);
    assert_eq!(envs["RSTEST_DOCTOR"], "1");
    assert_eq!(envs["RSTEST_TIMEOUT"], "1.5");
    assert_eq!(envs["RSTEST_LEAKCHECK"], "1");
    assert_eq!(envs["RSTEST_DEAD_MASTER_SCAN"], "1");
}

#[test]
fn build_command_maxfail_exemption_envs() {
    // Off by default: a plain run sets neither.
    let cmd = build_worker_command(Path::new("python3"), None, Stdio::Null, &base_env(), 3, 4);
    let envs = envs_of(&cmd);
    assert!(!envs.contains_key("RSTEST_RERUNS"));
    assert!(!envs.contains_key("RSTEST_QUARANTINE"));
    let mut env = base_env();
    env.reruns = true;
    env.quarantine = Some(super::env::WorkerQuarantine {
        file: "^a\\.py::t$\n^b\\.py::.*$".into(),
        auto: "c.py::flap".into(),
        max_pct: 5,
    });
    let cmd = build_worker_command(Path::new("python3"), Some((0, 2)), Stdio::Null, &env, 3, 4);
    let envs = envs_of(&cmd);
    assert_eq!(envs["RSTEST_RERUNS"], "1");
    assert_eq!(envs["RSTEST_QUARANTINE"], "^a\\.py::t$\n^b\\.py::.*$");
    assert_eq!(envs["RSTEST_AUTO_QUARANTINE"], "c.py::flap");
    assert_eq!(envs["RSTEST_AUTO_QUARANTINE_MAX"], "5");
}

#[test]
fn build_command_pool_worker_identity_and_send_ids() {
    // Worker 0 of a pool ships ids and carries the gwN identity.
    let cmd0 = build_worker_command(
        Path::new("python3"),
        Some((0, 4)),
        Stdio::Null,
        &base_env(),
        3,
        4,
    );
    let e0 = envs_of(&cmd0);
    assert_eq!(e0["RSTEST_WORKER_ID"], "gw0");
    assert_eq!(e0["RSTEST_WORKER_COUNT"], "4");
    assert_eq!(e0["RSTEST_SEND_IDS"], "1");
    assert!(e0.contains_key("RSTEST_BASETEMP"));

    // A non-zero pool worker does not ship ids.
    let cmd1 = build_worker_command(
        Path::new("python3"),
        Some((1, 4)),
        Stdio::Null,
        &base_env(),
        3,
        4,
    );
    let e1 = envs_of(&cmd1);
    assert_eq!(e1["RSTEST_WORKER_ID"], "gw1");
    assert_eq!(e1["RSTEST_SEND_IDS"], "0");
}

/// Keys the command explicitly removes (`env_remove` shows up in
/// `get_envs` as a `None` value).
fn removed_of(cmd: &Command) -> Vec<String> {
    cmd.get_envs()
        .filter(|(_, v)| v.is_none())
        .map(|(k, _)| k.to_string_lossy().into_owned())
        .collect()
}

#[test]
fn build_command_clears_inherited_internal_env() {
    // A lone (-n 0) worker must not inherit RSTEST_WORKER_ID & co. or a
    // stale xdist identity from the caller: each is removed, not left to
    // fall through from the parent environment.
    let cmd = build_worker_command(Path::new("python3"), None, Stdio::Null, &base_env(), 3, 4);
    let removed = removed_of(&cmd);
    for key in super::env::INTERNAL_ENV
        .iter()
        .copied()
        .filter(|k| *k != "RSTEST_SEND_IDS")
        .chain([
            "PYTEST_XDIST_WORKER",
            "PYTEST_XDIST_WORKER_COUNT",
            "PYTEST_XDIST_TESTRUNUID",
        ])
    {
        assert!(removed.iter().any(|r| r == key), "{key} not cleared");
    }
    // User settings and the shared run uid still pass through.
    for kept in ["RSTEST_WORKER_PATH", "RSTEST_MAX_MESSAGE_BYTES"] {
        assert!(
            !removed.iter().any(|r| r == kept),
            "{kept} must stay inherited"
        );
    }
    assert_eq!(envs_of(&cmd)["RSTEST_RUN_UID"], "uid-1");
}

#[test]
fn worker_commands_never_carry_the_remote_cache_token() {
    // Test code runs in these processes; the cache write token must not
    // reach it, on the plain spawn path or the fork-pool zygote.
    let cmd = build_worker_command(Path::new("python3"), None, Stdio::Null, &base_env(), 3, 4);
    assert!(removed_of(&cmd)
        .iter()
        .any(|r| r == "RSTEST_CACHE_REMOTE_TOKEN"));
    #[cfg(unix)]
    {
        let mut zygote = Command::new("python3");
        super::env::apply_shared_worker_env(&mut zygote, 2, &base_env());
        assert!(removed_of(&zygote)
            .iter()
            .any(|r| r == "RSTEST_CACHE_REMOTE_TOKEN"));
    }
}

#[test]
fn report_spool_reaches_pool_workers_only_when_set() {
    let spool = std::path::PathBuf::from("/tmp/spool");
    let on = WorkerEnv {
        report_spool: Some(spool.clone()),
        ..base_env()
    };
    let cmd = build_worker_command(Path::new("python3"), Some((0, 2)), Stdio::Null, &on, 3, 4);
    assert_eq!(envs_of(&cmd)["RSTEST_REPLAY_SPOOL"], "/tmp/spool");
    let off = build_worker_command(Path::new("python3"), None, Stdio::Null, &base_env(), 3, 4);
    assert!(removed_of(&off).iter().any(|r| r == "RSTEST_REPLAY_SPOOL"));
    #[cfg(unix)]
    {
        let mut zygote = Command::new("python3");
        super::env::apply_shared_worker_env(&mut zygote, 2, &on);
        assert_eq!(envs_of(&zygote)["RSTEST_REPLAY_SPOOL"], "/tmp/spool");
    }
}

#[test]
fn replay_command_is_a_controller_session_without_rstest_internals() {
    // The replay loads the project's conftests like any session: no cache
    // token, and no worker identity, so plugins take their controller branch.
    let args = vec!["--ctrf=c.json".to_string()];
    let cmd = super::env::replay_command(Path::new("python3"), Path::new("/tmp/spool"), &args);
    let argv: Vec<_> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        argv,
        [
            "-m",
            "rstest_worker",
            "--replay-reports",
            "/tmp/spool",
            "--ctrf=c.json"
        ]
    );
    let removed = removed_of(&cmd);
    for key in [
        "RSTEST_WORKER_ID",
        "RSTEST_REPLAY_SPOOL",
        "PYTEST_XDIST_WORKER",
        "RSTEST_CACHE_REMOTE_TOKEN",
    ] {
        assert!(removed.iter().any(|r| r == key), "{key} not cleared");
    }
}

#[test]
fn build_command_pool_worker_sets_identity_over_cleared_env() {
    // In a pool the identity is cleared and then set: the explicit value
    // wins, and the xdist vars are left for rstest_worker to assign.
    let cmd = build_worker_command(
        Path::new("python3"),
        Some((2, 4)),
        Stdio::Null,
        &base_env(),
        3,
        4,
    );
    let envs = envs_of(&cmd);
    assert_eq!(envs["RSTEST_WORKER_ID"], "gw2");
    assert_eq!(envs["RSTEST_WORKER_COUNT"], "4");
    assert!(!removed_of(&cmd).iter().any(|r| r == "PYTEST_XDIST_WORKER"));
}

#[test]
fn endpoint_into_raw_takes_ownership_without_closing() {
    // A fake, never-opened raw value: raw() reads it, into_raw() hands it
    // off and defuses Drop (no close of an fd we don't own).
    let e = Endpoint::new(0xDEAD_BEEF);
    assert_eq!(e.raw(), 0xDEAD_BEEF);
    assert_eq!(e.into_raw(), 0xDEAD_BEEF);
}

#[test]
fn worker_pythonpath_includes_explicit_override() {
    // The explicit override is pushed first, so it must appear in the joined
    // result. Exercises build_pythonpath directly to avoid mutating the
    // process-global RSTEST_WORKER_PATH (which would race parallel tests).
    let sentinel = "/tmp/rstest-pp-sentinel";
    let pp = super::env::build_pythonpath(Some(sentinel), None);
    assert!(
        pp.contains(sentinel),
        "PYTHONPATH {pp:?} missing explicit override {sentinel:?}"
    );
}

// fcntl(F_GETFD) on an fd that was never opened fails with EBADF, driving
// the parent-end error path. F_SETFD's own failure branch is left uncovered
// (no way to make GETFD succeed but SETFD fail on the same live fd).
#[cfg(unix)]
#[test]
fn prepare_parent_end_errors_on_a_bad_fd() {
    // A high fd number that is not open in the test process.
    let err = super::transport::prepare_parent_end(1_000_000).unwrap_err();
    assert!(err.to_string().contains("F_GETFD"), "{err}");
}

// WorkerEnv / Path already imported at the module top (used by the
// build_worker_command tests on every platform).
#[cfg(unix)]
use super::Worker;
#[cfg(unix)]
use std::path::PathBuf;

/// A repo python that can import pytest + rstest_worker, plus the worker
/// PYTHONPATH root. None => skip (no suitable interpreter present).
#[cfg(unix)]
fn worker_python() -> Option<(PathBuf, PathBuf)> {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)?
        .to_path_buf();
    let worker_path = repo.join("python");
    let candidates = [
        std::env::var("RSTEST_TEST_PYTHON").ok().map(PathBuf::from),
        Some(repo.join(".venv/bin/python")),
    ];
    for cand in candidates.into_iter().flatten() {
        if !cand.exists() {
            continue;
        }
        let ok = std::process::Command::new(&cand)
            .args(["-c", "import pytest, rstest_worker"])
            .env("PYTHONPATH", &worker_path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            return Some((cand, worker_path));
        }
    }
    None
}

/// [`worker_python`], with production `worker_pythonpath()` pointed at the
/// repo package while the returned guard lives. None => skip.
#[cfg(unix)]
fn live_python(held: &crate::test_env::Held) -> Option<(PathBuf, crate::test_env::VarGuard<'_>)> {
    let found = worker_python();
    found
        .is_none()
        .then(|| eprintln!("skipping: no python with pytest found"));
    let (python, worker_path) = found?;
    let guard = crate::test_env::set_var(held, "RSTEST_WORKER_PATH", &worker_path);
    Some((python, guard))
}

/// Run `f` with a worker-capable python, holding the env lock throughout:
/// [`worker_python`] and the spawn resolve python via PATH, and the spawn
/// reads RSTEST_WORKER_PATH. Skips (returns) when no such python exists.
#[cfg(unix)]
pub(super) fn with_live_python(f: impl FnOnce(&crate::test_env::Held, &Path)) {
    let held = crate::test_env::lock();
    let found = live_python(&held);
    if let Some((python, _worker_path)) = found {
        f(&held, &python);
    }
}

/// A worker's pid: the child's for an owned worker, the tracked one for a
/// forked worker (None once it has been forgotten).
#[cfg(unix)]
pub(super) fn pid_of(w: &Worker) -> Option<u32> {
    match &w.proc {
        super::proc::Proc::Owned(child) => Some(child.id()),
        super::proc::Proc::Reparented(t) => t.map(|t| t.pid),
    }
}

/// Whether `pid` still exists. A zombie (killed but un-reaped) still counts
/// as alive here — signal 0 succeeds until the parent `wait()`s it away.
#[cfg(unix)]
pub(super) fn alive(pid: u32) -> bool {
    // SAFETY: signal 0 performs no action; it only probes whether `pid`
    // is a live, signalable process. Touches no memory.
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

/// Both pools' respawn arm reaps the old worker with `kill()` + `wait()`
/// before replacing it: a decode-error respawn can leave the child alive,
/// and `Child`'s drop neither kills nor waits. After kill+wait the pid must
/// be GONE (ESRCH) — a `<defunct>` zombie would still answer `kill(pid, 0)`,
/// so this asserts the reaping `wait()`, not merely the `kill()`.
#[cfg(unix)]
#[test]
fn kill_then_wait_reaps_the_worker_child() {
    with_live_python(|_, python| {
        let env = WorkerEnv {
            run_uid: format!("reap-{}", std::process::id()),
            doctor: false,
            timeout: None,
            leakcheck: false,
            warm: None,
            dead_master_scan: false,
            track_inputs: false,
            send_ids: false,
            debug_port: None,
            stream_output: false,
            junitxml: None,
            reruns: false,
            quarantine: None,
            network: None,
            shared_fixtures: Vec::new(),
            report_spool: None,
            controller_input: None,
        };
        // A freshly spawned worker blocks on its first command: alive, and never
        // sent anything — the decode-error/respawn precondition (child still
        // running against the pipe, not a clean exit).
        let mut worker = Worker::spawn(python, None, &env).expect("spawn worker");
        assert!(!worker.is_forked(), "plain spawn should be Owned");
        let pid = pid_of(&worker).expect("fresh worker has a pid");
        assert!(alive(pid), "worker should be alive right after spawn");

        // Exactly what the respawn arm now does with the old worker.
        worker.kill();
        let _ = worker.wait();

        // wait() returning is itself proof the child was reaped; the alive()
        // probe is the observable proxy. It can in theory false-fail if the
        // kernel recycles `pid` to another live process between wait() and the
        // probe, but this thread spawns nothing after wait(), so that window is
        // negligible (and reuse can only spuriously fail, never falsely pass).
        assert!(
            !alive(pid),
            "worker pid {pid} still present after kill+wait -> orphan or <defunct> zombie"
        );
    });
}

/// Fork-prewarm spawns N live workers off one zygote, each a distinct
/// reparented pid on its own pipe pair, and each shuts down cleanly with no
/// zombie left behind (init reaps the orphans). Exercises the whole zygote
/// round-trip: pid report parse, per-worker Files, and `Proc::Reparented`
/// kill/wait.
#[cfg(unix)]
#[test]
fn fork_prewarm_pool_spawns_distinct_live_workers_and_reaps_clean() {
    with_live_python(|_, python| {
        let env = WorkerEnv {
            run_uid: format!("fork-{}", std::process::id()),
            doctor: false,
            timeout: None,
            leakcheck: false,
            warm: None,
            dead_master_scan: false,
            track_inputs: false,
            send_ids: false,
            debug_port: None,
            stream_output: false,
            junitxml: None,
            reruns: false,
            quarantine: None,
            network: None,
            shared_fixtures: Vec::new(),
            report_spool: None,
            controller_input: None,
        };
        let n = 3;
        let workers = Worker::spawn_pool(python, n, &env, true).expect("fork-prewarm pool");
        assert_eq!(workers.len(), n, "expected {n} forked workers");

        let mut pids = Vec::new();
        for w in &workers {
            assert!(w.is_forked(), "fork-prewarm worker should be Reparented");
            // Its own stderr pipe: deduped at startup, tailed for a crash.
            assert!(w.stderr.is_some(), "forked worker should own its stderr");
            let pid = pid_of(w).expect("fresh forked worker lost its pid");
            assert!(alive(pid), "forked worker pid {pid} should be alive");
            pids.push(pid);
        }
        pids.sort_unstable();
        pids.dedup();
        assert_eq!(pids.len(), n, "forked worker pids must be distinct");

        // Clean shutdown: each worker blocks on its first command, so Shutdown
        // ends it. shutdown() waits until the worker has exited, so it must not
        // be running on return. A not-yet-reaped zombie counts as exited:
        // init reaps it on its own schedule, so `kill(pid, 0)` (which still
        // answers for a zombie) raced init and flaked on CI.
        for w in workers {
            w.shutdown().expect("shutdown forked worker");
        }
        for pid in pids {
            assert!(
                !matches!(super::proc::probe(pid), super::proc::Probe::Alive { .. }),
                "forked worker pid {pid} still running after shutdown"
            );
        }
    });
}

/// `reap()` on a forked worker that is exiting on its own (the crash/EOF
/// path) leaves it gone and forgets the pid, so it is never signalled
/// again.
#[cfg(unix)]
#[test]
fn reap_forgets_pid_of_exited_forked_worker() {
    with_live_python(|_, python| {
        let env = WorkerEnv {
            run_uid: format!("fork-reap-{}", std::process::id()),
            doctor: false,
            timeout: None,
            leakcheck: false,
            warm: None,
            dead_master_scan: false,
            track_inputs: false,
            send_ids: false,
            debug_port: None,
            stream_output: false,
            junitxml: None,
            reruns: false,
            quarantine: None,
            network: None,
            shared_fixtures: Vec::new(),
            report_spool: None,
            controller_input: None,
        };
        let mut workers = Worker::spawn_pool(python, 1, &env, true).expect("fork-prewarm pool");
        let mut worker = workers.pop().expect("one forked worker");
        assert!(
            worker.is_forked(),
            "fork-prewarm worker should be Reparented"
        );
        let pid = pid_of(&worker).expect("fresh forked worker has a pid");

        // The worker exits on its own, as after a crash, before reap runs.
        worker
            .send(&crate::proto::Command::Shutdown)
            .expect("send shutdown");
        worker.reap();

        // A zombie init has yet to reap counts as exited (see above).
        assert!(
            !matches!(super::proc::probe(pid), super::proc::Probe::Alive { .. }),
            "forked worker pid {pid} still alive after reap"
        );
        assert!(
            matches!(worker.proc, super::proc::Proc::Reparented(None)),
            "reap must forget the pid of an exited worker"
        );
    });
}

/// `reap` SIGKILLs a still-alive forked worker at once (the watchdog /
/// decode-error case, on the event-loop thread) and then forgets it.
#[cfg(unix)]
#[test]
fn reap_kills_live_forked_worker_without_grace() {
    with_live_python(|_, python| {
        let mut env = base_env();
        env.run_uid = format!("fork-kill-{}", std::process::id());
        let mut workers = Worker::spawn_pool(python, 1, &env, true).expect("fork-prewarm pool");
        let mut worker = workers.pop().expect("one forked worker");
        assert!(
            worker.is_forked(),
            "fork-prewarm worker should be Reparented"
        );
        let pid = pid_of(&worker).expect("fresh forked worker has a pid");
        assert!(
            alive(pid),
            "forked worker should block on its first command"
        );

        let started = std::time::Instant::now();
        worker.reap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "reap waited for a live worker instead of killing it at once"
        );

        // Not running: gone, or a zombie launchd/init has yet to reap
        // (`reap` returns as soon as the kill lands, before the reaper).
        assert!(
            !matches!(super::proc::probe(pid), super::proc::Probe::Alive { .. }),
            "forked worker pid {pid} survived the SIGKILL fallback"
        );
        assert!(matches!(worker.proc, super::proc::Proc::Reparented(None)));
        // Once forgotten, kill and wait are no-ops (no signal to a recycled pid).
        worker.kill();
        worker.wait().expect("wait on a forgotten worker");
    });
}

/// A forked worker still running when the exit timeout lapses (stuck in
/// teardown) is SIGKILLed rather than abandoned to outlive the run.
#[cfg(unix)]
#[test]
fn wait_kills_forked_worker_stuck_past_exit_timeout() {
    with_live_python(|_, python| {
        let mut env = base_env();
        env.run_uid = format!("fork-stuck-{}", std::process::id());
        let mut workers = Worker::spawn_pool(python, 1, &env, true).expect("fork-prewarm pool");
        let mut worker = workers.pop().expect("one forked worker");
        assert!(
            worker.is_forked(),
            "fork-prewarm worker should be Reparented"
        );
        let pid = pid_of(&worker).expect("fresh forked worker has a pid");
        // Never sent Shutdown: it blocks on its first command, i.e. it will not
        // exit on its own within the (zero) timeout.
        worker.proc.wait_or_kill(std::time::Duration::ZERO);

        assert!(
            !matches!(super::proc::probe(pid), super::proc::Probe::Alive { .. }),
            "stuck forked worker {pid} left running"
        );
        assert!(matches!(worker.proc, super::proc::Proc::Reparented(None)));
    });
}

/// Only `Shutdown` stamps the wind-down deadline, and only the first one.
#[cfg(unix)]
#[test]
fn shutdown_deadline_is_stamped_once_by_first_shutdown() {
    with_live_python(|_, python| {
        let mut worker = Worker::spawn(python, None, &base_env()).expect("spawn worker");
        assert!(worker.shutdown_sent.is_none());
        worker
            .send(&crate::proto::Command::Shutdown)
            .expect("send shutdown");
        let first = worker.shutdown_sent.expect("stamped by Shutdown");
        let _ = worker.send(&crate::proto::Command::Shutdown);
        assert_eq!(
            worker.shutdown_sent,
            Some(first),
            "restamped by a later Shutdown"
        );
        worker.wait().expect("wait");
    });
}

#[cfg(unix)]
#[test]
fn fd_exhaustion_is_detected_through_context() {
    let emfile = anyhow::Error::from(std::io::Error::from_raw_os_error(libc::EMFILE))
        .context("pipe()")
        .context("spawning pool");
    assert!(super::proc::is_fd_exhaustion(&emfile));
    let other = anyhow::Error::from(std::io::Error::from_raw_os_error(libc::EACCES));
    assert!(!super::proc::is_fd_exhaustion(&other));
}

/// Raising headroom never lowers the soft limit and never exceeds the hard.
#[cfg(unix)]
#[test]
fn ensure_fd_headroom_raises_soft_limit_within_hard() {
    let get = || {
        // SAFETY: an all-zero rlimit is a valid value of this plain-data struct.
        let mut lim: libc::rlimit = unsafe { std::mem::zeroed() };
        // SAFETY: `lim` is a live rlimit for getrlimit to fill.
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) }, 0);
        lim
    };
    let before = get();
    super::proc::ensure_fd_headroom(64);
    let after = get();
    assert!(after.rlim_cur >= before.rlim_cur);
    assert!(after.rlim_cur <= after.rlim_max);
    assert!(after.rlim_cur >= (4 * 64 + 4 + 256).min(after.rlim_max));
}

/// `wait_reparented` gives up (false) when the worker outlives the timeout,
/// keeping the pid, and returns true at once for an already-forgotten slot.
#[cfg(unix)]
#[test]
fn wait_reparented_times_out_on_live_pid_and_skips_forgotten_slot() {
    // Our own pid is always alive and never our child (waitpid -> ECHILD).
    let me = super::proc::Tracked::capture(std::process::id()).expect("self is alive");
    let mut slot = Some(me);
    assert!(!super::proc::wait_reparented(
        &mut slot,
        std::time::Duration::ZERO
    ));
    assert_eq!(slot, Some(me), "a live pid must be kept");

    let mut gone = None;
    assert!(super::proc::wait_reparented(
        &mut gone,
        std::time::Duration::ZERO
    ));
}

/// A tracked pid whose start time no longer matches (the pid was recycled
/// to another process) counts as exited: `wait_reparented` forgets it and
/// `kill` never signals it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn recycled_pid_is_treated_as_exited_and_never_signalled() {
    let me = super::proc::Tracked::capture(std::process::id()).expect("self is alive");
    let start = me.start.expect("linux/macos expose a start time");
    let recycled = super::proc::Tracked {
        start: Some(start.wrapping_add(1)),
        ..me
    };
    assert_eq!(recycled.status(), super::proc::Status::Gone);

    let mut slot = Some(recycled);
    assert!(super::proc::wait_reparented(
        &mut slot,
        std::time::Duration::ZERO
    ));
    assert_eq!(slot, None);

    // Would SIGKILL this test process if identity weren't re-checked.
    let mut proc = super::proc::Proc::Reparented(Some(recycled));
    proc.kill();
    assert!(matches!(proc, super::proc::Proc::Reparented(None)));
}

/// An exited-but-unreaped child (zombie) counts as exited, so a PID 1 that
/// never reaps orphans can't stall wind-down for the full exit timeout.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn zombie_counts_as_exited() {
    let mut child = Command::new("true").spawn().expect("spawn true");
    let tracked = super::proc::Tracked {
        pid: child.id(),
        start: None,
    };
    // Our own child: it stays a zombie until we wait() it. Poll for the
    // zombie state rather than sleeping a fixed time.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !matches!(
        super::proc::probe(tracked.pid),
        super::proc::Probe::Zombie { .. }
    ) {
        assert!(
            std::time::Instant::now() < deadline,
            "child never became a zombie"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_ne!(tracked.status(), super::proc::Status::Running);
    child.wait().expect("reap zombie");
}

/// Spawn `true` and wait until it is a zombie (our own child, so it stays
/// one until we reap it: the PID 1 / subreaper case for a forked worker).
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn zombie_child() -> u32 {
    let child = Command::new("true").spawn().expect("spawn true");
    let pid = child.id();
    // Dropping a Child neither kills nor waits it.
    drop(child);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !matches!(super::proc::probe(pid), super::proc::Probe::Zombie { .. }) {
        assert!(
            std::time::Instant::now() < deadline,
            "child never became a zombie"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    pid
}

/// `kill` on a zombie worker keeps it tracked, so the following `wait`
/// reaps it instead of leaving it <defunct> when we are its reaper.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn kill_keeps_zombie_so_wait_reaps_it() {
    let pid = zombie_child();
    let tracked = super::proc::Tracked { pid, start: None };
    let mut proc = super::proc::Proc::Reparented(Some(tracked));
    proc.kill();
    assert!(
        matches!(proc, super::proc::Proc::Reparented(Some(_))),
        "kill must not forget an unreaped zombie"
    );
    proc.wait(None);
    assert!(matches!(proc, super::proc::Proc::Reparented(None)));
    assert_eq!(
        super::proc::probe(pid),
        super::proc::Probe::Gone,
        "zombie left unreaped"
    );
}

/// A worker already dead when first tracked stays tracked on Linux (a
/// zombie's start time is visible), so the following wait reaps it.
#[cfg(target_os = "linux")]
#[test]
fn captured_zombie_with_known_identity_is_reaped() {
    let pid = zombie_child();
    let mut slot = super::proc::Tracked::capture(pid);
    assert!(slot.is_some(), "linux exposes a zombie's start time");
    assert!(super::proc::wait_reparented(
        &mut slot,
        std::time::Duration::ZERO
    ));
    assert_eq!(slot, None);
    assert_eq!(
        super::proc::probe(pid),
        super::proc::Probe::Gone,
        "zombie left unreaped"
    );
}

/// On macOS a zombie has no start time (and launchd is always the reaper),
/// so a worker already dead when first tracked is dropped.
#[cfg(target_os = "macos")]
#[test]
fn captured_zombie_without_identity_is_dropped() {
    let pid = zombie_child();
    assert_eq!(super::proc::Tracked::capture(pid), None);
    assert!(super::proc::try_reap(pid), "clean up the test zombie");
}

/// A reparented worker that exits within a few ms of Shutdown is noticed
/// within a few ms, not after a fixed 10ms sleep: on a fork pool, wind-down
/// pays that sleep at the end of every run. The clock starts once `cat` is
/// provably running and is told to exit, so process startup (several ms on
/// a loaded CI runner) stays out of the measurement. `cat` still needs to be
/// scheduled to exit, so the limit is the 10ms sleep itself, held against the
/// lower quartile: load only adds time, and that sleep would put nearly every
/// wait above it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn wait_reparented_notices_a_quick_exit_quickly() {
    let mut waits: Vec<std::time::Duration> = (0..20)
        .map(|_| {
            let mut child = Command::new("cat")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .expect("spawn cat");
            let mut stdin = child.stdin.take().expect("cat stdin");
            std::io::Write::write_all(&mut stdin, b"x").expect("write to cat");
            let mut echo = [0u8; 1];
            child
                .stdout
                .as_mut()
                .expect("cat stdout")
                .read_exact(&mut echo)
                .expect("cat echoes");
            let mut slot = super::proc::Tracked::capture(child.id());
            assert!(slot.is_some(), "cat is running");
            let t = std::time::Instant::now();
            drop(stdin); // EOF: cat exits at once
            assert!(super::proc::wait_reparented(
                &mut slot,
                std::time::Duration::from_secs(5)
            ));
            let waited = t.elapsed();
            drop(child); // already reaped by wait_reparented (it was ours)
            waited
        })
        .collect();
    waits.sort();
    let quartile = waits[waits.len() / 4];
    assert!(
        quartile < std::time::Duration::from_millis(10),
        "lower-quartile wait {quartile:?} for a process exiting at once: {waits:?}"
    );
}

/// A worker already reaped when first tracked leaves nothing to track.
#[cfg(unix)]
#[test]
fn capture_of_a_reaped_pid_tracks_nothing() {
    let mut child = Command::new("true").spawn().expect("spawn true");
    let pid = child.id();
    child.wait().expect("reap true");
    assert_eq!(super::proc::Tracked::capture(pid), None);
}

/// The signal-0 fallback reports existence only: no start time.
#[cfg(unix)]
#[test]
fn probe_by_signal_reports_liveness_without_start_time() {
    assert_eq!(
        super::proc::probe_by_signal(std::process::id()),
        super::proc::Probe::Alive { start: None }
    );
    let mut child = Command::new("true").spawn().expect("spawn true");
    let pid = child.id();
    child.wait().expect("reap true");
    assert_eq!(super::proc::probe_by_signal(pid), super::proc::Probe::Gone);
}

/// A zombie whose start time doesn't match the tracked worker (the worker
/// was reaped and its pid recycled to another, now-exited child of ours) is
/// forgotten without `waitpid`, leaving that child's exit status intact.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn zombie_with_other_identity_is_forgotten_not_reaped() {
    let pid = zombie_child();
    let mut slot = Some(super::proc::Tracked {
        pid,
        start: Some(1),
    });
    assert!(super::proc::wait_reparented(
        &mut slot,
        std::time::Duration::ZERO
    ));
    assert_eq!(slot, None);
    assert!(
        matches!(super::proc::probe(pid), super::proc::Probe::Zombie { .. }),
        "someone else's zombie must not be reaped"
    );
    assert!(super::proc::try_reap(pid), "clean up the test zombie");
}

#[cfg(target_os = "linux")]
#[test]
fn parse_proc_stat_reads_state_and_start_time() {
    // comm with spaces and a ')' exercises the rfind split.
    let line = "42 (a b) c) S 1 42 42 0 -1 4194560 0 0 0 0 0 0 0 0 20 0 1 0 777 0 0";
    assert_eq!(
        super::proc::parse_proc_stat(line),
        Some(super::proc::Probe::Alive { start: Some(777) })
    );
    let zombie = "42 (w) Z 1 42 42 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 777 0 0";
    assert_eq!(
        super::proc::parse_proc_stat(zombie),
        Some(super::proc::Probe::Zombie { start: Some(777) })
    );
    assert_eq!(super::proc::parse_proc_stat("garbage"), None);
}

/// The zygote-report read gives up when the writer never closes, and
/// returns everything written once it does.
#[cfg(unix)]
#[test]
fn read_with_timeout_times_out_on_open_writer_and_reads_to_eof() {
    let mut p = super::transport::pipe().expect("pipe");
    let r = super::transport::into_file(p.read.take_raw());
    let w = super::transport::into_file(p.write.take_raw());
    let err = super::read_with_timeout(r, std::time::Duration::from_millis(20)).unwrap_err();
    assert!(format!("{err:#}").contains("timed out"));

    let mut p = super::transport::pipe().expect("pipe");
    let r = super::transport::into_file(p.read.take_raw());
    let mut w2 = super::transport::into_file(p.write.take_raw());
    std::io::Write::write_all(&mut w2, b"11\n22\n").expect("write");
    drop(w2);
    let text = super::read_with_timeout(r, std::time::Duration::from_secs(5)).expect("read");
    assert_eq!(text, "11\n22\n");
    drop(w);
}

/// `reap` on a directly spawned (owned) worker kills and waits it.
#[cfg(unix)]
#[test]
fn reap_kills_and_waits_owned_worker() {
    with_live_python(|_, python| {
        let mut worker = Worker::spawn(python, None, &base_env()).expect("spawn worker");
        assert!(!worker.is_forked(), "plain spawn should be Owned");
        let pid = pid_of(&worker).expect("owned worker has a pid");
        worker.reap();
        assert!(
            !alive(pid),
            "owned worker pid {pid} still present after reap"
        );
    });
}

/// Without fork-prewarm, `spawn_pool` spawns `n` independent owned workers.
#[cfg(unix)]
#[test]
fn spawn_pool_without_prewarm_spawns_owned_workers() {
    with_live_python(|_, python| {
        let workers = Worker::spawn_pool(python, 2, &base_env(), false).expect("plain pool");
        assert_eq!(workers.len(), 2);
        for w in workers {
            assert!(!w.is_forked());
            w.shutdown().expect("shutdown plain worker");
        }
    });
}

#[cfg(unix)]
#[test]
fn parse_pid_report_accepts_exact_count_and_rejects_mismatch_or_garbage() {
    assert_eq!(
        super::parse_pid_report("11\n22\n", 2).unwrap(),
        vec![11, 22]
    );
    let short = super::parse_pid_report("11\n", 2).unwrap_err();
    assert!(format!("{short:#}").contains("reported 1 worker pids, expected 2"));
    let bad = super::parse_pid_report("11\nxx\n", 2).unwrap_err();
    assert!(format!("{bad:#}").contains("parsing zygote pid report"));
}

/// `--fork-pool=app`: every worker records its imports; only the zygote
/// gets the manifest to import and the result path.
#[test]
fn warm_env_records_everywhere_and_prewarms_only_the_zygote() {
    let mut env = base_env();
    env.warm = Some(crate::scheduling::warm::WorkerWarm {
        manifest: Some("/c/warm/manifest.json".into()),
        result: "/t/warm-result.json".into(),
        coverage: Some(crate::scheduling::warm::WarmCoverage {
            data: "/t/warm.coverage".into(),
            args: vec!["--cov=pkg".into()],
        }),
    });
    let cmd = build_worker_command(Path::new("python3"), None, Stdio::Null, &env, 3, 4);
    let envs = envs_of(&cmd);
    assert_eq!(envs["RSTEST_WARM_RECORD"], "1");
    assert!(!envs.contains_key("RSTEST_WARM_MANIFEST"));
    assert!(!envs.contains_key("RSTEST_WARM_COV"));
    #[cfg(unix)]
    {
        let mut cmd = Command::new("python");
        super::env::apply_shared_worker_env(&mut cmd, 3, &env);
        let envs = envs_of(&cmd);
        assert_eq!(envs["RSTEST_WARM_RECORD"], "1");
        assert_eq!(envs["RSTEST_WARM_MANIFEST"], "/c/warm/manifest.json");
        assert_eq!(envs["RSTEST_WARM_RESULT"], "/t/warm-result.json");
        assert_eq!(
            envs["RSTEST_WARM_COV"],
            r#"{"data":"/t/warm.coverage","args":["--cov=pkg"]}"#
        );
    }
    let cmd = build_worker_command(Path::new("python3"), None, Stdio::Null, &base_env(), 3, 4);
    assert!(!envs_of(&cmd).contains_key("RSTEST_WARM_RECORD"));
}

/// The zygote carries every run-wide opt-in flag its children inherit.
#[cfg(unix)]
#[test]
fn shared_worker_env_sets_run_wide_flags() {
    let mut env = base_env();
    env.doctor = true;
    env.timeout = Some(1.5);
    env.leakcheck = true;
    env.stream_output = true;
    env.dead_master_scan = true;
    let mut cmd = Command::new("python");
    super::env::apply_shared_worker_env(&mut cmd, 3, &env);
    let envs = envs_of(&cmd);
    assert_eq!(envs["RSTEST_WORKER_COUNT"], "3");
    assert_eq!(envs["RSTEST_DOCTOR"], "1");
    assert_eq!(envs["RSTEST_TIMEOUT"], "1.5");
    assert_eq!(envs["RSTEST_LEAKCHECK"], "1");
    assert_eq!(envs["RSTEST_STREAM_OUTPUT"], "1");
    assert_eq!(envs["RSTEST_DEAD_MASTER_SCAN"], "1");
    // Per-worker identity is applied post-fork, never on the shared env.
    assert!(!envs.contains_key("RSTEST_WORKER_ID"));
    assert!(!envs.contains_key("RSTEST_SEND_IDS"));
}

/// A read error on the zygote-report pipe (here EISDIR) surfaces as an
/// error instead of being retried or treated as EOF.
#[cfg(unix)]
#[test]
fn read_with_timeout_surfaces_read_errors() {
    let dir = std::fs::File::open(std::env::temp_dir()).expect("open temp dir");
    let err = super::read_with_timeout(dir, std::time::Duration::from_secs(5)).unwrap_err();
    assert!(
        err.downcast_ref::<std::io::Error>().is_some(),
        "expected an io error, got {err:#}"
    );
}

/// Run `spawn_pool` with fork-prewarm against a stand-in `rstest_worker`
/// package whose `__main__` is `body`, so the zygote misbehaves on cue, and
/// assert the pool fails with an error mentioning `needle`.
#[cfg(unix)]
fn assert_fake_zygote_fails(tag: &str, body: &str, needle: &str) {
    with_live_python(|held, python| {
        let root =
            std::env::temp_dir().join(format!("rstest-fake-zygote-{}-{tag}", std::process::id()));
        let pkg = root.join("rstest_worker");
        std::fs::create_dir_all(&pkg).expect("create fake package");
        std::fs::write(pkg.join("__init__.py"), "").expect("write __init__");
        std::fs::write(pkg.join("__main__.py"), body).expect("write __main__");
        // Shadows the repo package: the explicit worker path leads PYTHONPATH.
        let fake = crate::test_env::set_var(held, "RSTEST_WORKER_PATH", &root);
        let result = Worker::spawn_pool(python, 2, &base_env(), true);
        drop(fake);
        let _ = std::fs::remove_dir_all(&root);
        let err = result
            .err()
            .expect("a bad zygote report must fail the pool");
        assert!(format!("{err:#}").contains(needle), "{err:#}");
    });
}

/// A zygote that exits without reporting any pid fails the pool with the
/// count mismatch (and is reaped, not left a zombie).
#[cfg(unix)]
#[test]
fn fork_pool_rejects_a_zygote_that_reports_no_pids() {
    assert_fake_zygote_fails(
        "empty",
        "import sys\nsys.exit(0)\n",
        "reported 0 worker pids, expected 2",
    );
}

/// A zygote report that can't be read (not UTF-8) fails the pool with the
/// read context.
#[cfg(unix)]
#[test]
fn fork_pool_rejects_an_unreadable_zygote_report() {
    assert_fake_zygote_fails(
        "utf8",
        "import os, sys\nos.write(int(sys.argv[3]), b'\\xff')\n",
        "reading forked worker pids from zygote",
    );
}

/// Env var marking the re-executed child of
/// [`fork_prewarm_falls_back_to_plain_spawns_on_fd_exhaustion`].
#[cfg(unix)]
const FD_CHILD: &str = "RSTEST_TEST_FD_EXHAUSTION_CHILD";

/// When the zygote's ~6n pipe fds don't fit under the fd limit (but the
/// plain path's ~3n do), `spawn_pool` falls back to plain spawns instead of
/// failing. Lowering the hard limit can't be undone, so the body runs in a
/// re-executed copy of this test binary.
#[cfg(unix)]
#[test]
fn fork_prewarm_falls_back_to_plain_spawns_on_fd_exhaustion() {
    if std::env::var_os(FD_CHILD).is_none() {
        let (_, module) = module_path!()
            .split_once("::")
            .expect("crate-qualified path");
        let name = format!("{module}::fork_prewarm_falls_back_to_plain_spawns_on_fd_exhaustion");
        let out = Command::new(std::env::current_exe().expect("test binary"))
            .args([name.as_str(), "--exact", "--nocapture", "--test-threads=1"])
            .env(FD_CHILD, "1")
            .output()
            .expect("re-exec test binary");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "child failed or ran no test:\n{stdout}{stderr}"
        );
        return;
    }

    with_live_python(|_, python| {
        let n = 12;
        // Room for the plain path (3 fds per live worker: command, event and
        // stderr pipes; plus the child ends and spawn's internal pipe while
        // each spawns), not the zygote's 6n + 4.
        let open = std::fs::read_dir("/dev/fd").expect("list fds").count() as u64;
        let limit = open + 3 * n as u64 + 10;
        let lim = libc::rlimit {
            rlim_cur: limit as libc::rlim_t,
            rlim_max: limit as libc::rlim_t,
        };
        // SAFETY: `lim` is a valid rlimit; this process is a throwaway child.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lim) }, 0);

        let workers = Worker::spawn_pool(python, n, &base_env(), true).expect("fallback pool");
        assert_eq!(workers.len(), n);
        for w in workers {
            assert!(
                !w.is_forked(),
                "fd exhaustion must fall back to plain spawns"
            );
            w.shutdown().expect("shutdown fallback worker");
        }
    });
}
