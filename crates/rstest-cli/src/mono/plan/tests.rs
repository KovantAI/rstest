use super::{plan_shares, plan_shares_with_fixed, project_cost};
use std::path::PathBuf;

#[test]
fn cold_start_splits_evenly() {
    assert_eq!(plan_shares(&[None, None, None, None], 8), vec![2, 2, 2, 2]);
}

#[test]
fn weighted_by_cost_with_minimum_one() {
    // 100s + 4 tiny projects on 14 workers: the heavy one dominates,
    // everyone still gets a worker.
    let shares = plan_shares(
        &[Some(100.0), Some(2.0), Some(1.0), Some(1.0), Some(1.0)],
        14,
    );
    assert_eq!(shares.iter().sum::<usize>(), 14);
    assert!(shares[0] >= 9, "{shares:?}");
    assert!(shares.iter().all(|&s| s >= 1), "{shares:?}");
}

#[test]
fn unknown_projects_get_average_weight() {
    let shares = plan_shares(&[Some(10.0), None], 4);
    assert_eq!(shares.iter().sum::<usize>(), 4);
    assert_eq!(shares, vec![2, 2]); // unknown assumed average (=10)
}

#[test]
fn more_projects_than_budget_still_one_each() {
    let shares = plan_shares(&[None, None, None], 2);
    assert!(shares.iter().all(|&s| s >= 1));
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rstest_cost_{}_{}", std::process::id(), tag));
    std::fs::create_dir_all(dir.join(".rstest_cache")).unwrap();
    dir
}

#[test]
fn prefers_wall_over_call_durations() {
    // A fixture-bound project: near-zero call time, tens of seconds of wall.
    // The cost must reflect the wall, or the planner starves it.
    let dir = scratch("wall");
    std::fs::write(
        dir.join(".rstest_cache/durations.json"),
        br#"{"schema":1,"tests":{"t::a":{"secs":0.05},"t::b":{"secs":0.05}}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join(".rstest_cache/wall.json"),
        br#"{"schema":1,"secs":35.3,"epoch":0}"#,
    )
    .unwrap();
    assert_eq!(project_cost(&dir.join(".rstest_cache")), Some(35.3));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn shares_do_not_follow_the_split_the_last_run_got() {
    // langgraph's checkpoint, sqlite and cli projects: the same work, with
    // walls measured at two different splits. Weighted by wall, a big
    // share made checkpoint look cheap and cost it a worker next run.
    let next = |tag: &str, walls: [f64; 3]| {
        let costs: Vec<Option<f64>> = walls
            .iter()
            .zip([127.0, 42.0, 24.0])
            .enumerate()
            .map(|(i, (secs, work))| {
                let dir = scratch(&format!("swing_{tag}_{i}"));
                let cache = dir.join(".rstest_cache");
                let doc = format!(r#"{{"schema":1,"secs":{secs},"epoch":0,"work":{work}}}"#);
                std::fs::write(cache.join("wall.json"), doc).unwrap();
                let cost = project_cost(&cache);
                std::fs::remove_dir_all(&dir).ok();
                cost
            })
            .collect();
        plan_shares(&costs, 14)
    };
    let after_small_share = next("small", [49.3, 17.5, 12.7]);
    let after_big_share = next("big", [24.5, 21.7, 12.5]);
    assert_eq!(after_small_share, after_big_share);
}

#[test]
fn falls_back_to_call_durations_without_wall() {
    // Pre-wall caches (durations.json only) still weight by call-time sum.
    let dir = scratch("nowall");
    std::fs::write(
        dir.join(".rstest_cache/durations.json"),
        br#"{"schema":1,"tests":{"t::a":{"secs":1.5},"t::b":{"secs":0.5}}}"#,
    )
    .unwrap();
    assert_eq!(project_cost(&dir.join(".rstest_cache")), Some(2.0));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn pinned_projects_keep_their_n() {
    // project 1 pins -n 0 (single-worker exact mode)
    let shares = plan_shares_with_fixed(&[Some(50.0), Some(50.0), None], &[None, Some(0), None], 8);
    assert_eq!(shares[1], 0);
    // the others split the remaining budget
    assert_eq!(shares[0] + shares[2], 7);
    assert!(shares[0] >= 1 && shares[2] >= 1);
}

#[test]
fn pin_clamps_to_budget() {
    let shares = plan_shares_with_fixed(&[None, None], &[Some(64), None], 4);
    assert_eq!(shares[0], 4);
    assert!(shares[1] >= 1);
}

#[test]
fn all_pinned() {
    let shares = plan_shares_with_fixed(&[None, None], &[Some(2), Some(3)], 8);
    assert_eq!(shares, vec![2, 3]);
}
