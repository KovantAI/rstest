use std::collections::HashSet;

use super::*;
use crate::scheduling::orchestrator::tests::rep;

#[test]
fn failed_attempt_retries_until_the_budget_is_spent() {
    let mut r: Reruns<u64> = Reruns::new(2, &[], None);
    let failed = [rep("failed", Some("boom"))];
    assert!(r.retry_attempt(&7, None, &failed, true));
    assert!(r.retry_attempt(&7, None, &failed, true));
    assert!(!r.retry_attempt(&7, None, &failed, true));
    assert_eq!(r.used(&7), 2);
}

#[test]
fn passing_attempt_never_retries_or_spends() {
    let mut r: Reruns<u64> = Reruns::new(2, &[], None);
    assert!(!r.retry_attempt(&7, None, &[rep("passed", None)], false));
    assert_eq!(r.used(&7), 0);
}

#[test]
fn flaky_mark_budget_overrides_the_global_one() {
    let mut r: Reruns<u64> = Reruns::new(0, &[], None);
    r.marked.insert(7, 1);
    assert!(r.retry_crash(&7, None));
    assert!(!r.retry_crash(&7, None));
    assert!(!r.retry_crash(&8, None));
}

#[test]
fn only_rerun_gates_attempts_but_not_crashes() {
    let only = [regex::Regex::new("Timeout").unwrap()];
    let mut r: Reruns<u64> = Reruns::new(1, &only, None);
    let other = [rep("failed", Some("AssertionError"))];
    assert!(!r.retry_attempt(&7, None, &other, true));
    assert_eq!(r.used(&7), 0);
    assert!(r.retry_attempt(&7, None, &[rep("failed", Some("Timeout!"))], true));
    // A crash has no report to match: the budget alone decides.
    assert!(r.retry_crash(&8, None));
}

#[test]
fn no_rerun_report_blocks_the_retry() {
    let mut r: Reruns<u64> = Reruns::new(1, &[], None);
    let mut f = rep("failed", Some("boom"));
    f.no_rerun = true;
    assert!(!r.retry_attempt(&7, None, &[f], true));
}

#[test]
fn known_flaky_gate_needs_history_or_a_mark() {
    let known: HashSet<String> = ["t.py::flaky".to_string()].into();
    let mut r: Reruns<String> = Reruns::new(1, &[], Some(&known));
    let failed = [rep("failed", Some("boom"))];
    let k = "t.py::new".to_string();
    assert!(!r.retry_attempt(&k, Some(&k), &failed, true));
    assert!(!r.retry_crash(&k, Some(&k)));
    let f = "t.py::flaky".to_string();
    assert!(r.retry_attempt(&f, Some(&f), &failed, true));
    let m = "t.py::marked".to_string();
    r.marked.insert(m.clone(), 1);
    assert!(r.retry_crash(&m, None));
}
