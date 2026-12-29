"""e2e gate sections: plugins."""

import json
import marshal
import shutil
import subprocess
from pathlib import Path

from _harness import (
    BASE_DEPS,
    CRASH,
    CRASHLOOP,
    DOCTEST_MOD,
    MP_SPAWN,
    WINDOWS,
    Gate,
    check,
    find_python,
    make_venv,
    venv_bin,
    write_file,
)


def gate_multiprocessing_spawn_children(g, args, binary):
    print("== multiprocessing-spawn children ==")
    # spawn-mode children re-import the worker's __main__ as __mp_main__
    # (runpy, no package context): the worker entry must import absolutely,
    # guard main(), and keep its sys.path bootstrap idempotent. anyio's
    # to_process exercises the same protocol.
    g.write("mpspawn/test_mpspawn.py", MP_SPAWN)
    r = g.run("mpspawn", "-n", "2")
    check("mp-spawn under pool", "2 passed" in r.stdout, r.stdout[-300:])


def gate_crash_handling(g, args, binary):
    print("== crash handling ==")
    g.write("crash/test_crash.py", CRASH)
    r = g.run("crash", "-n", "2")
    check("crash run completes", "1 failed, 5 passed" in r.stdout, r.stdout[-200:])
    check("crash attributed", "test_killer" in r.stdout and "crashed while running" in r.stdout)
    check("crash respawn notice", "respawning" in r.stderr, r.stderr[-200:])
    check("crash exit 1", r.returncode == 1)
    g.write("crashloop/test_loop.py", CRASHLOOP)
    r = g.run("crashloop", "-n", "2", timeout=60)
    # 6 crashes spend the budget (4 respawns) and kill both workers; test_ok
    # either ran first or is reported not run, but every test is accounted for.
    # The summary counts each dead worker's collection error as an error too.
    check(
        "crash-loop terminates",
        r.returncode == 3
        and "6 failed" in r.stdout
        and ("1 passed, 2 errors" in r.stdout or "3 errors" in r.stdout),
        r.stdout[-200:],
    )


def gate_interpreter_probe_cache_heals_after_deps(g, args, binary):
    print("== interpreter probe cache (heals after deps installed) ==")
    # Regression: a NEGATIVE probe (interpreter present but worker shim not
    # importable, e.g. msgpack missing) must NOT be cached. The cache keys on
    # binary mtime, unchanged by pip install, so a cached false would persist.
    bare = g.tmp / "bareenv"
    shutil.rmtree(bare, ignore_errors=True)
    subprocess.run([find_python(), "-m", "venv", str(bare)], check=True)  # no deps -> no msgpack
    barepy = venv_bin(bare, "python")
    probe_cache = g.tmp / "probecache"
    shutil.rmtree(probe_cache, ignore_errors=True)
    g.write("probe/test_p.py", "def test_ok(): assert True\n")
    # 1) msgpack absent: the interpreter runs but can't host a worker, so the
    #    probe is negative and (with the fix) is not written to the cache.
    r = g.run("probe", "--python", str(barepy), env_extra={"RSTEST_CACHE_DIR": str(probe_cache)})
    check(
        "probe: msgpack-less interpreter rejected",
        r.returncode != 0 and ("worker shim" in r.stderr or "no usable" in r.stderr.lower()),
        f"rc={r.returncode} " + r.stderr[-200:],
    )
    # 2) install the worker deps into the SAME interpreter (binary mtime
    #    unchanged), then rerun with the SAME cache dir: a stale cached negative
    #    would still reject it; the fix re-probes negatives so it now succeeds.
    subprocess.run([str(venv_bin(bare, "pip")), "install", "-q", *BASE_DEPS], check=True)
    r = g.run("probe", "--python", str(barepy), env_extra={"RSTEST_CACHE_DIR": str(probe_cache)})
    check(
        "probe: heals after deps installed (negative not cached)",
        r.returncode == 0 and "1 passed" in r.stdout,
        f"rc={r.returncode} " + r.stderr[-200:] + " || " + r.stdout[-200:],
    )


def gate_doctest_modules(g, args, binary):
    print("== --doctest-modules ==")
    g.write("doctests/mymod.py", DOCTEST_MOD)
    g.write("doctests/test_real.py", "def test_plain(): assert True\n")
    r = g.run(".", "-n", "2", "--doctest-modules", cwd=g.tmp / "doctests")
    check(
        "doctest-modules pool counts",
        "1 failed, 2 passed" in r.stdout,
        r.stdout[-200:],
    )
    check(
        "doctest failure rendered",
        "Expected:" in r.stdout and "Got:" in r.stdout,
        r.stdout[-400:],
    )
    r = g.run(".", "-n", "0", "--doctest-modules", cwd=g.tmp / "doctests")
    check("doctest-modules -n 0", "1 failed, 2 passed" in r.stdout, r.stdout[-200:])


def gate_pytest_benchmark_pool(g, args, binary):
    print("== pytest-benchmark (measures under the pool, serial tail) ==")
    # Isolated venv: pytest-benchmark registers a `benchmark` fixture that would
    # collide with pytest-codspeed's. With a measuring flag the worker lets the
    # plugin measure and pins benchmark tests to the serial tail: each benchmark
    # test asserts every plain test already finished (proves alone, after the
    # parallel phase).
    bm_venv = Path(args.venv + "-benchmark").resolve()
    make_venv(bm_venv, extra_deps=["pytest-benchmark"])
    gb = Gate(binary, bm_venv)
    plain = "".join(
        f"def test_plain{i}(request):\n    request.addfinalizer(lambda: (MARKS / 'p{i}').touch())\n"
        for i in range(4)
    )
    gb.write(
        "bm/test_bm.py",
        "import pathlib\n"
        "MARKS = pathlib.Path(__file__).parent / 'marks'\n"
        "MARKS.mkdir(exist_ok=True)\n"
        + plain
        + "".join(
            f"def test_bench{i}(benchmark):\n"
            "    assert sorted(p.name for p in MARKS.iterdir()) == ['p0', 'p1', 'p2', 'p3']\n"
            "    assert benchmark(lambda: sum(range(100))) == 4950\n"
            for i in range(2)
        ),
    )
    marks = gb.tmp / "bm" / "marks"

    def fresh():
        for p in marks.glob("*"):
            p.unlink()

    fresh()
    j2 = gb.tmp / "bench_n2.json"
    r = gb.run("bm", "-n", "2", f"--benchmark-json={j2}")
    n = len(json.loads(j2.read_text()).get("benchmarks", [])) if j2.exists() else 0
    check(
        "benchmark: -n 2 --benchmark-json measures after the parallel phase",
        "6 passed" in r.stdout and n == 2,
        f"benchmarks={n} {r.stdout[-300:]}",
    )
    check("benchmark: table forwarded", "benchmark: 2 tests" in r.stdout, r.stdout[-300:])
    # Plain tests are skipped here, so the markers from the run above stay.
    r = gb.run("bm", "-n", "2", "--benchmark-only")
    check(
        "benchmark: -n 2 --benchmark-only runs (was UsageError)",
        "2 passed, 4 skipped" in r.stdout,
        r.stdout[-300:] + r.stderr[-300:],
    )
    fresh()
    gb.run("bm", "-n", "2", "--benchmark-autosave")
    saved = list((gb.tmp / ".benchmarks").rglob("*.json"))
    check("benchmark: -n 2 --benchmark-autosave writes one file", len(saved) == 1, f"{saved}")
    fresh()
    j0 = gb.tmp / "bench_n0.json"
    r = gb.run("bm", "-n", "0", f"--benchmark-json={j0}")
    n = len(json.loads(j0.read_text()).get("benchmarks", [])) if j0.exists() else 0
    check("benchmark: -n 0 unchanged", "6 passed" in r.stdout and n == 2, r.stdout[-300:])
    # --benchmark-compare-fail: a regression against a saved baseline fails a
    # pool run (PerformanceRegression surfaces as a session error), no warning.
    gb.write(
        "bmc/test_c.py",
        "import os, time\n"
        "def test_plain(): pass\n"
        "def test_slow(benchmark):\n"
        "    d = float(os.environ['BM_SLEEP'])\n"
        "    benchmark.pedantic(lambda: time.sleep(d), rounds=3, iterations=1)\n",
    )
    store = f"--benchmark-storage={gb.tmp / 'bmc_store'}"  # own store: autosave above wrote 0001
    # 20ms baseline, fail at +200%. The no-regression run sleeps 0: a loaded
    # macOS runner oversleeps even 20ms past +200% (flaked an equal-sleep pair),
    # so it must be strictly faster than the baseline. The regression run sleeps
    # 4x the measured baseline: a fixed 200ms is under +200% once the baseline
    # oversleeps past 67ms, and sleep never returns early, so 4x is >= +300%.
    gb.run("bmc", "-n", "2", store, "--benchmark-save=base", env_extra={"BM_SLEEP": "0.02"})
    saved = next((gb.tmp / "bmc_store").rglob("*.json"))
    base = json.loads(saved.read_text())["benchmarks"][0]["stats"]["min"]
    cmp = ["bmc", "-n", "2", store, "--benchmark-compare=0001", "--benchmark-compare-fail=min:200%"]
    r = gb.run(*cmp, env_extra={"BM_SLEEP": "0"})
    check("benchmark: -n 2 compare-fail, no regression exits 0", r.returncode == 0, r.stdout[-300:])
    r = gb.run(*cmp, env_extra={"BM_SLEEP": str(4 * base)})
    check(
        "benchmark: -n 2 compare-fail, regression exits 1",
        r.returncode == 1 and "PerformanceRegression" in r.stdout,
        f"rc={r.returncode} baseline min={base:.3f}s {r.stdout[-300:]}",
    )
    check(
        "benchmark: compare-fail has no pool warning",
        "--benchmark-compare-fail" not in r.stderr,
        r.stderr[-300:],
    )


_OLDPIN_PYPROJECT = """[project]
name = "pytest-oldpin"
version = "0.3"
dependencies = ["pytest>=7,<9"]

[project.entry-points.pytest11]
oldpin = "pytest_oldpin"

[build-system]
requires = ["setuptools"]
build-backend = "setuptools.build_meta"
"""


def gate_pytest_pin_warning(g, args, binary):
    print("== plugin pinned to pytest<9 (inert pin warned once) ==")
    # A pytest11 plugin declaring `pytest<9` still runs against the vendored
    # pytest 9.2.0; rstest says so once per run (the standalone session, or gw0
    # in the pool), and the run itself is unaffected.
    src = Path(args.venv + "-oldpin-src").resolve()
    (src / "pytest_oldpin").mkdir(parents=True, exist_ok=True)
    (src / "pyproject.toml").write_text(_OLDPIN_PYPROJECT)
    (src / "pytest_oldpin" / "__init__.py").write_text("def pytest_configure(config):\n    pass\n")
    gp = _plugin_gate(binary, args, "-oldpin", [str(src)])
    gp.write("pin/test_pin.py", "def test_a(): pass\ndef test_b(): pass\ndef test_c(): pass\n")
    needle = "pytest-oldpin 0.3 requires pytest"
    for n in ("0", "2"):
        r = gp.run("pin", "-n", n)
        check(
            f"pin warning: run passes at -n {n}",
            "3 passed" in r.stdout and r.returncode == 0,
            r.stdout[-200:],
        )
        check(
            f"pin warning: printed exactly once at -n {n}",
            r.stderr.count(needle) == 1 and "vendored pytest 9.2.0" in r.stderr,
            r.stderr[-400:],
        )


_TOYPLUG_PYPROJECT = """[project]
name = "pytest-toyplug"
version = "0.1"

[project.entry-points.pytest11]
toyplug = "pytest_toyplug"

[build-system]
requires = ["setuptools"]
build-backend = "setuptools.build_meta"
"""

# The toy plugin's own suite: its fixture directly, and through pytester both
# inline (a nested session in the worker) and as a subprocess.
_TOYPLUG_TESTS = {
    "pytest_toyplug/__init__.py": (
        "import pytest\n@pytest.fixture\ndef toy_value():\n    return 42\n"
    ),
    "tests/conftest.py": 'pytest_plugins = ["pytester"]\n',
    "tests/test_fixture.py": "".join(
        f"def test_fixture_{i}(toy_value):\n    assert toy_value == 42\n" for i in range(6)
    ),
    "tests/test_pytester.py": (
        "INNER = 'def test_a(toy_value):\\n    assert toy_value == 42\\n'\n"
        "def test_inline(pytester):\n"
        "    pytester.makepyfile(INNER)\n"
        "    pytester.runpytest().assert_outcomes(passed=1)\n"
        "def test_subprocess(pytester):\n"
        "    pytester.makepyfile(INNER)\n"
        "    pytester.runpytest_subprocess().assert_outcomes(passed=1)\n"
    ),
}


def _toyplug_repo(root, extra=None):
    """A checkout of the toy plugin's repo at `root` (pyproject, package, tests)."""
    write_file(root / "pyproject.toml", _TOYPLUG_PYPROJECT)
    for rel, text in {**_TOYPLUG_TESTS, **(extra or {})}.items():
        write_file(root / rel, text)
    return root


def gate_plugin_check(g, args, binary):
    print("== plugin-check (a plugin's own suite as a compatibility row) ==")
    clean = _toyplug_repo(Path(args.venv + "-toyplug-src").resolve())
    gp = _plugin_gate(binary, args, "-toyplug", [str(clean)])
    out = gp.tmp / "plugin-check.json"
    r = gp.run("plugin-check", "--plugin-check-json", str(out), cwd=str(clean), timeout=300)
    doc = json.loads(out.read_text()) if out.exists() else {}
    check(
        "plugin-check: clean plugin exits 0 with a Works row",
        r.returncode == 0 and "| \u2013 | pytest-toyplug | \u2013 | ✅ Works | V |" in r.stdout,
        f"exit {r.returncode}: {r.stdout[-400:]} {r.stderr[-600:]}",
    )
    check(
        "plugin-check: JSON verdict, entry point and both legs",
        doc.get("verdict") == "works"
        and doc.get("plugin", {}).get("entry_points") == ["toyplug = pytest_toyplug"]
        and doc["plugin"]["loaded"] is True
        and [leg["label"] for leg in doc.get("legs", [])] == ["pytest", "rstest"]
        and all(leg["tests"] == 8 for leg in doc["legs"]),
        json.dumps(doc)[:600],
    )
    # One test that only holds outside a worker: differs in the pool, identical
    # at -n 0 (a standalone -n 0 run sets no PYTEST_XDIST_WORKER).
    serial = _toyplug_repo(
        gp.tmp / "toyplug-serial",
        {
            "tests/test_env.py": (
                "import os\n"
                "def test_no_worker():\n"
                "    assert 'PYTEST_XDIST_WORKER' not in os.environ\n"
            )
        },
    )
    r = gp.run("plugin-check", "--plugin-check-json", str(out), cwd=str(serial), timeout=300)
    doc = json.loads(out.read_text()) if out.exists() else {}
    check(
        "plugin-check: worker-only difference exits 1 with a -n 0 row",
        r.returncode == 1 and "| 🔶 `-n 0` | V |" in r.stdout,
        f"exit {r.returncode}: {r.stdout[-400:]} {r.stderr[-600:]}",
    )
    check(
        "plugin-check: JSON verdict n0 with the -n 0 leg identical",
        doc.get("verdict") == "n0"
        and [(leg["label"], leg.get("differ")) for leg in doc.get("legs", [])]
        == [("pytest", None), ("rstest", 1), ("rstest -n 0", 0)],
        json.dumps(doc)[:600],
    )


_ALEMBIC_ENV = """from alembic import context
conn = context.config.attributes["connection"]
with conn.connect() as c:
    context.configure(connection=c, target_metadata=None)
    with context.begin_transaction():
        context.run_migrations()
"""

_ALEMBIC_TESTS = """import pytest, sqlalchemy
from pytest_alembic.tests import (
    test_single_head_revision, test_up_down_consistency, test_upgrade
)

@pytest.fixture
def alembic_engine(tmp_path):
    return sqlalchemy.create_engine(f"sqlite:///{tmp_path}/t.db")

@pytest.mark.parametrize("i", range(5))
def test_migrated(i, alembic_runner, alembic_engine):
    alembic_runner.migrate_up_to("r2")
    with alembic_engine.connect() as c:
        assert c.execute(sqlalchemy.text("select count(*) from t2")).scalar() == 0
"""


def _alembic_project(gp, root):
    """Two linear revisions, each creating a table, and pytest-alembic's tests."""
    gp.write(f"{root}/pytest.ini", "[pytest]\n")
    gp.write(f"{root}/alembic.ini", "[alembic]\nscript_location = migrations\n")
    gp.write(f"{root}/migrations/env.py", _ALEMBIC_ENV)
    for rev, down in (("r1", None), ("r2", "r1")):
        gp.write(
            f"{root}/migrations/versions/{rev}.py",
            "import sqlalchemy as sa\nfrom alembic import op\n"
            f"revision, down_revision = {rev!r}, {down!r}\n"
            f"def upgrade(): op.create_table('t{rev[1]}', sa.Column('id', sa.Integer))\n"
            f"def downgrade(): op.drop_table('t{rev[1]}')\n",
        )
    gp.write(f"{root}/test_mig.py", _ALEMBIC_TESTS)


def gate_small_plugins(g, args, binary):
    print("== pytest-alembic / pytest-clarity / pytest-harvest ==")
    # setuptools: clarity imports pkg_resources, harvest distutils.
    gp = _plugin_gate(
        binary,
        args,
        "-small",
        ["pytest-alembic", "pytest-clarity", "pytest-harvest", "setuptools<81"],
    )
    _alembic_project(gp, "alembic")
    r = gp.run("-n", "3", cwd=str(gp.tmp / "alembic"))
    check(
        "pytest-alembic: a SQLite migration suite passes at -n 3",
        "8 passed" in r.stdout and r.returncode == 0,
        r.stdout[-600:] + r.stderr[-400:],
    )
    gp.write("clarity/test_diff.py", "def test_diff():\n    assert 'left word' == 'right word'\n")
    diffs = [gp.run("clarity", "-vv", "-n", n).stdout for n in ("0", "2")]
    check(
        "pytest-clarity: its diff reaches the failure output at -n 0 and -n 2",
        all("[pytest-clarity diff shown]" in d for d in diffs),
        diffs[1][-600:],
    )
    # The sleep keeps one worker from running all seven before the other starts.
    gp.write(
        "harvest/test_h.py",
        "import time\nimport pytest\n@pytest.mark.parametrize('i', range(6))\n"
        "def test_a(i): time.sleep(0.2)\n"
        "def test_z(module_results_dct):\n    assert len(module_results_dct) == 6\n",
    )
    r = gp.run("harvest", "-n", "0")
    check("pytest-harvest: the store is whole at -n 0", "7 passed" in r.stdout, r.stdout[-400:])
    r = gp.run("harvest", "-n", "2")
    check(
        "pytest-harvest: a worker's store holds only its own results at -n 2",
        "1 failed, 6 passed" in r.stdout and "FAILED harvest/test_h.py::test_z" in r.stdout,
        r.stdout[-600:],
    )


def gate_pytest_memray_limit_memory(g, args, binary):
    print("== pytest-memray (limit_memory enforced in parallel) ==")
    if WINDOWS:
        print("  skip: pytest-memray has no Windows support")
        return
    # limit_memory is enforced per test *process* by pytest-memray, independent
    # of the --memray report flag (the flag only drives the terminal summary,
    # which workers forward). So the marker must fire the same
    # way at -n 0 and under the pool: each worker tracks its own allocations, so
    # the over-limit test fails identically in both — parallel parity on the
    # feature, not just coexistence.
    mr_venv = Path(args.venv + "-memray").resolve()
    make_venv(mr_venv, extra_deps=["pytest-memray"])
    gm = Gate(binary, mr_venv)
    gm.write(
        "mem/test_mem.py",
        "import pytest\n"
        "@pytest.mark.limit_memory('30 MB')\n"
        "def test_under():\n"
        "    b = bytearray(1 * 1024 * 1024)\n"
        "    assert len(b) == 1048576\n"
        "@pytest.mark.limit_memory('5 MB')\n"
        "def test_over():\n"
        "    b = bytearray(50 * 1024 * 1024)\n"
        "    assert len(b) == 52428800\n",
    )
    r0 = gm.run("mem", "-n", "0")
    check(
        "memray: limit_memory enforced at -n 0",
        "1 failed, 1 passed" in r0.stdout,
        r0.stdout[-300:],
    )
    check(
        "memray: over-limit test named with its cap",
        "test_over" in r0.stdout and "limited to 5" in r0.stdout,
        r0.stdout[-400:],
    )
    r2 = gm.run("mem", "-n", "2")
    check(
        "memray: same enforcement under the pool (parallel parity)",
        "1 failed, 1 passed" in r2.stdout,
        r2.stdout[-300:],
    )
    r2 = gm.run("mem", "-n", "2", "--memray")
    check(
        "memray: --memray report forwarded from the workers",
        "MEMRAY REPORT" in r2.stdout and "test_under" in r2.stdout,
        r2.stdout[-400:],
    )


def gate_pytest_codspeed_coexists(g, args, binary):
    print("== pytest-codspeed (fixture/marker coexist; --codspeed runs under pool) ==")
    # Isolated venv: codspeed also registers a `benchmark` fixture (would clash
    # with pytest-benchmark). Verdict under test: ⚠️ (top-50 #45). Without
    # --codspeed the benchmark fixture + @mark.benchmark just run the target once
    # and must pass under the pool and at -n 0 (coexistence); with --codspeed the
    # measurement pass (walltime simulation absent valgrind) must complete under
    # the pool without crashing.
    cs_venv = Path(args.venv + "-codspeed").resolve()
    make_venv(cs_venv, extra_deps=["pytest-codspeed"])
    gc = Gate(binary, cs_venv)
    gc.write(
        "cs/test_cs.py",
        "import pytest\n"
        "@pytest.mark.benchmark\n"
        "def test_marked():\n"
        "    assert sum(range(10)) == 45\n"
        "def test_fixture(benchmark):\n"
        "    assert benchmark(lambda: sum(range(10))) == 45\n",
    )
    r = gc.run("cs", "-n", "2")
    check("codspeed: fixture+marker coexist under pool", "2 passed" in r.stdout, r.stdout[-300:])
    r = gc.run("cs", "-n", "0")
    check("codspeed: 2 passed at -n 0", "2 passed" in r.stdout, r.stdout[-300:])
    r = gc.run("cs", "-n", "2", "--codspeed", timeout=180)
    check(
        "codspeed: --codspeed measurement completes under pool",
        "2 passed" in r.stdout,
        r.stdout[-300:],
    )
    check(
        "codspeed: results table forwarded from the workers",
        "Benchmark Results" in r.stdout and "test_fixture" in r.stdout,
        r.stdout[-600:],
    )


def _plugin_gate(binary, args, suffix, deps):
    """Make (or reuse) an isolated venv for one plugin and return a Gate."""
    venv = Path(args.venv + suffix).resolve()
    make_venv(venv, extra_deps=deps)
    return Gate(binary, venv)


# One passing + one failing test — the fixture several coexistence gates reuse.
_OK_BAD = "def test_ok():\n    assert True\ndef test_bad():\n    assert False\n"


def gate_pytest_subtests(g, args, binary):
    print("== pytest-subtests (sub-results ride the report hook) ==")
    # Each subtest emits its own report through the standard runtest hook, so a
    # failing subtest must surface as a distinct failure under the pool, keyed to
    # its worker — proving sub-reports survive the streamed merge.
    gs = _plugin_gate(binary, args, "-subtests", ["pytest-subtests"])
    gs.write(
        "st/test_st.py",
        "def test_all_pass(subtests):\n"
        "    for i in range(3):\n"
        "        with subtests.test(msg='ok', i=i):\n"
        "            assert i >= 0\n"
        "def test_one_sub_fails(subtests):\n"
        "    for i in range(3):\n"
        "        with subtests.test(msg='chk', i=i):\n"
        "            assert i != 1\n",
    )
    r = gs.run("st", "-n", "2")
    # pytest's accounting: the failing subtest and its parent each count as
    # failed (pytest prints "2 failed, 1 passed" for this file).
    check(
        "subtests: clean + failing test both reported",
        "2 failed, 1 passed" in r.stdout,
        r.stdout[-300:],
    )
    check(
        "subtests: failing subtest attributed",
        "failed subtest" in r.stdout and "test_one_sub_fails" in r.stdout,
        r.stdout[-400:],
    )


def gate_pytest_check(g, args, binary):
    print("== pytest-check (soft multi-assert) ==")
    # A soft-assert test collects multiple failures in one test; all must survive
    # to the merged report under the pool (not just the first).
    gc = _plugin_gate(binary, args, "-check", ["pytest-check"])
    gc.write(
        "chk/test_chk.py",
        "import pytest_check as check\n"
        "def test_soft_multi():\n"
        "    check.equal(1, 2)\n"
        "    check.equal(3, 3)\n"
        "    check.is_true(False)\n"
        "def test_soft_clean():\n"
        "    check.equal(5, 5)\n",
    )
    r = gc.run("chk", "-n", "2")
    check("check: soft failures collected", "1 failed, 1 passed" in r.stdout, r.stdout[-300:])
    check(
        "check: both soft failures survive the merge",
        "Failed Checks: 2" in r.stdout,
        r.stdout[-400:],
    )


def gate_pytest_unordered(g, args, binary):
    print("== pytest-unordered (assertion helper) ==")
    gu = _plugin_gate(binary, args, "-unordered", ["pytest-unordered"])
    gu.write(
        "uo/test_uo.py",
        "from pytest_unordered import unordered\n"
        "def test_uo():\n"
        "    assert [1, 2, 3] == unordered([3, 1, 2])\n",
    )
    r = gu.run("uo", "-n", "2")
    check("unordered: helper works under pool", "1 passed" in r.stdout, r.stdout[-300:])


def gate_pytest_base_url(g, args, binary):
    print("== pytest-base-url (--base-url fixture) ==")
    gb = _plugin_gate(binary, args, "-baseurl", ["pytest-base-url"])
    gb.write(
        "bu/test_bu.py",
        "def test_bu(base_url):\n    assert base_url == 'https://example.test'\n",
    )
    r = gb.run("bu", "-n", "2", "--base-url", "https://example.test")
    check("base-url: fixture delivered to every worker", "1 passed" in r.stdout, r.stdout[-300:])


def gate_pytest_env(g, args, binary):
    print("== pytest-env (ini env applied per worker) ==")
    # Its pytest_load_initial_conftests hook must run in every worker session,
    # so the ini-set var is visible on whichever worker runs the test.
    ge = _plugin_gate(binary, args, "-env", ["pytest-env"])
    ge.write("pe/pytest.ini", "[pytest]\nenv =\n    PYTEST_ENV_MARKER=hello123\n")
    ge.write(
        "pe/test_env.py",
        "import os\n"
        "def test_a():\n    assert os.environ.get('PYTEST_ENV_MARKER') == 'hello123'\n"
        "def test_b():\n    assert os.environ.get('PYTEST_ENV_MARKER') == 'hello123'\n",
    )
    r = ge.run(".", "-n", "2", cwd=ge.tmp / "pe")
    check("env: ini env set on every worker", "2 passed" in r.stdout, r.stdout[-300:])


def gate_pytest_repeat(g, args, binary):
    print("== pytest-repeat (copies distribute, none lost or doubled) ==")
    # @mark.repeat(3) wins over --count 2 for test_a; test_b gets 2 copies.
    # Each copy records its nodeid, so a drop or a double run shows up.
    gr = _plugin_gate(binary, args, "-repeat", ["pytest-repeat"])
    seen = gr.tmp / "rp-seen"
    seen.mkdir(exist_ok=True)
    gr.write(
        "rp/test_rp.py",
        "import os, uuid, pytest\n"
        "def _rec(request):\n"
        "    d = os.environ['RP_SEEN']\n"
        "    with open(os.path.join(d, uuid.uuid4().hex), 'w') as f:\n"
        "        f.write(request.node.nodeid)\n"
        "@pytest.mark.repeat(3)\n"
        "def test_a(request):\n    _rec(request)\n"
        "def test_b(request):\n    _rec(request)\n",
    )
    r = gr.run("rp", "-n", "2", "--count", "2", env_extra={"RP_SEEN": str(seen)})
    ids = sorted(p.read_text().split("::")[-1] for p in seen.iterdir())
    want = ["test_a[1-3]", "test_a[2-3]", "test_a[3-3]", "test_b[1-2]", "test_b[2-2]"]
    check("repeat: 5 copies pass under pool", "5 passed" in r.stdout, r.stdout[-300:])
    check("repeat: each copy ran exactly once", ids == want, f"{ids}")


def gate_pytest_httpx(g, args, binary):
    print("== pytest-httpx (per-test httpx mock) ==")
    # httpx_mock is function-scoped; each test's mocked transport must be isolated
    # per worker (no shared master state).
    gh = _plugin_gate(binary, args, "-httpx", ["pytest-httpx", "httpx"])
    gh.write(
        "hx/test_hx.py",
        "import httpx\n"
        "def test_mock(httpx_mock):\n"
        "    httpx_mock.add_response(json={'ok': True})\n"
        "    assert httpx.get('https://x.test/api').json() == {'ok': True}\n",
    )
    r = gh.run("hx", "-n", "2")
    check("httpx: per-test mock works under pool", "1 passed" in r.stdout, r.stdout[-300:])


SOCKET_TESTS = """
import socket

import pytest


def reach():
    s = socket.socket()
    s.settimeout(0.2)
    try:
        s.connect(("192.0.2.1", 80))
    except OSError:
        pass
    finally:
        s.close()


def test_external():
    reach()


@pytest.mark.allow_hosts(["192.0.2.1"])
def test_allowed():
    reach()


def test_local():
    srv = socket.socket()
    srv.bind(("127.0.0.1", 0))
    srv.listen()
    socket.create_connection(srv.getsockname()).close()
    srv.close()
"""


def gate_pytest_socket(g, args, binary):
    print("== pytest-socket (--allow-hosts under the pool) ==")
    # The docs send users from doctor's NETWORK ACCESS to pytest-socket's
    # --allow-hosts to fail hidden calls: it must hold on every worker, and
    # coexist with the doctor's own connect patch.
    gs = _plugin_gate(binary, args, "-socket", ["pytest-socket"])
    gs.write("so/test_so.py", SOCKET_TESTS)
    for extra in ([], ["--doctor"]):
        r = gs.run("so", "-n", "2", *extra, "--", "--allow-hosts=127.0.0.1,::1")
        label = " with --doctor" if extra else ""
        check(
            f"pytest-socket: --allow-hosts fails the hidden call under the pool{label}",
            r.returncode == 1
            and "1 failed, 2 passed" in r.stdout
            and "test_external" in r.stdout
            and "SocketConnectBlockedError" in r.stdout,
            f"rc={r.returncode} " + r.stdout[-600:],
        )


FORKED_TESTS = """
import ctypes

import pytest

STATE = []


def test_leak_a():
    STATE.append(1)


def test_leak_b():
    assert STATE == []


@pytest.mark.forked
def test_segv():
    ctypes.string_at(0)
"""


def gate_pytest_forked(g, args, binary):
    print("== pytest-forked (per-test fork under the pool) ==")
    if WINDOWS:
        return  # fork() only
    # A crashed forked child comes back as one `when="???"` report; pytest
    # counts it failed, not as a setup/teardown error.
    gf = _plugin_gate(binary, args, "-forked", ["pytest-forked"])
    gf.write("fk/test_fk.py", FORKED_TESTS)
    r = gf.run("fk", "-n", "2", "--dist", "loadfile", "--output", "verbose", "--", "--forked")
    check(
        "pytest-forked: a crashed child counts as failed, state stays isolated",
        r.returncode == 1
        and "1 failed, 2 passed" in r.stdout
        and "error" not in r.stdout.splitlines()[-1]
        and "test_fk.py::test_segv FAILED" in r.stdout
        and "CRASHED with signal" in r.stdout,
        f"rc={r.returncode} " + r.stdout[-600:],
        # pytest-forked 1.7.5 can't marshal pytest 9.2's TestReport._id, so
        # every forked child exits 3, under plain pytest too. Fix pending
        # upstream: https://github.com/pytest-dev/pytest-forked/pull/112
        known_bug=True,
    )


def gate_pytest_dotenv(g, args, binary):
    print("== pytest-dotenv (.env applied per worker) ==")
    # Every worker process must load the .env, so env-dependent tests pass on
    # whichever worker runs them.
    gd = _plugin_gate(binary, args, "-dotenv", ["pytest-dotenv"])
    gd.write("de/.env", "DOTENV_MARKER=hello123\n")
    gd.write("de/pytest.ini", "[pytest]\nenv_files = .env\n")
    gd.write(
        "de/test_env.py",
        "import os\n"
        "def test_a():\n    assert os.environ.get('DOTENV_MARKER') == 'hello123'\n"
        "def test_b():\n    assert os.environ.get('DOTENV_MARKER') == 'hello123'\n",
    )
    r = gd.run(".", "-n", "2", cwd=gd.tmp / "de")
    check("dotenv: .env loaded on every worker", "2 passed" in r.stdout, r.stdout[-300:])


# Each test calls its own helper, so a profile's function names say which tests
# it holds.
_PROFILING_TESTS = 32
_PROFILING_SUITE = "".join(
    f"def helper_{i}():\n    return sum(range(100))\ndef test_{i}():\n    assert helper_{i}()\n"
    for i in range(_PROFILING_TESTS)
)


def _profiled_helpers(prof):
    """Calls per `helper_N` function in one .prof file (a marshalled dict keyed
    by (file, line, function); the second value is the call count)."""
    if not prof.exists():
        return {}
    stats = marshal.loads(prof.read_bytes())
    return {key[2]: v[1] for key, v in stats.items() if key[2].startswith("helper_")}


def gate_pytest_profiling_pool(g, args, binary):
    print("== pytest-profiling (one merged profile) ==")
    # Every worker wrote and read back the same prof/combined.prof: a torn read
    # raised in the plugin's summary and turned a green run red. Now workers
    # write per-test files only and the replay session combines them.
    gp = _plugin_gate(binary, args, "-profiling", ["pytest-profiling"])
    gp.write("pp/test_pp.py", _PROFILING_SUITE)
    once = {f"helper_{i}": 1 for i in range(_PROFILING_TESTS)}
    cwd = gp.tmp / "pp"
    combined = cwd / "prof" / "combined.prof"
    # Repeated in one directory: the race was intermittent, and an earlier
    # run's files must not be counted again.
    bad = []
    for _ in range(5):
        r = gp.run("-n", "4", "--profile", cwd=str(cwd))
        if (
            r.returncode != 0
            or f"{_PROFILING_TESTS} passed" not in r.stdout
            or r.stdout.count("Profiling (from ") != 1
            or _profiled_helpers(combined) != once
        ):
            bad.append(f"rc={r.returncode} " + r.stdout[-300:] + r.stderr[-300:])
    check(
        "profiling: -n 4 --profile is green with one whole-suite profile and table, 5 of 5",
        not bad,
        "\n".join(bad),
    )
    workers = [p for p in (cwd / "prof").glob("gw*") if any(p.glob("test_*.prof"))]
    check(
        "profiling: per-test files are per worker, combined.prof is not",
        len(workers) > 1 and not list((cwd / "prof").glob("gw*/combined.prof")),
        str(workers),
    )

    # Without graphviz the plugin prints its own error: once either way.
    r = gp.run("-n", "4", "--profile-svg", "--pstats-dir", "out", cwd=str(cwd))
    svg = r.stdout.count("SVG profile created in ") + r.stdout.count("Error when executing: ")
    check(
        "profiling: --profile-svg and --pstats-dir produce one merged result",
        r.returncode == 0 and svg == 1 and _profiled_helpers(cwd / "out" / "combined.prof") == once,
        f"rc={r.returncode} svg={svg} " + r.stdout[-300:],
    )

    r = gp.run("-n", "0", "--profile", "--pstats-dir", "single", cwd=str(cwd))
    check(
        "profiling: -n 0 writes the same profile and prints its table",
        r.returncode == 0
        and r.stdout.count("Profiling (from ") == 1
        and _profiled_helpers(cwd / "single" / "combined.prof") == once,
        f"rc={r.returncode} " + r.stdout[-300:],
    )


def gate_pytest_snapshot(g, args, binary):
    print("== pytest-snapshot (--snapshot-update forces one process, assert under pool) ==")
    # --snapshot-update writes baselines; rstest runs it in one process even
    # under an explicit -n 4 (no same-file write races) and says so. Then the
    # snapshots assert under the pool: the parallel-safe half of the workflow.
    gs = _plugin_gate(binary, args, "-snapshot", ["pytest-snapshot"])
    gs.write(
        "sn/test_sn.py",
        "def test_snap(snapshot):\n    snapshot.assert_match('hello world\\n', 'greeting.txt')\n",
    )
    r = gs.run(".", "-n", "4", "--snapshot-update", cwd=gs.tmp / "sn")
    check(
        "snapshot: --snapshot-update at -n 4 runs in one process, with a note",
        "napshot" in r.stdout
        and "--snapshot-update runs the session in a single process" in r.stderr,
        r.stdout[-300:] + r.stderr[-300:],
    )
    r = gs.run(".", "-n", "2", cwd=gs.tmp / "sn")
    check("snapshot: asserts under pool", "1 passed" in r.stdout, r.stdout[-300:])


def gate_pytest_deadfixtures(g, args, binary):
    print("== pytest-deadfixtures (--dead-fixtures forces one process) ==")
    # A whole-suite scan that prints its own report: under the pool the worker's
    # stdout went to /dev/null and the report was lost.
    gd = _plugin_gate(binary, args, "-deadfixtures", ["pytest-deadfixtures"])
    gd.write(
        "df/test_df.py",
        "import pytest\n"
        "@pytest.fixture\ndef never_used_fx():\n    return 1\n"
        "def test_a():\n    pass\n",
    )
    r = gd.run("df", "-n", "2", "--dead-fixtures")
    check("deadfixtures: report printed at -n 2", "never_used_fx" in r.stdout, r.stdout[-400:])


def gate_pytest_factoryboy(g, args, binary):
    print("== pytest-factoryboy (registered factory fixtures) ==")
    gf = _plugin_gate(binary, args, "-factoryboy", ["pytest-factoryboy", "factory_boy"])
    gf.write(
        "fb/test_fb.py",
        "import factory\n"
        "from pytest_factoryboy import register\n"
        "class User:\n"
        "    def __init__(self, name):\n        self.name = name\n"
        "class UserFactory(factory.Factory):\n"
        "    class Meta:\n        model = User\n"
        "    name = 'alice'\n"
        "register(UserFactory)\n"
        "def test_fb(user):\n    assert user.name == 'alice'\n",
    )
    r = gf.run("fb", "-n", "2")
    check("factoryboy: generated fixture on worker", "1 passed" in r.stdout, r.stdout[-300:])


def gate_pytest_mypy(g, args, binary):
    print("== pytest-mypy (seeded stash path, no dead-master-path crash) ==")
    # pytest-mypy's worker branch reads workerinput["mypy_config_stash_serialized"]
    # (top-100 #97), a key only its xdist CONTROLLER sets. Under rstest every
    # process has workerinput but none is the controller, so the worker branch
    # read a key nobody set -> KeyError aborting configure at -n>=2 (same
    # dead-master-path class as random-order). rstest now seeds a unique per-worker
    # results-cache path; mypy runs lazily per worker (MypyResults.from_session).
    gm = _plugin_gate(binary, args, "-mypy", ["pytest-mypy"])
    # A clean file (mypy passes) and one with a return-type error (mypy fails);
    # both carry a real test so we also see the tests execute alongside the mypy
    # items under the pool.
    gm.write(
        "mp/test_good.py",
        "def add(a: int, b: int) -> int:\n    return a + b\n\n\n"
        "def test_add():\n    assert add(1, 2) == 3\n",
    )
    gm.write(
        "mp/test_bad.py",
        # Declared -> str but returns int: mypy reports an incompatible return.
        "def wrong(a: int) -> str:\n    return a\n\n\n"
        "def test_wrong_runs():\n    assert wrong(1) == 1\n",
    )
    r = gm.run("mp", "-n", "2", "--mypy", timeout=180)
    out = r.stdout + r.stderr
    # The dead-master-path signature is a KeyError on the un-seeded stash key and
    # a dead id-carrier worker. (A plain "KeyError" substring is too broad — the
    # mypy-status item's expected type-error failure renders pluggy source that
    # literally contains `except KeyError`.) Assert the SPECIFIC key is gone and
    # no worker died at collection.
    check(
        "mypy: no dead-master-path crash at -n>=2",
        "mypy_config_stash_serialized" not in out
        and "died before reporting" not in out
        and "<internalerror>" not in out.lower(),
        out[-600:],
    )
    check(
        "mypy: type error surfaced under the pool (mypy actually ran per worker)",
        r.returncode != 0 and ("error:" in out or "mypy" in out.lower()),
        f"rc={r.returncode} " + out[-500:],
    )
    # Parity: the same type error surfaces at -n 0 (single session, plugin's own
    # controller branch — the path rstest is standing in for under the pool).
    r0 = gm.run("mp", "-n", "0", "--mypy", timeout=180)
    out0 = r0.stdout + r0.stderr
    check(
        "mypy: same type error at -n 0 (behavior parity)",
        r0.returncode != 0 and ("error:" in out0 or "mypy" in out0.lower()),
        f"rc={r0.returncode} " + out0[-500:],
    )


def gate_pytest_httpserver(g, args, binary):
    print("== pytest-httpserver (per-test local server) ==")
    gh = _plugin_gate(binary, args, "-httpserver", ["pytest-httpserver"])
    gh.write(
        "hs/test_hs.py",
        "import json, urllib.request\n"
        "def test_srv(httpserver):\n"
        "    httpserver.expect_request('/ping').respond_with_json({'pong': True})\n"
        "    url = httpserver.url_for('/ping')\n"
        "    assert json.load(urllib.request.urlopen(url)) == {'pong': True}\n",
    )
    r = gh.run("hs", "-n", "2")
    check("httpserver: per-test server on its own port", "1 passed" in r.stdout, r.stdout[-300:])


def gate_pytest_bdd(g, args, binary):
    print("== pytest-bdd (.feature-generated items per worker) ==")
    # pytest-bdd 9.0.0 reads FixtureManager internals pytest 9.2 renamed;
    # 9.0.1 is the first release that runs on 9.2.
    gb = _plugin_gate(binary, args, "-bdd", ["pytest-bdd>=9.0.1"])
    gb.write(
        "bd/add.feature",
        "Feature: calc\n"
        "  Scenario: add two numbers\n"
        "    Given I have 1 and 2\n"
        "    When I add them\n"
        "    Then the result is 3\n",
    )
    gb.write(
        "bd/test_bdd.py",
        "from pytest_bdd import scenario, given, when, then\n"
        "@scenario('add.feature', 'add two numbers')\n"
        "def test_add():\n    pass\n"
        "@given('I have 1 and 2', target_fixture='nums')\n"
        "def nums():\n    return {'a': 1, 'b': 2, 'r': None}\n"
        "@when('I add them')\n"
        "def add(nums):\n    nums['r'] = nums['a'] + nums['b']\n"
        "@then('the result is 3')\n"
        "def check_it(nums):\n    assert nums['r'] == 3\n",
    )
    r = gb.run(".", "-n", "2", cwd=gb.tmp / "bd")
    check("bdd: scenario runs under pool", "1 passed" in r.stdout, r.stdout[-300:])


def gate_pytest_custom_exit_code(g, args, binary):
    print("== pytest-custom-exit-code (flags apply to rstest's merged exit status) ==")
    # The plugin rewrites each worker's session status, never the merged one
    # rstest exits with; rstest applies --suppress-tests-failed-exit-code itself.
    gc = _plugin_gate(binary, args, "-customexit", ["pytest-custom-exit-code"])
    gc.write("ce/test_ce.py", _OK_BAD)
    r = gc.run("ce", "-n", "2", "--suppress-tests-failed-exit-code")
    check(
        "custom-exit-code: --suppress-tests-failed-exit-code greens a failing pool run",
        "1 failed, 1 passed" in r.stdout and r.returncode == 0,
        f"rc={r.returncode} " + r.stdout[-300:],
    )
    r = gc.run("ce", "-n", "2")
    check(
        "custom-exit-code: without the flag a failing pool run still exits 1",
        r.returncode == 1,
        f"rc={r.returncode} " + r.stdout[-300:],
    )


def gate_pytest_timeouts(g, args, binary):
    print("== pytest-timeouts (coexists; native --timeout/--worker-timeout) ==")
    if WINDOWS:
        print("  skip: pytest-timeouts uses signal.SIGALRM (Unix only)")
        return
    gt = _plugin_gate(binary, args, "-timeouts", ["pytest-timeouts"])
    gt.write("to/test_to.py", "def test_1():\n    assert True\ndef test_2():\n    assert True\n")
    r = gt.run("to", "-n", "2")
    check("timeouts: coexists under the pool", "2 passed" in r.stdout, r.stdout[-300:])
