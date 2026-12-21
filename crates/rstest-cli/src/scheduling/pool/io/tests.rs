use super::*;
use crate::scheduling::worker::WorkerEnv;

/// A worker process that never reads its command pipe (from the
/// orchestrator's side, a worker busy running a long list). An unbounded
/// write to it blocks once the pipe buffer fills.
fn silent_worker(tag: &str) -> (WorkerState, std::path::PathBuf) {
    let script = std::env::temp_dir().join(format!(
        "rstest-silent-worker-{}-{tag}.sh",
        std::process::id()
    ));
    crate::test_env::write_executable(&script, "#!/bin/sh\nexec sleep 60\n");
    let env = WorkerEnv {
        run_uid: "uid-feed".into(),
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
    let worker = Worker::spawn(&script, Some((0, 1)), &env).expect("spawn stand-in");
    (WorkerState::fresh(worker), script)
}

#[test]
fn seed_list_feeds_two_chunks_then_tops_up_per_item_done() {
    // A 60k-item seed (--dist each at scale) written in one go fills the
    // pipe and blocks here until the worker reads it; fed, it returns at
    // once with only two chunks sent.
    let (mut s, script) = silent_worker("topup");
    let n = 60_000usize;
    seed_list(&mut s, (0..n as u64).collect());
    assert_eq!(s.outstanding.len(), n);
    assert_eq!(s.backlog.len(), n - 2 * FEED_CHUNK);
    assert!(!s.finishing, "released before the backlog was fed");
    // ItemDones through the first chunk: exactly one more chunk goes out,
    // once the worker must have read everything sent before it.
    for _ in 0..FEED_CHUNK - 1 {
        s.outstanding.pop_front();
        feed(&mut s, false);
    }
    assert_eq!(s.backlog.len(), n - 2 * FEED_CHUNK);
    s.outstanding.pop_front();
    feed(&mut s, false);
    assert_eq!(s.backlog.len(), n - 3 * FEED_CHUNK);
    // A global stop drops the unsent tail from `outstanding` (it never
    // ran and never will) so the session can end.
    feed(&mut s, true);
    assert!(s.backlog.is_empty());
    assert_eq!(s.outstanding.len(), 2 * FEED_CHUNK);
    assert!(!s.release_after_backlog);
    s.worker.reap();
    let _ = std::fs::remove_file(script);
}

#[test]
fn seed_list_releases_once_the_backlog_is_sent() {
    let (mut s, script) = silent_worker("release");
    seed_list(&mut s, (0..10).collect());
    assert!(s.backlog.is_empty());
    assert_eq!(s.outstanding.len(), 10);
    assert!(s.finishing, "a fully sent list releases the held item");
    s.worker.reap();
    let _ = std::fs::remove_file(script);
}
