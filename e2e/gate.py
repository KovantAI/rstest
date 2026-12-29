#!/usr/bin/env python3
"""rstest test gate: end-to-end assertions for every shipped behavior.

Hermetic: builds its own venv (worker runtime deps) and fixture suites.
Usage: python3 e2e/gate.py [--binary target/release/rstest]

Exit 0 = all gates green. Designed to be the single CI entry point.
"""

import argparse
import sys
import time
from pathlib import Path

import _harness
from _harness import REPO, WINDOWS, Gate, make_venv
from gates.coverage import (
    gate_changed_deleted_module,
    gate_changed_from_subdir,
    gate_changed_import_forms,
    gate_coverage,
    gate_coverage_based_selection_changed_uses_th,
    gate_coverage_conftest_imports,
    gate_coverage_contexts_line_test_index_cov_co,
    gate_coverage_selection_under_autocrlf_crlf_w,
    gate_diff_coverage_gate,
    gate_smart_selection,
)
from gates.dispatch import (
    gate_auto_lazy_long_pole_budget,
    gate_auto_worker_capping,
    gate_budget,
    gate_crash_after_restart_budget,
    gate_crash_restart_exhaustion,
    gate_dist_each,
    gate_dist_each_crash_remnant,
    gate_dist_validation,
    gate_duration_regression_gate,
    gate_fixture_cost_dispatch,
    gate_fork_pool,
    gate_fork_pool_app,
    gate_isolated_mark,
    gate_lazy_collection,
    gate_lazy_work_stealing,
    gate_lf,
    gate_loadscope_loadgroup,
    gate_maxfail_bound,
    gate_native_timeout,
    gate_order_fail_fast,
    gate_rootdir_matches_pytest,
    gate_serial_after_crash,
    gate_serial_fixture_scope,
    gate_serial_mark,
    gate_session_exit_stops_pool,
    gate_shard_k_n,
    gate_shard_verify,
    gate_shuffle,
    gate_worker_timeout_watchdog,
    gate_x_maxfail,
)
from gates.flaky import (
    gate_flaky_aware_reruns_reruns_only_known_fla,
    gate_flaky_marks_only_rerun,
    gate_flaky_reruns,
    gate_quarantine,
    gate_verify_vendor,
)
from gates.incremental import (
    gate_explain,
    gate_incremental_closure_function_bodies,
    gate_incremental_closure_imported_before_coverage,
    gate_incremental_comments_and_test_files,
    gate_incremental_covered_function_bodies,
    gate_incremental_dispatch_skip,
    gate_incremental_docs_and_repo_files,
    gate_incremental_follow_up_moves_lines,
    gate_incremental_guards,
    gate_incremental_import_time_and_data,
    gate_incremental_midrun_save,
    gate_incremental_out_of_scope_source,
    gate_incremental_shared_fixture_bodies,
    gate_since_green_dirty_tree,
    gate_since_green_incremental,
    gate_since_green_sharded,
    gate_what_changed_since_green,
)
from gates.matrix import gate_python_matrix
from gates.misc import (
    gate_basics,
    gate_collection_error_semantics,
    gate_failures_by_cause,
    gate_lone_surrogate_in_report,
    gate_network_guard,
    gate_worker_identity_fixtures,
    gate_worker_version_mismatch,
)
from gates.monorepo import (
    gate_monorepo,
    gate_shared_cache_backend,
    gate_tool_rstest_config,
)
from gates.personas import gate_personas
from gates.plugins import (
    gate_crash_handling,
    gate_doctest_modules,
    gate_interpreter_probe_cache_heals_after_deps,
    gate_multiprocessing_spawn_children,
    gate_plugin_check,
    gate_pytest_base_url,
    gate_pytest_bdd,
    gate_pytest_benchmark_pool,
    gate_pytest_check,
    gate_pytest_codspeed_coexists,
    gate_pytest_custom_exit_code,
    gate_pytest_deadfixtures,
    gate_pytest_dotenv,
    gate_pytest_env,
    gate_pytest_factoryboy,
    gate_pytest_forked,
    gate_pytest_httpserver,
    gate_pytest_httpx,
    gate_pytest_memray_limit_memory,
    gate_pytest_mypy,
    gate_pytest_pin_warning,
    gate_pytest_profiling_pool,
    gate_pytest_repeat,
    gate_pytest_snapshot,
    gate_pytest_socket,
    gate_pytest_subtests,
    gate_pytest_timeouts,
    gate_pytest_unordered,
    gate_small_plugins,
)
from gates.plugins_ordering import (
    gate_pytest_dependency,
    gate_pytest_order,
    gate_pytest_ordering,
    gate_pytest_random_order,
    gate_pytest_randomly_real_plugin,
    gate_pytest_split,
    gate_pytest_testmon,
)
from gates.plugins_reporters import (
    gate_azurepipelines_pool,
    gate_pytest_allure,
    gate_pytest_durations,
    gate_pytest_gh_annotate,
    gate_pytest_html_real_plugin,
    gate_pytest_icdiff,
    gate_pytest_instafail,
    gate_pytest_json_ctrf_pool,
    gate_pytest_json_report_pool,
    gate_pytest_metadata,
    gate_pytest_pytestrail_pool,
    gate_pytest_reportportal_pool,
    gate_report_aggregators_pool,
)
from gates.plugins_services import (
    gate_django_db_clone,
    gate_pytest_homeassistant,
    gate_pytest_playwright,
    gate_pytest_postgresql,
    gate_shared_fixtures_docker,
    gate_shared_fixtures_testcontainers,
)
from gates.plugins_xdist import (
    gate_dead_master_path_warning,
    gate_looponfail_with_xdist,
    gate_one_arg_pytest_testnodedown,
    gate_pdb_with_addopts_n_and_xdist,
    gate_pytest_rerunfailures_xdist_no_sock_port_,
    gate_pytest_retry_xdist_server_port_self_prov,
    gate_silent_master_warning,
    gate_testnodedown_for_crashed_workers,
    gate_xdist_master_side_hooks,
    gate_xdist_removal_trial_flaky,
)
from gates.replay import (
    gate_replay,
    gate_replay_journal_validation,
    gate_replay_side_effects,
    gate_replay_timeline,
)
from gates.reporting import (
    gate_collect_only_discovery_json,
    gate_doctor,
    gate_durations,
    gate_failure_output,
    gate_fixture_times,
    gate_html_report,
    gate_junitxml,
    gate_output_styles,
    gate_report_json_contract,
    gate_resource_leak_detection,
    gate_run_cost,
    gate_session_error_output,
    gate_verbose_skip_reasons,
    gate_warnings,
)
from gates.serve_watch import (
    gate_bisect,
    gate_json_live,
    gate_migrate_check,
    gate_try,
    gate_watch_incremental,
    gate_watch_mode,
    gate_watch_rundone,
)

# CI runs each shard as its own job. A section's shard is its gates module, so
# a new section lands in a shard automatically and a new module must be mapped
# here (an unmapped module fails every run). Every section writes the fixtures
# it reads, so any shard runs standalone.
# Balanced by the section times CI prints (main, 2026-12-23, seconds,
# ubuntu / windows / py3.10): the plugins modules together are 252 / 464 / 524,
# everything else in `a` is 221 / 507 / 275, personas 193 / 215 / 219. plugins
# outweighs any other group, so it gets `b` to itself; python-compat pairs
# `a,personas`.
SHARD_OF_MODULE = {
    "gates.misc": "a",
    "gates.reporting": "a",
    "gates.replay": "a",
    "gates.dispatch": "a",
    "gates.flaky": "a",
    "gates.monorepo": "a",
    "gates.matrix": "a",
    "gates.serve_watch": "a",
    "gates.coverage": "a",
    "gates.incremental": "a",
    "gates.plugins": "b",
    "gates.plugins_ordering": "b",
    "gates.plugins_reporters": "b",
    "gates.plugins_services": "b",
    "gates.plugins_xdist": "b",
    "gates.personas": "personas",
}


def main():
    ap = argparse.ArgumentParser()
    default_binary = REPO / "target" / "release" / ("rstest.exe" if WINDOWS else "rstest")
    ap.add_argument("--binary", default=str(default_binary))
    ap.add_argument("--venv", default=str(REPO / ".gate-venv"))
    ap.add_argument(
        "--only",
        default="",
        help="run only sections whose name contains this substring (dev iteration; "
        "sections run in order, so a section that reuses an earlier one's fixtures "
        "may need a broader filter). Use --list to see names.",
    )
    ap.add_argument(
        "--shard",
        default="",
        help="comma-separated shards to run (--list shows each section's shard); "
        "CI runs each shard as its own job",
    )
    ap.add_argument("--list", action="store_true", help="list section names and exit")
    args = ap.parse_args()

    sections = (
        gate_basics,
        gate_collection_error_semantics,
        gate_lone_surrogate_in_report,
        gate_failures_by_cause,
        gate_network_guard,
        gate_worker_identity_fixtures,
        gate_worker_version_mismatch,
        gate_output_styles,
        gate_multiprocessing_spawn_children,
        gate_crash_handling,
        gate_report_json_contract,
        gate_collect_only_discovery_json,
        gate_pytest_randomly_real_plugin,
        gate_pytest_rerunfailures_xdist_no_sock_port_,
        gate_pdb_with_addopts_n_and_xdist,
        gate_looponfail_with_xdist,
        gate_xdist_removal_trial_flaky,
        gate_pytest_retry_xdist_server_port_self_prov,
        gate_pytest_benchmark_pool,
        gate_pytest_html_real_plugin,
        gate_pytest_pin_warning,
        gate_plugin_check,
        gate_pytest_memray_limit_memory,
        gate_pytest_codspeed_coexists,
        gate_pytest_subtests,
        gate_pytest_check,
        gate_pytest_unordered,
        gate_pytest_base_url,
        gate_pytest_env,
        gate_pytest_repeat,
        gate_pytest_httpx,
        gate_pytest_forked,
        gate_pytest_socket,
        gate_pytest_dotenv,
        gate_pytest_metadata,
        gate_pytest_icdiff,
        gate_small_plugins,
        gate_pytest_snapshot,
        gate_pytest_deadfixtures,
        gate_pytest_profiling_pool,
        gate_pytest_factoryboy,
        gate_pytest_allure,
        gate_pytest_json_report_pool,
        gate_pytest_json_ctrf_pool,
        gate_pytest_mypy,
        gate_report_aggregators_pool,
        gate_azurepipelines_pool,
        gate_pytest_reportportal_pool,
        gate_pytest_pytestrail_pool,
        gate_silent_master_warning,
        gate_dead_master_path_warning,
        gate_pytest_random_order,
        gate_pytest_httpserver,
        gate_pytest_bdd,
        gate_pytest_dependency,
        gate_pytest_order,
        gate_pytest_ordering,
        gate_pytest_split,
        gate_pytest_testmon,
        gate_pytest_instafail,
        gate_pytest_durations,
        gate_shared_fixtures_docker,
        gate_shared_fixtures_testcontainers,
        gate_pytest_custom_exit_code,
        gate_pytest_timeouts,
        gate_pytest_gh_annotate,
        gate_pytest_postgresql,
        gate_django_db_clone,
        gate_pytest_playwright,
        gate_pytest_homeassistant,
        gate_interpreter_probe_cache_heals_after_deps,
        gate_lazy_collection,
        gate_auto_lazy_long_pole_budget,
        gate_rootdir_matches_pytest,
        gate_serial_mark,
        gate_serial_after_crash,
        gate_serial_fixture_scope,
        gate_failure_output,
        gate_verbose_skip_reasons,
        gate_session_error_output,
        gate_x_maxfail,
        gate_maxfail_bound,
        gate_lazy_work_stealing,
        gate_dist_each_crash_remnant,
        gate_crash_restart_exhaustion,
        gate_crash_after_restart_budget,
        gate_fixture_cost_dispatch,
        gate_session_exit_stops_pool,
        gate_replay,
        gate_replay_journal_validation,
        gate_replay_side_effects,
        gate_replay_timeline,
        gate_lf,
        gate_junitxml,
        gate_html_report,
        gate_shard_k_n,
        gate_shard_verify,
        gate_dist_each,
        gate_dist_validation,
        gate_fork_pool,
        gate_fork_pool_app,
        gate_isolated_mark,
        gate_testnodedown_for_crashed_workers,
        gate_xdist_master_side_hooks,
        gate_one_arg_pytest_testnodedown,
        gate_durations,
        gate_doctest_modules,
        gate_monorepo,
        gate_python_matrix,
        gate_warnings,
        gate_doctor,
        gate_fixture_times,
        gate_run_cost,
        gate_resource_leak_detection,
        gate_auto_worker_capping,
        gate_coverage,
        gate_coverage_conftest_imports,
        gate_coverage_contexts_line_test_index_cov_co,
        gate_diff_coverage_gate,
        gate_smart_selection,
        gate_changed_deleted_module,
        gate_changed_import_forms,
        gate_changed_from_subdir,
        gate_since_green_incremental,
        gate_since_green_dirty_tree,
        gate_incremental_dispatch_skip,
        gate_incremental_midrun_save,
        gate_incremental_guards,
        gate_incremental_closure_function_bodies,
        gate_incremental_shared_fixture_bodies,
        gate_incremental_closure_imported_before_coverage,
        gate_incremental_covered_function_bodies,
        gate_incremental_comments_and_test_files,
        gate_incremental_follow_up_moves_lines,
        gate_incremental_docs_and_repo_files,
        gate_incremental_import_time_and_data,
        gate_incremental_out_of_scope_source,
        gate_explain,
        gate_what_changed_since_green,
        gate_since_green_sharded,
        gate_coverage_based_selection_changed_uses_th,
        gate_coverage_selection_under_autocrlf_crlf_w,
        gate_shuffle,
        gate_order_fail_fast,
        gate_budget,
        gate_duration_regression_gate,
        gate_shared_cache_backend,
        gate_tool_rstest_config,
        gate_flaky_reruns,
        gate_flaky_aware_reruns_reruns_only_known_fla,
        gate_quarantine,
        gate_verify_vendor,
        gate_loadscope_loadgroup,
        gate_flaky_marks_only_rerun,
        gate_worker_timeout_watchdog,
        gate_native_timeout,
        gate_try,
        gate_personas,
        gate_migrate_check,
        gate_bisect,
        gate_watch_mode,
        gate_watch_rundone,
        gate_json_live,
        gate_watch_incremental,
    )
    assert len(set(sections)) == len(sections), "a section is listed twice"
    shard_of = {s: SHARD_OF_MODULE[s.__module__] for s in sections}
    if args.list:
        print("\n".join(f"{shard_of[s]}\t{s.__name__.removeprefix('gate_')}" for s in sections))
        return
    shards = set(filter(None, args.shard.split(",")))
    if unknown := shards - set(shard_of.values()):
        sys.exit(f"unknown --shard {', '.join(sorted(unknown))}")
    selected = [
        s
        for s in sections
        if (not args.only or args.only in s.__name__) and (not shards or shard_of[s] in shards)
    ]
    if not selected:
        sys.exit(f"--only {args.only!r} matched no section; --list to see names")
    if args.only or shards:
        print(f"running {len(selected)}/{len(sections)} sections")

    binary = Path(args.binary).resolve()
    assert binary.exists(), f"binary missing: {binary} (cargo build --release first)"
    make_venv(Path(args.venv))
    g = Gate(binary, Path(args.venv).resolve())

    took = []
    for _section in selected:
        t0 = time.monotonic()
        _section(g, args, binary)
        took.append((time.monotonic() - t0, _section.__name__.removeprefix("gate_")))
        print(f"  ({took[-1][0]:.1f}s)")

    print("\nslowest sections:")
    for secs, name in sorted(took, reverse=True)[:15]:
        print(f"  {secs:7.1f}s  {name}")
    print(
        f"\n{_harness.PASS} ok, {len(_harness.FAIL)} failed, "
        f"{len(_harness.XFAIL)} xfail (known bugs)"
    )
    if _harness.FAIL:
        print("FAILED:", ", ".join(_harness.FAIL))
        sys.exit(1)


if __name__ == "__main__":
    main()
