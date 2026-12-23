"""e2e gate sections: `rstest replay` (record a parallel schedule, re-pin it).

Only what takes several runs lives here: record then replay, the same journal
replayed repeatedly or from another checkout, what replays leave behind. What
one `rstest replay` does with a given journal (pinned order, crash remainder,
serial phase, reruns off, recorded --lf) is tested in
crates/rstest-cli/tests/replay.rs."""

import json
import shutil
import tempfile
from pathlib import Path

from _harness import (
    REPLAY_ORDER,
    check,
    clear_e2e_log,
    read_e2e_rows,
)


def _project(files):
    """A fresh project dir OUTSIDE g.tmp: an ini another section left in g.tmp
    would move the rootdir and change the nodeids the journals below name.
    Resolved: Windows temp dirs come back as 8.3 short names (RUNNER~1), and
    pytest's rootdir is the common ancestor of the cwd and the args, so a short
    cwd plus a long absolute arg would root the nodeids at C:\\Users."""
    d = Path(tempfile.mkdtemp(prefix="rstest-gate-replay-")).resolve()
    for rel, content in files.items():
        p = d / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(content, encoding="utf-8")
    return d


def _journal(d, name, assignment, args=()):
    """Hand-written journal, so the schedule under test is fixed, not emergent."""
    (d / name).write_text(
        json.dumps(
            {
                "schema": 1,
                "rstest_version": "gate",
                "run_uid": name,
                "created_epoch": 0,
                "workers": len(assignment),
                "dist": "load",
                "shuffle_seed": None,
                "args": list(args),
                "collection_hash": None,
                "collection_size": sum(len(w) for w in assignment),
                "assignment": assignment,
            }
        ),
        encoding="utf-8",
    )


def _replay(g, d, journal, log, env=None):
    clear_e2e_log(log)
    r = g.run(
        "replay",
        "--journal",
        journal,
        cwd=str(d),
        env_extra={"RSTEST_E2E_LOG": str(log), **(env or {})},
    )
    return r, read_e2e_rows(log)


def gate_replay(g, args, binary):
    print("== replay: record + pin ==")
    d = _project({"test_order.py": REPLAY_ORDER})
    log = d / "e2e.jsonl"
    p, v, o, s = (f"test_order.py::test_{n}" for n in ("polluter", "victim", "other", "slow"))

    # Record: every pool run journals its schedule, args stored portably (an
    # absolute path under the cwd comes back relative).
    clear_e2e_log(log)
    r = g.run(
        "-n",
        "2",
        str(d.resolve() / "test_order.py"),
        "-k",
        "not always_fails",
        cwd=str(d),
        env_extra={"RSTEST_E2E_LOG": str(log)},
    )
    latest = d / ".rstest_cache" / "replay" / "latest.json"
    check("replay: pool run writes latest.json", latest.exists(), r.stdout[-200:])
    if latest.exists():
        j = json.loads(latest.read_text(encoding="utf-8"))
        check(
            "replay: absolute arg recorded relative",
            j["args"] == ["test_order.py", "-k", "not always_fails"],
            str(j["args"]),
        )
        check(
            "replay: every started test journaled once",
            sorted(t for w in j["assignment"] for t in w) == sorted([p, v, o, s]),
            str(j["assignment"]),
        )
        r2 = g.run("replay", cwd=str(d))
        check(
            "replay: banner lists the recorded args",
            "args: test_order.py -k 'not always_fails'" in r2.stderr + r2.stdout,
            (r2.stderr + r2.stdout)[-300:],
        )

    # The point of replay: the order-dependent failure follows the schedule.
    _journal(d, "together.json", [[p, v], [o]])
    _journal(d, "apart.json", [[p, o], [v]])
    fails = passes = 0
    for _ in range(3):
        r, _rows = _replay(g, d, "together.json", log)
        fails += r.returncode == 1 and "[gw0] test_order.py::test_victim" in r.stdout
        r, _rows = _replay(g, d, "apart.json", log)
        passes += r.returncode == 0
    check("replay: polluter-then-victim fails 3/3", fails == 3, r.stdout[-300:])
    check("replay: split schedule passes 3/3", passes == 3, r.stdout[-300:])

    # Portability: the same project at another path (another machine) replays
    # the recorded journal unchanged.
    if latest.exists():
        moved = Path(tempfile.mkdtemp(prefix="rstest-gate-replay-moved-")).resolve()
        shutil.copy(d / "test_order.py", moved / "test_order.py")
        shutil.copy(latest, moved / "ci.json")
        mlog = moved / "e2e.jsonl"
        r, rows = _replay(g, moved, "ci.json", mlog)
        check(
            "replay: journal portable across checkouts",
            r.returncode in (0, 1) and len(rows) == 4,
            r.stdout[-300:],
        )
        shutil.rmtree(moved, ignore_errors=True)
    shutil.rmtree(d, ignore_errors=True)


def gate_replay_journal_validation(g, args, binary):
    print("== replay: journal validation ==")
    d = _project({"test_order.py": REPLAY_ORDER})
    j = {
        "schema": 1,
        "rstest_version": "gate",
        "run_uid": "bad",
        "created_epoch": 0,
        "workers": 3,
        "dist": "load",
        "shuffle_seed": None,
        "args": [],
        "collection_hash": None,
        "collection_size": 2,
        "assignment": [["test_order.py::test_other"], ["test_order.py::test_slow"]],
    }
    (d / "bad.json").write_text(json.dumps(j), encoding="utf-8")
    r = g.run("replay", "--journal", "bad.json", cwd=str(d))
    out = r.stdout + r.stderr
    check(
        "replay: mismatched workers rejected",
        r.returncode != 0 and "3 worker(s) but 2" in out,
        out[-300:],
    )
    shutil.rmtree(d, ignore_errors=True)


def gate_replay_side_effects(g, args, binary):
    print("== replay: what it leaves behind ==")
    d = _project({"test_order.py": REPLAY_ORDER})
    log = d / "e2e.jsonl"
    env = {"RSTEST_E2E_LOG": str(log)}
    replay_dir = d / ".rstest_cache" / "replay"
    g.run("-n", "2", "test_order.py", "-k", "not always_fails", cwd=str(d), env_extra=env)
    latest = replay_dir / "latest.json"
    before = latest.read_text(encoding="utf-8") if latest.exists() else None
    check("replay: parallel run recorded", before is not None)

    # A one-worker pool (-n 1 --reruns) has no schedule to replay and must not
    # overwrite the last parallel run's journal.
    g.run("-n", "1", "--reruns", "1", "test_order.py", cwd=str(d), env_extra=env)
    after = latest.read_text(encoding="utf-8") if latest.exists() else None
    check("replay: -n 1 --reruns leaves latest.json alone", after == before)

    # Repeated replays of a failing schedule are diagnostics, not history: no
    # failed counts piled into flakes.json, no durations rewritten.
    flakes = d / ".rstest_cache" / "flakes.json"
    durations = d / ".rstest_cache" / "durations.json"
    history = d / ".rstest_cache" / "history.msgpack"
    snap = lambda p: p.read_bytes() if p.exists() else None  # noqa: E731
    f0, d0, h0 = snap(flakes), snap(durations), snap(history)
    t = "test_order.py::test_"
    _journal(d, "fail.json", [[t + "polluter", t + "victim"], [t + "other"]])
    codes = [_replay(g, d, "fail.json", log)[0].returncode for _ in range(3)]
    check("replay: failing journal fails each time", codes == [1, 1, 1], str(codes))
    check("replay: flakes.json untouched", snap(flakes) == f0, str(snap(flakes)))
    check("replay: durations.json untouched", snap(durations) == d0)
    check("replay: history.msgpack untouched", h0 is not None and snap(history) == h0)

    # RSTEST_NO_REPLAY_JOURNAL=0 reads as "don't disable": still journals.
    shutil.rmtree(replay_dir, ignore_errors=True)
    g.run(
        "-n",
        "2",
        "test_order.py",
        "-k",
        "not always_fails",
        cwd=str(d),
        env_extra={**env, "RSTEST_NO_REPLAY_JOURNAL": "0"},
    )
    check("replay: RSTEST_NO_REPLAY_JOURNAL=0 keeps journaling", latest.exists())
    shutil.rmtree(d, ignore_errors=True)


_TIMELINE_FILE = """import time
import pytest

@pytest.mark.parametrize("i", range(4))
def test_short(i):
    time.sleep(0.05)

def test_long():
    time.sleep(0.4)
"""


def gate_replay_timeline(g, args, binary):
    print("== replay: journal timeline (report --timeline) ==")
    d = _project({"test_a.py": _TIMELINE_FILE, "test_b.py": _TIMELINE_FILE})
    latest = d / ".rstest_cache" / "replay" / "latest.json"
    for mode in ("full", "lazy"):
        latest.unlink(missing_ok=True)
        r = g.run("-n", "2", "--collect", mode, cwd=str(d))
        j = json.loads(latest.read_text(encoding="utf-8")) if latest.exists() else {}
        tl = j.get("timeline") or {}
        spans = tl.get("spans", [])
        problems = [
            f"gw{w}: {len(ss)} spans for {len(ids)} tests"
            for w, (ids, ss) in enumerate(zip(j.get("assignment", []), spans, strict=False))
            if len(ids) != len(ss)
        ]
        for w, ss in enumerate(spans):
            for k, (a, b) in enumerate(ss):
                if not a <= b <= tl["pool_ms"]:
                    problems.append(f"gw{w}[{k}] {a}..{b} outside 0..{tl['pool_ms']}")
                if k and a < ss[k - 1][1]:
                    problems.append(f"gw{w}[{k}] overlaps the test before it")
        check(
            f"timeline: one span per journaled test, ordered, inside the pool ({mode})",
            bool(spans) and len(spans) == j["workers"] and not problems,
            (str(problems) or r.stdout[-300:])[:400],
        )
        r = g.run("report", "--timeline", "--json", cwd=str(d))
        try:
            doc = json.loads(r.stdout)
        except ValueError:
            doc = {}
        drawn = sum(w["tests"] for w in doc.get("workers_detail", []))
        check(f"timeline: --json draws all 10 tests ({mode})", drawn == 10, r.stdout[-300:])
    shutil.rmtree(d, ignore_errors=True)
