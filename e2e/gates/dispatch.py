"""e2e gate sections: dispatch."""

import contextlib
import hashlib
import json
import os
import re
import shutil
import signal
import subprocess
import xml.etree.ElementTree as ET

from _harness import (
    BASIC,
    CRASH,
    CRASHMANY,
    EACH_CRASH,
    FLAKY,
    HANG,
    LAZY_CONFTEST,
    LAZY_SESSION_A,
    LAZY_SESSION_B,
    LF,
    MAXFAIL,
    MAXFAIL_MANY,
    SCOPE_A,
    SCOPE_B,
    SCOPE_C,
    SERIAL,
    SERIAL_CRASH,
    SERIAL_SCOPE,
    STEAL,
    STEAL_CONFTEST,
    STEAL_SMALL,
    WINDOWS,
    check,
    clear_e2e_log,
    git_init_commit,
    read_e2e_rows,
)

LAZY_PKG_CONFTEST = """
import pytest

@pytest.fixture(scope="package")
def pkg_setups(request):
    request.config._pkg_setups = getattr(request.config, "_pkg_setups", 0) + 1
    return request.config._pkg_setups

@pytest.fixture(autouse=True)
def pkg_auto():
    pass
"""

# Counts pytest_collect_file calls (one per file per directory listing) per
# worker, appended at session end.
LAZY_LISTING_COUNTER = """
import os

CALLS = [0]

def pytest_collect_file(file_path, parent):
    CALLS[0] += 1

def pytest_sessionfinish(session):
    with open(os.environ["LISTING_LOG"], "a") as f:
        f.write(f"{CALLS[0]}\\n")
"""

LAZY_PKG_TEST = """
def test_a(pkg_setups, request):
    assert pkg_setups == 1
    assert "pkg_auto" in request.fixturenames

def test_b(pkg_setups, request):
    assert pkg_setups == 1
    assert "pkg_auto" in request.fixturenames
"""

# R32: a test swaps its worker's command pipe for one at EOF, so the
# orchestrator's next send to it gets EPIPE. DIES: the worker then dies
# hard when it reads its next command (a crashed worker); otherwise it ends
# its session cleanly with ids still handed to it.
LAZY_DEAD_PIPE = """
import gc
import os

from rstest_worker._internal.protocol import Connection


def test_close_cmd_pipe():
    r, w = os.pipe()
    os.close(w)
    for o in gc.get_objects():
        if isinstance(o, Connection):
            os.dup2(r, o._cmd_fd)
            if os.environ.get("DIES"):
                o.recv_one = lambda: os._exit(1)
    os.close(r)
""" + "".join(f"\ndef test_x{i}():\n    pass\n" for i in range(40))


def gate_lazy_collection(g, args, binary):
    print("== lazy collection ==")
    # D5 single-point collection: same fixtures, same outcomes, no
    # initial collection pass in any worker.
    # Self-contained: these fixtures are also written by gate_basics,
    # gate_crash_handling and gate_collection_error_semantics.
    g.write("basic/test_basic.py", BASIC)
    g.write("crash/test_crash.py", CRASH)
    g.write("broken/test_broken.py", "import nonexistent_module_xyz\n")
    g.write("broken/test_fine.py", "def test_ok(): assert True\n")
    r = g.run("basic/test_basic.py", "-n", "2", "--collect", "lazy")
    check("lazy: parallel counts", "2 failed, 2 passed" in r.stdout, r.stdout[-200:])
    check("lazy: exit 1", r.returncode == 1)
    r = g.run("basic", "-n", "2", "--collect", "lazy", "-k", "passes")
    check(
        "lazy: -k filters per file",
        "2 passed" in r.stdout and "failed" not in r.stdout,
        r.stdout[-200:],
    )
    r = g.run("crash", "-n", "2", "--collect", "lazy")
    check("lazy: crash completes", "1 failed, 5 passed" in r.stdout, r.stdout[-200:])
    check("lazy: crash attributed", "crashed while running" in r.stdout, r.stdout[-300:])
    # R52: a conftest that skips its directory skips it, as directory
    # collection does; it used to abort the run as a collection error. Two
    # files below it: the directory skip still counts once.
    g.write(
        "dirskip/skipped/conftest.py",
        'import pytest\npytest.importorskip("no_such_module_xyz")\n',
    )
    g.write("dirskip/skipped/test_s1.py", "def test_s(): pass\n")
    g.write("dirskip/skipped/test_s2.py", "def test_s(): pass\n")
    g.write("dirskip/test_a.py", "def test_a(): pass\n")
    g.write("dirskip/test_b.py", "def test_b(): pass\n")
    r = g.run("dirskip", "-n", "2", "--collect", "lazy")
    check(
        "lazy: conftest skipping its directory skips it",
        r.returncode == 0 and "2 passed, 1 skipped" in r.stdout and "error" not in r.stdout,
        f"rc={r.returncode} " + (r.stdout + r.stderr)[-300:],
    )
    # R54: `::` in an option value is no nodeid selection; lazy stays on and
    # honors the deselect.
    r = g.run("dirskip", "-n", "2", "--collect", "lazy", "--deselect", "dirskip/test_a.py::test_a")
    check(
        "lazy: a --deselect nodeid keeps lazy collection",
        r.returncode == 0
        and "1 passed, 1 skipped, 1 deselected" in r.stdout
        and "falls back" not in r.stdout + r.stderr,
        f"rc={r.returncode} " + (r.stdout + r.stderr)[-300:],
    )
    # --pyargs: each name resolves to its package (or module) path, which the
    # lazy file walk starts from; same tests as full collection. A name that
    # doesn't resolve keeps full collection.
    g.write("pyargs_proj/pytest.ini", "")
    g.write("pyargs_proj/pkgx/__init__.py", "")
    g.write("pyargs_proj/pkgx/tests/__init__.py", "")
    g.write("pyargs_proj/pkgx/tests/test_a.py", "def test_a(): pass\ndef test_b(): pass\n")
    g.write("pyargs_proj/pkgx/tests/test_c.py", "def test_c(): pass\n")
    pcwd = g.tmp / "pyargs_proj"
    ids = {}
    for mode in ("full", "lazy"):
        rp = pcwd / f"{mode}.json"
        r = g.run(
            "--pyargs", "pkgx", "-n", "2", "--collect", mode, "--report-json", str(rp), cwd=pcwd
        )
        ids[mode] = set(json.loads(rp.read_text())["tests"]) if rp.exists() else set()
    check(
        "lazy: --pyargs package runs lazy, same tests as full",
        r.returncode == 0
        and "falls back" not in r.stdout + r.stderr
        and len(ids["full"]) == 3
        and ids["lazy"] == ids["full"],
        f"rc={r.returncode} full={sorted(ids['full'])} lazy={sorted(ids['lazy'])} "
        + (r.stdout + r.stderr)[-300:],
    )
    r = g.run("--pyargs", "pkgx.tests.test_c", "-n", "2", "--collect", "lazy", cwd=pcwd)
    check(
        "lazy: --pyargs module runs lazy",
        r.returncode == 0 and "1 passed" in r.stdout and "falls back" not in r.stderr,
        f"rc={r.returncode} " + (r.stdout + r.stderr)[-300:],
    )
    r = g.run("--pyargs", "no_such_pkg_xyz", "-n", "2", "--collect", "lazy", cwd=pcwd)
    check(
        "lazy: unresolved --pyargs falls back to full collection",
        "did not resolve" in r.stderr,
        f"rc={r.returncode} " + (r.stdout + r.stderr)[-300:],
    )
    # R32: a send to a dead worker is not fatal; its ids are requeued and
    # run on the respawned worker.
    if not WINDOWS:
        g.write("deadpipe/test_pipe.py", LAZY_DEAD_PIPE)
        r = g.run("deadpipe", "-n", "2", "--collect", "lazy", env_extra={"DIES": "1"})
        check(
            "lazy: send to a dead worker requeues its ids",
            r.returncode == 0 and "41 passed" in r.stdout,
            f"rc={r.returncode} " + (r.stdout + r.stderr)[-300:],
        )
        # A worker whose session ended with ids still handed to it, and no
        # worker left: they are reported as not run, never silently dropped.
        r = g.run("deadpipe", "-n", "2", "--collect", "lazy")
        check(
            "lazy: ids left at the last worker's end are reported",
            r.returncode == 1 and "1 passed, 40 errors" in r.stdout,
            f"rc={r.returncode} " + (r.stdout + r.stderr)[-300:],
        )
    r = g.run(".", "-n", "2", "--collect", "lazy", cwd=g.tmp / "broken")
    check(
        "lazy: collect error aborts",
        r.returncode == 2,
        f"rc={r.returncode} " + r.stdout[-200:],
    )
    g.write("lazyfix/test_one.py", LAZY_SESSION_A)
    g.write("lazyfix/test_two.py", LAZY_SESSION_B)
    g.write("lazyfix/conftest.py", LAZY_CONFTEST)
    r = g.run("lazyfix", "-n", "2", "--collect", "lazy")
    check(
        "lazy: session fixture once per worker",
        "3 passed" in r.stdout and "failed" not in r.stdout,
        r.stdout[-300:],
    )
    # Each batch of files is its own perform_collect; the package node must
    # be shared across them, or its fixtures rerun per batch and the
    # conftest's autouse fixtures stop applying after a worker's first batch.
    g.write("lazypkg/pkg/__init__.py", "")
    g.write("lazypkg/pkg/conftest.py", LAZY_PKG_CONFTEST)
    for i in range(6):
        g.write(f"lazypkg/pkg/test_{i}.py", LAZY_PKG_TEST)
    r = g.run("lazypkg", "-n", "2", "--collect", "lazy")
    check(
        "lazy: package fixture once per worker, autouse on every file",
        "12 passed" in r.stdout and "failed" not in r.stdout,
        r.stdout[-600:],
    )
    # A flat directory of many files: the lazy worker collects files in
    # batches, each listing the directory once. One listing per file was
    # quadratic (1000 files: 18.6s vs 0.7s full); count listings, not time.
    n = 400
    for i in range(n):
        g.write(f"flatdir/tests/test_{i}.py", "def test_a(): pass\n")
    g.write("flatdir/conftest.py", LAZY_LISTING_COUNTER)
    counts = g.tmp / "flatdir_listings"
    counts.unlink(missing_ok=True)
    r = g.run(
        "tests",
        "-n",
        "2",
        "--collect",
        "lazy",
        cwd=g.tmp / "flatdir",
        env_extra={"LISTING_LOG": str(counts)},
    )
    listings = sum(int(x) for x in counts.read_text().split()) / n if counts.exists() else -1
    check(
        "lazy: a flat directory is listed per batch, not per file",
        f"{n} passed" in r.stdout and 0 < listings < n / 4,
        f"listings={listings} " + r.stdout[-200:],
    )
    g.write("empty/.keep", "")  # self-contained (also written by gate_basics)
    r = g.run("empty", "--collect", "lazy", "-n", "2")
    check("lazy: no tests exit 5", r.returncode in (4, 5), f"rc={r.returncode}")
    fdir = g.tmp / "flaky"
    marker = g.tmp / "flaky_marker_lazy"
    if marker.exists():
        marker.unlink()
    g.write("flaky/test_flaky.py", FLAKY)
    r = g.run(
        "test_flaky.py",
        "-n",
        "2",
        "--collect",
        "lazy",
        "--reruns",
        "2",
        cwd=fdir,
        env_extra={"FLAKY_MARKER": str(marker)},
    )
    check(
        "lazy: flaky passes with reruns",
        r.returncode == 0 and "1 flaky" in r.stdout,
        r.stdout[-200:],
    )
    # lazy + --only-rerun: the failure text matches the regex, so the flaky test
    # is rerun-eligible and recovers (exercises the lazy rerun gate).
    marker.unlink(missing_ok=True)
    r = g.run(
        "test_flaky.py",
        "-n",
        "2",
        "--collect",
        "lazy",
        "--reruns",
        "2",
        "--only-rerun",
        "first attempt fails",
        cwd=fdir,
        env_extra={"FLAKY_MARKER": str(marker)},
    )
    check(
        "lazy: --only-rerun match reruns and recovers",
        r.returncode == 0 and "1 flaky" in r.stdout,
        r.stdout[-200:],
    )
    # lazy + -x: the global maxfail trip halts dispatch and tells every worker
    # no_more_items (bounded overshoot), same coordination as the pool path.
    g.write("maxfail/test_maxfail.py", MAXFAIL)
    r = g.run("maxfail", "-n", "2", "--collect", "lazy", "-x", timeout=60)
    check(
        "lazy: -x trips global maxfail",
        r.returncode == 1 and "1 failed" in r.stdout,
        f"rc={r.returncode} " + r.stdout[-200:],
    )
    log = g.tmp / "serial_lazy.jsonl"
    clear_e2e_log(log)
    g.write("serial/test_serial.py", SERIAL)
    r = g.run("serial", "-n", "3", "--collect", "lazy", env_extra={"RSTEST_E2E_LOG": str(log)})
    check("lazy: serial run green", "8 passed" in r.stdout, r.stdout[-200:])
    rows = read_e2e_rows(log)
    lser = [x for x in rows if x["name"].startswith("serial")]
    overlap = any(
        s["start"] < o["end"] and o["start"] < s["end"] for s in lser for o in rows if o is not s
    )
    check(
        "lazy: serial exclusive",
        not overlap and len({s["worker"] for s in lser}) == 1,
    )


def gate_rootdir_matches_pytest(g, args, binary):
    print("== rootdir matches pytest ==")
    # rstest anchors .rstest_cache at its own reading of pytest's rootdir and
    # keys file lookups on it; cached test ids hang off pytest's real one. If
    # they differ nothing matches, scheduling silently falls back to path
    # order, and rstest warns. pytest reads PYTEST_ADDOPTS before it settles
    # the rootdir, so a `--rootdir` there moves it, and rstest must follow.
    g.write("rootmm/pytest.ini", "")
    g.write("rootmm/tests/test_a.py", "def test_a(): pass\n")
    g.write("rootmm/tests/test_b.py", "def test_b(): pass\n")
    cwd = g.tmp / "rootmm"
    for mode in ("full", "lazy"):
        r = g.run("tests", "-n", "2", "--collect", mode, cwd=cwd)
        check(
            f"rootdir: no warning when pytest agrees ({mode})",
            r.returncode == 0 and "rootdir" not in r.stderr,
            r.stderr[-300:],
        )
        r = g.run(
            "tests",
            "-n",
            "2",
            "--collect",
            mode,
            cwd=cwd,
            env_extra={"PYTEST_ADDOPTS": "--rootdir=tests"},
        )
        check(
            f"rootdir: a PYTEST_ADDOPTS --rootdir anchors the cache there ({mode})",
            r.returncode == 0
            and "differs from the one rstest resolved" not in r.stderr
            and (cwd / "tests" / ".rstest_cache" / "durations.json").exists(),
            r.stderr[-300:],
        )


def gate_auto_lazy_long_pole_budget(g, args, binary):
    print("== auto-lazy long-pole budget ==")
    # Auto-lazy keeps full collection when one file kept whole (--dist
    # loadfile) would run long past its per-worker share, unless lazy saves more
    # than that. The default --dist splits the file, so it holds nothing up.
    # What lazy saves: every eager worker
    # re-collects the whole suite, which collect.json records. 2,000 tests x
    # 8 workers clears the size gate; the seeded timings put test_big.py ~31s
    # past its share. Every run rewrites both caches, so each check re-seeds.
    proj = g.tmp / "autolazy"
    shutil.rmtree(proj, ignore_errors=True)
    g.write("autolazy/pytest.ini", "")
    body = "import pytest\n@pytest.mark.parametrize('i', range(500))\ndef test_x(i): pass\n"
    files = ["test_big.py", "test_a.py", "test_b.py", "test_c.py"]
    for f in files:
        g.write(f"autolazy/{f}", body)
    cache = proj / ".rstest_cache"

    def key(*args):  # selection::selection_key
        raw = b"".join(a.encode() + b"\0" for a in args) + b"\1"
        return hashlib.sha256(raw + os.environ.get("PYTEST_ADDOPTS", "").encode()).hexdigest()

    def seed(collect, mode_walls=None):
        cache.mkdir(parents=True, exist_ok=True)
        timings = {
            f"{f}::test_x[{i}]": {"secs": (40.0 if f == "test_big.py" else 10.0) / 500}
            for f in files
            for i in range(500)
        }
        (cache / "durations.json").write_text(
            json.dumps({"schema": 1, "tests": timings}), encoding="utf-8"
        )
        # A run records what its tests really cost, which would win over the seed.
        (cache / "selected_files.json").unlink(missing_ok=True)
        (cache / "collect.json").unlink(missing_ok=True)
        if collect is not None:
            (cache / "collect.json").write_text(
                json.dumps({"schema": 2, "runs": [[key(), {"secs": collect, "epoch": 0}]]}),
                encoding="utf-8",
            )
        # Every run records its mode's wall: start each check from a known one.
        (cache / "mode_wall.json").unlink(missing_ok=True)
        if mode_walls is not None:
            (cache / "mode_wall.json").write_text(
                json.dumps({"schema": 2, "runs": [[f"{key()}:8", mode_walls]]}),
                encoding="utf-8",
            )

    def picked_lazy(*extra):
        r = g.run("-n", "8", *extra, cwd=proj)
        return r.returncode == 0 and "auto-selected lazy" in r.stderr, r

    for collect, want, label in [
        (None, False, "no collection recorded: the 1s floor keeps full"),
        (40.0, True, "collection lazy saves covers the long pole: lazy"),
        (5.0, False, "too little collection saved: full"),
    ]:
        seed(collect)
        lazy, r = picked_lazy("--dist", "loadfile")
        check(
            f"auto-lazy: {label}",
            lazy == want and r.returncode == 0,
            f"rc={r.returncode} " + r.stderr[-300:],
        )

    seed(None)
    lazy, r = picked_lazy()
    check("auto-lazy: the default --dist splits the long file: lazy", lazy, r.stderr[-300:])

    # The outcome guard: with the budget allowing lazy, a recorded lazy run
    # that took longer than the recorded full run (same workers, same suite)
    # keeps auto on full collection; a faster one keeps lazy.
    def walls(full_secs, lazy_secs):
        run = lambda secs: {"secs": secs, "tests": 2000, "epoch": 0}  # noqa: E731
        return {"full": run(full_secs), "lazy": run(lazy_secs)}

    for full_secs, lazy_secs, want, label in [
        (10.0, 20.0, False, "lazy measured slower than full here: full"),
        (20.0, 10.0, True, "lazy measured faster than full here: lazy"),
    ]:
        seed(40.0, walls(full_secs, lazy_secs))
        lazy, r = picked_lazy()
        check(
            f"auto-lazy: {label}",
            lazy == want and r.returncode == 0,
            f"rc={r.returncode} " + r.stderr[-300:],
        )
    recorded_walls = dict(json.loads((cache / "mode_wall.json").read_text())["runs"]).get(
        f"{key()}:8", {}
    )
    check(
        "auto-lazy: a parallel run records its mode's wall",
        (recorded_walls.get("lazy") or {}).get("tests") == 2000
        # seeded entries carry epoch 0; only a real recording stamps one
        and (recorded_walls.get("lazy") or {}).get("epoch", 0) > 0,
        f"mode_wall.json={recorded_walls} " + r.stdout[-300:] + r.stderr[-300:],
    )
    seed(None)
    r = g.run("-n", "8", "--collect", "full", cwd=proj)
    recorded = (
        dict(json.loads((cache / "collect.json").read_text())["runs"]).get(key(), {})
        if (cache / "collect.json").exists()
        else {}
    )
    check(
        "auto-lazy: a full-collection run records collect.json",
        r.returncode == 0 and recorded.get("secs", 0) > 0,
        f"rc={r.returncode} collect.json={recorded}",
    )


def gate_serial_mark(g, args, binary):
    print("== serial mark ==")
    g.write("serial/test_serial.py", SERIAL)
    log = g.tmp / "serial.jsonl"
    clear_e2e_log(log)
    r = g.run("serial", "-n", "3", env_extra={"RSTEST_E2E_LOG": str(log)})
    check("serial run green", "8 passed" in r.stdout, r.stdout[-200:])
    rows = read_e2e_rows(log)
    serial = [x for x in rows if x["name"].startswith("serial")]
    par = [x for x in rows if x["name"].startswith("par")]
    overlap = any(
        s["start"] < o["end"] and o["start"] < s["end"] for s in serial for o in rows if o is not s
    )
    check("serial exclusive", not overlap and len({s["worker"] for s in serial}) == 1)
    check(
        "serial after parallel",
        min(s["start"] for s in serial) >= max(p["end"] for p in par),
    )


def gate_serial_fixture_scope(g, args, binary):
    # Serial tests of one module share its module/class fixtures: one setup
    # each, as under pytest, though the serial phase reaches the designate a
    # chunk at a time after it drained. A rerun arriving after that drain
    # must still run (no held item waiting forever for a successor).
    print("== serial fixture scope ==")
    g.write("serialscope/test_scope.py", SERIAL_SCOPE)
    for n in ("2", "4"):
        log = g.tmp / f"serial_scope_{n}.jsonl"
        clear_e2e_log(log)
        marker = g.tmp / f"serial_scope_marker_{n}"
        marker.unlink(missing_ok=True)
        r = g.run(
            "serialscope",
            "-n",
            n,
            "--reruns",
            "1",
            env_extra={"RSTEST_E2E_LOG": str(log), "SERIAL_SCOPE_MARKER": str(marker)},
            timeout=60,
        )
        check(
            f"serial scope -n {n}: green, rerun ran",
            "12 passed, 1 flaky" in r.stdout,
            r.stdout[-250:],
        )
        setups = [
            line
            for f in g.tmp.glob(log.name + ".*")
            for line in f.read_text(encoding="utf-8").splitlines()
        ]
        # The rerun sets the module fixture up again, as pytest-rerunfailures does.
        check(
            f"serial scope -n {n}: module/class fixtures set up once",
            sorted(setups) == ["class", "module", "module"],
            f"setups={sorted(setups)}",
        )


def gate_x_maxfail(g, args, binary):
    print("== -x / --maxfail ==")
    g.write("maxfail/test_maxfail.py", MAXFAIL)
    r = g.run("maxfail", "-n", "2", "-x", timeout=60)
    full = g.run("maxfail", "-n", "2", timeout=60)
    ran_x = int(r.stdout.split(" passed")[0].rsplit(" ", 1)[-1]) if " passed" in r.stdout else 0
    check("-x stops early", "1 failed" in r.stdout and ran_x < 8, r.stdout[-120:])
    check("full run unaffected", "8 passed" in full.stdout, full.stdout[-120:])


def gate_lf(g, args, binary):
    print("== --lf ==")
    lf = g.tmp / "lf"
    shutil.rmtree(lf / ".pytest_cache", ignore_errors=True)
    g.write("lf/test_lf.py", LF)
    g.run("test_lf.py", "-n", "2", cwd=lf)
    r = g.run("test_lf.py", "-n", "2", "--lf", cwd=lf)
    check(
        "--lf reruns only failures",
        "1 failed" in r.stdout and "passed" not in r.stdout,
        r.stdout[-200:],
    )
    # A collector lastfailed recorded as broken collects now: pytest swaps its
    # key for its children, so the ones this run deselected stay failed. -n 0
    # is pytest's own cacheprovider; the pool's merged write must match it.
    rec = g.tmp / "lf_recollect"
    g.write("lf_recollect/test_a.py", "def test_1(): pass\ndef test_2(): pass\n")
    for mode in (["-n", "0"], ["-n", "2"], ["-n", "2", "--collect", "lazy"]):
        cache = rec / ".pytest_cache" / "v" / "cache"
        shutil.rmtree(rec / ".pytest_cache", ignore_errors=True)
        cache.mkdir(parents=True)
        (cache / "lastfailed").write_text(json.dumps({"test_a.py": True}), encoding="utf-8")
        g.run("test_a.py", *mode, "-k", "test_1", cwd=rec)
        got = json.loads((cache / "lastfailed").read_text(encoding="utf-8"))
        check(
            f"lastfailed keeps a recollected file's deselected tests ({' '.join(mode)})",
            got == {"test_a.py::test_2": True},
            got,
        )


def gate_shard_k_n(g, args, binary):
    print("== --shard K/N ==")
    g.write("shardsuite/test_a.py", "".join(f"def test_a{i}(): assert True\n" for i in range(4)))
    g.write("shardsuite/test_b.py", "".join(f"def test_b{i}(): assert True\n" for i in range(4)))

    # Sibling shards MUST partition from an identical duration cache (in CI
    # each job restores the same snapshot). Run every shard in an isolated
    # cwd and wipe its cache first so all shards see the same cold cache --
    # otherwise shard 1 writes timings that shard 2 reads, and the partition
    # is no longer disjoint/covering.
    shard_cwd = g.tmp / "shardsuite"

    def shard_ids(k, n, *extra):
        shutil.rmtree(shard_cwd / ".rstest_cache", ignore_errors=True)
        tag = "_".join([str(k), str(n), *extra]).replace("/", "").replace("-", "")
        xp = g.tmp / f"shard_{tag}.xml"
        g.run(
            ".", "-n", "2", "--shard", f"{k}/{n}", "--junitxml", str(xp), *extra, cwd=str(shard_cwd)
        )
        root = ET.parse(xp).getroot()
        return {(tc.get("classname"), tc.get("name")) for tc in root.iter("testcase")}

    s1, s2 = shard_ids(1, 2), shard_ids(2, 2)
    check("shard: buckets disjoint", s1.isdisjoint(s2), f"overlap={s1 & s2}")
    check("shard: buckets cover the suite", len(s1 | s2) == 8, f"union={len(s1 | s2)}")
    check("shard: no empty bucket", bool(s1) and bool(s2), f"sizes={len(s1)},{len(s2)}")
    r = g.run("shardsuite", "-n", "2", "--shard", "5/4")
    check("shard: K>N rejected", r.returncode != 0 and "1..=4" in r.stderr, r.stderr[-160:])
    r = g.run("shardsuite", "-n", "2", "--shard", "1/2", "--shuffle")
    check(
        "shard: +shuffle rejected",
        r.returncode != 0 and "not supported with --shuffle" in r.stderr,
        r.stderr[-160:],
    )
    r = g.run("shardsuite", "-n", "2", "--shard", "1/1")
    check("shard: 1/1 runs whole suite", "8 passed" in r.stdout, r.stdout[-160:])

    # Lazy-collect shards at file granularity via shard_files.
    l1, l2 = shard_ids(1, 2, "--collect", "lazy"), shard_ids(2, 2, "--collect", "lazy")
    check("shard lazy: buckets disjoint", l1.isdisjoint(l2), f"overlap={l1 & l2}")
    check("shard lazy: buckets cover the suite", len(l1 | l2) == 8, f"union={len(l1 | l2)}")

    # Affinity mode (loadfile): a file's tests must never split across shards.
    def by_file(ids):
        files = {}
        for cls, name in ids:
            files.setdefault(cls, set()).add(name)
        return files

    f1 = by_file(shard_ids(1, 2, "--dist", "loadfile"))
    f2 = by_file(shard_ids(2, 2, "--dist", "loadfile"))
    split = list(set(f1) & set(f2))
    check("shard loadfile: no file split across shards", not split, f"split files={split}")
    all_files = set(f1) | set(f2)
    check("shard loadfile: buckets cover both files", len(all_files) == 2, f"files={all_files}")


def gate_shard_verify(g, args, binary):
    print("== shard-verify ==")
    g.write("sv/test_a.py", "".join(f"def test_a{i}(): assert True\n" for i in range(4)))
    g.write("sv/test_b.py", "".join(f"def test_b{i}(): assert True\n" for i in range(4)))
    sv_cwd = g.tmp / "sv"

    def run_shard(k, n):
        # Identical cold cache per shard, as CI would restore one snapshot.
        shutil.rmtree(sv_cwd / ".rstest_cache", ignore_errors=True)
        rp = g.tmp / f"sv.{k}.json"
        g.run(".", "-n", "2", "--shard", f"{k}/{n}", "--report-json", str(rp), cwd=str(sv_cwd))
        return rp

    p1, p2 = run_shard(1, 2), run_shard(2, 2)

    # The run stamps meta.shard so shard-verify has something to reconcile.
    meta = json.loads(p1.read_text()).get("meta", {}).get("shard", {})
    check(
        "shard-verify: report stamped with shard meta",
        meta.get("n") == 2
        and meta.get("collection_size") == 8
        and bool(meta.get("collection_hash")),
        str(meta),
    )

    # A complete set of shards verifies clean (exit 0).
    r = g.run("shard-verify", str(p1), str(p2))
    check(
        "shard-verify: complete coverage exits 0",
        r.returncode == 0 and "cover all 8" in r.stdout,
        f"rc={r.returncode} out={r.stdout[-160:]} err={r.stderr[-160:]}",
    )

    # A missing shard fails (exit 1) and names the gap.
    r = g.run("shard-verify", str(p1))
    check(
        "shard-verify: missing shard fails",
        r.returncode == 1 and "missing shard 2/2" in r.stderr,
        f"rc={r.returncode} err={r.stderr[-200:]}",
    )

    # A duplicated shard fails.
    r = g.run("shard-verify", str(p1), str(p1))
    check(
        "shard-verify: duplicated shard fails",
        r.returncode == 1 and "supplied 2 times" in r.stderr,
        f"rc={r.returncode} err={r.stderr[-200:]}",
    )

    # A non-shard report (no --shard) has no meta.shard stamp: errors clearly.
    plain = g.tmp / "sv.plain.json"
    g.run(".", "-n", "2", "--report-json", str(plain), cwd=str(sv_cwd))
    r = g.run("shard-verify", str(plain))
    check(
        "shard-verify: non-shard report rejected",
        r.returncode != 0 and "no shard metadata" in r.stderr,
        f"rc={r.returncode} err={r.stderr[-200:]}",
    )

    # A fabricated drop in report CONTENT (a ran test removed from a shard's
    # report) is caught end-to-end, not just in the unit tests.
    doc = json.loads(p1.read_text())
    doc["tests"].pop(next(iter(doc["tests"])))
    dropped = g.tmp / "sv.dropped.json"
    dropped.write_text(json.dumps(doc))
    r = g.run("shard-verify", str(dropped), str(p2))
    check(
        "shard-verify: dropped test in report content caught",
        r.returncode == 1 and "dropped" in r.stderr,
        f"rc={r.returncode} err={r.stderr[-200:]}",
    )


def gate_shard_verify_lazy(g, args, binary):
    print("== shard-verify, --collect lazy ==")
    suite = g.tmp / "svl"

    def run_shards(tag, n, *extra):
        reports = []
        for k in range(1, n + 1):
            # Identical cold cache per shard, as CI would restore one snapshot.
            shutil.rmtree(suite / ".rstest_cache", ignore_errors=True)
            (suite / "flaked").unlink(missing_ok=True)
            rp = g.tmp / f"svl.{tag}.{k}.json"
            shard = ("--collect", "lazy", "--shard", f"{k}/{n}", "--report-json", str(rp))
            g.run("-n", "2", *shard, *extra, cwd=str(suite))
            reports.append(rp)
        return reports

    def verify(reports):
        r = g.run("shard-verify", *map(str, reports))
        return r.returncode, r.stdout + r.stderr

    # What could inflate the collected count: a rerun, a worker crash (its
    # tests are collected again elsewhere), files split over the workers
    # (--dist load), a serial test. And what could shrink the reported one: a
    # module that skips itself, a deselected test, an empty file.
    g.write("svl/pytest.ini", "[pytest]\nmarkers = serial\n")
    many = "import pytest\n@pytest.mark.parametrize('i', range(40))\ndef test_{0}(i): pass\n"
    g.write("svl/test_a.py", many.format("a"))
    g.write(
        "svl/test_b.py",
        many.format("b") + "import os\ndef test_crash(): os._exit(1)\ndef test_after(): pass\n",
    )
    g.write(
        "svl/test_c.py",
        "import os, pytest\n"
        "def test_flaky():\n"
        "    seen = os.path.exists('flaked')\n"
        "    open('flaked', 'w').close()\n"
        "    assert seen\n"
        "@pytest.mark.serial\ndef test_serial(): pass\n"
        "def test_left_out(): pass\n",
    )
    g.write("svl/test_d.py", "import pytest\npytest.skip('no', allow_module_level=True)\n")
    g.write("svl/test_e.py", "")
    extra = ("--dist", "load", "--reruns", "1", "-k", "not left_out")
    ok = run_shards("ok", 2, *extra)
    rc, out = verify(ok)
    check(
        "shard-verify lazy: a complete pair passes",
        rc == 0 and "2 shards cover all 5 test files, 84 tests" in out,
        f"rc={rc} {out[-400:]}",
    )
    # More shards than files: the surplus ones run nothing and still count.
    rc, out = verify(run_shards("surplus", 6, *extra))
    check(
        "shard-verify lazy: empty shards reconcile",
        rc == 0 and "6 shards cover all 5 test files" in out,
        f"rc={rc} {out[-400:]}",
    )

    rc, out = verify(ok[:1])
    check(
        "shard-verify lazy: missing shard fails",
        rc == 1 and "missing shard 2/2" in out,
        f"rc={rc} {out[-400:]}",
    )
    doc = json.loads(ok[0].read_text())
    doc["tests"].pop(next(iter(doc["tests"])))
    dropped = g.tmp / "svl.dropped.json"
    dropped.write_text(json.dumps(doc))
    rc, out = verify([dropped, ok[1]])
    check(
        "shard-verify lazy: dropped test caught",
        rc == 1 and "tests but collected" in out,
        f"rc={rc} {out[-400:]}",
    )

    # A lazy shard next to a full one.
    full = g.tmp / "svl.full.json"
    g.run("-n", "2", "--shard", "2/2", "--report-json", str(full), *extra, cwd=str(suite))
    rc, out = verify([ok[0], full])
    check(
        "shard-verify lazy: a mix with full collection fails",
        rc == 1 and "same --collect" in out,
        f"rc={rc} {out[-400:]}",
    )

    # A broken file stops its shard before the shard's other files run.
    shutil.rmtree(suite)
    g.write("svl/pytest.ini", "[pytest]\n")
    g.write("svl/test_a.py", "import no_such_module\n")
    for i in range(30):
        g.write(f"svl/test_b{i:02}.py", "import time\ndef test_x(): time.sleep(0.05)\n")
    broken = run_shards("broken", 2)
    left = json.loads(broken[0].read_text())["meta"]["shard_files"]["uncollected"]
    rc, out = verify(broken)
    check(
        "shard-verify lazy: a broken file and the files it left uncollected are caught",
        rc == 1
        and left != []
        and "collection error(s)" in out
        and f"before collecting {len(left)} of its test files" in out,
        f"rc={rc} left={left} {out[-600:]}",
    )


def gate_dist_each(g, args, binary):
    print("== --dist each ==")
    g.write("basic/test_basic.py", BASIC)  # self-contained (also written by gate_basics)
    r = g.run("basic/test_basic.py", "-n", "2", "--dist", "each")
    check("each: counts are per-worker", "4 failed, 4 passed" in r.stdout, r.stdout[-200:])
    check("each: exit 1", r.returncode == 1)
    check(
        "each: outcomes keyed per worker",
        "[gw0]" in r.stdout and "[gw1]" in r.stdout,
        r.stdout[-400:],
    )
    r = g.run("basic/test_basic.py", "-n", "2", "--dist", "each", "--reruns", "2")
    check(
        "each: --reruns rejected",
        r.returncode != 0 and "not supported" in r.stderr,
        r.stderr[-200:],
    )


def gate_fork_pool(g, args, binary):
    print("== --fork-pool ==")
    if WINDOWS:
        check("fork-pool: skipped on Windows", True)
        return
    g.write("fp/test_fp.py", BASIC)
    # Parity: fork-prewarmed pool must produce the SAME outcomes as the plain
    # spawn path (only worker startup differs, never results).
    plain = g.run("fp/test_fp.py", "-n", "4")
    forked = g.run("fp/test_fp.py", "-n", "4", "--fork-pool")
    check(
        "fork-pool: same counts as plain spawn",
        "2 failed, 2 passed" in plain.stdout and "2 failed, 2 passed" in forked.stdout,
        f"plain={plain.stdout[-120:]!r} forked={forked.stdout[-120:]!r}",
    )
    check("fork-pool: same exit code", plain.returncode == forked.returncode == 1)
    # Crash + respawn under fork-pool: a worker that dies mid-test is reported
    # failed (respawn uses the plain spawn path), never hangs.
    g.write(
        "fp/test_crash.py",
        "import os\ndef test_boom(): os._exit(1)\ndef test_ok(): assert True\n",
    )
    cr = g.run("fp", "-n", "4", "--fork-pool", "-k", "boom or ok")
    check(
        "fork-pool: crash reported, run completes",
        cr.returncode != 0 and "test_boom" in cr.stdout,
        cr.stdout[-200:],
    )
    # A startup error every forked worker hits prints once, as in the plain
    # pool (R1): each forked worker has its own stderr pipe, deduped.
    g.write("fpconf/conftest.py", "import conftest_missing_mod\n")
    for i in range(3):
        g.write(f"fpconf/test_{i}.py", "def test_x():\n    pass\n")
    for label, extra in (("plain pool", ()), ("fork-pool", ("--fork-pool",))):
        r = g.run(".", "-n", "3", *extra, cwd=g.tmp / "fpconf")
        out = r.stdout + r.stderr
        check(
            f"{label}: startup error printed once",
            out.count("ImportError while loading conftest") == 1,
            f"count={out.count('ImportError while loading conftest')}",
        )
    # Doctor JSON records whether fork-prewarm was used.
    dj = g.tmp / "fp-doctor.json"
    g.run("fp/test_fp.py", "-n", "4", "--fork-pool", "--doctor-json", str(dj))
    d = json.loads(dj.read_text(encoding="utf-8"))
    check(
        "fork-pool: doctor json fork_prewarm=true + startup_seconds present",
        d.get("fork_prewarm") is True and "startup_seconds" in d,
        str({k: d.get(k) for k in ("fork_prewarm", "startup_seconds")}),
    )


def gate_fork_pool_app(g, args, binary):
    print("== --fork-pool=app ==")
    if WINDOWS:
        check("fork-pool=app: skipped on Windows", True)
        return
    tests = "".join(f"def test_{i}():\n    assert helper.VALUE == 41\n" for i in range(3))
    g.write("fpa/pytest.ini", "")
    g.write("fpa/helper.py", "VALUE = 41\n")
    g.write("fpa/test_a.py", "import helper\n" + tests)
    cwd = g.tmp / "fpa"
    shutil.rmtree(cwd / ".rstest_cache", ignore_errors=True)
    # Run 1 records the app modules; run 2 forks its workers off a template
    # that imported them first. Same results either way.
    first = g.run("-n", "2", "--fork-pool=app", "--doctor", cwd=cwd)
    second = g.run("-n", "2", "--fork-pool=app", "--doctor", cwd=cwd)
    check(
        "fork-pool=app: records the template, then uses it, same results",
        first.returncode == second.returncode == 0
        and "3 passed" in first.stdout
        and "3 passed" in second.stdout
        and (cwd / ".rstest_cache" / "warm" / "manifest.json").exists()
        and "warm template:" in second.stdout + second.stderr,
        f"rc={first.returncode},{second.returncode} " + (second.stdout + second.stderr)[-300:],
    )
    # --cov under the template: the template imports the package, so its
    # `def` line runs there and never in a worker. The template measures its
    # own imports and covtool merges them: still 100%, not refused.
    g.write("fpc/pytest.ini", "")
    g.write("fpc/covpkg/__init__.py", "def used(x):\n    return x * 2\n")
    g.write(
        "fpc/test_c.py",
        "import covpkg\n"
        + "".join(f"def test_{i}():\n    assert covpkg.used(2) == 4\n" for i in range(3)),
    )
    cwd = g.tmp / "fpc"
    shutil.rmtree(cwd / ".rstest_cache", ignore_errors=True)
    cov = ("-n", "2", "--fork-pool=app", "--cov=covpkg", "--cov-fail-under=100", "--doctor")
    first = g.run(*cov, cwd=cwd, env_extra={"PYTHONPATH": str(cwd)})
    second = g.run(*cov, cwd=cwd, env_extra={"PYTHONPATH": str(cwd)})
    out = second.stdout + second.stderr
    check(
        "fork-pool=app --cov: the template is used and its import-time lines are merged",
        first.returncode == second.returncode == 0
        and "warm template:" in out
        and "does not support" not in out
        and "100%" in second.stdout,
        f"rc={first.returncode},{second.returncode} " + out[-600:],
    )
    # A template every forked worker dies under (here: an app module that
    # remembers the pid that imported it; agent-platform-backend on macOS: an
    # Objective-C fork-safety abort). Nothing ran, so rstest runs the suite
    # again without the template instead of failing it.
    g.write("fpb/pytest.ini", "")
    g.write("fpb/pidmod.py", "import os\nPID = os.getpid()\n")
    g.write(
        "fpb/conftest.py",
        "import os\nimport pidmod\nif pidmod.PID != os.getpid():\n    os._exit(3)\n",
    )
    g.write("fpb/test_b.py", "".join(f"def test_{i}():\n    pass\n" for i in range(3)))
    cwd = g.tmp / "fpb"
    shutil.rmtree(cwd / ".rstest_cache", ignore_errors=True)
    g.run("-n", "2", "--fork-pool=app", cwd=cwd)
    r = g.run("-n", "2", "--fork-pool=app", cwd=cwd)
    out = r.stdout + r.stderr
    check(
        "fork-pool=app: a template that kills every worker reruns without it",
        r.returncode == 0 and "3 passed" in r.stdout and "running again without it" in out,
        f"rc={r.returncode} " + out[-400:],
    )


def gate_dist_validation(g, args, binary):
    print("== --dist validation ==")
    g.write("basic/test_basic.py", BASIC)  # self-contained (also written by gate_basics)
    # An invalid --dist value must be rejected the same way on every path;
    # the small-suite/lazy path used to accept garbage silently (exit 0).
    r = g.run("basic/test_basic.py", "--dist", "bogus")
    check(
        "dist: bogus rejected on small/lazy path",
        r.returncode != 0 and "unknown --dist mode" in r.stderr,
        f"rc={r.returncode} " + r.stderr[-200:],
    )
    r = g.run("basic/test_basic.py", "-n", "2", "--dist", "bogus")
    check(
        "dist: bogus rejected on pool path",
        r.returncode != 0 and "unknown --dist mode" in r.stderr,
        f"rc={r.returncode} " + r.stderr[-200:],
    )


def gate_loadscope_loadgroup(g, args, binary):
    print("== loadscope / loadgroup ==")
    g.write("scopes/test_sc_a.py", SCOPE_A)
    g.write("scopes/test_sc_b.py", SCOPE_B)
    g.write("scopes/test_sc_c.py", SCOPE_C)
    slog = g.tmp / "scope_log"
    for mode, _label in (("loadscope", "class"), ("loadgroup", "group")):
        clear_e2e_log(slog)
        r = g.run("-n", "3", "--dist", mode, cwd=g.tmp / "scopes", env_extra={"SLOG": str(slog)})
        rows = read_e2e_rows(slog)
        import collections

        by = collections.defaultdict(set)
        for x in rows:
            by[x["t"].split(".")[0]].add(x["w"])
        if mode == "loadscope":
            check(
                "loadscope: classes cohesive",
                len(by["alpha"]) == 1 and len(by["beta"]) == 1 and "12 passed" in r.stdout,
                str(dict(by)),
            )
        else:
            check(
                "loadgroup: cross-file group cohesive",
                len(by["grp"]) == 1 and "12 passed" in r.stdout,
                str(dict(by)),
            )


def gate_auto_worker_capping(g, args, binary):
    print("== auto worker capping ==")
    for i in range(6):
        g.write(f"kovstyle/mod{i}_test.py", "def test_a(): assert True\n")
    r = g.run(cwd=g.tmp / "kovstyle")
    check(
        "auto scales on *_test.py suites",
        "workers (parallel" in r.stdout.splitlines()[0],
        r.stdout[:100],
    )
    g.write("tiny/test_one.py", "def test_only(): assert True\n")
    r = g.run(cwd=g.tmp / "tiny")
    check(
        "auto caps tiny suite to single worker",
        "test session starts" in r.stdout.splitlines()[0],
        r.stdout[:100],
    )
    # --pyargs names an import path, not a file: run from a folder with no
    # Python files (the corpus' pandas/sklearn shape) the walk is empty, and
    # that must not read as "nothing to run" -> one worker.
    g.write("pyargs_src/pyagate/__init__.py", "")
    for i in range(6):
        g.write(f"pyargs_src/pyagate/test_m{i}.py", "def test_a(): assert True\n")
    g.write("pyargs_cwd/README", "no python here\n")
    r = g.run(
        "--pyargs",
        "pyagate",
        cwd=g.tmp / "pyargs_cwd",
        env_extra={"PYTHONPATH": str(g.tmp / "pyargs_src")},
    )
    check(
        "auto scales a --pyargs run from a folder with no Python files",
        r.returncode == 0
        and "6 passed" in r.stdout
        and "workers (parallel" in r.stdout.splitlines()[0],
        f"rc={r.returncode} " + r.stdout[:100] + r.stdout[-100:],
    )


def gate_shuffle(g, args, binary):
    print("== shuffle ==")
    for i in range(6):
        g.write(f"shuf/test_s{i}.py", f"def test_s{i}(): assert True\n")
    r = g.run("shuf", "-n", "2", "--shuffle=42")
    check(
        "shuffle: explicit seed echoed, run green",
        r.returncode == 0
        and "shuffle seed 42" in r.stderr
        and "--shuffle=42" in r.stderr
        and "6 passed" in r.stdout,
        r.stderr[-200:] + r.stdout[-100:],
    )
    r = g.run("shuf", "-n", "2", "--shuffle")
    check(
        "shuffle: random seed printed with reproduce hint",
        r.returncode == 0 and "reproduce with --shuffle=" in r.stderr,
        r.stderr[-200:],
    )
    r = g.run("shuf", "-n", "0", "--shuffle")
    check(
        "shuffle: refused in single-worker mode",
        r.returncode != 0 and "parallel pool" in r.stderr,
        f"rc={r.returncode} " + r.stderr[-200:],
    )


def gate_duration_regression_gate(g, args, binary):
    print("== duration regression gate ==")
    g.write(
        "dreg/test_d.py",
        "import os, time\n\n"
        "def test_variable():\n"
        "    time.sleep(float(os.environ.get('DREG_SLEEP', '0.1')))\n\n"
        "def test_stable():\n"
        "    time.sleep(0.05)\n",
    )
    ddir = g.tmp / "dreg"
    r = g.run(
        ".", "-n", "2", "--durations-regress", "2.0", cwd=ddir, env_extra={"DREG_SLEEP": "0.1"}
    )
    check(
        "durations-regress: cold baseline skips, run green",
        r.returncode == 0 and "no duration baseline yet" in r.stderr,
        f"rc={r.returncode} " + r.stderr[-200:],
    )
    r = g.run(
        ".", "-n", "2", "--durations-regress", "2.0", cwd=ddir, env_extra={"DREG_SLEEP": "0.1"}
    )
    check(
        "durations-regress: warm baseline, no regressions",
        r.returncode == 0 and "no regressions" in r.stderr,
        f"rc={r.returncode} " + r.stderr[-200:],
    )
    dreg_rj = g.tmp / "dreg.json"
    r = g.run(
        ".",
        "-n",
        "2",
        "--durations-regress",
        "2.0",
        "--report-json",
        str(dreg_rj),
        cwd=ddir,
        env_extra={"DREG_SLEEP": "1.2"},
    )
    check(
        "durations-regress: regression flagged, exit 1, stable test quiet",
        r.returncode == 1
        and "duration regressions" in r.stdout
        and "test_variable" in r.stdout
        and "test_stable" not in r.stdout.split("duration regressions")[1]
        and "1 duration regression" in r.stderr,
        f"rc={r.returncode} " + r.stdout[-300:] + r.stderr[-150:],
    )
    by = {k.split("::")[-1]: v for k, v in json.loads(dreg_rj.read_text())["tests"].items()}
    reg = by["test_variable"].get("duration_regressed", {})
    check(
        "durations-regress: report-json records baseline and new time",
        0 < reg.get("baseline", 0) < 0.5 <= reg.get("new", 0)
        and "duration_regressed" not in by["test_stable"],
        json.dumps(by)[:500],
    )
    # Editing the test file stales its scheduling timings, but the gate still
    # compares against them, so --require-baseline must accept that baseline.
    with open(ddir / "test_d.py", "a") as f:
        f.write("\n# edited\n")
    r = g.run(
        ".",
        "-n",
        "2",
        "--durations-regress",
        "2.0",
        "--require-baseline",
        cwd=ddir,
        env_extra={"DREG_SLEEP": "0.1"},
    )
    check(
        "durations-regress: require-baseline accepts an edited file's baseline",
        r.returncode == 0 and "no regressions" in r.stderr,
        f"rc={r.returncode} " + r.stderr[-200:],
    )
    # With 5+ passing runs in the history, the baseline is their median. The
    # flagged 1.2s run above kept its time out of the history, so this is
    # 0.1s runs only, and a regression run keeps flagging until accepted.
    for _ in range(2):
        g.run(".", "-n", "2", cwd=ddir, env_extra={"DREG_SLEEP": "0.1"})
    for attempt in ("first", "repeat"):
        r = g.run(
            ".", "-n", "2", "--durations-regress", "2.0", cwd=ddir, env_extra={"DREG_SLEEP": "1.2"}
        )
        check(
            f"durations-regress: history median baseline ({attempt} slow run flags)",
            r.returncode == 1
            and "test_variable" in r.stdout
            # The label is "median of 5 runs" or, when the last 0.1s run was a
            # hair slower than the median (runner load), "last recorded"; the
            # noise band shows the history was used either way.
            and "normal up to" in r.stdout,
            f"rc={r.returncode} " + r.stdout[-300:],
        )
    # Accepting the slowdown is still one run without the gate, even with a
    # history full of fast runs.
    g.run(".", "-n", "2", cwd=ddir, env_extra={"DREG_SLEEP": "1.2"})
    r = g.run(
        ".", "-n", "2", "--durations-regress", "2.0", cwd=ddir, env_extra={"DREG_SLEEP": "1.2"}
    )
    check(
        "durations-regress: one ungated run accepts the slowdown",
        r.returncode == 0 and "no regressions" in r.stderr,
        f"rc={r.returncode} " + r.stdout[-300:] + r.stderr[-200:],
    )
    # The doctor reads the same history for timeout advice: both tests have
    # 5+ passing runs, so it suggests a suite --timeout covering them.
    r = g.run(".", "-n", "2", "--doctor", cwd=ddir, env_extra={"DREG_SLEEP": "0.1"})
    check(
        "doctor: suggests a --timeout from the run history",
        r.returncode == 0
        and "TIMEOUTS (a test's limit: 3x its slowest recorded passing run" in r.stdout
        and re.search(r"--timeout \d+ covers 2 of the 2 test\(s\)", r.stdout) is not None,
        r.stdout[-600:],
    )


def gate_native_timeout(g, args, binary):
    print("== native per-test timeout (--timeout) ==")
    tp = g.tmp / "toproj"
    g.write(
        "toproj/test_to.py",
        "import time, pytest\n"
        "def test_fast(): assert True\n"
        "def test_slow():\n"
        "    time.sleep(5)\n"
        "    assert True\n"
        "@pytest.mark.timeout(0.3)\n"
        "def test_marked():\n"
        "    time.sleep(5)\n"
        "    assert True\n",
    )
    r = g.run("test_to.py", "-n", "2", "--timeout", "1", cwd=tp, env_extra={"PYTHONPATH": str(tp)})
    # In-process interrupt of a blocked test needs SIGALRM firing INSIDE the
    # stuck syscall — Unix-only. Windows has no equivalent, so native per-test
    # --timeout is a no-op there (the --worker-timeout watchdog is the backstop,
    # see gate_worker_timeout_watchdog). Assert the in-process behavior only
    # where it can hold.
    if not WINDOWS:
        check(
            "timeout: slow test fails in-process with a traceback at the stuck line",
            r.returncode == 1
            and "2 failed, 1 passed" in r.stdout
            and "test_to.py::test_slow" in r.stdout
            and "exceeded --timeout (1s)" in r.stdout
            and "time.sleep(5)" in r.stdout,  # traceback points at the blocked line
            r.stdout[-500:],
        )
        check(
            "timeout: @pytest.mark.timeout overrides the global value",
            "exceeded --timeout (0.3s)" in r.stdout,
            r.stdout[-500:],
        )
    else:
        # Windows: --timeout can't fire in-process, so the orchestrator warns
        # the user once and points at the --worker-timeout backstop.
        check(
            "timeout: Windows warns --timeout is not enforced in-process",
            "--timeout can't interrupt a blocked test in-process on Windows" in r.stderr
            and "--worker-timeout" in r.stderr,
            r.stderr[-500:],
        )
    # A suite that finishes under the deadline is unaffected.
    g.write("toproj/test_ok.py", "def test_a(): assert True\ndef test_b(): assert True\n")
    r = g.run("test_ok.py", "-n", "2", "--timeout", "5", cwd=tp, env_extra={"PYTHONPATH": str(tp)})
    check(
        "timeout: fast suite passes, no timeout",
        r.returncode == 0 and "2 passed" in r.stdout and "timeout" not in r.stdout.lower(),
        r.stdout[-200:],
    )


def gate_worker_timeout_watchdog(g, args, binary):
    print("== worker-timeout watchdog ==")
    g.write("hang/test_hang.py", HANG)
    r = g.run("test_hang.py", "-n", "2", "--worker-timeout", "3", cwd=g.tmp / "hang", timeout=60)
    check(
        "hung test killed and attributed",
        r.returncode == 1 and "exceeded --worker-timeout" in r.stdout and "2 passed" in r.stdout,
        r.stdout[-300:],
    )
    # A process the hung test forked inherits the worker's event pipe and
    # outlives the SIGKILL: the run must not wait for it to exit.
    if not WINDOWS:
        pidfile = g.tmp / "hangfork" / "child.pid"
        g.write(
            "hangfork/test_hangfork.py",
            "import os, time\n"
            "def test_hangs_with_a_child():\n"
            "    pid = os.fork()\n"
            "    if pid == 0:\n"
            "        time.sleep(90)\n"
            "        os._exit(0)\n"
            f"    open({str(pidfile)!r}, 'w').write(str(pid))\n"
            "    time.sleep(120)\n"
            "def test_ok(): pass\n",
        )
        try:
            r = g.run(
                "test_hangfork.py",
                "-n",
                "2",
                "--worker-timeout",
                "3",
                cwd=g.tmp / "hangfork",
                timeout=45,
            )
            ok, detail = (
                r.returncode == 1 and "exceeded --worker-timeout" in r.stdout,
                r.stdout[-300:],
            )
        except subprocess.TimeoutExpired:
            ok, detail = False, "run still waiting on the killed worker's leftover child"
        finally:
            if pidfile.exists():
                with contextlib.suppress(ProcessLookupError):
                    os.kill(int(pidfile.read_text()), signal.SIGKILL)
        check("watchdog: a leftover forked child doesn't hang the run", ok, detail)
    # The auto-armed watchdog is sized per test from that test's own timeout.
    # A marker longer than the global --timeout must not be killed at the
    # global limit (3*1+10 = 13s here): it runs 15s under timeout(30) and passes.
    g.write(
        "longmark/test_long.py",
        "import time, pytest\n"
        "@pytest.mark.timeout(30)\n"
        "def test_long():\n"
        "    time.sleep(15)\n"
        "def test_quick(): pass\n",
    )
    r = g.run("test_long.py", "-n", "2", "--timeout", "1", cwd=g.tmp / "longmark", timeout=90)
    # Match the kill message ("the hang watchdog (13s: ..."), not the bare
    # word: on Windows the --timeout warning itself mentions the watchdog.
    check(
        "watchdog: a marker longer than --timeout is not killed at the global limit",
        r.returncode == 0
        and "2 passed" in r.stdout
        and "hang watchdog (" not in r.stdout + r.stderr,
        r.stdout[-300:] + r.stderr[-300:],
    )


def _count(stdout, word):
    """Parse the 'N word' figure from the summary line (0 if absent). Uses the
    LAST match so a traceback mentioning the word can't shadow the summary."""
    matches = re.findall(rf"(\d+) {word}\b", stdout)
    return int(matches[-1]) if matches else 0


def gate_maxfail_bound(g, args, binary):
    # Precision beyond gate_x_maxfail's "< 8": at -n 1 there is no second
    # worker to overshoot, so --maxfail=K reports EXACTLY K failures and leaves
    # the rest unrun; at -n 2 the overshoot stays bounded (never the full suite).
    print("== maxfail bound ==")
    g.write("mfmany/test_mf.py", MAXFAIL_MANY)
    r = g.run("mfmany", "-n", "1", "--maxfail", "3", timeout=60)
    check(
        "maxfail: -n1 stops at exactly K",
        _count(r.stdout, "failed") == 3 and r.returncode == 1,
        r.stdout[-200:],
    )
    r = g.run("mfmany", "-n", "2", "--maxfail", "2", timeout=60)
    failed = _count(r.stdout, "failed")
    # >= maxfail (the trip), but bounded: two workers can overshoot by at most
    # their in-flight items, never the whole 6-fail suite.
    check(
        "maxfail: -n2 overshoot bounded",
        r.returncode == 1 and 2 <= failed < 6,
        f"failed={failed} " + r.stdout[-200:],
    )


def gate_lazy_work_stealing(g, args, binary):
    # One 30-item file, more workers than files. --dist load (steal ON) forces
    # idle workers to steal from the collector's own_queue -> work spreads across
    # >=2 workers. --dist loadfile (steal OFF) pins the whole file to its
    # collecting worker -> exactly one worker runs it. The contrast proves both
    # the steal branch AND its affinity guard.
    print("== lazy work stealing ==")
    g.write("steal/test_big.py", STEAL)
    g.write("steal/test_small.py", STEAL_SMALL)
    g.write("steal/conftest.py", STEAL_CONFTEST)
    log = g.tmp / "steal_on.jsonl"
    clear_e2e_log(log)
    r = g.run(
        "steal",
        "-n",
        "2",
        "--collect",
        "lazy",
        "--dist",
        "load",
        env_extra={"RSTEST_E2E_LOG": str(log)},
        timeout=60,
    )
    workers_on = {row["worker"] for row in read_e2e_rows(log)}
    check(
        "steal ON: all 41 run and big file spreads across workers",
        "41 passed" in r.stdout and len(workers_on) >= 2,
        f"workers={workers_on} " + r.stdout[-150:],
    )
    log = g.tmp / "steal_off.jsonl"
    clear_e2e_log(log)
    r = g.run(
        "steal",
        "-n",
        "2",
        "--collect",
        "lazy",
        "--dist",
        "loadfile",
        env_extra={"RSTEST_E2E_LOG": str(log)},
        timeout=60,
    )
    workers_off = {row["worker"] for row in read_e2e_rows(log)}
    check(
        "steal OFF: affinity pins the big file to one worker",
        "41 passed" in r.stdout and len(workers_off) == 1,
        f"workers={workers_off} " + r.stdout[-150:],
    )


def gate_dist_each_crash_remnant(g, args, binary):
    # --dist each + a crash: gw0 dies once on test_crashes_once; its replacement
    # must run only the REMAINING item (test_other) from each_remnant, while gw1
    # runs the full suite. Net: the crashed item fails once [gw0], the other
    # three cells pass. Guards the each-mode remnant reseed path.
    print("== dist each crash remnant ==")
    g.write("eachcrash/test_ec.py", EACH_CRASH)
    marker = g.tmp / "each_crash_marker"
    marker.unlink(missing_ok=True)
    r = g.run(
        "eachcrash",
        "-n",
        "2",
        "--dist",
        "each",
        env_extra={"CRASH_MARKER": str(marker)},
        timeout=60,
    )
    # 4 cells (2 workers x 2 tests): the crashed one fails once, the other three
    # pass -> proves gw1 ran the full suite AND gw0's replacement ran the remnant.
    check(
        "each+crash: 1 failed, 3 passed",
        _count(r.stdout, "failed") == 1 and _count(r.stdout, "passed") == 3,
        r.stdout[-250:],
    )
    # Only failures print their nodeid in default output; the crash is keyed to
    # the worker that died and attributed. (Passing cells don't echo [gwN].)
    check(
        "each+crash: crash keyed to its worker and attributed",
        "[gw0]" in r.stdout and "crashed while running" in r.stdout,
        r.stdout[-400:],
    )
    check("each+crash: exit 1", r.returncode == 1)


def gate_serial_after_crash(g, args, binary):
    # A non-designate worker (gw1) crashes during the parallel phase. The
    # designate (gw0) survives, so the serial phase must still activate once all
    # parallel work resolves and run the serial tests exclusively, after parallel.
    print("== serial after crash ==")
    g.write("serialcrash/test_sc.py", SERIAL_CRASH)
    log = g.tmp / "serial_crash.jsonl"
    clear_e2e_log(log)
    marker = g.tmp / "serial_crash_marker"
    marker.unlink(missing_ok=True)
    r = g.run(
        "serialcrash",
        "-n",
        "2",
        env_extra={"RSTEST_E2E_LOG": str(log), "CRASH_MARKER": str(marker)},
        timeout=60,
    )
    check(
        "serial-after-crash: crash attributed, others green",
        _count(r.stdout, "failed") == 1 and "crashed while running" in r.stdout,
        r.stdout[-250:],
    )
    rows = read_e2e_rows(log)
    serial = [x for x in rows if x["name"].startswith("serial")]
    par = [x for x in rows if x["name"].startswith("par")]
    overlap = any(
        s["start"] < o["end"] and o["start"] < s["end"] for s in serial for o in rows if o is not s
    )
    check(
        "serial-after-crash: both serial ran, exclusive, on one worker",
        len(serial) == 2 and not overlap and len({s["worker"] for s in serial}) == 1,
        f"serial={serial}",
    )
    check(
        "serial-after-crash: serial runs after all parallel",
        bool(serial)
        and bool(par)
        and min(s["start"] for s in serial) >= max(p["end"] for p in par),
    )


def gate_crash_restart_exhaustion(g, args, binary):
    # Ten crashers, restart budget is n.max(4)=4. Once the budget is spent a
    # further crash is non-restartable: the worker is recorded as an internal
    # error (pytest exit 3), not respawned. Guards the else (give-up) crash arm.
    print("== crash restart exhaustion ==")
    g.write("crashmany/test_cm.py", CRASHMANY)
    r = g.run("crashmany", "-n", "2", timeout=90)
    check(
        "restart budget exhausts -> internal error exit 3",
        r.returncode == 3 and "terminated unexpectedly" in (r.stdout + r.stderr),
        f"rc={r.returncode} " + (r.stdout + r.stderr)[-300:],
    )

    # After the budget is spent, a dead worker's in-flight test is reported
    # failed and its queued tests move to the survivors; with no survivor
    # left they are reported as not run. Every test id must reach the report
    # and junit either way, eager and lazy.
    def outcomes(suite, n, collect):
        tag = f"{suite}_{collect}"
        rj, xp = g.tmp / f"budget_{tag}.json", g.tmp / f"budget_{tag}.xml"
        r = g.run(
            suite,
            "-n",
            str(n),
            "--collect",
            collect,
            "--report-json",
            str(rj),
            "--junitxml",
            str(xp),
            timeout=90,
        )
        tests = json.loads(rj.read_text(encoding="utf-8"))["tests"]

        # pytest buckets: a setup failure with no call is an error (not run).
        def bucket(v):
            if v.get("setup") == "failed" and "call" not in v:
                return "errors"
            return v.get("call")

        got = {k.split("::")[-1]: bucket(v) for k, v in tests.items()}
        cases = {tc.get("name") for tc in ET.parse(xp).getroot().iter("testcase")}
        return r, got, cases

    # 6 crashers at -n 4: each crashes once (no reruns), so 4 respawns, then
    # exactly 2 workers die for good and the other 2 finish the suite. Spread
    # over 6 files: lazy mode runs at most one worker per file.
    def crash_files(suite, crashers, ok, nfiles):
        body = [
            "import os\n"
            + "".join(f"def {t}(): os._exit(1)\n" for t in crashers[k::nfiles])
            + "".join(f"def {t}(): pass\n" for t in ok[k::nfiles])
            for k in range(nfiles)
        ]
        for k, text in enumerate(body):
            g.write(f"{suite}/test_f{k}.py", text)

    survivors = {f"test_ok{i}" for i in range(30)}
    crashers = {f"test_k{i}" for i in range(6)}
    crash_files("crashsurv", sorted(crashers), sorted(survivors), 6)
    for collect in ("full", "lazy"):
        r, got, cases = outcomes("crashsurv", 4, collect)
        check(
            f"budget spent ({collect}): survivors run every queued test",
            set(got) == survivors | crashers
            and all(got[t] == "passed" for t in survivors)
            and all(got[t] == "failed" for t in crashers),
            f"rc={r.returncode} missing={sorted((survivors | crashers) - set(got))} {got}",
        )
        check(
            f"budget spent ({collect}): junit has every test",
            cases == survivors | crashers,
            f"missing={sorted((survivors | crashers) - cases)}",
        )
        check(f"budget spent ({collect}): exit 3", r.returncode == 3, f"rc={r.returncode}")

    # 10 crashers at -n 2: 6 crashes (4 respawns + 2 deaths), then nobody is
    # left for the other 4, which are reported as not run (errors).
    everything = {f"test_k{i:02d}" for i in range(1, 11)}
    crash_files("crashnone", sorted(everything), [], 2)
    for collect in ("full", "lazy"):
        r, got, cases = outcomes("crashnone", 2, collect)
        vals = sorted(got.values())
        check(
            f"no survivors ({collect}): every test reported, 6 crashed + 4 not run",
            set(got) == everything and vals == ["errors"] * 4 + ["failed"] * 6,
            f"rc={r.returncode} {got}",
        )
        check(
            f"no survivors ({collect}): junit has every test",
            cases == everything,
            f"missing={sorted(everything - cases)}",
        )
        check(
            f"no survivors ({collect}): not-run tests say why",
            "not run: every worker" in r.stdout,
            r.stdout[-400:],
        )


def gate_order_fail_fast(g, args, binary):
    print("== --order fail-fast ==")
    suite = g.tmp / "ffsuite"
    shutil.rmtree(suite, ignore_errors=True)
    g.write(
        "ffsuite/test_ff.py",
        "".join(f"def test_ok{i}(): assert True\n" for i in range(6))
        + "def test_red(): assert False\n",
    )
    # First run records the hard failure in .rstest_cache/flakes.json.
    r = g.run(".", "-n", "2", cwd=str(suite))
    flakes = suite / ".rstest_cache" / "flakes.json"
    check(
        "fail-fast: failure recorded in flakes.json",
        r.returncode == 1
        and flakes.exists()
        and any(
            k.endswith("test_red") for k in json.loads(flakes.read_text(encoding="utf-8"))["tests"]
        ),
        f"rc={r.returncode} " + r.stderr[-200:],
    )
    # Pool path loads that history and leads with the red test.
    r = g.run(".", "-n", "2", "--order", "fail-fast", "-x", cwd=str(suite))
    check(
        "fail-fast: pool run reads flake history, red still fails",
        r.returncode == 1 and "test_red" in r.stdout and "no effect" not in r.stderr,
        r.stdout[-300:] + r.stderr[-200:],
    )
    r = g.run(".", "-n", "1", "--order", "fail-fast", cwd=str(suite))
    check(
        "fail-fast: single-worker run warns it needs the pool",
        "--order fail-fast needs the parallel pool" in r.stderr,
        r.stderr[-300:],
    )
    r = g.run(".", "-n", "2", "--collect", "lazy", "--order", "fail-fast", cwd=str(suite))
    check(
        "fail-fast: --collect lazy warns it is ignored",
        "ignored under --collect lazy" in r.stderr,
        r.stderr[-300:],
    )
    # A test file edited in the working tree leads even on a cold cache (no
    # flake history): its red surfaces first, not after the 40 clean tests
    # collected before it.
    near = g.tmp / "ffnear"
    shutil.rmtree(near, ignore_errors=True)
    g.write("ffnear/pytest.ini", "[pytest]\n")
    for f in "abcdefgh":
        g.write(
            f"ffnear/test_{f}.py",
            "import time\n" + "".join(f"def test_{i}(): time.sleep(0.05)\n" for i in range(5)),
        )
    g.write("ffnear/test_z.py", "def test_edited(): assert True\n")
    git_init_commit(near)
    g.write("ffnear/test_z.py", "def test_edited(): assert False\n")
    r = g.run("-n", "2", "-x", "-v", "--order", "fail-fast", cwd=str(near))
    m = re.search(r"(\d+) passed", r.stdout)
    check(
        "fail-fast: test file edited in the working tree runs first",
        r.returncode == 1 and "test_edited" in r.stdout and (m is None or int(m.group(1)) < 10),
        r.stdout[-300:] + r.stderr[-200:],
    )
    check(
        "fail-fast: -v says what leads the queue",
        "fail-fast: leading with 0 recent failures, 1 near changes, 0 flaky" in r.stderr,
        r.stderr[-300:],
    )
    # Co-failure: a and b failed together in two runs. With no flake record
    # pulling b forward (flakes.json gone, history kept), a's failure must pull
    # b, collected last, ahead of the 40 clean tests, so --maxfail 2 stops early.
    co = g.tmp / "ffco"
    shutil.rmtree(co, ignore_errors=True)
    g.write("ffco/pytest.ini", "[pytest]\n")
    g.write("ffco/test_a.py", "def test_a(): assert False\n")
    for f in "cdefghij":
        g.write(
            f"ffco/test_{f}.py",
            "import time\n" + "".join(f"def test_{i}(): time.sleep(0.05)\n" for i in range(5)),
        )
    g.write("ffco/test_z.py", "def test_b(): assert False\n")
    for _ in range(2):
        g.run("-n", "2", cwd=str(co))
    (co / ".rstest_cache" / "flakes.json").unlink()
    r = g.run("-n", "2", "--maxfail", "2", "--order", "fail-fast", cwd=str(co))
    m = re.search(r"(\d+) passed", r.stdout)
    check(
        "fail-fast: a failure pulls its co-failure partner forward",
        r.returncode == 1
        and "test_a" in r.stdout
        and "test_b" in r.stdout
        and (m is None or int(m.group(1)) < 15),
        r.stdout[-300:] + r.stderr[-200:],
    )
    # Monorepo root validates --order once, before fanning out.
    mono = g.tmp / "ffmono"
    shutil.rmtree(mono, ignore_errors=True)
    g.write("ffmono/a/pytest.ini", "[pytest]\n")
    g.write("ffmono/a/tests/test_a.py", "def test_a(): pass\n")
    g.write("ffmono/b/pytest.ini", "[pytest]\n")
    g.write("ffmono/b/tests/test_b.py", "def test_b(): pass\n")
    r = g.run("-n", "2", "--order", "bogus", cwd=mono)
    check(
        "fail-fast: monorepo rejects bad --order once",
        r.returncode != 0
        and r.stderr.count("unknown --order mode: bogus") == 1
        and "monorepo:" not in r.stdout,
        f"rc={r.returncode} " + r.stderr[-300:] + r.stdout[-200:],
    )
    r = g.run("-n", "2", "--order", "fail-fast", cwd=mono)
    check(
        "fail-fast: monorepo forwards a valid --order",
        r.returncode == 0 and "monorepo: 2 projects" in r.stdout,
        f"rc={r.returncode} " + r.stdout[-300:],
    )


def gate_budget(g, args, binary):
    print("== --budget ==")
    suite = g.tmp / "bgsuite"
    shutil.rmtree(suite, ignore_errors=True)
    g.write("bgsuite/pytest.ini", "[pytest]\n")
    for f in "abcdef":
        g.write(
            f"bgsuite/test_slow_{f}.py",
            "import time\n" + "".join(f"def test_{i}(): time.sleep(0.2)\n" for i in range(4)),
        )
    g.write("bgsuite/test_fast.py", "".join(f"def test_{i}(): pass\n" for i in range(10)))
    g.write("bgsuite/test_red.py", "def test_red(): assert False\n")
    g.write("bgsuite/test_edit.py", "def test_e(): pass\n")
    git_init_commit(suite)
    # Cold: no durations to estimate from, so everything runs (and is timed).
    r = g.run("-n", "2", "--budget", "2s", cwd=str(suite))
    check(
        "budget: a cold cache runs everything and says so",
        r.returncode == 1
        and "no recorded durations yet, running all 36" in r.stderr
        and "35 passed" in r.stdout
        and "deselected" not in r.stdout,
        r.stdout[-300:] + r.stderr[-300:],
    )
    # Warm, with a test file edited: the edit and the recorded failure run,
    # the fast tests fill, and most of the 4.8s of slow tests are left out.
    g.write("bgsuite/test_edit.py", "def test_e(): assert True\n")
    r = g.run("-n", "2", "--budget", "2s", "-v", cwd=str(suite))
    m = re.search(r"(\d+) passed", r.stdout)
    check(
        "budget: changed file and last failure run, the rest is cut to fit",
        r.returncode == 1
        and re.search(r"--budget 2s -> \d+ of 36 test\(s\)", r.stderr) is not None
        and "1 changed-file, 1 failed" in r.stderr
        and "test_edit.py::test_e PASSED" in r.stdout
        and "test_red.py::test_red FAILED" in r.stdout
        and "deselected" in r.stdout
        and m is not None
        and 11 <= int(m.group(1)) < 35,
        r.stdout[-600:] + r.stderr[-300:],
    )
    # Under --shard each shard spends the budget on its own bucket, and
    # shard-verify counts what a budget left out as covered, not dropped.
    snap = g.tmp / "bgsuite_cache"
    shutil.rmtree(snap, ignore_errors=True)
    shutil.copytree(suite / ".rstest_cache", snap)
    reports, lines = [], []
    for k in (1, 2):
        # One cache snapshot for every shard, as CI restores it per job.
        shutil.rmtree(suite / ".rstest_cache", ignore_errors=True)
        shutil.copytree(snap, suite / ".rstest_cache")
        rp = g.tmp / f"bg.shard{k}.json"
        r = g.run(
            "-n",
            "2",
            "--shard",
            f"{k}/2",
            "--budget",
            "1s",
            "--report-json",
            str(rp),
            cwd=str(suite),
        )
        reports.append(rp)
        lines += [ln for ln in r.stderr.splitlines() if "--budget 1s ->" in ln]
    skipped = sum(
        len(json.loads(rp.read_text())["meta"]["shard"].get("budget_skipped", [])) for rp in reports
    )
    r = g.run("shard-verify", *map(str, reports))
    check(
        "budget: each shard picks from its bucket and shard-verify accepts the cut",
        len(lines) == 2
        and all(" of 36 " not in ln for ln in lines)
        and skipped > 0
        and r.returncode == 0
        and f"{skipped} left out by --budget" in r.stdout,
        f"rc={r.returncode} skipped={skipped} {lines} " + r.stdout[-200:] + r.stderr[-300:],
    )
    # A budget run is never green: it leaves out tests, so a pass proves
    # nothing about them. Neither the environment snapshot nor the
    # --since-green baseline may move; the plain runs after show they would.
    green = g.tmp / "bggreen"
    shutil.rmtree(green, ignore_errors=True)
    g.write("bggreen/pytest.ini", "[pytest]\n")
    g.write("bggreen/.gitignore", ".rstest_cache/\n")
    g.write("bggreen/test_g.py", "".join(f"def test_{i}(): pass\n" for i in range(4)))
    git_init_commit(green)
    cache = green / ".rstest_cache"
    r = g.run("-n", "2", "--budget", "30s", cwd=str(green))
    check(
        "budget: a green budget run records no green environment",
        r.returncode == 0 and not (cache / "green_env.json").exists(),
        f"rc={r.returncode} " + r.stderr[-300:],
    )

    # Nor may it push a green marker for other runners to pull (R11). A plain
    # push of the same commit afterwards shows the pull side would see one.
    remote = g.tmp / "bggreen_remote"

    def pushed_green(*extra):
        shutil.rmtree(remote, ignore_errors=True)
        r = g.run(
            "-n",
            "2",
            *extra,
            "--cache-remote",
            str(remote),
            "--cache-push",
            cwd=str(green),
            env_extra={"RSTEST_CACHE": str(g.tmp / "bggreen_pusher")},
        )
        pull_env = {"RSTEST_CACHE": str(g.tmp / f"bggreen_puller{len(extra)}")}
        shutil.rmtree(pull_env["RSTEST_CACHE"], ignore_errors=True)
        g.run(
            "-k",
            "no_such_test",
            "--cache-remote",
            str(remote),
            "--cache-pull",
            cwd=str(green),
            env_extra=pull_env,
        )
        s = g.run("since-green", "--json", cwd=str(green), env_extra=pull_env)
        doc = json.loads(s.stdout) if s.returncode == 0 else {}
        return r, doc

    r, doc = pushed_green("--budget", "30s")
    check(
        "budget: a green budget run pushes no green marker",
        r.returncode == 0 and doc.get("found") is False,
        f"rc={r.returncode} doc={str(doc)[:200]} " + r.stderr[-300:],
    )
    r, doc = pushed_green()
    check(
        "budget: the same push without --budget is green",
        r.returncode == 0 and doc.get("found") is True,
        f"rc={r.returncode} doc={str(doc)[:200]} " + r.stderr[-300:],
    )
    r = g.run("-n", "2", "--since-green", "--budget", "30s", cwd=str(green))
    check(
        "budget: a green --since-green budget run leaves the baseline alone",
        r.returncode == 0
        and not (cache / "since_green_baseline.json").exists()
        and "baseline not advanced" in r.stderr,
        f"rc={r.returncode} " + r.stderr[-300:],
    )
    r = g.run("-n", "2", "--since-green", cwd=str(green))
    g.run("-n", "2", cwd=str(green))
    check(
        "budget: the same runs without --budget record both",
        (cache / "since_green_baseline.json").exists() and (cache / "green_env.json").exists(),
        f"rc={r.returncode} " + r.stderr[-300:],
    )
    # It picks from the pool's dispatch list: refused where there is none.
    r = g.run("-n", "0", "--budget", "2s", cwd=str(suite))
    check(
        "budget: refused without the parallel pool",
        r.returncode != 0 and "--budget needs the parallel pool" in r.stderr,
        f"rc={r.returncode} " + r.stderr[-300:],
    )


def gate_session_exit_stops_pool(g, args, binary):
    # R6: pytest.exit() stops the whole run, as under pytest and -n 0: every
    # worker stops starting tests, pytest's Exit banner names the reason, and
    # the exit code is pytest's (2, or the returncode passed). It used to end
    # only that worker's session: the other kept going, the tests the exiting
    # worker held were lost, and the summary showed a bare "1 error".
    print("== pytest.exit() in a parallel test ==")
    g.write(
        "sessexit/test_exit.py",
        "import pytest\ndef test_exit(): pytest.exit('bye')\n",
    )
    for i in range(6):
        g.write(
            f"sessexit/test_p{i}.py",
            "import time\n" + "".join(f"def test_p{j}(): time.sleep(0.05)\n" for j in range(10)),
        )
    g.write(
        "sessexit_rc/test_exit.py",
        "import pytest\n"
        "def test_exit(): pytest.exit('custom', returncode=7)\n"
        "def test_ok(): pass\n",
    )
    for mode in ((), ("--collect", "lazy")):
        tag = " ".join(("-n 2", *mode))
        r = g.run("sessexit", "-n", "2", *mode, timeout=90)
        out = r.stdout + r.stderr
        summary = r.stdout.strip().splitlines()[-1] if r.stdout.strip() else ""
        check(
            f"exit {tag}: exit code 2 (interrupted)",
            r.returncode == 2,
            f"rc={r.returncode} " + out[-300:],
        )
        check(f"exit {tag}: Exit banner names the reason", "Exit: bye" in r.stdout, r.stdout[-300:])
        check(f"exit {tag}: exiting test not counted as an error", "error" not in summary, summary)
        m = re.search(r"(\d+) passed", summary)
        check(
            f"exit {tag}: other worker stopped early",
            m is None or int(m.group(1)) < 40,
            summary,
        )
        r = g.run("sessexit_rc", "-n", "2", *mode, timeout=60)
        check(
            f"exit {tag}: returncode= is the exit code",
            r.returncode == 7,
            f"rc={r.returncode} " + r.stdout[-200:],
        )


def gate_crash_after_restart_budget(g, args, binary):
    # R8 (B2): a worker that dies after the restart budget is spent is not
    # respawned. Its crashing test must still be reported failed and the tests
    # it held handed to the live workers; they used to vanish from every report.
    print("== crash after restart budget ==")
    for i in range(6):
        g.write(
            f"crashbudget/test_m{i}.py",
            "import os\n"
            "def test_crash(): os._exit(1)\n"
            + "".join(f"def test_p{j}(): pass\n" for j in range(15)),
        )
    names = ["test_crash"] + [f"test_p{j}" for j in range(15)]
    want = {f"crashbudget/test_m{i}.py::{t}" for i in range(6) for t in names}
    for mode in ((), ("--collect", "lazy")):
        tag = " ".join(("-n 4", *mode))
        rp = g.tmp / "crashbudget.json"
        rp.unlink(missing_ok=True)
        r = g.run(
            "crashbudget",
            "-n",
            "4",
            *mode,
            "--report-json",
            str(rp),
            "-p",
            "no:cacheprovider",
            timeout=90,
        )
        tests = json.loads(rp.read_text(encoding="utf-8"))["tests"] if rp.exists() else {}
        check(
            f"crash budget {tag}: every test reported",
            set(tests) >= want,
            f"missing {sorted(want - set(tests))[:5]} " + r.stdout[-200:],
        )
        crashers = [tests.get(f"crashbudget/test_m{i}.py::test_crash", {}) for i in range(6)]
        check(
            f"crash budget {tag}: every crasher reported failed",
            all(c.get("call") == "failed" for c in crashers),
            str(crashers),
        )
        check(
            f"crash budget {tag}: 6 failed, 90 passed, exit 3",
            "6 failed" in r.stdout and "90 passed" in r.stdout and r.returncode == 3,
            f"rc={r.returncode} " + r.stdout[-200:],
        )


FIXTURE_COST_DB = """
import os, time, pytest

@pytest.fixture(scope="module")
def db():
    time.sleep(0.6)
    with open(os.environ["SETUP_LOG"], "a") as f:
        f.write(f"{os.getpid()}\\n")
    yield

@pytest.fixture
def row():
    time.sleep(0.2)

def test_row(db, row): pass

""" + "".join(f"def test_db{i}(db): pass\n" for i in range(40))


def gate_fixture_cost_dispatch(g, args, binary):
    # --dist load hands out small contiguous chunks, so a module used to be
    # spread over several workers and each paid its module fixture again. Once
    # a run has recorded the setup cost, the module's tests go to one worker.
    print("== fixture-cost-aware dispatch ==")
    g.write("fixcost/test_db.py", FIXTURE_COST_DB)
    g.write("fixcost/test_cheap.py", "".join(f"def test_c{i}(): pass\n" for i in range(200)))
    log = g.tmp / "fixcost_setups"
    proj = g.tmp / "fixcost"
    for run in ("cold", "warm"):
        log.write_text("")
        r = g.run("-n", "4", "--collect", "full", cwd=proj, env_extra={"SETUP_LOG": str(log)})
        check(f"fixture-cost {run}: suite passes", "241 passed" in r.stdout, r.stdout[-300:])
    saved = proj / ".rstest_cache" / "scope_costs.json"
    costs = json.loads(saved.read_text())["scopes"] if saved.exists() else {}
    check(
        "fixture-cost: the setup cost is recorded",
        costs.get("test_db.py", 0) >= 0.5,
        str(costs)[:200],
    )
    setups = log.read_text().split()
    check("fixture-cost warm: costly module fixture set up once", len(setups) == 1, str(setups))
    # The duration cache learns each test's own (function fixture) setup for
    # scheduling, without the module fixture its first test happened to pay.
    timings = json.loads((proj / ".rstest_cache" / "durations.json").read_text())["tests"]
    own = {k.split("::")[1]: t.get("setup", 0) for k, t in timings.items() if "test_db.py" in k}
    check(
        "fixture-cost: own fixture setup learned, module fixture left out",
        0.15 <= own.get("test_row", 0) < 0.5 and max(own.values()) < 0.5,
        str(sorted(own.items(), key=lambda kv: -kv[1])[:3]),
    )

    # The doctor names the module it kept together and the setup time saved.
    r = g.run(
        "-n", "4", "--collect", "full", "--doctor", cwd=proj, env_extra={"SETUP_LOG": str(log)}
    )
    check(
        "fixture-cost doctor: grouping section with the time saved",
        "FIXTURE GROUPING (~" in r.stdout and "set up 1x" in r.stdout and "test_db.py" in r.stdout,
        r.stdout[-800:],
    )

    # A run that pushes to the shared cache lets a fresh checkout (no local
    # .rstest_cache) group the module on its very first run.
    remote = g.tmp / "fixcost_remote"
    r = g.run(
        "-n",
        "4",
        "--collect",
        "full",
        "--cache-remote",
        str(remote),
        "--cache-push",
        cwd=proj,
        env_extra={"SETUP_LOG": str(log)},
    )
    check("fixture-cost push: suite passes", "241 passed" in r.stdout, r.stdout[-300:])
    fresh = g.tmp / "fixcost_fresh"
    shutil.copytree(proj, fresh, ignore=shutil.ignore_patterns(".rstest_cache", ".pytest_cache"))
    log.write_text("")
    r = g.run(
        "-n",
        "4",
        "--collect",
        "full",
        "--cache-remote",
        str(remote),
        "--cache-pull",
        cwd=fresh,
        env_extra={"SETUP_LOG": str(log)},
    )
    setups = log.read_text().split()
    check(
        "fixture-cost pull: a fresh checkout sets the module fixture up once",
        "241 passed" in r.stdout and len(setups) == 1,
        f"{setups} " + r.stdout[-300:],
    )


ISOLATED = """
import os
import threading
import time

import pytest

STATE = {"polluted": False}


@pytest.mark.isolated
def test_a_polluter():
    STATE["polluted"] = True
    os.environ["RSTEST_ISO_POLLUTED"] = "1"


def test_b_victim():
    assert not STATE["polluted"]
    assert "RSTEST_ISO_POLLUTED" not in os.environ


@pytest.mark.isolated
def test_c_leaks_a_thread():
    threading.Thread(target=time.sleep, args=(30,), daemon=True).start()


@pytest.mark.isolated
def test_d_crash():
    os._exit(3)
"""


def gate_isolated_mark(g, args, binary):
    print("== @pytest.mark.isolated ==")
    if WINDOWS:
        check("isolated: skipped on Windows (no fork)", True)
        return
    g.write("isolated/test_iso.py", ISOLATED)
    for mode in (("-n", "0"), ("-n", "2"), ("-n", "2", "--collect", "lazy")):
        label = " ".join(mode)
        r = g.run("isolated", *mode, "-p", "no:randomly", "--fail-on-leak", "--dist", "loadfile")
        out = r.stdout + r.stderr
        # The polluter's state never reaches the victim, the leaked thread
        # dies with its child (no leak to gate on), and the crash is one
        # failed test, not a dead worker.
        check(
            f"isolated ({label}): state contained, crash reported",
            "1 failed, 3 passed" in out
            and "isolated test crashed" in out
            and "leaked threads/fds" not in out,
            out[-400:],
        )
