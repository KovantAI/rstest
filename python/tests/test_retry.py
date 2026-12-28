"""Flaky-mark budgets, single-session flaky reruns, and the -x / --maxfail
exemptions (quarantine, retryable attempts)."""

from __future__ import annotations

import uuid
from types import SimpleNamespace

import pytest
from rstest_worker._internal import retry, runner_pytest
from rstest_worker._internal.retry import (
    FlakyReruns,
    MaxfailExemptions,
    PoolMarkReruns,
    flaky_reruns,
)


def _item(*args, **kwargs):
    mark = SimpleNamespace(args=args, kwargs=kwargs)
    return SimpleNamespace(
        get_closest_marker=lambda name: mark if name == "flaky" else None,
        keywords={"flaky"},
        config=SimpleNamespace(),
        obj=lambda: None,
    )


def test_flaky_reruns_without_mark_is_zero():
    item = SimpleNamespace(get_closest_marker=lambda name: None, keywords=())
    assert flaky_reruns(item) == 0


@pytest.mark.parametrize(
    ("args", "kwargs", "expected"),
    [
        ((), {}, 1),
        ((3,), {}, 3),
        ((), {"reruns": 2}, 2),
        ((5,), {"reruns": 2}, 2),
        ((), {"reruns": 0}, 0),
        ((), {"reruns": "x"}, 0),
        ((), {"reruns": 2, "condition": False}, 0),
        ((), {"reruns": 2, "condition": True}, 2),
        ((), {"reruns": 2, "condition": "sys.platform == 'no-such-os'"}, 0),
        ((), {"reruns": 2, "condition": "os.sep in ('/', '\\\\')"}, 2),
        # Unevaluable condition: rstest keeps the reruns.
        ((), {"reruns": 2, "condition": "undefined_name"}, 2),
    ],
)
def test_flaky_reruns_reads_the_mark_like_rerunfailures(args, kwargs, expected):
    assert flaky_reruns(_item(*args, **kwargs)) == expected


def _session(tmp_path, monkeypatch, source, *args, plugins, quarantine=None, auto=None):
    """Run a real in-process session over one test file; returns
    (exit status, outcomes by (nodeid, when)). `auto`: (test function names,
    cap percent) for the auto-quarantine set."""
    if quarantine is not None:
        monkeypatch.setenv("RSTEST_QUARANTINE", quarantine)
    else:
        monkeypatch.delenv("RSTEST_QUARANTINE", raising=False)
    name = f"test_retry_{uuid.uuid4().hex[:8]}.py"
    if auto is not None:
        funcs, max_pct = auto
        monkeypatch.setenv("RSTEST_AUTO_QUARANTINE", "\n".join(f"{name}::{f}" for f in funcs))
        monkeypatch.setenv("RSTEST_AUTO_QUARANTINE_MAX", str(max_pct))
    else:
        monkeypatch.delenv("RSTEST_AUTO_QUARANTINE", raising=False)
        monkeypatch.delenv("RSTEST_AUTO_QUARANTINE_MAX", raising=False)
    (tmp_path / name).write_text(source)
    seen: list[tuple[str, str, str]] = []

    class Recorder:
        def pytest_runtest_logreport(self, report):
            seen.append((report.nodeid.split("::", 1)[1], report.when, report.outcome))

    # Pin the rootdir: nodeids are matched as `<file>::<test>`, but when cwd and
    # TMPDIR share a parent (fermut's sandbox) pytest would root there instead.
    status = runner_pytest._pytest_main(
        [
            str(tmp_path / name),
            "--rootdir",
            str(tmp_path),
            "-q",
            "-p",
            "no:cacheprovider",
            "-p",
            "no:randomly",
            *args,
        ],
        plugins=[*plugins(), Recorder()],
    )
    return int(status), seen


FLAKY_SRC = (
    "import pytest\n"
    "_n = {'a': 0}\n"
    "@pytest.mark.flaky(reruns=2)\n"
    "def test_recovers():\n"
    "    _n['a'] += 1\n"
    "    assert _n['a'] >= 3\n"
    "@pytest.mark.flaky(1)\n"
    "def test_always():\n"
    "    assert False\n"
    "def test_ok():\n"
    "    pass\n"
)


def test_session_reruns_flaky_marks(tmp_path, monkeypatch):
    status, seen = _session(tmp_path, monkeypatch, FLAKY_SRC, plugins=lambda: [FlakyReruns()])
    calls = [(n, o) for n, w, o in seen if w == "call"]
    assert calls == [
        ("test_recovers", "rerun"),
        ("test_recovers", "rerun"),
        ("test_recovers", "passed"),
        ("test_always", "rerun"),
        ("test_always", "failed"),
        ("test_ok", "passed"),
    ]
    assert status == 1  # test_always exhausted its budget


def test_rerun_attempts_do_not_trip_x(tmp_path, monkeypatch):
    # The first failed attempt is a `rerun`, not a failure: -x waits for the
    # last attempt, so test_recovers passes and test_always stops the run.
    status, seen = _session(tmp_path, monkeypatch, FLAKY_SRC, "-x", plugins=lambda: [FlakyReruns()])
    calls = [(n, o) for n, w, o in seen if w == "call"]
    assert ("test_recovers", "passed") in calls
    assert ("test_always", "failed") in calls
    assert ("test_ok", "passed") not in calls
    assert status == 1


def test_rerun_redoes_a_failed_module_setup(tmp_path, monkeypatch):
    src = (
        "import pytest\n"
        "_n = {'a': 0}\n"
        "@pytest.fixture(scope='module')\n"
        "def res():\n"
        "    _n['a'] += 1\n"
        "    assert _n['a'] >= 2, 'first setup fails'\n"
        "    return _n['a']\n"
        "@pytest.mark.flaky(reruns=1)\n"
        "def test_uses(res):\n"
        "    assert res == 2\n"
    )
    status, seen = _session(tmp_path, monkeypatch, src, plugins=lambda: [FlakyReruns()])
    assert ("test_uses", "setup", "rerun") in seen
    assert ("test_uses", "call", "passed") in seen
    assert status == 0


QUAR_SRC = (
    "def test_a_quarantined():\n    assert False\n"
    "def test_b_ok():\n    pass\n"
    "def test_c_real():\n    assert False\n"
    "def test_d_ok():\n    pass\n"
)


def test_quarantined_failure_does_not_trip_x(tmp_path, monkeypatch):
    status, seen = _session(
        tmp_path,
        monkeypatch,
        QUAR_SRC,
        "-x",
        plugins=lambda: [MaxfailExemptions(pool=False)],
        quarantine=r"^.*::test_a_quarantined$",
    )
    calls = [(n, o) for n, w, o in seen if w == "call"]
    assert calls == [
        ("test_a_quarantined", "failed"),
        ("test_b_ok", "passed"),
        ("test_c_real", "failed"),
    ]
    assert status == 1


def test_quarantine_exemption_keeps_maxfail_exact(tmp_path, monkeypatch):
    # --maxfail=2 with one quarantined failure: the run goes on to the second
    # real failure instead of stopping at the first.
    src = QUAR_SRC + "def test_e_real():\n    assert False\ndef test_f_ok():\n    pass\n"
    status, seen = _session(
        tmp_path,
        monkeypatch,
        src,
        "--maxfail=2",
        plugins=lambda: [MaxfailExemptions(pool=False)],
        quarantine=r"^.*::test_a_quarantined$",
    )
    calls = [n for n, w, _ in seen if w == "call"]
    assert calls[-1] == "test_e_real"
    assert status == 1


AUTO_SRC = (
    "def test_a_flap():\n    assert False\n"
    "def test_b_ok():\n    pass\n"
    "def test_c_flap():\n    assert False\n"
    "def test_d_ok():\n    pass\n"
)


def test_auto_quarantined_failures_under_the_cap_do_not_trip_x(tmp_path, monkeypatch):
    # 50% of 4 tests: a cap of 2, both auto failures stay quarantined.
    _, seen = _session(
        tmp_path,
        monkeypatch,
        AUTO_SRC,
        "-x",
        plugins=lambda: [MaxfailExemptions(pool=False)],
        auto=(["test_a_flap", "test_c_flap"], 50),
    )
    calls = [n for n, w, _ in seen if w == "call"]
    assert calls == ["test_a_flap", "test_b_ok", "test_c_flap", "test_d_ok"]


@pytest.mark.parametrize(
    ("flaps", "max_pct", "last"),
    [
        # The cap is at least one test: test_a is held, the real test_c trips -x.
        (["test_a_flap"], 0, "test_c_flap"),
        # 30% of 4 rounds up to 2: both held, the session runs to the end.
        (["test_a_flap", "test_c_flap"], 30, "test_d_ok"),
    ],
)
def test_auto_quarantine_cap_rounds_up_and_floors_at_one(
    tmp_path, monkeypatch, flaps, max_pct, last
):
    _, seen = _session(
        tmp_path,
        monkeypatch,
        AUTO_SRC,
        "-x",
        plugins=lambda: [MaxfailExemptions(pool=False)],
        auto=(flaps, max_pct),
    )
    calls = [n for n, w, _ in seen if w == "call"]
    assert calls[-1] == last


def test_auto_quarantined_failures_over_the_cap_trip_x(tmp_path, monkeypatch):
    # 10% of 4 tests: a cap of 1. The second auto failure is over it, so the
    # post-run demotion quarantines neither and -x stops right there.
    status, seen = _session(
        tmp_path,
        monkeypatch,
        AUTO_SRC,
        "-x",
        plugins=lambda: [MaxfailExemptions(pool=False)],
        auto=(["test_a_flap", "test_c_flap"], 10),
    )
    calls = [n for n, w, _ in seen if w == "call"]
    assert calls == ["test_a_flap", "test_b_ok", "test_c_flap"]
    assert status == 1


def test_held_auto_failures_count_toward_maxfail_past_the_cap(tmp_path, monkeypatch):
    # --maxfail=2, cap 1: crossing the cap puts the held failure back, so the
    # count is 2 at test_c and the run stops there, not at a later failure.
    src = AUTO_SRC + "def test_e_real():\n    assert False\n"
    status, seen = _session(
        tmp_path,
        monkeypatch,
        src,
        "--maxfail=2",
        plugins=lambda: [MaxfailExemptions(pool=False)],
        auto=(["test_a_flap", "test_c_flap"], 10),
    )
    calls = [n for n, w, _ in seen if w == "call"]
    assert calls[-1] == "test_c_flap"
    assert status == 1


def test_pool_never_counts_auto_quarantined_failures(tmp_path, monkeypatch):
    # Cap 1 of 4 tests, two auto failures: a single session would stop, but a
    # pool worker leaves the cap to the orchestrator and runs on.
    monkeypatch.delenv("RSTEST_RERUNS", raising=False)
    _, seen = _session(
        tmp_path,
        monkeypatch,
        AUTO_SRC,
        "-x",
        plugins=lambda: [MaxfailExemptions(pool=True)],
        auto=(["test_a_flap", "test_c_flap"], 10),
    )
    calls = [n for n, w, _ in seen if w == "call"]
    assert calls == ["test_a_flap", "test_b_ok", "test_c_flap", "test_d_ok"]


def test_without_maxfail_the_count_is_untouched(tmp_path, monkeypatch):
    # No -x: the quarantined failure still counts in pytest's own exit status
    # (rstest demotes it after the run).
    status, _ = _session(
        tmp_path,
        monkeypatch,
        "def test_a_quarantined():\n    assert False\n",
        plugins=lambda: [MaxfailExemptions(pool=False)],
        quarantine=r"^.*::test_a_quarantined$",
    )
    assert status == 1


def test_pool_exempts_retryable_attempts(tmp_path, monkeypatch):
    # In a pool worker the orchestrator owns retries: with --reruns in play
    # no failed attempt may stop the worker's own session.
    monkeypatch.setenv("RSTEST_RERUNS", "1")
    status, seen = _session(
        tmp_path, monkeypatch, QUAR_SRC, "-x", plugins=lambda: [MaxfailExemptions(pool=True)]
    )
    assert [n for n, w, _ in seen if w == "call"][-1] == "test_d_ok"
    assert status == 0


def test_pool_exempts_flaky_marked_attempts_only(tmp_path, monkeypatch):
    monkeypatch.delenv("RSTEST_RERUNS", raising=False)
    src = (
        "import pytest\n"
        "@pytest.mark.flaky(reruns=1)\n"
        "def test_a_marked():\n    assert False\n"
        "def test_b_ok():\n    pass\n"
        "def test_c_real():\n    assert False\n"
        "def test_d_ok():\n    pass\n"
    )
    status, seen = _session(
        tmp_path, monkeypatch, src, "-x", plugins=lambda: [MaxfailExemptions(pool=True)]
    )
    assert [n for n, w, _ in seen if w == "call"][-1] == "test_c_real"
    assert status == 1


def test_exemptions_inactive_without_pool_or_quarantine(monkeypatch):
    monkeypatch.delenv("RSTEST_QUARANTINE", raising=False)
    assert not MaxfailExemptions(pool=False).active()
    assert MaxfailExemptions(pool=True).active()
    monkeypatch.setenv("RSTEST_QUARANTINE", "^a$\n(unclosed\n")
    exemptions = MaxfailExemptions(pool=False)
    assert exemptions.active()
    assert len(exemptions._quarantine) == 1  # the bad pattern is skipped


def test_flaky_reruns_steps_aside_for_rerunfailures():
    plugin = FlakyReruns()
    unregistered = []
    manager = SimpleNamespace(
        hasplugin=lambda name: name == "rerunfailures",
        unregister=unregistered.append,
    )
    plugin.pytest_configure(SimpleNamespace(pluginmanager=manager))
    assert unregistered == [plugin]


def test_rerun_teststatus():
    plugin = FlakyReruns()
    assert plugin.pytest_report_teststatus(SimpleNamespace(outcome="rerun"))[1] == "R"
    assert plugin.pytest_report_teststatus(SimpleNamespace(outcome="passed")) is None


# The mark's only_rerun / rerun_except / reruns_delay, as rerunfailures reads
# them: filters match `Type: message` of each exception in the chain, or an
# exception class by isinstance.
FILTER_SRC = (
    "import pytest\n"
    "@pytest.mark.flaky(reruns=2, only_rerun=['ValueError'])\n"
    "def test_a_only_nomatch():\n    assert False\n"
    "@pytest.mark.flaky(reruns=2, only_rerun='ValueError')\n"
    "def test_b_only_match():\n    raise ValueError('boom')\n"
    "@pytest.mark.flaky(reruns=2, rerun_except=['AssertionError'])\n"
    "def test_c_except_match():\n    assert False\n"
    "@pytest.mark.flaky(reruns=2, only_rerun=ConnectionError)\n"
    "def test_d_only_class():\n    raise ConnectionResetError('reset')\n"
    "@pytest.mark.flaky(reruns=2, only_rerun=['KeyError'])\n"
    "def test_e_only_chained():\n"
    "    try:\n        {}['k']\n"
    "    except KeyError as e:\n        raise RuntimeError('wrapped') from e\n"
    "@pytest.mark.flaky(reruns=2, only_rerun='Runtime', rerun_except='wrapped')\n"
    "def test_f_both():\n    raise RuntimeError('wrapped')\n"
)

# Call attempts per test under FILTER_SRC, as pytest-rerunfailures 16.7 runs them.
FILTER_ATTEMPTS = {
    "test_a_only_nomatch": 1,
    "test_b_only_match": 3,
    "test_c_except_match": 1,
    "test_d_only_class": 3,
    "test_e_only_chained": 3,
    "test_f_both": 1,
}


def test_session_honors_the_marks_rerun_filters(tmp_path, monkeypatch):
    _, seen = _session(tmp_path, monkeypatch, FILTER_SRC, plugins=lambda: [FlakyReruns()])
    attempts: dict[str, int] = {}
    for n, w, _ in seen:
        if w == "call":
            attempts[n] = attempts.get(n, 0) + 1
    assert attempts == FILTER_ATTEMPTS


def test_pool_tags_failures_the_mark_rules_out(tmp_path, monkeypatch):
    tagged: dict[str, bool] = {}

    class Tags:
        def pytest_runtest_logreport(self, report):
            if report.when == "call":
                tagged[report.nodeid.split("::", 1)[1]] = getattr(report, "_rstest_no_rerun", False)

    _session(tmp_path, monkeypatch, FILTER_SRC, plugins=lambda: [PoolMarkReruns(), Tags()])
    # Ruled out exactly where rerunfailures runs the test once.
    assert tagged == {n: count == 1 for n, count in FILTER_ATTEMPTS.items()}


DELAY_SRC = (
    "import pytest\n"
    "@pytest.mark.flaky(reruns=1, reruns_delay=2.5)\n"
    "def test_a_delayed():\n    assert False\n"
    "@pytest.mark.flaky(reruns=1, reruns_delay=2.5, only_rerun='ValueError')\n"
    "def test_b_ruled_out():\n    assert False\n"
    "@pytest.mark.flaky(reruns=1, reruns_delay=2.5)\n"
    "def test_c_passes():\n    pass\n"
)


def test_reruns_delay_waits_before_a_rerun_only(tmp_path, monkeypatch):
    slept: list[float] = []
    monkeypatch.setattr(retry.time, "sleep", slept.append)
    monkeypatch.delenv("RSTEST_RERUNS", raising=False)
    # Single session: once, before test_a's one rerun.
    _session(tmp_path, monkeypatch, DELAY_SRC, plugins=lambda: [FlakyReruns()])
    assert slept == [2.5]
    # Pool: after each failed attempt the orchestrator may retry (it owns the
    # budget); never after a pass or a ruled-out failure.
    slept.clear()
    _session(tmp_path, monkeypatch, DELAY_SRC, plugins=lambda: [PoolMarkReruns()])
    assert slept == [2.5]


def _raised(fn):
    try:
        fn()
    except BaseException:
        return pytest.ExceptionInfo.from_current()
    raise AssertionError("did not raise")


def _implicitly_chained():
    try:
        {}["k"]
    except KeyError:
        raise RuntimeError("while handling")  # noqa: B904 - implicit __context__


def test_matches_follows_implicit_context_only_when_asked():
    excinfo = _raised(_implicitly_chained)
    # only_rerun follows `During handling ...` context, rerun_except does not.
    assert retry._matches(["KeyError"], excinfo, follow_context=True) is True
    assert retry._matches(["KeyError"], excinfo, follow_context=False) is False
    assert retry._matches(["RuntimeError: while"], excinfo, follow_context=False) is True


def test_matches_suppressed_context_is_not_followed():
    def suppressed():
        try:
            {}["k"]
        except KeyError:
            raise RuntimeError("clean") from None

    assert retry._matches(["KeyError"], _raised(suppressed), follow_context=True) is False


def test_matches_ignores_non_exception_classes_and_bad_patterns():
    excinfo = _raised(lambda: int("x"))
    assert retry._matches([int, "(unclosed", 42], excinfo, follow_context=True) is False
    assert retry._matches([int, ValueError], excinfo, follow_context=True) is True
    # No exception at all (a failure without excinfo) matches nothing.
    assert retry._matches(["ValueError"], None, follow_context=True) is False


def test_mark_rules_out_rerun_needs_a_failed_report_and_a_filtering_mark():
    excinfo = _raised(lambda: int("x"))
    failed = SimpleNamespace(failed=True)
    unmarked = SimpleNamespace(get_closest_marker=lambda name: None, keywords=())
    assert retry.mark_rules_out_rerun(unmarked, failed, excinfo) is False
    # A plain flaky mark (no only_rerun / rerun_except) rules nothing out.
    assert retry.mark_rules_out_rerun(_item(2), failed, excinfo) is False
    only_key = _item(2, only_rerun="KeyError")
    assert retry.mark_rules_out_rerun(only_key, failed, excinfo) is True
    assert retry.mark_rules_out_rerun(only_key, SimpleNamespace(failed=False), excinfo) is False
    xfailed = SimpleNamespace(failed=True, wasxfail="")
    assert retry.mark_rules_out_rerun(only_key, xfailed, excinfo) is False


@pytest.mark.parametrize(
    ("kwargs", "expected"),
    [
        ({}, 0.0),
        ({"reruns_delay": 1.5}, 1.5),
        ({"reruns_delay": -3}, 0.0),
        ({"reruns_delay": "soon"}, 0.0),
        ({"reruns_delay": [1]}, 0.0),
        ({"reruns_delay": None}, 0.0),
    ],
)
def test_rerun_delay_reads_the_mark(kwargs, expected):
    assert retry.rerun_delay(_item(1, **kwargs)) == expected


def test_rerun_delay_without_mark_is_zero():
    assert (
        retry.rerun_delay(SimpleNamespace(get_closest_marker=lambda name: None, keywords=())) == 0.0
    )


def test_quarantine_patterns_skip_blank_and_unparsable_lines(monkeypatch):
    monkeypatch.setenv("RSTEST_QUARANTINE", "a\\.py::t1\n\n(bad\nb\\.py::.*\n")
    assert [p.pattern for p in retry._quarantine_patterns()] == ["a\\.py::t1", "b\\.py::.*"]


def test_forget_failed_setup_tears_down_from_the_first_failed_node():
    torn: list[str] = []

    def fin(name, boom=False):
        def run():
            torn.append(name)
            if boom:
                raise RuntimeError("finalizer error is swallowed")

        return run

    session, module, cls, fn = "session", "module", "class", "fn"
    stack = {
        session: ([fin("s")], None),
        module: ([fin("m1"), fin("m2", boom=True)], ("err",)),
        cls: ([fin("c")], None),
        fn: ([], None),
    }
    errored = SimpleNamespace(cached_result=(None, None, ("exc",)))
    good = SimpleNamespace(cached_result=(1, None, None))
    unset = SimpleNamespace(cached_result=None)
    item = SimpleNamespace(
        session=SimpleNamespace(_setupstate=SimpleNamespace(stack=stack)),
        _fixtureinfo=SimpleNamespace(name2fixturedefs={"a": [errored, good], "b": [unset]}),
    )
    retry._forget_failed_setup(item)
    # Innermost first, each node's finalizers LIFO, past a raising one.
    assert torn == ["c", "m2", "m1"]
    assert list(stack) == [session]
    assert errored.cached_result is None
    assert good.cached_result == (1, None, None)
