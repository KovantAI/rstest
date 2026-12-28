use super::{
    check_order_shuffle, order_ignored_warning, resolve_order, resolve_shard, resolve_shuffle_seed,
    RunPath,
};
use crate::cli::Cli;
use crate::config::RstestSettings;
use crate::reporting::sink::Sink;
use crate::scheduling::pool;
use clap::Parser;

fn cli() -> Cli {
    Cli::parse_from(["rstest"])
}

/// `cli()` with `[tool.rstest] order` merged in.
fn cli_order(mode: Option<&str>) -> Cli {
    let mut c = cli();
    c.apply_settings(&RstestSettings {
        order: mode.map(Into::into),
        ..Default::default()
    });
    c
}

#[test]
fn resolve_order_defaults_throughput_and_watch_auto_failfast() {
    // No flag, no watch => throughput.
    assert_eq!(resolve_order(&cli()).unwrap(), pool::Order::Throughput);
    // --watch auto-selects fail-fast.
    let mut w = cli();
    w.watch = true;
    assert_eq!(resolve_order(&w).unwrap(), pool::Order::FailFast);
}

#[test]
fn resolve_order_explicit_beats_watch_and_config() {
    // Explicit --order throughput overrides the watch auto-pick.
    let mut w = cli();
    w.watch = true;
    w.order = Some("throughput".into());
    assert_eq!(resolve_order(&w).unwrap(), pool::Order::Throughput);
    // Config supplies it when the flag is absent.
    assert_eq!(
        resolve_order(&cli_order(Some("fail-fast"))).unwrap(),
        pool::Order::FailFast
    );
}

#[test]
fn resolve_order_budget_auto_failfast_explicit_wins() {
    let mut b = cli();
    b.budget = Some("90s".into());
    assert_eq!(resolve_order(&b).unwrap(), pool::Order::FailFast);
    b.order = Some("throughput".into());
    assert_eq!(resolve_order(&b).unwrap(), pool::Order::Throughput);
}

#[test]
fn resolve_order_rejects_unknown() {
    assert!(resolve_order(&cli_order(Some("sideways"))).is_err());
}

#[test]
fn order_ignored_warning_emits_one_actionable_message() {
    use pool::Order::{FailFast, Throughput};
    use RunPath::{Lazy, Passthrough, Pool, SingleWorker};
    let w = |dist, path| order_ignored_warning(FailFast, true, true, dist, path);
    // Passthrough names -s/--pdb, not -n (which may already be >= 2).
    let pt = w("load", Passthrough).unwrap();
    assert!(
        pt.contains("-s/--pdb") && !pt.contains("-n >= 2"),
        "got {pt}"
    );
    assert!(w("loadfile", SingleWorker)
        .unwrap()
        .contains("needs the parallel pool"));
    // --dist each: no dispatch queue, not "affinity order".
    let each = w("each", Pool).unwrap();
    assert!(each.contains("no dispatch queue"), "got {each}");
    // Lazy + affinity dist: ONE message naming both changes.
    let lazy_file = w("loadfile", Lazy).unwrap();
    assert!(
        lazy_file.contains("--collect full --dist load"),
        "got {lazy_file}"
    );
    assert!(!lazy_file.contains("affinity"));
    // Lazy + load: only the collect hint.
    assert!(w("load", Lazy).unwrap().ends_with("use --collect full"));
    // Full collection, affinity dist.
    assert!(w("loadscope", Pool)
        .unwrap()
        .contains("only reorders --dist load"));
    // Pool path on load, auto-pick, or throughput: silent.
    assert!(w("load", Pool).is_none());
    assert!(order_ignored_warning(FailFast, false, false, "load", Lazy).is_none());
    assert!(order_ignored_warning(Throughput, true, true, "load", Lazy).is_none());
}

#[test]
fn order_ignored_warning_single_worker_quiet_for_config_order() {
    use pool::Order::FailFast;
    use RunPath::{Lazy, Passthrough, SingleWorker};
    // [tool.rstest] order (explicit, not from CLI): -n auto capping to 1 or
    // a -s run must not warn every time.
    assert!(order_ignored_warning(FailFast, true, false, "load", SingleWorker).is_none());
    assert!(order_ignored_warning(FailFast, true, false, "load", Passthrough).is_none());
    // A config-level misconfiguration on the pool path still warns.
    assert!(order_ignored_warning(FailFast, true, false, "load", Lazy).is_some());
}

#[test]
fn check_order_shuffle_refuses_explicit_failfast_only() {
    use pool::Order::{FailFast, Throughput};
    assert!(check_order_shuffle(FailFast, true, true)
        .unwrap_err()
        .to_string()
        .contains("--shuffle cannot be combined"));
    // --watch auto-pick yields to --shuffle; no shuffle => no conflict.
    assert!(check_order_shuffle(FailFast, false, true).is_ok());
    assert!(check_order_shuffle(FailFast, true, false).is_ok());
    assert!(check_order_shuffle(Throughput, true, true).is_ok());
}

#[test]
fn resolve_shuffle_seed_none_and_happy_path() {
    // No flag => no seed, no error.
    assert_eq!(
        resolve_shuffle_seed(None, true, false, false, "load", &mut Sink::captured().0).unwrap(),
        None
    );
    // A numeric seed parses through on the parallel pool.
    assert_eq!(
        resolve_shuffle_seed(
            Some("42"),
            true,
            false,
            false,
            "load",
            &mut Sink::captured().0
        )
        .unwrap(),
        Some(42)
    );
    // `random` yields *some* seed (nondeterministic value).
    assert!(resolve_shuffle_seed(
        Some("random"),
        true,
        false,
        false,
        "load",
        &mut Sink::captured().0
    )
    .unwrap()
    .is_some());
}

#[test]
fn resolve_shuffle_seed_rejects_incompatible_modes() {
    // One-worker pool: its own tailored message.
    assert!(resolve_shuffle_seed(
        Some("1"),
        false,
        true,
        false,
        "load",
        &mut Sink::captured().0
    )
    .unwrap_err()
    .to_string()
    .contains("one-worker pool"));
    // Plain single-worker / passthrough.
    assert!(resolve_shuffle_seed(
        Some("1"),
        false,
        false,
        false,
        "load",
        &mut Sink::captured().0
    )
    .unwrap_err()
    .to_string()
    .contains("needs the parallel pool"));
    assert!(resolve_shuffle_seed(
        Some("1"),
        false,
        false,
        false,
        "load",
        &mut Sink::captured().0
    )
    .is_err());
    // Lazy collection and --dist each are unsupported.
    assert!(resolve_shuffle_seed(
        Some("1"),
        true,
        false,
        true,
        "load",
        &mut Sink::captured().0
    )
    .unwrap_err()
    .to_string()
    .contains("--collect lazy"));
    assert!(resolve_shuffle_seed(
        Some("1"),
        true,
        false,
        false,
        "each",
        &mut Sink::captured().0
    )
    .unwrap_err()
    .to_string()
    .contains("--dist each"));
    // A non-numeric seed is rejected.
    assert!(resolve_shuffle_seed(
        Some("abc"),
        true,
        false,
        false,
        "load",
        &mut Sink::captured().0
    )
    .unwrap_err()
    .to_string()
    .contains("must be an unsigned integer"));
}

#[test]
fn resolve_shard_none_noop_and_happy_path() {
    assert_eq!(
        resolve_shard(None, true, false, false, "load").unwrap(),
        None
    );
    // 1/1 is the whole suite => no filter.
    assert_eq!(
        resolve_shard(Some("1/1"), true, false, false, "load").unwrap(),
        None
    );
    assert_eq!(
        resolve_shard(Some("2/3"), true, false, false, "load").unwrap(),
        Some((2, 3))
    );
}

#[test]
fn resolve_shard_rejects_incompatible_modes() {
    assert!(resolve_shard(Some("2/3"), false, true, false, "load")
        .unwrap_err()
        .to_string()
        .contains("one-worker pool"));
    assert!(resolve_shard(Some("2/3"), false, false, false, "load")
        .unwrap_err()
        .to_string()
        .contains("needs the parallel pool"));
    // --shuffle active: shards must be machine-stable.
    assert!(resolve_shard(Some("2/3"), true, false, true, "load")
        .unwrap_err()
        .to_string()
        .contains("not supported with --shuffle"));
    assert!(resolve_shard(Some("2/3"), true, false, false, "each")
        .unwrap_err()
        .to_string()
        .contains("--dist each"));
}

#[test]
fn run_path_resolves_once_and_turns_lazy_only_from_the_pool() {
    use RunPath::{Lazy, Passthrough, Pool, SingleWorker};
    // (passthrough, n, single_worker_reruns) -> path
    for (pt, n, swr, want) in [
        (true, 8, false, Passthrough),
        (true, 1, false, Passthrough),
        (false, 1, false, SingleWorker),
        (false, 0, false, SingleWorker),
        (false, 1, true, Pool),
        (false, 4, false, Pool),
    ] {
        assert_eq!(RunPath::resolve(pt, n, swr), want, "{pt} {n} {swr}");
    }
    assert_eq!(Pool.with_lazy(true), Lazy);
    assert_eq!(Pool.with_lazy(false), Pool);
    // `--collect lazy` never moves a single session onto a pool.
    assert_eq!(SingleWorker.with_lazy(true), SingleWorker);
    assert_eq!(Passthrough.with_lazy(true), Passthrough);
    assert!(Lazy.is_pool() && Pool.is_pool() && !SingleWorker.is_pool());
}
