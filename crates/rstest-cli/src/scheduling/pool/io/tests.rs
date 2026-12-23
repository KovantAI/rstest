use super::*;

fn silent_worker(tag: &str) -> (WorkerState, std::path::PathBuf) {
    let (worker, script) = crate::test_env::silent_worker(tag);
    (WorkerState::fresh(worker, Default::default()), script)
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
    assert_eq!(s.extra.backlog.len(), n - 2 * FEED_CHUNK);
    assert!(!s.finishing, "released before the backlog was fed");
    // ItemDones through the first chunk: exactly one more chunk goes out,
    // once the worker must have read everything sent before it.
    for _ in 0..FEED_CHUNK - 1 {
        s.outstanding.pop_front();
        feed(&mut s, false);
    }
    assert_eq!(s.extra.backlog.len(), n - 2 * FEED_CHUNK);
    s.outstanding.pop_front();
    feed(&mut s, false);
    assert_eq!(s.extra.backlog.len(), n - 3 * FEED_CHUNK);
    // A global stop drops the unsent tail from `outstanding` (it never
    // ran and never will) so the session can end.
    feed(&mut s, true);
    assert!(s.extra.backlog.is_empty());
    assert_eq!(s.outstanding.len(), 2 * FEED_CHUNK);
    assert!(!s.extra.release_after_backlog);
    s.worker.reap();
    let _ = std::fs::remove_file(script);
}

#[test]
fn seed_list_releases_once_the_backlog_is_sent() {
    let (mut s, script) = silent_worker("release");
    seed_list(&mut s, (0..10).collect());
    assert!(s.extra.backlog.is_empty());
    assert_eq!(s.outstanding.len(), 10);
    assert!(s.finishing, "a fully sent list releases the held item");
    s.worker.reap();
    let _ = std::fs::remove_file(script);
}
