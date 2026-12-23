"""e2e gate sections: serve_watch."""

import json
import os
import subprocess
import time

from _harness import REPO, check


def _watch(g, binary, wd, *argv):
    """Start `rstest --watch *argv` in `wd`, stdout and stderr merged. Returns
    the process and `wait_for(needle, timeout)` -> (found, output so far)."""
    import queue
    import threading

    env = dict(os.environ, VIRTUAL_ENV=str(g.venv), RSTEST_WORKER_PATH=str(REPO / "python"))
    proc = subprocess.Popen(
        [str(binary), "--watch", *argv],
        cwd=str(wd),
        env=env,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    lines: queue.Queue[str] = queue.Queue()

    def _pump():
        assert proc.stdout is not None
        for line in proc.stdout:
            lines.put(line)

    threading.Thread(target=_pump, daemon=True).start()

    def wait_for(needle, timeout=30):
        # Never block on readline: a wrong expectation must time out,
        # not hang the gate.
        buf = []
        deadline = time.time() + timeout
        while time.time() < deadline:
            try:
                line = lines.get(timeout=0.25)
            except queue.Empty:
                continue
            buf.append(line)
            if needle in line:
                return True, "".join(buf)
        return False, "".join(buf)

    return proc, wait_for


def gate_watch_mode(g, args, binary):
    print("== watch mode ==")
    wd = g.tmp / "watch"
    wd.mkdir(exist_ok=True)
    (wd / "helper.py").write_text("VALUE = 1\n")
    (wd / "test_w.py").write_text("from helper import VALUE\n\ndef test_one(): assert VALUE >= 1\n")
    (wd / "test_other.py").write_text("def test_other(): assert True\n")
    proc, wait_for = _watch(g, binary, wd, "-n", "2")

    try:
        ok1, _ = wait_for("waiting for changes")
        check("watch initial run", ok1)
        time.sleep(0.5)
        with open(wd / "test_w.py", "a") as f:
            f.write("\ndef test_two(): assert True\n")
        ok2, out2 = wait_for("rerunning changed files")
        ok3, out3 = wait_for("passed")
        check("watch targeted rerun", ok2 and ok3, (out2 + out3)[-200:])
        ok4, _ = wait_for("waiting for changes")
        time.sleep(0.5)
        (wd / "helper.py").write_text("VALUE = 2\n")
        ok5, out5 = wait_for("rerunning affected tests")
        ok6, out6 = wait_for("2 passed")  # test_w.py holds 2 tests by now
        check(
            "watch source change -> affected tests only",
            ok4 and ok5 and ok6,
            (out5 + out6)[-300:],
        )
        # `q` + Enter ends the session cleanly (exit 0). A graceful exit is also
        # what lets an instrumented binary flush its coverage profile; a kill
        # would leave watch_loop uncovered.
        ok7, _ = wait_for("waiting for changes")
        assert proc.stdin is not None
        proc.stdin.write("q\n")
        proc.stdin.flush()
        try:
            code = proc.wait(timeout=15)
        except subprocess.TimeoutExpired:
            code = None
        check("watch quits on q", ok7 and code == 0, f"exit={code}")
    finally:
        if proc.poll() is None:
            proc.kill()


def gate_watch_rundone(g, args, binary):
    """`rundone` closes each run after its report files are written; under
    --watch later cycles append to --stream-json instead of truncating it."""
    print("== rundone event ==")
    wd = g.tmp / "rundone"
    wd.mkdir(exist_ok=True)
    (wd / "test_r.py").write_text("def test_one(): assert True\n")
    rj, sj = wd / "report.json", wd / "stream.ndjson"
    # A plain run ends its stdout NDJSON with rundone, after sessionfinish.
    r = g.run("test_r.py", "-n", "1", "--output", "json", cwd=wd)
    events = [json.loads(ln)["event"] for ln in r.stdout.splitlines() if ln.startswith("{")]
    check(
        "rundone: closes a --output json run, after sessionfinish",
        events[-2:] == ["sessionfinish", "rundone"],
        str(events[-4:]),
    )
    env = dict(os.environ, VIRTUAL_ENV=str(g.venv), RSTEST_WORKER_PATH=str(REPO / "python"))
    proc = subprocess.Popen(
        [
            str(binary),
            "--watch",
            "-n",
            "1",
            "--output",
            "json",
            "--report-json",
            str(rj),
            "--stream-json",
            str(sj),
        ],
        cwd=str(wd),
        env=env,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
    )

    import queue
    import threading

    lines: queue.Queue[str] = queue.Queue()

    def _pump():
        assert proc.stdout is not None
        for line in proc.stdout:
            lines.put(line)

    threading.Thread(target=_pump, daemon=True).start()

    def report_at_rundone(timeout=30):
        # The report as it is on disk the moment rundone arrives.
        deadline = time.time() + timeout
        while time.time() < deadline:
            try:
                line = lines.get(timeout=0.25)
            except queue.Empty:
                continue
            if '"rundone"' in line:
                return sorted(json.loads(rj.read_text())["tests"])
        return None

    try:
        first = report_at_rundone()
        time.sleep(0.5)
        with open(wd / "test_r.py", "a") as f:
            f.write("\ndef test_two(): assert True\n")
        second = report_at_rundone()
        check(
            "rundone: each watch cycle's report is on disk when it arrives",
            first == ["test_r.py::test_one"]
            and second == ["test_r.py::test_one", "test_r.py::test_two"],
            f"first={first} second={second}",
        )
        assert proc.stdin is not None
        proc.stdin.write("q\n")
        proc.stdin.flush()
        proc.wait(timeout=15)
        events = [json.loads(ln)["event"] for ln in sj.read_text().splitlines()]
        check(
            "rundone: --stream-json keeps both watch cycles",
            events.count("sessionfinish") == 2 and events.count("rundone") == 2,
            str(events),
        )
    finally:
        if proc.poll() is None:
            proc.kill()


def gate_json_live(g, args, binary):
    """`-n 1 --output json --stream-json`: both are buffered, and the
    single-worker loop has no idle tick, so it flushes before blocking. A
    finished test's report must be readable while the next test still runs."""
    print("== json live (single worker) ==")
    wd = g.tmp / "json_live"
    wd.mkdir(exist_ok=True)
    started = wd / "slow_started"
    started.unlink(missing_ok=True)
    (wd / "test_j.py").write_text(
        "import pathlib, time\n"
        "def test_fast(): pass\n"
        "def test_slow():\n"
        f"    pathlib.Path({str(started)!r}).write_text('x')\n"
        "    time.sleep(6)\n"
    )
    sj = wd / "stream.ndjson"
    env = dict(os.environ, VIRTUAL_ENV=str(g.venv), RSTEST_WORKER_PATH=str(REPO / "python"))
    proc = subprocess.Popen(
        [str(binary), "test_j.py", "-n", "1", "--output", "json", "--stream-json", str(sj)],
        cwd=str(wd),
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
    )

    import queue
    import threading

    lines: queue.Queue[str] = queue.Queue()

    def _pump():
        assert proc.stdout is not None
        for line in proc.stdout:
            lines.put(line)

    threading.Thread(target=_pump, daemon=True).start()

    def fast_call(text):
        return any(
            '"test_j.py::test_fast"' in ln and '"when":"call"' in ln for ln in text.splitlines()
        )

    try:
        deadline = time.time() + 60
        while not started.exists() and time.time() < deadline:
            time.sleep(0.05)
        time.sleep(1.5)  # well past STREAM_FLUSH_EVERY, well short of the sleep
        out = ""
        while not lines.empty():
            out += lines.get()
        live = proc.poll() is None and started.exists()
        check(
            "json live: stdout has the finished test mid-run", live and fast_call(out), out[-300:]
        )
        sj_text = sj.read_text() if sj.exists() else ""
        check(
            "json live: --stream-json has the finished test mid-run",
            live and fast_call(sj_text),
            sj_text[-300:],
        )
        proc.wait(timeout=60)
    finally:
        if proc.poll() is None:
            proc.kill()


def gate_try(g, args, binary):
    print("== try (pytest-vs-rstest parity proof) ==")
    # A clean all-pass suite: pytest and rstest -n auto agree, so `try` reports
    # identical parity and exits 0. Exercises run_try end-to-end (pytest baseline
    # + rstest run + parity/speed diff). pytest is available via the pytest-cov
    # dep in the gate venv.
    g.write(
        "tryfix/test_t.py",
        "def test_a(): assert True\ndef test_b(): assert True\ndef test_c(): assert True\n",
    )
    r = g.run("try", cwd=g.tmp / "tryfix")
    check(
        "try: identical parity + speed line + drop-in verdict, exit 0",
        r.returncode == 0
        and "rstest try" in r.stdout
        and "identical outcomes to pytest" in r.stdout
        and "at -n auto" in r.stdout
        and "drop-in ready" in r.stdout,
        f"rc={r.returncode} " + r.stdout[-400:] + r.stderr[-200:],
    )


def gate_migrate_check(g, args, binary):
    print("== migrate-check (parallel-readiness preflight) ==")
    # Clean suite: stable ids across two collections, no parallel-only failures
    # -> ready at -n auto, exit 0. Drives the full preflight: collect-twice +
    # the -n auto parallel phase + failure classification (with zero failures).
    g.write(
        "mcclean/test_ok.py",
        "def test_a(): assert True\ndef test_b(): assert True\n"
        "def test_c(): assert True\ndef test_d(): assert True\n",
    )
    r = g.run("migrate-check", cwd=g.tmp / "mcclean")
    check(
        "migrate-check: clean suite is parallel-ready (exit 0)",
        r.returncode == 0
        and "tests collected" in r.stdout
        and "UNSTABLE NODEIDS: none" in r.stdout
        and "PARALLEL: ready" in r.stdout,
        f"rc={r.returncode} " + r.stdout[-500:] + r.stderr[-200:],
    )
    # Unstable parametrize ids: fresh uuid4 per collection -> the two collections
    # disagree, the classifier tags them `uuid` (a per-process-unstable kind that
    # forces -n 0). Blocks the run (exit 1) before the parallel phase.
    g.write(
        "mcunstable/test_u.py",
        "import uuid\nimport pytest\n\n"
        # Dashed uuid form so the classifier's uuid regex matches (a WILL-bail
        # kind); .hex (undashed) would fall through to the may-bail "other".
        "@pytest.mark.parametrize('x', [str(uuid.uuid4()), str(uuid.uuid4())])\n"
        "def test_u(x):\n    assert True\n",
    )
    jpath = g.tmp / "mc.json"
    r = g.run("migrate-check", "--migrate-check-json", str(jpath), cwd=g.tmp / "mcunstable")
    check(
        "migrate-check: unstable uuid ids force -n 0 (exit 1)",
        r.returncode == 1 and "UNSTABLE NODEIDS:" in r.stdout and "force -n 0" in r.stdout,
        f"rc={r.returncode} " + r.stdout[-500:] + r.stderr[-200:],
    )
    doc = json.loads(jpath.read_text(encoding="utf-8"))
    check(
        "migrate-check-json: versioned findings doc marks not-ready",
        doc["ready"] is False and doc["will_bail_count"] >= 1 and bool(doc["unstable_ids"]),
        str(doc)[:300],
    )


def gate_bisect(g, args, binary):
    print("== bisect (order-dependency polluter search) ==")
    # One polluter among clean predecessors: test_poison leaks an env var the
    # victim asserts is absent. Passes alone, fails after the full prefix, so
    # ddmin runs and must shrink the prefix to exactly test_poison.
    g.write(
        "bisectfix/test_pol.py",
        "import os\n\n"
        "def test_a(): assert True\n"
        "def test_b(): assert True\n"
        "def test_poison(): os.environ['RSTEST_BISECT_POISON'] = '1'\n"
        "def test_c(): assert True\n"
        "def test_victim(): assert 'RSTEST_BISECT_POISON' not in os.environ\n",
    )
    jpath = g.tmp / "bisect.json"
    r = g.run(
        "bisect",
        "test_pol.py::test_victim",
        "--bisect-json",
        str(jpath),
        cwd=g.tmp / "bisectfix",
    )
    repro = (
        "rstest -n 0 --auto-quarantine=0 -p no:randomly"
        " test_pol.py::test_poison test_pol.py::test_victim"
    )
    check(
        "bisect: polluter found, minimal reproduce command printed (exit 0)",
        r.returncode == 0 and "culprit: 1 predecessor" in r.stdout and repro in r.stdout,
        f"rc={r.returncode} " + r.stdout[-500:] + r.stderr[-200:],
    )
    doc = json.loads(jpath.read_text(encoding="utf-8"))
    check(
        "bisect-json: versioned doc names the culprit + reproduce command",
        doc["meta"]["kind"] == "bisect"
        and doc["order_dependent"] is True
        and doc["culprits"] == ["test_pol.py::test_poison"]
        and doc["reproduce_command"] == repro,
        str(doc)[:300],
    )
    # A test no ordering breaks: likely parallel-only, so bisect points at
    # `audit`, the fix loop for a suite already on rstest (not the onboarding
    # `migrate-check`).
    r = g.run("bisect", "test_pol.py::test_c", cwd=g.tmp / "bisectfix")
    check(
        "bisect: no order dependency points at `rstest audit`",
        "likely parallel-only" in r.stdout and "run `rstest audit`" in r.stdout,
        f"rc={r.returncode} " + r.stdout[-400:] + r.stderr[-200:],
    )
    # A nodeid that isn't collected exits 2 without running anything.
    r = g.run("bisect", "test_pol.py::test_nope", cwd=g.tmp / "bisectfix")
    check(
        "bisect: uncollected nodeid exits 2",
        r.returncode == 2 and "was not collected" in r.stdout,
        f"rc={r.returncode} " + r.stdout[-300:] + r.stderr[-200:],
    )


def gate_watch_incremental(g, args, binary):
    """`--watch --incremental` reruns only the tests whose key moved. A watch
    cycle on one small file sizes -n auto to 1 worker, which used to turn
    --incremental off on every cycle ("needs the parallel pool")."""
    print("== watch + incremental: test-level reruns ==")
    wd = g.tmp / "watchincr"
    wd.mkdir(exist_ok=True)
    one_ok = "def test_one():\n    assert 1 + 1 == 2\n"
    one_bad = "def test_one():\n    assert 1 + 1 == 3\n"
    two = "def test_two():\n    assert {} == {}\n"
    (wd / "test_w.py").write_text(one_ok + "\n" + two.format(1, 1))
    proc, wait_for = _watch(
        g, binary, wd, "--incremental", "--cov=.", "--cov-context=test", "--cov-report="
    )

    def cycle(write, path="test_w.py"):
        """Save once, return the output up to the cycle's end."""
        time.sleep(0.5)  # land the save after the previous cycle's start stamp
        (wd / path).write_text(write)
        _, out = wait_for("waiting for changes", timeout=60)
        return out

    try:
        ok, out = wait_for("waiting for changes", timeout=60)
        check(
            "watch+incremental: first cycle runs both, pool stays on",
            ok and "2 passed" in out and "needs the parallel pool" not in out,
            out[-400:],
        )
        # 1. Edit only test_two's body: test_one is cached.
        out = cycle(one_ok + "\n" + two.format(2, 2))
        check(
            "watch+incremental: editing one test body reruns only it",
            "1 of 2 test(s) unchanged" in out and "needs the parallel pool" not in out,
            out[-400:],
        )
        # 2. Break test_one: it reruns and fails; test_two is cached.
        out = cycle(one_bad + "\n" + two.format(2, 2))
        check(
            "watch+incremental: a broken test reruns and fails",
            "1 of 2 test(s) unchanged" in out and "1 failed" in out,
            out[-400:],
        )
        # 3. Edit test_two again: test_one is not green, so it reruns too.
        out = cycle(one_bad + "\n" + two.format(3, 3))
        check(
            "watch+incremental: a failing test is never skipped",
            "unchanged since" not in out and "1 failed, 1 passed" in out,
            out[-400:],
        )
        # 4. Fix test_one, then add a conftest: the fingerprint change runs both.
        out = cycle(one_ok + "\n" + two.format(3, 3))
        check(
            "watch+incremental: the fixed test reruns, the other is cached",
            "1 of 2 test(s) unchanged" in out and "2 passed" in out and "(1 cached)" in out,
            out[-400:],
        )
        out = cycle("import pytest\n\n@pytest.fixture\ndef f():\n    return 1\n", "conftest.py")
        check(
            "watch+incremental: a conftest edit runs everything",
            "unchanged since" not in out and "2 passed" in out,
            out[-400:],
        )
    finally:
        if proc.poll() is None:
            proc.kill()
