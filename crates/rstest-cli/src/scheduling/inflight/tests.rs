use super::*;
use crate::scheduling::orchestrator::tests::rep;

fn slot(tag: &str) -> (InFlight<u64, ()>, std::path::PathBuf) {
    let (worker, script) = crate::test_env::silent_worker(tag);
    (InFlight::fresh(worker, ()), script)
}

#[test]
fn crash_leaves_the_running_item_out_of_the_rest() {
    let (mut s, script) = slot("inflight-crash");
    let mut retry: Reruns<u64> = Reruns::new(1, &[], None);
    s.outstanding.extend([1, 2, 3]);
    s.start(2, None);
    s.attempt.push(rep("failed", Some("boom")));
    let c = s.crash(true, &mut retry, |_| None);
    assert_eq!((c.retry, c.report, c.rest), (Some(2), None, vec![1, 3]));
    assert!(s.outstanding.is_empty() && s.running.is_none() && s.attempt.is_empty());

    // The replacement crashes on it again: budget spent, reported.
    s.outstanding.extend([2, 3]);
    s.start(2, None);
    let c = s.crash(true, &mut retry, |_| None);
    assert_eq!((c.retry, c.report, c.rest), (None, Some(2), vec![3]));

    // No restart budget: reported whatever the rerun budget says.
    let mut fresh: Reruns<u64> = Reruns::new(5, &[], None);
    s.start(4, None);
    let c = s.crash(false, &mut fresh, |_| None);
    assert_eq!((c.retry, c.report), (None, Some(4)));
    let _ = std::fs::remove_file(script);
}

#[test]
fn finish_requeues_a_failure_then_finalizes_with_its_attempt_count() {
    let (mut s, script) = slot("inflight-finish");
    let mut retry: Reruns<u64> = Reruns::new(1, &[], None);
    s.outstanding.extend([5, 6]);
    s.start(5, None);
    s.attempt.push(rep("failed", Some("boom")));
    s.attempt_failed = true;
    s.done(&5);
    assert_eq!(s.outstanding, [6]);
    assert!(s.running.is_none() && s.running_since.is_none());
    assert!(matches!(
        s.finish(5, None, &mut retry),
        Some(Finish::Requeue(5))
    ));
    assert!(s.attempt.is_empty() && !s.attempt_failed);

    s.attempt.push(rep("passed", None));
    s.done(&5);
    let Some(Finish::Finalize(a)) = s.finish(5, None, &mut retry) else {
        panic!("expected the final attempt");
    };
    assert_eq!(a.attempts_used, 1);
    assert!(!a.failed);
    assert_eq!(a.flaky_key.as_deref(), Some("t.py::x"));
    assert_eq!(a.reports.len(), 1);
    let _ = std::fs::remove_file(script);
}

#[test]
fn finish_without_reruns_leaves_the_attempt_alone() {
    let (mut s, script) = slot("inflight-noreruns");
    let mut retry: Reruns<u64> = Reruns::new(0, &[], None);
    s.attempt_failed = true;
    s.done(&1);
    assert!(s.finish(1, None, &mut retry).is_none());
    assert!(s.attempt_failed);
    let _ = std::fs::remove_file(script);
}
