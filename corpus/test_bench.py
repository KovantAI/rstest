"""Gate-classification unit tests for the corpus speed-ramp bench.

The bench's job is to tell three cases apart from a single measured row:
  investigate — the pytest *baseline* collapsed at collection (nothing to
                compare against), so the row is surfaced as a warning, not gated;
  regression  — a usable baseline was beaten wrong (rstest broke collection on
                its own, or per-test parity dropped below the floor);
  ok          — usable baseline, rstest matched it.

The regression tests here pin two subtle boundaries that have each been broken
before:
  * a baseline with a FEW collect errors that still collected tests is usable —
    it must be gated on the tests it did collect, not waived wholesale;
  * rstest having collect errors is a fault only when pytest DIDN'T — the SAME
    upstream drift breaking collection under BOTH runners is agreement (they
    miss the same modules), and parity, not the raw error count, is the arbiter.
"""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))  # bench imports its sibling `run`

import json
import subprocess

import pytest
from bench import (
    _baseline_unusable,
    _outliers,
    _parity_row,
    _render_sweep,
    _repeat,
    _resolve_floor,
    _row_status,
    _speed_gate,
    render,
)
from procmem import linear_fit, suspended
from run import Suite, _status, diff

FLOOR = 99.5


def _write_snap(path, tests, collect_errors=()):
    path.write_text(json.dumps({"tests": tests, "collect_errors": list(collect_errors)}))
    return str(path)


def _row(
    base_err=0, base_tests=100, cand_err=0, parity=100.0, missing=0, mismatch=0, unexplained=0
):
    # `missing`/`mismatch` = per-test diff counts: tests the baseline had that
    # rstest lost, and shared tests whose outcome diverged. `unexplained` = extra
    # tests rstest collected from a module the baseline collected FINE (phantom
    # over-collection); extras from a module the baseline dropped don't count.
    return {
        "baseline_collect_errors": base_err,
        "baseline_tests": base_tests,
        "candidate_collect_errors": cand_err,
        "parity": parity,
        "parity_missing": missing,
        "parity_mismatch": mismatch,
        "parity_unexplained": unexplained,
    }


# ---- _baseline_unusable: only TOTAL collapse (errors AND zero tests) ---------


def test_baseline_unusable_only_on_total_collapse():
    assert _baseline_unusable(_row(base_err=444, base_tests=0)) is True


def test_baseline_with_errors_but_tests_is_usable():
    # A few collect errors but tests still collected -> parity over the
    # intersection is meaningful, so the baseline is NOT waived.
    assert _baseline_unusable(_row(base_err=5, base_tests=900)) is False


def test_healthy_baseline_is_usable():
    assert _baseline_unusable(_row(base_err=0, base_tests=500)) is False


def test_empty_baseline_without_errors_is_not_unusable():
    # Zero tests but no collect errors is a different problem (empty/misconfig),
    # not the "reference broke" carve-out.
    assert _baseline_unusable(_row(base_err=0, base_tests=0)) is False


# ---- _row_status: the three-way classification ------------------------------


def test_total_collapse_is_investigate_not_gated():
    row = _row(base_err=444, base_tests=0, cand_err=444, parity=0.0)
    assert _row_status(row, FLOOR) == "investigate"


def test_symmetric_partial_drift_that_agrees_is_ok():
    # REGRESSION GUARD: the same drift breaks collection under BOTH runners; they
    # miss the same modules and agree by absence (parity 100). rstest's non-zero
    # collect-error count must NOT, by itself, read as a regression.
    row = _row(base_err=5, base_tests=900, cand_err=5, parity=100.0)
    assert _row_status(row, FLOOR) == "ok"


def test_rstest_broke_collection_while_baseline_healthy_is_regression():
    row = _row(base_err=0, base_tests=900, cand_err=3, parity=100.0)
    assert _row_status(row, FLOOR) == "regression"


def test_parity_below_floor_is_regression_even_with_matching_errors():
    # Both drifted, but per-test outcomes diverged too -> parity is the arbiter.
    row = _row(base_err=5, base_tests=900, cand_err=5, parity=90.0, mismatch=1)
    assert _row_status(row, FLOOR) == "regression"


def test_regression_on_collectible_portion_of_partly_broken_baseline():
    # REGRESSION GUARD: baseline has 1 collect error but 999 usable tests; rstest
    # regresses one of them (a shared-test mismatch). The partial breakage must
    # not waive the gate.
    row = _row(base_err=1, base_tests=999, cand_err=0, parity=90.0, mismatch=1)
    assert _row_status(row, FLOOR) == "regression"


def test_partial_baseline_superset_is_investigate():
    # REGRESSION GUARD: baseline drifted (5 collect errors) but still collected
    # 900 tests; rstest collected a SUPERSET (lost none, diverged on none — its
    # extra tests just drag parity under the floor). That is the baseline's
    # missing coverage, not an rstest fault -> investigate, not gated.
    row = _row(base_err=5, base_tests=900, cand_err=0, parity=95.0, missing=0, mismatch=0)
    assert _row_status(row, FLOOR) == "investigate"


def test_partial_baseline_with_lost_tests_is_regression():
    # Same drifting baseline, but rstest actually LOST tests it should have had
    # (missing > 0) -> not a superset -> gated.
    row = _row(base_err=5, base_tests=900, cand_err=0, parity=95.0, missing=3)
    assert _row_status(row, FLOOR) == "regression"


def test_partial_baseline_with_unexplained_extras_is_regression():
    # REGRESSION GUARD: baseline drifted, but rstest's extra tests come from
    # modules the baseline collected FINE (phantom over-collection, unexplained >
    # 0). The superset carve-out must NOT waive a genuine over-collection fault
    # just because the baseline happened to drift elsewhere.
    row = _row(base_err=5, base_tests=900, cand_err=0, parity=95.0, unexplained=4)
    assert _row_status(row, FLOOR) == "regression"


def test_all_healthy_is_ok():
    row = _row(base_err=0, base_tests=500, cand_err=0, parity=100.0)
    assert _row_status(row, FLOOR) == "ok"


def test_parity_exactly_at_floor_is_ok():
    row = _row(parity=FLOOR)
    assert _row_status(row, FLOOR) == "ok"


# ---- diff() -> row wiring: the keys _parity_row/_row_status rely on exist -----


def test_diff_emits_collect_error_and_unexplained_keys(tmp_path):
    base = _write_snap(tmp_path / "b.json", {"t1": {"call": "passed"}}, collect_errors=["mod_x.py"])
    cand = _write_snap(tmp_path / "c.json", {"t1": {"call": "passed"}})
    d = diff(base, cand)
    for key in ("baseline_collect_errors", "candidate_collect_errors", "extra_unexplained_count"):
        assert key in d, f"diff() dropped {key} — the bench gate reads it"
    assert d["baseline_collect_errors"] == 1
    assert d["candidate_collect_errors"] == 0
    assert d["extra_unexplained_count"] == 0


def test_diff_extra_from_dropped_module_is_explained(tmp_path):
    # rstest collected mod_x's test that the baseline dropped at collection ->
    # extra, but EXPLAINED -> _parity_row feeds a superset -> investigate.
    base = _write_snap(tmp_path / "b.json", {"keep.py::t1": {"call": "passed"}}, ["mod_x.py"])
    cand = _write_snap(
        tmp_path / "c.json",
        {"keep.py::t1": {"call": "passed"}, "mod_x.py::t2": {"call": "passed"}},
    )
    row = _parity_row(base, cand)
    assert row["parity_unexplained"] == 0
    assert row["parity"] < 100.0  # the extra dragged parity down
    assert _row_status(row, FLOOR) == "investigate"


def test_diff_pairs_wall_clock_param_ids(tmp_path):
    # marshmallow builds IDs from datetime.now(); the runs straddled a minute.
    p = {"t.py::test_dt[01:46:59 2026-11-02]": {"call": "passed"}}
    c = {"t.py::test_dt[01:47:00 2026-11-02]": {"call": "passed"}}
    d = diff(_write_snap(tmp_path / "b.json", p), _write_snap(tmp_path / "c.json", c))
    assert (d["score"], d["unstable_id_pairs"]) == (100.0, 1)


def test_diff_pairs_multiline_ids_in_any_line_order(tmp_path):
    # pydantic-core pretty-prints its fields map in per-process hash order;
    # pytest escapes the newlines to a literal backslash-n.
    nl = "\\n"
    p = {f"t.py::test_any[{nl.join(['M {', '  a: 1,', '  b: 2,', '}'])}]": {"call": "passed"}}
    c = {f"t.py::test_any[{nl.join(['M {', '  b: 2,', '  a: 1,', '}'])}]": {"call": "passed"}}
    d = diff(_write_snap(tmp_path / "b.json", p), _write_snap(tmp_path / "c.json", c))
    assert (d["score"], d["unstable_id_pairs"]) == (100.0, 1)


def test_diff_pairing_still_reports_outcome_divergence(tmp_path):
    p = {"t.py::test_dt[01:46:59]": {"call": "passed"}}
    c = {"t.py::test_dt[01:47:00]": {"call": "failed"}}
    d = diff(_write_snap(tmp_path / "b.json", p), _write_snap(tmp_path / "c.json", c))
    assert d["mismatch_count"] == 1 and d["score"] < 100.0


def _snap_exit(path, tests, exitstatus):
    path.write_text(
        json.dumps({"tests": tests, "collect_errors": [], "meta": {"exitstatus": exitstatus}})
    )
    return str(path)


def test_exit_code_divergence_fails_a_full_parity_suite(tmp_path):
    # flask 2026-11-02: 491/491 passed under both, but a `<session: PytestWarning>`
    # made rstest exit 1. Per-test parity alone read that as "ok".
    t = {"t.py::a": {"call": "passed"}}
    d = diff(_snap_exit(tmp_path / "b.json", t, 0), _snap_exit(tmp_path / "c.json", t, 1))
    assert (d["score"], d["pytest_exit"], d["rstest_exit"]) == (100.0, 0, 1)
    assert _status(d) == "exit-diff"
    d = diff(_snap_exit(tmp_path / "b.json", t, 1), _snap_exit(tmp_path / "c.json", t, 1))
    assert _status(d) == "ok"


def test_session_error_flagged_even_when_exit_codes_match(tmp_path):
    # httpx 2026-11-02: both runners exit 1 on real failures, so the exit check
    # passed while rstest's session had crashed after them.
    t = {"t.py::a": {"call": "failed"}}
    base = _snap_exit(tmp_path / "b.json", t, 1)
    cand = tmp_path / "c.json"
    cand.write_text(
        json.dumps(
            {"tests": t, "collect_errors": ["<session: PytestWarning>"], "meta": {"exitstatus": 1}}
        )
    )
    d = diff(base, str(cand))
    assert d["session_errors"] == ["<session: PytestWarning>"]
    assert _status(d) == "session-error"


NOISY = ["PytestUnraisableExceptionWarning"]


def test_noisy_failure_cause_is_left_out_of_the_score(tmp_path):
    # urllib3 2026-11-02: a socket leaked by an earlier test was GC'd during
    # test_preserve_chunked_on_retry_after under rstest only.
    leak = "E   pytest.PytestUnraisableExceptionWarning: Exception ignored in: <ssl.SSLSocket>"
    p = {"t.py::leak": {"call": "passed"}, "t.py::real": {"call": "passed"}}
    c = {
        "t.py::leak": {"call": "failed", "longrepr": leak},
        "t.py::real": {"call": "failed", "longrepr": "E   AssertionError"},
    }
    b, cand = _write_snap(tmp_path / "b.json", p), _write_snap(tmp_path / "c.json", c)
    d = diff(b, cand, noisy_failures=NOISY)
    assert d["noisy_failure_excluded"] == 1
    assert d["mismatch"] == ["t.py::real"]  # a real failure still counts
    assert d["score"] == 0.0  # 0 of the 1 judged test agrees


def test_noisy_failure_session_error_does_not_fail_the_suite(tmp_path):
    t = {"t.py::a": {"call": "passed"}}
    err = "<session: PytestUnraisableExceptionWarning>"
    cand = tmp_path / "c.json"
    cand.write_text(
        json.dumps(
            {
                "tests": t,
                "collect_errors": [err],
                "collect_error_reprs": {err: "PytestUnraisableExceptionWarning: <ssl.SSLSocket>"},
                "meta": {"exitstatus": 1},
            }
        )
    )
    d = diff(_snap_exit(tmp_path / "b.json", t, 1), str(cand), noisy_failures=NOISY)
    assert (d["session_errors"], d["noisy_session_errors"]) == ([], 1)
    assert _status(d) == "ok"
    d = diff(_snap_exit(tmp_path / "b.json", t, 1), str(cand))  # no rule: still flagged
    assert _status(d) == "session-error"


def test_noisy_failure_explains_exit_diff_on_a_clean_baseline(tmp_path):
    # aiohttp 2026-12-11: pytest exits 0; a leaked socket GC'd at a worker's
    # session end (or inside a later test) made rstest exit 1 with every test
    # agreeing. The noisy rule must cover the exit code it caused too.
    t = {"t.py::a": {"call": "passed"}}
    err = "<session: ExceptionGroup>"
    cand = tmp_path / "c.json"
    cand.write_text(
        json.dumps(
            {
                "tests": t,
                "collect_errors": [err],
                "collect_error_reprs": {err: "PytestUnraisableExceptionWarning: <socket>"},
                "meta": {"exitstatus": 1},
            }
        )
    )
    base = _snap_exit(tmp_path / "b.json", t, 0)
    assert _status(diff(base, str(cand), noisy_failures=NOISY)) == "ok"
    leak = "E   pytest.PytestUnraisableExceptionWarning: Exception ignored in: <socket>"
    t2 = {**t, "t.py::b": {"call": "passed"}}
    c = {"t.py::a": {"call": "failed", "longrepr": leak}, "t.py::b": {"call": "passed"}}
    base2 = _snap_exit(tmp_path / "b2.json", t2, 0)
    cand2 = _snap_exit(tmp_path / "c2.json", c, 1)
    assert _status(diff(base2, cand2, noisy_failures=NOISY)) == "ok"
    # Nothing noisy to explain it, or an exit code a test failure can't cause:
    # still an exit-diff.
    assert _status(diff(base, _snap_exit(tmp_path / "c3.json", t, 1), noisy_failures=NOISY)) == (
        "exit-diff"
    )
    cand4 = json.loads(cand.read_text())
    cand4["meta"]["exitstatus"] = 3
    (tmp_path / "c4.json").write_text(json.dumps(cand4))
    assert _status(diff(base, str(tmp_path / "c4.json"), noisy_failures=NOISY)) == "exit-diff"


def test_recorder_keeps_failure_text(tmp_path):
    # diff() can only judge the pytest side's cause if the recorder kept it.
    import types

    from recorder import Recorder

    rec = Recorder()
    rep = types.SimpleNamespace(
        nodeid="t.py::a",
        when="call",
        outcome="failed",
        failed=True,
        skipped=False,
        duration=0.1,
        longrepr="E   PytestUnraisableExceptionWarning",
    )
    rec.pytest_runtest_logreport(rep)
    assert "PytestUnraisableExceptionWarning" in rec.tests["t.py::a"]["longrepr"]


def test_status_outcome_diff_wins_and_missing_exit_is_not_judged():
    assert _status({"score": 99.0, "pytest_exit": 0, "rstest_exit": 1}) == "diff"
    assert _status({"score": 100.0, "pytest_exit": None, "rstest_exit": 1}) == "ok"


def test_mono_baseline_exit_is_worst_project_ignoring_empty(tmp_path, monkeypatch):
    import types

    import run

    exits = iter([0, 5, 1])

    def fake_sh(argv, cwd=None, env=None, timeout=None):
        assert env is not None
        Path(env["RSTEST_RECORD"]).write_text(
            json.dumps({"tests": {}, "collect_errors": [], "meta": {"exitstatus": next(exits)}})
        )
        return types.SimpleNamespace(returncode=0, stdout="", stderr="")

    monkeypatch.setattr(run, "sh", fake_sh)
    suite = Suite("m", {"mode": "mono", "projects": ["a", "b", "c"]}, "w.whl", "rstest")
    suite.dir = suite.src = tmp_path
    snap, _ = suite.run_pytest()
    assert json.loads(Path(snap).read_text())["meta"]["exitstatus"] == 1


def test_diff_excludes_noisy_prefixes_from_score(tmp_path):
    p = {"a.py::test_net[x]": {"call": "failed"}, "a.py::test_ok": {"call": "passed"}}
    c = {"a.py::test_net[x]": {"call": "skipped"}, "a.py::test_ok": {"call": "passed"}}
    b, cand = _write_snap(tmp_path / "b.json", p), _write_snap(tmp_path / "c.json", c)
    assert diff(b, cand)["score"] < 100.0
    d = diff(b, cand, noisy=["a.py::test_net"])
    assert (d["score"], d["noisy_excluded"], d["baseline_tests"]) == (100.0, 1, 2)


def test_diff_extra_from_healthy_module_is_unexplained(tmp_path):
    # rstest collected an extra from a module the baseline collected FINE (only
    # mod_x errored) -> unexplained -> _row_status gates it.
    base = _write_snap(tmp_path / "b.json", {"keep.py::t1": {"call": "passed"}}, ["mod_x.py"])
    cand = _write_snap(
        tmp_path / "c.json",
        {"keep.py::t1": {"call": "passed"}, "keep.py::t_phantom": {"call": "passed"}},
    )
    row = _parity_row(base, cand)
    assert row["parity_unexplained"] == 1
    assert _row_status(row, FLOOR) == "regression"


def test_noisy_session_error_is_not_rstest_breaking_collection(tmp_path):
    # aiohttp 2026-12-12: sockets leaked by its tests surface at session end as
    # an ExceptionGroup of PytestUnraisableExceptionWarning. suites.toml marks
    # that noisy; the bench gate used to count it as a collect error and fail
    # with "rstest broke collection" on a 100%-parity run.
    t = {"t.py::a": {"call": "passed"}}
    err = "<session: ExceptionGroup>"
    cand = tmp_path / "c.json"
    cand.write_text(
        json.dumps(
            {
                "tests": t,
                "collect_errors": [err],
                "collect_error_reprs": {
                    err: "ExceptionGroup: multiple unraisable exception warnings\n"
                    "pytest.PytestUnraisableExceptionWarning: Exception ignored in: <socket>"
                },
            }
        )
    )
    base = _write_snap(tmp_path / "b.json", t)
    row = _parity_row(base, str(cand), {"noisy_failures": NOISY})
    assert row["candidate_collect_errors"] == 0
    assert _row_status(row, FLOOR) == "ok"
    # Without the suite's rule it is still a real session error.
    assert _row_status(_parity_row(base, str(cand)), FLOOR) == "regression"


# ---- sweep rendering: matched-n xdist column, ties are ties -----------------


def _point(n, rs, xd=None):
    """A sweep point: rstest (median, min, max), optional xdist likewise."""
    med, lo, hi = rs
    p = {
        "workers": n,
        "rstest_wall": med,
        "rstest_band": f"{med} ({lo}-{hi})",
        "min": lo,
        "max": hi,
        "speedup": round(10 / med, 2),
        "efficiency": round(10 / med / n, 2),
        **_row(),
    }
    if xd:
        xm, xl, xh = xd
        p["xdist"] = {
            "wall": xm,
            "band": f"{xm} ({xl}-{xh})",
            "min": xl,
            "max": xh,
            "speedup": round(10 / xm, 2),
            "efficiency": round(10 / xm / n, 2),
            "parity": 100.0,
        }
    return p


def _sweep_table(points, gated=True):
    sweep = {"suite": "s", "pytest_wall": 10.0, "pytest_band": "10.0 (9.9-10.1)", "points": points}
    return "\n".join(_render_sweep(sweep, 2.0, FLOOR, gated))


def test_sweep_overlapping_spreads_render_as_parity():
    out = _sweep_table([_point(4, (3.0, 2.9, 3.2), xd=(3.1, 3.0, 3.3))])
    assert "| parity |" in out
    assert "| rstest |" not in out


def test_sweep_disjoint_spreads_name_the_faster_runner():
    out = _sweep_table([_point(4, (3.0, 2.9, 3.1), xd=(4.0, 3.9, 4.1))])
    assert "| rstest |" in out


def test_sweep_without_xdist_has_no_xdist_columns():
    out = _sweep_table([_point(2, (5.0, 5.0, 5.0))])
    assert "xdist" not in out
    assert "| 100% |" in out  # efficiency = speedup / n = 2.0 / 2


def test_only_first_sweep_is_gated():
    assert "(floor 2.0x)" in _sweep_table([_point(2, (5.0, 5.0, 5.0))], gated=True)
    assert "(not gated)" in _sweep_table([_point(2, (5.0, 5.0, 5.0))], gated=False)


def test_render_accepts_single_sweep_dict_and_list():
    sweep = {"suite": "s", "pytest_wall": 10.0, "points": [_point(2, (5.0, 5.0, 5.0))]}
    assert render([], sweep, 2.0, FLOOR) == render([], [sweep], 2.0, FLOOR)


# ---- bench gates: slow outliers, three-way speed gate, cold floor ------------


def test_outliers_flags_one_slow_run():
    # 2026-11-18 sympy sweep: 12.6 (12.3-22.2), one run the median absorbed.
    assert _outliers([12.3, 12.5, 12.6, 12.7, 22.2]) == [22.2]


def test_outliers_flat_walls_flag_nothing():
    # aiohttp cold: MAD 0; the 5% term stops every run from being an outlier.
    assert _outliers([150.0] * 5) == []


def test_outliers_need_three_runs():
    assert _outliers([1.0, 2.0]) == []


def test_outliers_ignore_fast_runs():
    assert _outliers([10.0, 10.1, 10.0, 2.0]) == []


def _fake_run(walls):
    it = iter(walls)
    calls = []

    def run():
        calls.append(1)
        return "snap", next(it)

    return run, calls


def test_repeat_remeasures_a_slow_outlier(monkeypatch):
    import bench

    monkeypatch.setattr(bench, "suspended", lambda clock, wall: False)
    run, calls = _fake_run([5, 5, 9, 5])
    kept, _, raw = _repeat(run, 3, 0, remeasure=True)
    assert sorted(kept) == [5, 5, 5]
    assert raw == [5, 5, 9, 5]
    assert len(calls) <= 6


def test_repeat_remeasure_is_capped_at_twice_repeat(monkeypatch):
    import bench

    monkeypatch.setattr(bench, "suspended", lambda clock, wall: False)
    # Every re-run is slower still: stops at 2 * repeat timed runs, still noisy.
    run, calls = _fake_run([5, 5, 9, 20, 40, 80, 160])
    kept, _, raw = _repeat(run, 3, 0, remeasure=True)
    assert len(calls) == len(raw) == 6
    assert _outliers(kept)


def test_repeat_without_remeasure_keeps_every_run(monkeypatch):
    import bench

    monkeypatch.setattr(bench, "suspended", lambda clock, wall: False)
    run, calls = _fake_run([5, 5, 9])
    kept, _, raw = _repeat(run, 3, 0)
    assert kept == raw == [5, 5, 9]
    assert len(calls) == 3


def test_speed_gate_three_way():
    assert _speed_gate(2.0, 2.0, 0.10, False) == "pass"
    assert _speed_gate(1.85, 2.0, 0.10, False) == "warn"
    assert _speed_gate(1.5, 2.0, 0.10, False) == "fail"
    assert _speed_gate(1.5, 2.0, 0.10, True) == "warn"
    assert _speed_gate(2.1, 2.0, 0.10, True) == "pass"


def test_floor_defaults_per_cache_mode():
    assert _resolve_floor(None, cold=True) == 1.2
    assert _resolve_floor(None, cold=False) == 2.0
    assert _resolve_floor(2.0, cold=True) == 2.0


def test_sweep_outlier_is_marked_in_the_report():
    p = _point(2, (5.0, 5.0, 5.0))
    p["outliers"] = 1
    assert "⚠ 1 outlier" in _sweep_table([p])


# ---- memory model fit ----------------------------------------------------------


def test_linear_fit_recovers_fixed_and_per_worker_cost():
    xs = [1, 2, 4, 8]
    a, b, r2 = linear_fit(xs, [12 + 106 * x for x in xs])
    assert round(a, 6) == 12
    assert round(b, 6) == 106
    assert r2 == 1.0


def test_linear_fit_single_x_does_not_divide_by_zero():
    a, b, _ = linear_fit([4, 4], [100, 110])
    assert b == 0.0
    assert a == 105


def test_suspended_flags_a_run_that_straddled_sleep():
    # Wall clock ran 20 min longer than the monotonic clock: the machine slept.
    assert suspended(1285.0, 85.0) is True


def test_suspended_ignores_clock_noise():
    assert suspended(85.3, 85.0) is False


def test_memory_sampling_without_psutil_exits(tmp_path, monkeypatch):
    # R60: without psutil a sampled run returned peak_tree_rss None and the
    # bench still exited 0, publishing a memory table with no tree totals.
    import procmem
    import pytest

    monkeypatch.setattr(procmem, "psutil", None)
    with pytest.raises(SystemExit, match="needs psutil"):
        procmem.run_measured([sys.executable, "-c", "pass"], tmp_path, sample=0.1)
    # Timing alone never needs it.
    assert procmem.run_measured([sys.executable, "-c", "pass"], tmp_path)["rc"] == 0


def test_bench_memory_without_psutil_exits_before_any_run(tmp_path, monkeypatch):
    # The memory phase runs after the spectrum and sweeps: the check must come
    # first, not hours in.
    import bench
    import procmem
    import pytest

    def ran(*a, **k):
        raise AssertionError("a timed run started")

    monkeypatch.setattr(procmem, "psutil", None)
    monkeypatch.setattr(bench, "bench_suite", ran)
    with pytest.raises(SystemExit, match="needs psutil"):
        _run_main(
            tmp_path, monkeypatch, ["--only", "fastapi", "--sweep", "", "--memory", "fastapi"]
        )


# ---- Suite command lines -------------------------------------------------------


def test_rstest_argv_workers_override_suite_policy(tmp_path):
    suite = Suite("x", {"rstest_args": ["-n", "4", "--collect", "lazy"]}, "w.whl", "rstest")
    argv = suite.rstest_argv(tmp_path / "s.json", workers=2)
    assert argv.count("-n") == 1
    assert argv[argv.index("-n") + 1] == "2"
    assert "--collect" in argv


def test_rstest_argv_default_keeps_suite_policy(tmp_path):
    suite = Suite("x", {"rstest_args": ["-n", "4"]}, "w.whl", "rstest")
    argv = suite.rstest_argv(tmp_path / "s.json")
    assert argv[argv.index("-n") + 1] == "4"


def test_run_pytest_passes_xdist_args_only_with_workers(tmp_path, monkeypatch):
    import types

    import run

    argvs = []

    def fake_sh(argv, cwd=None, env=None, timeout=None):
        argvs.append(argv)
        assert env is not None
        Path(env["RSTEST_RECORD"]).write_text('{"tests": {}, "collect_errors": []}')
        return types.SimpleNamespace(returncode=0, stdout="", stderr="")

    monkeypatch.setattr(run, "sh", fake_sh)
    monkeypatch.setattr(run, "WORK", tmp_path)
    suite = Suite("x", {}, "w.whl", "rstest")
    suite.dir = tmp_path
    suite.run_pytest(xdist_workers=8, xdist_args=["--dist", "worksteal"])
    suite.run_pytest()
    assert argvs[0][-4:] == ["-n", "8", "--dist", "worksteal"]
    assert "--dist" not in argvs[1] and "-n" not in argvs[1]


def test_run_rstest_keeps_output_next_to_snapshot(tmp_path, monkeypatch):
    # The snapshot records a `<session: X>` collect error by path only; its
    # traceback lives in the terminal summary, so that output must be kept.
    import types

    import run

    def fake_sh(argv, cwd=None, env=None, timeout=None):
        Path(argv[argv.index("--report-json") + 1]).write_text(
            '{"tests": {}, "collect_errors": ["<session: PytestWarning>"]}'
        )
        return types.SimpleNamespace(
            returncode=1, stdout="ERROR collecting <session: PytestWarning>\n", stderr="tb\n"
        )

    monkeypatch.setattr(run, "sh", fake_sh)
    suite = Suite("x", {}, "w.whl", "rstest")
    suite.dir = tmp_path
    snap, _ = suite.run_rstest()
    assert snap.with_suffix(".log").read_text() == (
        "ERROR collecting <session: PytestWarning>\ntb\n"
    )


def test_each_runner_gets_a_private_tmpdir_wiped_after(tmp_path, monkeypatch):
    # flask leaves a mode-000 dir in $TMPDIR/pytest-of-<user>; the NEXT session
    # to clean that shared root crashed exit 1 under `filterwarnings = error`.
    import os
    import types

    import run

    seen = []

    def fake_sh(argv, cwd=None, env=None, timeout=None):
        assert env is not None
        tmp = Path(env["TMPDIR"])
        seen.append(tmp)
        # A Hypothesis failure saved in the checkout's .hypothesis replayed in
        # every later run (dateutil): the database is per-invocation too.
        assert Path(env["HYPOTHESIS_STORAGE_DIRECTORY"]).parent == tmp
        (tmp / "pytest-of-u" / "my_dir").mkdir(parents=True)
        os.chmod(tmp / "pytest-of-u" / "my_dir", 0)
        snap = env.get("RSTEST_RECORD") or argv[argv.index("--report-json") + 1]
        Path(snap).write_text('{"tests": {}, "collect_errors": []}')
        return types.SimpleNamespace(returncode=0, stdout="", stderr="")

    monkeypatch.setattr(run, "sh", fake_sh)
    suite = Suite("x", {}, "w.whl", "rstest")
    suite.dir = tmp_path
    suite.run_pytest()
    suite.run_rstest()
    assert len(set(seen)) == 2 and os.environ.get("TMPDIR") not in {str(p) for p in seen}
    assert not any(p.exists() for p in seen)
    # anyio 2026-11-02: under macOS's long $TMPDIR the private root pushed its
    # AF_UNIX socket paths past 104 bytes.
    if os.path.isdir("/tmp"):
        assert all(str(p).startswith("/tmp/") for p in seen)


def test_parity_rstest_runs_on_a_fresh_cache_each_time(tmp_path, monkeypatch):
    # A reused .rstest_cache carried flake history and auto-quarantine state
    # from one parity run into the next, changing rstest's outcomes.
    import types

    import run

    seen = []

    def fake_sh(argv, cwd=None, env=None, timeout=None):
        assert env is not None
        cache = Path(env["RSTEST_CACHE"])
        seen.append(cache.exists() and any(cache.iterdir()))
        cache.mkdir(parents=True, exist_ok=True)
        (cache / "flakes.json").write_text("{}")
        Path(argv[argv.index("--report-json") + 1]).write_text(
            '{"tests": {}, "collect_errors": []}'
        )
        return types.SimpleNamespace(returncode=0, stdout="", stderr="")

    monkeypatch.setattr(run, "sh", fake_sh)
    suite = Suite("x", {}, "w.whl", "rstest")
    suite.dir = tmp_path
    suite.run_rstest()
    suite.run_rstest()
    assert seen == [False, False]
    # Wiped at the start, not the end: the last run stays for replay/explain.
    assert (tmp_path / "rstest_cache" / "flakes.json").exists()


def test_save_merges_rows_and_records_history(tmp_path, monkeypatch):
    # `--only flask` used to overwrite results.json with flask alone.
    import run

    monkeypatch.setattr(run, "RESULTS", tmp_path / "results.json")
    monkeypatch.setattr(run, "HISTORY", tmp_path / "history")
    order = ["rich", "flask", "click"]
    run.RESULTS.write_text(
        json.dumps(
            [{"suite": "rich", "score": 100.0}, {"suite": "flask", "score": 1.0, "error": "x"}]
        )
    )
    meta = {"id": "20261102T120000Z", "rstest_commit": "abc", "dirty": False}
    run._save(
        {"click": {"suite": "click", "score": 99.0}, "flask": {"suite": "flask", "score": 100.0}},
        order,
        meta,
    )
    rows = json.loads(run.RESULTS.read_text())
    assert [r["suite"] for r in rows] == order
    assert rows[0] == {"suite": "rich", "score": 100.0}  # untouched
    assert rows[1] == {"suite": "flask", "score": 100.0, "run": meta["id"]}  # replaced whole
    hist = json.loads((run.HISTORY / "20261102T120000Z.json").read_text())
    assert hist["run"] == meta
    assert [r["suite"] for r in hist["results"]] == ["click", "flask"]


def test_save_prepare_only_keeps_parity_and_skips_history(tmp_path, monkeypatch):
    import run

    monkeypatch.setattr(run, "RESULTS", tmp_path / "results.json")
    monkeypatch.setattr(run, "HISTORY", tmp_path / "history")
    run.RESULTS.write_text(json.dumps([{"suite": "flask", "score": 100.0}]))
    run._save(
        {"flask": {"suite": "flask", "prepared": True}}, ["flask"], {"id": "r1"}, history=False
    )
    assert json.loads(run.RESULTS.read_text()) == [
        {"suite": "flask", "score": 100.0, "prepared": True}
    ]
    assert not run.HISTORY.exists()


def test_expected_editables_follows_install_steps(tmp_path):
    def exp(cfg):
        s = Suite("x", cfg, "w.whl", "rstest")
        s.src = tmp_path
        return s.expected_editables()

    (tmp_path / "req.txt").write_text("pytest\n-e .[socks]\n")
    assert exp({"install": ["--group dev", "-e ."]}) == [tmp_path]
    assert exp({}) == [tmp_path]  # fallback attempts are all editable
    assert exp({"install": ["-r req.txt"]}) == [tmp_path]  # httpx
    assert exp({"install": ["-r requirements-dev.txt"]}) == []  # missing file: nothing known
    assert exp({"install": [". pytest"]}) == []
    assert exp({"mode": "mono", "projects": ["libs/a"]}) == [tmp_path / "libs/a"]
    assert exp({"mode": "pyargs", "package": "p"}) == []


def test_check_editables_fails_prepare_when_checkout_swapped(tmp_path, monkeypatch):
    # pluggy 2026-11-02: the pinned pytest's `pluggy>=1.5` replaced the 0.1.devN
    # checkout with PyPI 1.7.0, and the corpus silently tested the release.
    import pytest
    import run

    s = Suite("x", {"install": ["-e ."]}, "w.whl", "rstest")
    s.src = tmp_path
    monkeypatch.setattr(run, "_editable_dirs", lambda py, env=None: set())
    with pytest.raises(RuntimeError, match="replaced by a PyPI release"):
        s.check_editables()
    monkeypatch.setattr(run, "_editable_dirs", lambda py, env=None: {tmp_path.resolve()})
    s.check_editables()


def test_editable_dirs_reads_pep610_direct_url(tmp_path):
    import os
    import sys

    import run

    site = tmp_path / "site"
    for name, editable in (("ed", True), ("plain", False)):
        info = site / f"{name}-1.0.dist-info"
        info.mkdir(parents=True)
        (info / "METADATA").write_text(f"Name: {name}\nVersion: 1.0\n")
        url = (tmp_path / name).as_uri()
        (info / "direct_url.json").write_text(
            json.dumps({"url": url, "dir_info": {"editable": editable}})
        )
    env = dict(os.environ, PYTHONPATH=str(site))
    assert (tmp_path / "ed").resolve() in run._editable_dirs(sys.executable, env)
    assert (tmp_path / "plain").resolve() not in run._editable_dirs(sys.executable, env)


def test_own_rootdir_stops_config_lookup_at_the_suite(tmp_path):
    # pandas/scikit-learn/... had no pytest config, so pytest climbed into the
    # rstest repo: its pyproject became their config and its root their shared
    # .rstest_cache (170 MB, +1.5s a run).
    def suite(files, mode="git"):
        s = Suite("x", {"mode": mode, "package": "p"}, "w.whl", "rstest")
        s.dir = tmp_path / f"case{len(list(tmp_path.iterdir()))}"
        s.src = s.dir / "src"
        s.src.mkdir(parents=True)
        for rel, text in files.items():
            (s.dir / rel).write_text(text)
        s.own_rootdir()
        return Path(s.cwd()) / "pytest.ini"

    assert suite({}).read_text().endswith("[pytest]\n")  # config-less: pinned
    assert suite({}, mode="pyargs").exists()  # runs from the suite dir
    assert suite({"src/pyproject.toml": "[project]\nname = 'x'\n"}).exists()  # no pytest table
    assert not suite({"src/pyproject.toml": "[tool.pytest.ini_options]\n"}).exists()
    assert not suite({"src/tox.ini": "[pytest]\n"}).exists()
    assert not suite({"src/setup.cfg": "[tool:pytest]\n"}).exists()
    assert not suite({"src/pytest.toml": "[pytest]\n"}).exists()  # pytest 9
    assert not suite({"pytest.ini": "[pytest]\n"}).exists()  # parent, inside the suite


def test_dateutil_install_steps_keep_editable_checkout(monkeypatch):
    # A tagless shallow clone versions as 0.1.devN under setuptools_scm, so
    # freezegun's `python-dateutil>=2.7` swapped the editable checkout for PyPI's
    # newest (3.0.0 broke collection). Every install step must carry a real
    # pretend version that satisfies that floor.
    import types

    import run
    import tomllib

    envs = []

    def fake_sh(argv, cwd=None, env=None, timeout=None):
        envs.append(env)
        return types.SimpleNamespace(returncode=0, stdout="", stderr="")

    monkeypatch.setattr(run, "sh", fake_sh)
    cfg = tomllib.loads((Path(__file__).parent / "suites.toml").read_text())["python-dateutil"]
    suite = Suite("python-dateutil", cfg, "w.whl", "rstest")
    for step in cfg["install"]:
        suite.pip(*step.split())
    assert len(envs) == len(cfg["install"])
    for env in envs:
        major, minor = map(int, env["SETUPTOOLS_SCM_PRETEND_VERSION"].split(".")[:2])
        assert (major, minor) >= (2, 7)


# ---- main(): what a result file records, and how each point is run -----------


def _fake_python(tmp_path):
    """A venv-shaped `bin/python` that forwards to this interpreter."""
    py = tmp_path / "venv" / "bin" / "python"
    py.parent.mkdir(parents=True)
    py.write_text(f'#!/bin/sh\nexec "{sys.executable}" "$@"\n')
    py.chmod(0o755)
    return py


def _run_main(tmp_path, monkeypatch, argv, runtime=None):
    """Run bench.main() offline against a fake suite; returns (bench.json, calls).

    The fake venv forwards to this interpreter, which needn't have rstest
    installed, so the venv gate is off unless `runtime` stands in for the probe.
    """
    import bench

    if runtime is None:
        monkeypatch.setattr(bench, "_venv_problem", lambda rt: None)
    else:
        monkeypatch.setattr(bench, "_suite_runtime", lambda s: runtime)

    _fake_python(tmp_path)
    snap = _write_snap(tmp_path / "snap.json", {"t.py::a": {"call": "passed"}})
    calls = []

    class FakeSuite:
        def __init__(self, name, cfg, wheel, rstest_bin):
            self.name, self.cfg, self.venv, self.dir = name, cfg, tmp_path / "venv", tmp_path

        def cwd(self):
            return tmp_path

        def run_pytest(self, xdist_workers=None, xdist_args=()):
            calls.append(("pytest", xdist_workers, tuple(xdist_args)))
            return snap, 1.0

        def run_rstest(self, workers=None, fresh_cache=True):
            # bench's warm runs need the durations cache kept across repeats.
            assert fresh_cache is False
            calls.append(("rstest", workers, ()))
            return snap, 0.5

    out = tmp_path / "bench.json"
    monkeypatch.setattr(bench, "Suite", FakeSuite)
    monkeypatch.setattr(bench, "BENCH", out)
    monkeypatch.setattr(bench, "_has_xdist", lambda s: True)
    monkeypatch.setattr(bench, "XDIST_ARGS", [], raising=False)
    monkeypatch.delenv("GITHUB_STEP_SUMMARY", raising=False)
    monkeypatch.setattr(sys, "argv", ["bench.py", "--rstest", sys.executable, *argv])
    bench.main()
    return json.loads(out.read_text()), calls


def test_result_records_interpreter_and_runner_versions(tmp_path, monkeypatch):
    # The published Environment table states Python / pytest / pytest-xdist
    # versions: they must come from the result file, not from memory.
    import importlib.metadata
    import platform

    doc, _ = _run_main(tmp_path, monkeypatch, ["--only", "fastapi", "--sweep", ""])
    env = doc["environment"]
    assert env["bench_python"] == platform.python_version()
    assert env["platform"] == platform.platform()
    assert env["xdist_dist"] == "load (xdist default)"
    rt = env["suite_runtimes"]["fastapi"]
    assert rt["python"] == platform.python_version()
    assert rt["pytest"] == importlib.metadata.version("pytest")
    assert "pytest_xdist" in rt
    assert "rstest_worker" in rt


def test_xdist_dist_mode_reaches_every_xdist_run(tmp_path, monkeypatch):
    doc, calls = _run_main(
        tmp_path,
        monkeypatch,
        [
            *("--only", "fastapi", "--sweep", "fastapi", "--sweep-workers", "8", "--xdist"),
            *("--xdist-dist", "worksteal", "--repeat", "2", "--warmup", "0"),
        ],
    )
    xdist = [c for c in calls if c[0] == "pytest" and c[1] is not None]
    assert xdist and all(c == ("pytest", 8, ("--dist", "worksteal")) for c in xdist)
    assert doc["environment"]["xdist_dist"] == "worksteal"


def test_spectrum_points_get_the_warmup_run(tmp_path, monkeypatch):
    # Methodology: every point gets --warmup untimed runs before its timed ones,
    # the spectrum's serial pytest baseline and rstest row included.
    _, calls = _run_main(
        tmp_path,
        monkeypatch,
        ["--only", "fastapi", "--sweep", "", "--repeat", "2", "--warmup", "1"],
    )
    assert [c[0] for c in calls].count("pytest") == 3
    assert [c[0] for c in calls].count("rstest") == 3


def test_sweep_points_record_raw_walls(tmp_path, monkeypatch):
    doc, _ = _run_main(
        tmp_path,
        monkeypatch,
        ["--only", "fastapi", "--sweep", "fastapi", "--sweep-workers", "2", "--repeat", "3"],
    )
    point = doc["sweeps"][0]["points"][0]
    assert point["walls"] == [0.5, 0.5, 0.5]
    assert point["outliers"] == 0
    assert doc["spectrum"][0]["pytest_walls"] == [1.0, 1.0, 1.0]


def test_speed_below_floor_within_tolerance_warns_not_fails(tmp_path, monkeypatch, capsys):
    # Fake suite: pytest 1.0s, rstest 0.5s -> 2.0x. Floor 2.1 is under 10% away.
    _run_main(
        tmp_path,
        monkeypatch,
        [*("--only", "fastapi", "--sweep", "fastapi", "--sweep-workers", "2"), "--floor", "2.1"],
    )
    assert "::warning title=speed below floor::" in capsys.readouterr().out


def test_speed_far_below_floor_fails(tmp_path, monkeypatch):
    with pytest.raises(SystemExit) as e:
        _run_main(
            tmp_path,
            monkeypatch,
            [*("--only", "fastapi", "--sweep", "fastapi", "--sweep-workers", "2"), "--floor", "3"],
        )
    assert e.value.code == 1


def test_cold_run_gates_on_the_cold_floor(tmp_path, monkeypatch, capsys):
    # 2.0x passes the 1.2x cold floor with no warning; warm it sits at the floor.
    _run_main(
        tmp_path,
        monkeypatch,
        ["--only", "fastapi", "--sweep", "fastapi", "--sweep-workers", "2", "--cold"],
    )
    out = capsys.readouterr().out
    assert "(floor 1.2x)" in out
    assert "speed below floor" not in out


if __name__ == "__main__":  # allow `python corpus/test_bench.py` without pytest
    import pytest

    raise SystemExit(pytest.main([__file__, "-q"]))


# ---- R59 / R58: half-prepared venvs must never be measured -------------------


def test_suite_makes_wheel_and_driver_paths_absolute(tmp_path, monkeypatch):
    # Installs and rstest runs use the suite dir as cwd, so a path relative to
    # the caller's cwd would resolve against the wrong directory (R59: the weekly
    # CI bench passed `--wheel target/wheels/...` and never prepared a suite).
    import types

    import run

    monkeypatch.chdir(tmp_path)
    argvs = []

    def fake_sh(argv, cwd=None, env=None, timeout=None):
        argvs.append(argv)
        return types.SimpleNamespace(returncode=0, stdout="", stderr="")

    monkeypatch.setattr(run, "sh", fake_sh)
    suite = Suite("s", {}, "target/wheels/w.whl", "target/release/rstest")
    suite.pip(run.PYTEST_PIN, suite.wheel)
    assert argvs[-1][-1] == str(tmp_path / "target" / "wheels" / "w.whl")
    assert suite.rstest_argv(tmp_path / "snap.json")[0] == str(
        tmp_path / "target" / "release" / "rstest"
    )
    assert Suite("s", {}, "w.whl", "rstest").rstest_bin == "rstest"  # PATH lookup kept
    assert Suite("s", {}, "", "rstest").wheel == ""  # bench: no wheel built


def _run_prepare_only(tmp_path, monkeypatch, fail):
    import run

    def fetch(self, lock):
        if fail:
            raise RuntimeError("install failed")

    monkeypatch.setattr(run.Suite, "fetch", fetch)
    monkeypatch.setattr(run.Suite, "install", lambda self: None)
    monkeypatch.setattr(run, "_record_plugins", lambda suite, res: None)
    monkeypatch.setattr(run, "LOCK", tmp_path / "lock.json")
    monkeypatch.setattr(run, "RESULTS", tmp_path / "results.json")
    monkeypatch.setattr(run, "HISTORY", tmp_path / "history")
    argv = ["run.py", "--prepare-only", "--only", "flask,click", "--wheel", "w.whl"]
    monkeypatch.setattr(sys, "argv", argv)
    run.main()


def test_prepare_only_exits_nonzero_when_a_suite_fails(tmp_path, monkeypatch):
    # R58: a failed prepare exited 0, so `run.py --prepare-only && bench.py`
    # went on to measure whatever the venvs held.
    with pytest.raises(SystemExit) as exc:
        _run_prepare_only(tmp_path, monkeypatch, fail=True)
    assert "prepare failed for: click, flask" in str(exc.value)


def test_prepare_only_returns_when_every_suite_prepares(tmp_path, monkeypatch):
    _run_prepare_only(tmp_path, monkeypatch, fail=False)


def test_venv_problem_names_a_half_prepared_venv():
    from bench import _venv_problem

    ok = {"pytest": "9.2.0", "rstest_worker": "0.12.0"}
    assert _venv_problem(ok) is None
    assert "rstest is not installed" in _venv_problem({**ok, "rstest_worker": None})
    assert "pytest is 8.4.1" in _venv_problem({**ok, "pytest": "8.4.1"})
    assert "probe failed" in _venv_problem({"error": "boom"})


def test_bench_refuses_a_venv_without_rstest_before_any_run(tmp_path, monkeypatch):
    # What the weekly CI bench measured for two months: suite deps installed,
    # rstest missing, pytest unpinned. No timed run may start.
    half = {"python": "3.13", "pytest": "8.4.1", "pytest_xdist": None, "rstest_worker": None}
    with pytest.raises(SystemExit) as exc:
        _run_main(tmp_path, monkeypatch, ["--only", "fastapi", "--sweep", ""], runtime=half)
    assert "fastapi: rstest is not installed" in str(exc.value)
    assert not (tmp_path / "bench.json").exists()


def test_ci_bench_example_is_its_own_rootdir():
    # examples/ci-bench/measure.py drops <example>/.rstest_cache for its cold
    # runs. With no config of its own the rootdir was the repo, the cache lived
    # in the repo root, and "cold" and "warm" measured the same thing.
    example = Path(__file__).resolve().parent.parent / "examples" / "ci-bench"
    out = subprocess.run(
        [sys.executable, "-m", "pytest", "--collect-only", "-p", "no:cacheprovider"],
        cwd=example,
        capture_output=True,
        text=True,
    ).stdout
    assert f"rootdir: {example}\n" in out, out[:500]


# fork_ab.py: the Linux fork-pool A/B verdicts (paired ratios, order-statistic
# interval, noise control) and its CI hooks.
import fork_ab  # noqa: E402


def test_fork_ab_paired_ratios_pair_by_repeat():
    assert fork_ab._paired_ratios({"plain": [2, 4], "app": [1, 2]}, "plain", "app") == [0.5, 0.5]


def test_fork_ab_median_ci_uses_order_statistics():
    xs = [10, 1, 9, 2, 8, 3, 7, 4, 6, 5]
    # n=10: 2nd and 9th sorted values cover the median with 97.9%.
    assert fork_ab._median_ci(xs) == (5.5, 2, 9)
    # n=5 reaches only 93.75%: no interval.
    assert fork_ab._median_ci([1, 2, 3, 4, 5]) is None


def test_fork_ab_verdicts():
    assert fork_ab._verdict((0.9, 0.85, 0.95)) == "faster"
    assert fork_ab._verdict((1.1, 1.05, 1.2)) == "slower"
    assert fork_ab._verdict((1.0, 0.95, 1.05)) == "tie"
    assert fork_ab._verdict(None) == "too few repeats"


def _ab_row(app, plain2, unsettled=()):
    plain = [10.0] * 10
    return {
        "suite": "s",
        "workers": "auto",
        "walls": {"plain": plain, "app": app, "plain2": plain2},
        "app_converged": {"runs": 2, "unsettled_notes": list(unsettled)},
    }


def test_fork_ab_noisy_control_withholds_the_verdict():
    arms = ["plain", "app", "plain2"]
    quiet = _ab_row([9.0] * 10, [10.0] * 10)
    assert fork_ab._ratios(quiet, arms)["app"]["verdict"] == "faster"
    assert fork_ab._ratios(quiet, arms)["plain2"]["verdict"] == "tie"
    noisy = _ab_row([9.0] * 10, [11.0] * 10)
    assert fork_ab._ratios(noisy, arms)["app"]["verdict"] == "runner noisy, no verdict"
    unsettled = _ab_row([9.0] * 10, [10.0] * 10, unsettled=["--fork-pool=app: x"])
    assert fork_ab._ratios(unsettled, arms)["app"]["verdict"] == "template unsettled, no verdict"


def test_fork_ab_parity_below_control_warns():
    row = {
        "suite": "s",
        "workers": "4",
        "worst_parity": {"app": {"score": 99.0}, "plain2": {"score": 100.0}},
    }
    (w,) = fork_ab._parity_warnings(row, ["plain", "app", "plain2"])
    assert "app parity 99.0%" in w
    row["worst_parity"]["plain2"]["score"] = 99.0
    assert fork_ab._parity_warnings(row, ["plain", "app", "plain2"]) == []


def _fork_ab_main(tmp_path, monkeypatch, argv, rows):
    monkeypatch.setattr(sys, "argv", ["fork_ab.py", "--out", str(tmp_path / "ab.json"), *argv])
    monkeypatch.setattr(fork_ab, "_machine", lambda _: {"platform": "Linux-x", "cpu": "cpu"})
    it = iter(rows)
    monkeypatch.setattr(fork_ab, "_point", lambda *a: next(it))
    return fork_ab.main()


def test_fork_ab_writes_the_job_summary(tmp_path, monkeypatch):
    summary = tmp_path / "summary.md"
    monkeypatch.setenv("GITHUB_STEP_SUMMARY", str(summary))
    row = _ab_row([9.0] * 10, [10.0] * 10)
    row["ratios"] = fork_ab._ratios(row, ["plain", "app", "plain2"])
    row["worst_parity"] = {
        a: {"score": 100.0, "differ": 0, "missing": 0} for a in ("app", "plain2")
    }
    rc = _fork_ab_main(
        tmp_path, monkeypatch, ["--only", "typer", "--arms", "plain,app,plain2"], [row]
    )
    assert rc == 0
    text = summary.read_text()
    assert "fork-pool A/B (Linux-x, cpu)" in text
    assert "| s | auto |" in text and "faster" in text
    assert json.loads((tmp_path / "ab.json").read_text())["machine"]["platform"] == "Linux-x"


def test_fork_ab_fails_only_when_every_row_errors(tmp_path, monkeypatch):
    def boom(*a):
        raise RuntimeError("no snapshot")

    monkeypatch.setattr(fork_ab, "_point", boom)
    monkeypatch.setattr(
        sys, "argv", ["fork_ab.py", "--out", str(tmp_path / "ab.json"), "--only", "typer"]
    )
    monkeypatch.setattr(fork_ab, "_machine", lambda _: {"platform": "p", "cpu": "c"})
    assert fork_ab.main() == 1


def test_fork_ab_memory_refused_off_macos(monkeypatch):
    monkeypatch.setattr(sys, "platform", "linux")
    monkeypatch.setattr(sys, "argv", ["fork_ab.py", "--only", "typer", "--memory"])
    with pytest.raises(SystemExit, match="macOS only"):
        fork_ab.main()
