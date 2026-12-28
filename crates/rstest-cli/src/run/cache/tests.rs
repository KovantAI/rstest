use super::{
    parse_duration_secs, resolve_retention_policy, run_cache_compact, validate_cache_flags,
};
use crate::cli::Cli;
use crate::remote;
use crate::reporting::sink::Sink;
use crate::test_env;
use clap::Parser;

fn cli() -> Cli {
    Cli::parse_from(["rstest"])
}

#[test]
fn validate_cache_flags_requires_remote() {
    // No cache flags => always fine, remote or not.
    assert!(validate_cache_flags(false, false, false).is_ok());
    // A cache action with a resolved remote => fine.
    assert!(validate_cache_flags(true, false, true).is_ok());
    // A cache action with no remote => hard error.
    let err = validate_cache_flags(false, true, false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("need --cache-remote"), "got {err}");
}

#[test]
fn parse_duration_secs_units_and_errors() {
    assert_eq!(parse_duration_secs("45").unwrap(), 45); // bare = seconds
    assert_eq!(parse_duration_secs("30s").unwrap(), 30);
    assert_eq!(parse_duration_secs("5m").unwrap(), 300);
    assert_eq!(parse_duration_secs("2h").unwrap(), 7200);
    assert_eq!(parse_duration_secs("30d").unwrap(), 30 * 86400);
    assert_eq!(parse_duration_secs("1w").unwrap(), 7 * 86400);
    assert!(parse_duration_secs("10y").is_err()); // unknown unit
    assert!(parse_duration_secs("abc").is_err()); // no number
}

fn compact_segment(id: &str, generated_at: u64) -> remote::Segment {
    remote::Segment {
        scope_costs: Default::default(),
        setups: Default::default(),
        schema: 1,
        id: id.into(),
        generated_at,
        durations: [(format!("{id}::t"), 0.1)].into_iter().collect(),
        flake_events: Vec::new(),
        cov_index: Default::default(),
        history: None,
        green: None,
    }
}

#[test]
fn run_cache_compact_errors_without_a_remote() {
    // No --cache-remote flag and no RSTEST_CACHE_REMOTE => hard error, never
    // a silent no-op.
    let held = test_env::lock();
    let _env = test_env::remove_var(&held, "RSTEST_CACHE_REMOTE");
    let mut c = cli();
    c.cache_remote = None;
    let (mut sink, _cap) = Sink::captured();
    let err = run_cache_compact(&c, &mut sink, None, None).unwrap_err();
    assert!(
        err.to_string().contains("needs --cache-remote"),
        "got: {err}"
    );
}

#[test]
fn run_cache_compact_folds_a_dir_remote_and_reports() {
    // A bare directory path resolves to a DirTransport; over-threshold loose
    // segments fold into a fresh base and are pruned, and the count is
    // reported. No retention window => fold all.
    use crate::remote::transport_for;
    let held = test_env::lock();
    let root = std::env::temp_dir().join(format!("rstest-run-compact-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let remote_str = root.to_str().unwrap().to_string();
    let t = transport_for(&remote_str).unwrap();
    remote::push(t.as_ref(), &compact_segment("a", 1)).unwrap();
    remote::push(t.as_ref(), &compact_segment("b", 2)).unwrap();

    let _env = test_env::remove_var(&held, "RSTEST_CACHE_KEEP_LAST");
    let mut c = cli();
    c.cache_remote = Some(remote_str.clone());
    let (mut sink, cap) = Sink::captured();
    let code = run_cache_compact(&c, &mut sink, None, None).unwrap();
    assert_eq!(code, 0);
    assert!(cap.err().contains("compacted"), "got: {}", cap.err());

    let after = transport_for(&remote_str).unwrap();
    assert!(after.read_base().unwrap().is_some(), "base written");
    assert!(
        after.list_segment_ids().unwrap().is_empty(),
        "all folded (no retention window)"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn resolve_retention_policy_flags_win_and_parse() {
    let _held = test_env::lock();
    let p = resolve_retention_policy(Some(5), Some("30d")).unwrap();
    assert_eq!(p.keep_last, Some(5));
    assert_eq!(p.max_age, Some(30 * 86400));
    // No flags, no env => fold-all (both None).
    assert_eq!(
        resolve_retention_policy(None, None).unwrap(),
        remote::RetentionPolicy::default()
    );
    // A bad duration flag is a hard error, never a silent fold-all.
    assert!(resolve_retention_policy(None, Some("nope")).is_err());
}

#[test]
fn resolve_retention_policy_reads_keep_last_env() {
    // No `keep_last` flag => fall through to RSTEST_CACHE_KEEP_LAST.
    let held = test_env::lock();
    let _env = test_env::set_var(&held, "RSTEST_CACHE_KEEP_LAST", "7");
    let p = resolve_retention_policy(None, None).unwrap();
    // A non-numeric env is a hard error, never a silent fold-all.
    let _env = test_env::set_var(&held, "RSTEST_CACHE_KEEP_LAST", "notnum");
    let err = resolve_retention_policy(None, None).unwrap_err();
    assert_eq!(p.keep_last, Some(7));
    assert!(err.to_string().contains("invalid RSTEST_CACHE_KEEP_LAST"));
}
