"""e2e gate sections: plugins."""

import contextlib
import json
import marshal
import os
import shutil
import subprocess
import time
from pathlib import Path

from _harness import (
    BASE_DEPS,
    CRASH,
    CRASHLOOP,
    DOCTEST_MOD,
    MP_SPAWN,
    NODECRASH_CONFTEST,
    NODECRASH_TEST,
    NODEHOOKS_CONFTEST,
    NODEHOOKS_TEST,
    NODEONEARG_CONFTEST,
    WINDOWS,
    Gate,
    check,
    clear_hook_log,
    find_python,
    make_venv,
    read_hook_log,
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


def gate_pytest_randomly_real_plugin(g, args, binary):
    print("== pytest-randomly (real plugin) ==")
    # Isolated venv: pytest-randomly shuffles collection order, so installing
    # it in the shared venv would break the source-order / lazy-order checks.
    # Here we prove the real plugin consumes rstest's synthesized workerinput
    # seed at -n >= 2 instead of KeyError-ing (the bug this PR fixes).
    rnd_venv = Path(args.venv + "-randomly").resolve()
    make_venv(rnd_venv, extra_deps=["pytest-randomly"])
    gr = Gate(binary, rnd_venv)
    gr.write(
        "rnd/test_rnd.py",
        "def test_a(): pass\n"
        "def test_b(): pass\n"
        "def test_c(): pass\n"
        # pytest-randomly resolves --randomly-seed from workerinput per worker.
        # A missing key -> KeyError at configure (no pass); a plugin that
        # ignored our key -> resolved seed != our derivation. Asserting the
        # plugin's *resolved* option (not just the raw workerinput value)
        # proves it actually consumed the key we synthesize.
        "def test_seed_consumed(request):\n"
        "    resolved = request.config.getoption('randomly_seed')\n"
        "    wi = request.config.workerinput\n"
        "    assert resolved == (int(wi['testrun_uid'], 16) & 0xFFFFFFFF)\n",
    )
    # Pin the run uid so a second invocation derives the same seed: same uid
    # -> same seed -> same shuffle. Reproducibility, end to end through the
    # real plugin.
    uid = "abc123def456789"
    r = gr.run("rnd", "-n", "2", env_extra={"RSTEST_RUN_UID": uid})
    check(
        "randomly: consumes synthesized seed, no crash at -n 2",
        "4 passed" in r.stdout,
        r.stdout[-400:],
    )
    r = gr.run("rnd", "-n", "2", env_extra={"RSTEST_RUN_UID": uid})
    check("randomly: reproducible seed with pinned uid", "4 passed" in r.stdout, r.stdout[-400:])

    # Same suite with pytest-xdist also installed (the staged-rollout setup):
    # randomly then registers XdistHooks, whose configure_node must not
    # overwrite the broadcast seed with its unresolved "default" (TypeError in
    # _reseed on every file before the fix).
    rx_venv = Path(args.venv + "-randomly-xdist").resolve()
    make_venv(rx_venv, extra_deps=["pytest-randomly", "pytest-xdist"])
    gx = Gate(binary, rx_venv)
    gx.write("rnd/test_rnd.py", (gr.tmp / "rnd" / "test_rnd.py").read_text())
    r = gx.run("rnd", "-n", "2", env_extra={"RSTEST_RUN_UID": uid})
    check(
        "randomly + xdist installed: broadcast seed survives XdistHooks, no crash at -n 2",
        "4 passed" in r.stdout,
        r.stdout[-400:] + r.stderr[-400:],
    )
    # An explicit --randomly-seed=N resolves to an int before configure_node
    # copies it, so it must win over the broadcast seed (what a master sends).
    gx.write(
        "rnd_seed/test_seed.py",
        "def test_explicit_seed_wins(request):\n"
        "    assert request.config.getoption('randomly_seed') == 1234\n"
        "    assert request.config.workerinput['randomly_seed'] == 1234\n",
    )
    r = gx.run("rnd_seed", "-n", "2", "-p", "randomly", "--randomly-seed=1234")
    check(
        "randomly + xdist installed: an explicit --randomly-seed=N wins at -n 2",
        r.returncode == 0 and "1 passed" in r.stdout,
        f"rc={r.returncode} " + r.stdout[-400:] + r.stderr[-400:],
    )


def gate_looponfail_with_xdist(g, args, binary):
    print("== --looponfail refused / switched off (xdist installed) ==")
    # xdist's loop-on-fail mode takes each worker session over and the run
    # never finishes. rstest refuses it on its command line and switches it off
    # in the worker when it comes from ini addopts.
    lf_venv = Path(args.venv + "-looponfail-xdist").resolve()
    make_venv(lf_venv, extra_deps=["pytest-xdist"])
    gx = Gate(binary, lf_venv)
    gx.write("lf/test_lf.py", "def test_a():\n    assert True\ndef test_b():\n    assert True\n")
    lf = str(gx.tmp / "lf")
    # On rstest's command line: refused up front, pointing at --watch.
    for flag in ("--looponfail", "-fv"):
        r = gx.run("-n", "2", flag, cwd=lf)
        check(
            f"{flag}: refused with a pointer to --watch",
            r.returncode == 1 and "--watch" in r.stderr,
            f"rc={r.returncode} " + (r.stdout + r.stderr)[-400:],
        )
    # From ini addopts (rstest can't see it): switched off in the worker, so the
    # run completes instead of xdist's loop-on-fail taking the session over.
    gx.write("lf/pytest.ini", "[pytest]\naddopts = --looponfail\n")
    for n in ("2", "0"):
        r = gx.run("-n", n, cwd=lf, timeout=60)
        check(
            f"addopts --looponfail at -n {n}: run completes",
            r.returncode == 0 and "2 passed" in (r.stdout + r.stderr),
            f"rc={r.returncode} " + (r.stdout + r.stderr)[-400:],
        )


def gate_xdist_removal_trial_flaky(g, args, binary):
    print("== xdist-removal-check --xdist-trial: flaky vs needs xdist ==")
    # The trial runs the suite once with pytest-xdist loaded, once hidden. A
    # test that only happened to fail in the hidden run is flaky: re-run, it
    # passes, and it must not block the uninstall. A test that needs xdist
    # fails every re-run and still blocks.
    venv = Path(args.venv + "-xdist").resolve()
    make_venv(venv, extra_deps=["pytest-xdist"])
    gx = Gate(binary, venv)
    count = gx.tmp / "xr_runs"
    gx.write(
        "xr/test_flaky.py",
        "import os\n"
        "def test_flaky():\n"
        "    # passes, then fails once (the hidden run), then passes again\n"
        "    p = os.environ['XR_COUNT']\n"
        "    n = int(open(p).read()) + 1 if os.path.exists(p) else 1\n"
        "    open(p, 'w').write(str(n))\n"
        "    assert n != 2\n",
    )
    xr = str(gx.tmp / "xr")
    count.unlink(missing_ok=True)
    r = gx.run("xdist-removal-check", "--xdist-trial", cwd=xr, env_extra={"XR_COUNT": str(count)})
    out = r.stdout + r.stderr
    check(
        "xdist trial: a flaky failure doesn't block the removal",
        r.returncode == 0 and "==> ready" in out and "flaky" in out and "test_flaky" in out,
        f"rc={r.returncode} " + out[-600:],
    )
    gx.write(
        "xr/test_needs.py",
        "def test_needs_xdist(request):\n"
        "    assert request.config.pluginmanager.hasplugin('xdist')\n",
    )
    count.unlink(missing_ok=True)
    r = gx.run("xdist-removal-check", "--xdist-trial", cwd=xr, env_extra={"XR_COUNT": str(count)})
    out = r.stdout + r.stderr
    regressed = out.split("fail or skip without it:")[-1].split("==>")[0]
    check(
        "xdist trial: a test that needs xdist still blocks, the flaky one doesn't",
        r.returncode == 1 and "test_needs_xdist" in regressed and "test_flaky" not in regressed,
        f"rc={r.returncode} " + out[-600:],
    )


def gate_pytest_rerunfailures_xdist_no_sock_port_(g, args, binary):
    print("== pytest-rerunfailures + xdist (no sock_port KeyError) ==")
    # rerunfailures+xdist reads workerinput["sock_port"], a key only an xdist
    # master sets; with no master rstest KeyError'd at -n>=2. rstest now drops
    # the plugin in pytest_cmdline_main and owns reruns. xdist reproduces it.
    rf_venv = Path(args.venv + "-rerunfailures").resolve()
    make_venv(rf_venv, extra_deps=["pytest-rerunfailures", "pytest-xdist"])
    grf = Gate(binary, rf_venv)
    grf.write(
        "rf/test_rf.py",
        "import pytest\n"
        "_calls = {}\n"
        "@pytest.mark.flaky(reruns=2)\n"
        "def test_recovers():\n"
        "    n = _calls.get('x', 0) + 1\n"
        "    _calls['x'] = n\n"
        "    assert n > 1\n"
        "def test_a(): assert True\n"
        "def test_b(): assert True\n",
    )
    r = grf.run("rf", "-n", "2", "--reruns", "2")
    check(
        "rerunfailures+xdist: no sock_port KeyError at -n 2",
        "sock_port" not in (r.stdout + r.stderr),
        (r.stdout + r.stderr)[-500:],
    )
    check(
        "rerunfailures+xdist: session completes, flaky recovered natively",
        r.returncode == 0 and "passed" in r.stdout and "failed" not in r.stdout,
        f"rc={r.returncode} " + (r.stdout + r.stderr)[-400:],
    )
    # -n 0: no RSTEST_WORKER_ID, so the plugin is NOT neutralized and keeps its
    # native single-process behavior (no sock_port branch, no crash).
    r = grf.run("rf", "-n", "0")
    check(
        "rerunfailures: -n 0 keeps native plugin, no crash",
        r.returncode == 0 and "sock_port" not in (r.stdout + r.stderr),
        f"rc={r.returncode} " + (r.stdout + r.stderr)[-400:],
    )


def gate_pdb_with_addopts_n_and_xdist(g, args, binary):
    print("== --pdb with addopts -n and pytest-xdist installed ==")
    # xdist's tryfirst pytest_cmdline_main raised "--pdb is incompatible with
    # distributing tests" from a leftover `addopts = -n 4` before rstest's
    # pytest_configure neutralized xdist. rstest's cmdline_main wrapper now
    # zeroes the distribution options before any impl runs.
    gx = _plugin_gate(binary, args, "-xdist", ["pytest-xdist"])
    gx.write("px/pytest.ini", "[pytest]\naddopts = -n 4\n")
    gx.write("px/test_px.py", "def test_ok():\n    assert True\n")
    r = gx.run("--pdb", cwd=str(gx.tmp / "px"))
    out = r.stdout + r.stderr
    check(
        "--pdb + addopts -n + xdist: no 'incompatible with distributing' error",
        "incompatible with distributing" not in out,
        out[-500:],
    )
    check(
        "--pdb + addopts -n + xdist: session runs and passes",
        r.returncode == 0 and "1 passed" in out,
        f"rc={r.returncode} " + out[-400:],
    )
    # The pool still runs with the leftover addopts (neutralized, no nesting).
    r = gx.run("-n", "2", cwd=str(gx.tmp / "px"))
    check(
        "addopts -n + xdist: pool run unaffected",
        r.returncode == 0 and "1 passed" in r.stdout,
        f"rc={r.returncode} " + (r.stdout + r.stderr)[-400:],
    )


def gate_pytest_retry_xdist_server_port_self_prov(g, args, binary):
    print("== pytest-retry + xdist (server_port self-provision) ==")
    # pytest-retry gates master vs worker on xdist + numprocesses; rstest keeps
    # numprocesses visible so each worker self-provisions a ReportServer (master
    # branch) and never reads the sourceless workerinput["server_port"].
    rt_venv = Path(args.venv + "-retry").resolve()
    make_venv(rt_venv, extra_deps=["pytest-retry", "pytest-xdist"])
    grt = Gate(binary, rt_venv)
    grt.write(
        "rt/test_rt.py",
        "import pytest\n"
        "from pytest_retry import retry_plugin\n"
        "from pytest_retry.server import ReportServer, ClientReporter\n"
        "_a = {}\n"
        "def test_retry_recovers():\n"
        # Only pytest-retry's --retries can pass this: no rstest --reruns, no
        # @mark.flaky. Fails on attempt 1, passes on attempt 2.
        "    _a['x'] = _a.get('x', 0) + 1\n"
        "    assert _a['x'] >= 2\n"
        "def test_master_branch(request):\n"
        # Prove the plugin self-provisioned (master), not the server_port client
        # branch - the direct evidence that the KeyError path is never taken.
        "    rep = retry_plugin.retry_manager.reporter\n"
        "    assert isinstance(rep, ReportServer), type(rep).__name__\n"
        "    assert not isinstance(rep, ClientReporter)\n"
        "    assert request.config.getoption('numprocesses', False)\n"
        "def test_real_failure_survives_retries():\n"
        # Retry must not mask a genuine always-failure.
        "    assert False\n",
    )
    r = grt.run("rt", "-n", "2", "--retries", "2")
    check(
        "retry+xdist: no server_port KeyError at -n 2",
        "server_port" not in (r.stdout + r.stderr) and "KeyError" not in (r.stdout + r.stderr),
        (r.stdout + r.stderr)[-500:],
    )
    check(
        "retry+xdist: master branch taken, engine recovers, real failure survives",
        r.returncode == 1 and "1 failed, 2 passed" in r.stdout,
        f"rc={r.returncode} " + (r.stdout + r.stderr)[-400:],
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


def gate_testnodedown_for_crashed_workers(g, args, binary):
    print("== testnodedown for crashed workers ==")
    g.write("nodecrash/conftest.py", NODECRASH_CONFTEST)
    g.write("nodecrash/test_crashy.py", NODECRASH_TEST)
    crash_log = g.tmp / "node_crash.log"
    clear_hook_log(crash_log)
    r = g.run("nodecrash", "-n", "2", env_extra={"NODE_HOOK_LOG": str(crash_log)})
    text = read_hook_log(crash_log)
    ups = {line.split(":", 1)[1] for line in text.splitlines() if line.startswith("up:")}
    downs = {line.split(":", 1)[1] for line in text.splitlines() if line.startswith("down:")}
    check(
        "every provisioned ident torn down (incl. crashed worker's)",
        ups and ups == downs,
        f"ups={sorted(ups)} downs={sorted(downs)}\n" + r.stdout[-200:],
    )
    check("crash still attributed", "crashed while running" in r.stdout, r.stdout[-300:])


def gate_xdist_master_side_hooks(g, args, binary):
    print("== xdist master-side hooks ==")
    g.write("nodehooks/conftest.py", NODEHOOKS_CONFTEST)
    g.write("nodehooks/test_node.py", NODEHOOKS_TEST)
    node_log = g.tmp / "node_hooks.log"
    clear_hook_log(node_log)
    r = g.run("nodehooks", "-n", "2", env_extra={"NODE_HOOK_LOG": str(node_log)})
    check("configure_node fills workerinput", "2 passed" in r.stdout, r.stdout[-300:])
    log_text = read_hook_log(node_log)
    check(
        "testnodedown fired per worker",
        "down:follower_gw0" in log_text and "down:follower_gw1" in log_text,
        log_text,
    )
    check("testnodeready fired", "ready:gw0" in log_text, log_text)


def gate_one_arg_pytest_testnodedown(g, args, binary):
    print("== one-arg pytest_testnodedown ==")
    g.write("nodeonearg/conftest.py", NODEONEARG_CONFTEST)
    # Two tests so both workers get real work (scheduling may still put both
    # on gw0, but every worker fires its own testnodedown regardless).
    g.write("nodeonearg/test_node.py", "def test_a(): assert True\n\n\ndef test_b(): assert True\n")
    oa_log = g.tmp / "node_onearg.log"
    clear_hook_log(oa_log)
    r = g.run("nodeonearg", "-n", "2", env_extra={"NODE_HOOK_LOG": str(oa_log)})
    oa_text = read_hook_log(oa_log)
    check("one-arg testnodedown: run not crashed", "2 passed" in r.stdout, r.stdout[-300:])
    check(
        "one-arg testnodedown fired (no error= TypeError)",
        "down:oa_gw0" in oa_text and "down:oa_gw1" in oa_text,
        oa_text + "\n" + r.stdout[-300:],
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
    # so it must be strictly faster than the baseline. 200ms is +900%.
    gb.run("bmc", "-n", "2", store, "--benchmark-save=base", env_extra={"BM_SLEEP": "0.02"})
    cmp = ["bmc", "-n", "2", store, "--benchmark-compare=0001", "--benchmark-compare-fail=min:200%"]
    r = gb.run(*cmp, env_extra={"BM_SLEEP": "0"})
    check("benchmark: -n 2 compare-fail, no regression exits 0", r.returncode == 0, r.stdout[-300:])
    r = gb.run(*cmp, env_extra={"BM_SLEEP": "0.2"})
    check(
        "benchmark: -n 2 compare-fail, regression exits 1",
        r.returncode == 1 and "PerformanceRegression" in r.stdout,
        f"rc={r.returncode} {r.stdout[-300:]}",
    )
    check(
        "benchmark: compare-fail has no pool warning",
        "--benchmark-compare-fail" not in r.stderr,
        r.stderr[-300:],
    )


def gate_pytest_html_real_plugin(g, args, binary):
    print("== pytest-html (real plugin: ini --html at -n 0 and under the pool) ==")
    # rstest owns a command-line --html (native report, gated in reporting.py),
    # so the real plugin only sees --html when it comes from ini addopts or
    # after `--`. Its writer is gated on the xdist controller; under the pool
    # rstest replays the workers' reports into one controller-side session, so
    # the plugin writes the whole suite there too.
    gh = _plugin_gate(binary, args, "-html", ["pytest-html"])
    gh.write("hp/test_h.py", _OK_BAD)
    gh.write("hp/pytest.ini", "[pytest]\naddopts = --html=plugin.html\n")
    hp = gh.tmp / "hp"
    out = hp / "plugin.html"
    r = gh.run("-n", "0", cwd=hp)
    doc = out.read_text() if out.exists() else ""
    check(
        "html plugin: writes its own report at -n 0",
        "1 failed, 1 passed" in r.stdout and "pytest-html" in doc,
        f"exists={out.exists()} {r.stdout[-200:]}",
    )
    out.unlink(missing_ok=True)
    r = gh.run("-n", "2", cwd=hp)
    doc = out.read_text() if out.exists() else ""
    check(
        "html plugin: writes the whole suite at -n 2 (replayed reports)",
        "1 failed, 1 passed" in r.stdout and "1 Failed" in doc and "1 Passed" in doc,
        f"exists={out.exists()} {r.stdout[-200:]}",
    )
    # The documented recipe: `--` hands --html to pytest (and so the plugin).
    gh.write("hp/pytest.ini", "[pytest]\n")
    passed = hp / "passed.html"
    r = gh.run("-n", "0", "--", f"--html={passed}", cwd=hp)
    doc = passed.read_text() if passed.exists() else ""
    check(
        "html plugin: `-n 0 -- --html=...` reaches the plugin",
        "pytest-html" in doc,
        f"exists={passed.exists()} {r.stdout[-200:]}",
    )
    native = hp / "native.html"
    r = gh.run("-n", "0", "--html", str(native), cwd=hp)
    doc = native.read_text() if native.exists() else ""
    check(
        "html plugin: a command-line --html is rstest's native report, even at -n 0",
        native.exists() and "pytest-html" not in doc,
        f"exists={native.exists()}",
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

# The report-plugin gates' suite: a pass, a failure, a skip, spread over workers.
_SUITE = (
    "import pytest\n"
    "def test_ok():\n    assert True\n"
    "def test_bad():\n    assert False\n"
    "@pytest.mark.skip(reason='no')\ndef test_skipped():\n    pass\n"
)
_SUITE_TOTAL = 3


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


def gate_pytest_metadata(g, args, binary):
    print("== pytest-metadata (session metadata per worker) ==")
    gm = _plugin_gate(binary, args, "-metadata", ["pytest-metadata"])
    gm.write(
        "md/test_md.py",
        "def test_loaded(request):\n"
        "    assert request.config.pluginmanager.hasplugin('metadata')\n",
    )
    r = gm.run("md", "-n", "2")
    check("metadata: plugin active on workers", "1 passed" in r.stdout, r.stdout[-300:])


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


def gate_pytest_icdiff(g, args, binary):
    print("== pytest-icdiff (assertion-diff repr) ==")
    # icdiff rewrites the assertion diff into a side-by-side view; the rewrite
    # must reach the merged failure output from a worker.
    gi = _plugin_gate(binary, args, "-icdiff", ["pytest-icdiff"])
    gi.write(
        "ic/test_ic.py",
        "def test_diff():\n    assert {'a': 1, 'b': 2} == {'a': 1, 'b': 3}\n",
    )
    r = gi.run("ic", "-n", "2")
    check(
        "icdiff: side-by-side diff in worker failure",
        "1 failed" in r.stdout and "assert equals failed" in r.stdout,
        r.stdout[-400:],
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


def gate_pytest_allure(g, args, binary):
    print("== allure-pytest (per-test result files under pool) ==")
    # allure writes one <uuid>-result.json per test to --alluredir; each worker
    # writes its own, so the dir must hold one file per test after a pool run.
    ga = _plugin_gate(binary, args, "-allure", ["allure-pytest"])
    ga.write(
        "al/test_al.py",
        "def test_a1():\n    assert True\ndef test_a2():\n    assert True\n",
    )
    outdir = ga.tmp / "alluredir"
    shutil.rmtree(outdir, ignore_errors=True)
    r = ga.run("al", "-n", "2", f"--alluredir={outdir}")
    n = len(list(outdir.glob("*-result.json"))) if outdir.exists() else 0
    check(
        "allure: one result file per test written across workers",
        "2 passed" in r.stdout and n == 2,
        f"passed? {'2 passed' in r.stdout} result_files={n}",
    )


def gate_pytest_json_report_pool(g, args, binary):
    print("== pytest-json-report (whole-suite file under the pool) ==")
    # Report aggregators write from the xdist controller only. Under the pool
    # rstest replays every worker's reports into one controller-side session
    # after the run, so the file lists every test (top-100 #16).
    gj = _plugin_gate(binary, args, "-jsonreport", ["pytest-json-report"])
    gj.write("jr/test_jr.py", _SUITE)
    for n in ("0", "2"):
        out = gj.tmp / f"jr_n{n}.json"
        out.unlink(missing_ok=True)
        r = gj.run("jr", "-n", n, "--json-report", f"--json-report-file={out}")
        doc = json.loads(out.read_text()) if out.exists() else {}
        check(
            f"json-report: every test at -n {n}",
            doc.get("summary", {}).get("total") == _SUITE_TOTAL
            and doc.get("summary", {}).get("failed") == 1,
            f"summary={doc.get('summary')} {r.stdout[-300:]}",
        )
    # A worker that dies mid-test: the test shows as failed in the file, as
    # xdist's controller reports it.
    gj.write("jrcrash/test_c.py", "import os\ndef test_ok(): pass\ndef test_dies(): os._exit(1)\n")
    out = gj.tmp / "jr_crash.json"
    out.unlink(missing_ok=True)
    gj.run("jrcrash", "-n", "2", "--json-report", f"--json-report-file={out}")
    doc = json.loads(out.read_text()) if out.exists() else {}
    outcomes = {t["nodeid"].split("::")[-1]: t["outcome"] for t in doc.get("tests", [])}
    check(
        "json-report: a crashed test is failed in the file",
        outcomes == {"test_ok": "passed", "test_dies": "failed"},
        f"outcomes={outcomes}",
    )
    # --reruns: an attempt that failed before the pass is a rerun, not a
    # failure. (json-report then keeps `rerun` as the test's outcome, as it
    # does under xdist with pytest-rerunfailures.)
    gj.write(
        "jrrerun/test_r.py",
        "from pathlib import Path\n"
        "def test_flaky():\n"
        "    mark = Path(__file__).with_name('failed-once')\n"
        "    if not mark.exists():\n"
        "        mark.write_text('x')\n"
        "        assert False\n",
    )
    (gj.tmp / "jrrerun" / "failed-once").unlink(missing_ok=True)
    out = gj.tmp / "jr_rerun.json"
    out.unlink(missing_ok=True)
    r = gj.run("jrrerun", "-n", "2", "--reruns", "1", "--json-report", f"--json-report-file={out}")
    doc = json.loads(out.read_text()) if out.exists() else {}
    check(
        "json-report: --reruns attempt counted once",
        doc.get("summary", {}).get("failed") is None and doc.get("summary", {}).get("total") == 1,
        f"summary={doc.get('summary')} {r.stdout[-300:]}",
    )


def gate_pytest_json_ctrf_pool(g, args, binary):
    print("== pytest-json-ctrf (whole-suite file under the pool) ==")
    gj = _plugin_gate(binary, args, "-ctrf", ["pytest-json-ctrf"])
    gj.write("cf/test_cf.py", _SUITE)
    for n in ("0", "2"):
        out = gj.tmp / f"ctrf_n{n}.json"
        out.unlink(missing_ok=True)
        r = gj.run("cf", "-n", n, f"--ctrf={out}")
        summary = json.loads(out.read_text())["results"]["summary"] if out.exists() else {}
        check(
            f"json-ctrf: every test at -n {n}",
            summary.get("tests") == _SUITE_TOTAL and summary.get("failed") == 1,
            f"summary={summary} {r.stdout[-300:]}",
        )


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


def _count_reportlog(text):
    return sum(1 for ln in text.splitlines() if '"when": "teardown"' in ln and '"TestReport"' in ln)


def gate_report_aggregators_pool(g, args, binary):
    print("== report aggregators (whole-suite artifact under the pool) ==")
    # pytest-reportlog / -md / -nunit / -csv each write ONE whole-suite artifact
    # from the xdist controller (top-100 #81/#84/#91/#98). Under the pool the
    # workers' reports are replayed into one controller-side session, so the
    # artifact at -n 2 lists every test, as at -n 0.
    cases = [
        ("reportlog", "pytest-reportlog", lambda f: [f"--report-log={f}"], _count_reportlog),
        (
            "md",
            "pytest-md",
            lambda f: [f"--md={f}"],
            lambda t: int(t.split(" tests ran")[0].split()[-1]) if " tests ran" in t else 0,
        ),
        ("nunit", "pytest-nunit", lambda f: [f"--nunit-xml={f}"], lambda t: t.count("<test-case ")),
        ("csv", "pytest-csv", lambda f: [f"--csv={f}"], lambda t: len(t.strip().splitlines()) - 1),
    ]
    for name, dep, flags, count in cases:
        gp = _plugin_gate(binary, args, "-agg-" + name, [dep])
        gp.write("ag/test_ag.py", _SUITE)
        for n in ("0", "2"):
            out = gp.tmp / f"{name}_n{n}.out"
            out.unlink(missing_ok=True)
            r = gp.run("ag", "-n", n, *flags(out), timeout=90)
            text = out.read_text() if out.exists() else ""
            check(
                f"{name}: every test in the artifact at -n {n}",
                count(text) == _SUITE_TOTAL,
                f"count={count(text)} " + (r.stdout + r.stderr)[-400:],
            )


def gate_azurepipelines_pool(g, args, binary):
    print("== pytest-azurepipelines (##vso lines under the pool) ==")
    # It prints its `##vso[results.publish` line from pytest_sessionfinish and
    # writes the NUnit file through pytest-nunit, controller-only. On Azure
    # Pipelines (TF_BUILD) the pool run replays its reports, so both appear.
    ga = _plugin_gate(binary, args, "-azure", ["pytest-azurepipelines"])
    ga.write("az/test_az.py", _SUITE)
    # No report flag at all: TF_BUILD alone turns the replay on.
    r = ga.run("az", "-n", "2", env_extra={"TF_BUILD": "True"})
    check(
        "azurepipelines: ##vso lines for the whole suite at -n 2",
        "##vso[results.publish" in r.stdout and "1 test(s) failed, 3 test(s) collected" in r.stdout,
        r.stdout[-400:],
    )
    # Off Azure Pipelines nothing is replayed (no second session, no ##vso).
    r = ga.run("az", "-n", "2", env_drop=("TF_BUILD",))
    check("azurepipelines: no replay without TF_BUILD", "##vso" not in r.stdout, r.stdout[-300:])


# A ReportPortal API stand-in: answers every call and logs it, one JSON line each.
_RP_STUB = """
import json, sys, uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class H(BaseHTTPRequestHandler):
    def _do(self):
        n = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(n) if n else b""
        try:
            data = json.loads(body) if body.startswith(b"{") else None
        except ValueError:
            data = None
        with open(sys.argv[2], "a") as f:
            f.write(json.dumps({"m": self.command, "p": self.path, "b": data}) + "\\n")
        raw = json.dumps({"id": str(uuid.uuid4()), "message": "ok", "responses": []}).encode()
        self.send_response(201 if self.command == "POST" else 200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    do_GET = do_POST = do_PUT = _do

    def log_message(self, *a):
        pass


srv = ThreadingHTTPServer(("127.0.0.1", 0), H)
open(sys.argv[1], "w").write(str(srv.server_address[1]))
srv.serve_forever()
"""


def _wait_for_port(port_file, proc, timeout=60.0):
    """The port a stub wrote to `port_file`. A fresh venv's first Python start
    on a macOS runner can take over 10s, so wait long, but stop at once if the
    stub died."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if port_file.exists() and (port := port_file.read_text()):
            return port
        if proc.poll() is not None:
            raise RuntimeError(f"API stub exited ({proc.returncode}) before writing its port")
        time.sleep(0.1)
    raise RuntimeError(f"API stub wrote no port to {port_file} within {timeout}s")


@contextlib.contextmanager
def _api_stub(gate, name, src):
    """Serve the stub `src` from the gate's venv; yields (port, events), the
    events list filled from the stub's JSON-lines log once the block exits."""
    gate.write(f"{name}_stub.py", src)
    port_file, log = gate.tmp / f"{name}_port", gate.tmp / f"{name}_log.jsonl"
    for f in (port_file, log):
        f.unlink(missing_ok=True)
    stub = subprocess.Popen(
        [
            str(venv_bin(gate.venv, "python")),
            str(gate.tmp / f"{name}_stub.py"),
            str(port_file),
            str(log),
        ]
    )
    events: list = []
    try:
        yield _wait_for_port(port_file, stub), events
    finally:
        stub.kill()
        stub.wait()
        if log.exists():
            events.extend(json.loads(line) for line in log.read_text().splitlines())


def gate_pytest_reportportal_pool(g, args, binary):
    print("== pytest-reportportal (one launch from a live controller) ==")
    # The plugin starts its launch in the xdist controller and pickles its
    # service into each worker's workerinput from pytest_configure_node.
    # rstest starts a controller session before the pool for it (top-100 #74):
    # one launch, every test reported into it, finished once.
    gr = _plugin_gate(binary, args, "-reportportal", ["pytest-reportportal"])
    for i in range(4):
        gr.write(f"rp/test_rp{i}.py", "def test_a(): pass\ndef test_b(): pass\n")
    with _api_stub(gr, "rp", _RP_STUB) as (port, events):
        r = gr.run(
            "rp",
            "-n",
            "2",
            "--",
            "--reportportal",
            f"--rp-endpoint=http://127.0.0.1:{port}",
            "--rp-project=p",
            "--rp-api-key=k",
            timeout=180,
        )
    starts = [e for e in events if e["m"] == "POST" and e["p"].rstrip("/").endswith("/launch")]
    finishes = [
        e for e in events if e["m"] == "PUT" and "/launch/" in e["p"] and e["p"].endswith("/finish")
    ]
    tests = [
        e["b"]
        for e in events
        if e["m"] == "POST" and "/item" in e["p"] and (e["b"] or {}).get("type") == "STEP"
    ]
    check("reportportal: run passes at -n 2", "8 passed" in r.stdout, (r.stdout + r.stderr)[-500:])
    check(
        "reportportal: one launch started and finished",
        len(starts) == 1 and len(finishes) == 1,
        f"starts={len(starts)} finishes={len(finishes)}",
    )
    check(
        "reportportal: every test in that one launch",
        len(tests) == 8 and len({t.get("launchUuid") for t in tests}) == 1,
        f"tests={len(tests)} launches={ {t.get('launchUuid') for t in tests} }",
    )


# A TestRail API stand-in (pre-6.7 list responses): runs 101+, cases 1-7.
_TR_STUB = """
import json, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

state = {"next": 100, "closed": set()}
lock = threading.Lock()


class H(BaseHTTPRequestHandler):
    def _do(self):
        n = int(self.headers.get("Content-Length") or 0)
        body = json.loads(self.rfile.read(n) or b"null") if n else None
        ep = self.path.split("/api/v2/", 1)[-1].split("&", 1)[0]
        parts = ep.split("/")
        code, out = 200, {}
        with lock:
            if parts[0] == "add_run":
                state["next"] += 1
                out = {"id": state["next"]}
            elif parts[0] == "get_tests":
                out = [{"case_id": c} for c in range(1, 8)]
            elif parts[0] == "add_result_for_case" and int(parts[1]) in state["closed"]:
                code, out = 400, {"error": "run closed"}
            elif parts[0] == "close_run":
                state["closed"].add(int(parts[1]))
            with open(sys.argv[2], "a") as f:
                f.write(json.dumps({"ep": ep, "code": code, "b": body}) + "\\n")
        raw = json.dumps(out).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    do_GET = do_POST = _do

    def log_message(self, *a):
        pass


srv = ThreadingHTTPServer(("127.0.0.1", 0), H)
open(sys.argv[1], "w").write(str(srv.server_address[1]))
srv.serve_forever()
"""

_TR_CASES = """
from pytest_pytestrail import pytestrail

@pytestrail.case("C1")
def test_one(): pass

@pytestrail.case("C2")
def test_two(): pass

@pytestrail.case("C3")
def test_three(): assert False

@pytestrail.case("C4")
def test_four(): pass
"""

_TR_STEPS = """
from pytest_pytestrail import pytestrail

flow = pytestrail.steps_case("C7")

@flow.step(1)
def test_s1(): pass

@flow.step(2)
def test_s2(): pass

@flow.step(3)
def test_s3(): pass
"""


def gate_pytest_pytestrail_pool(g, args, binary):
    print("== pytest-pytestrail (one TestRail run from the controller) ==")
    # The plugin has no xdist support: each process that configures it creates
    # a run (--tr-project-id) and closes its own (--tr-close-on-complete), and
    # a steps case is sent from the process that ran its last step, with the
    # steps it saw. Under the pool the controller session creates and closes
    # the one run, and a case's steps run on one worker (top-100 #96).
    gt = _plugin_gate(binary, args, "-pytestrail", ["pytest-pytestrail"])
    gt.write("tr/test_cases.py", _TR_CASES)
    gt.write("tr/test_steps.py", _TR_STEPS)
    with _api_stub(gt, "tr", _TR_STUB) as (port, events):
        # No -q: the plugin loads its case ids in pytest_report_header.
        r = gt.run(
            "tr",
            "-n",
            "3",
            "--",
            "--pytestrail",
            "--tr-report",
            f"--tr-url=http://127.0.0.1:{port}",
            "--tr-email=e",
            "--tr-password=p",
            "--tr-project-id=9",
            "--tr-close-on-complete",
            timeout=180,
        )
    runs = [e for e in events if e["ep"].startswith("add_run/")]
    closes = [e["ep"].split("/")[1] for e in events if e["ep"].startswith("close_run/")]
    results = {
        (e["ep"].split("/")[1], e["ep"].split("/")[2]): (
            e["code"],
            (e["b"] or {}).get("status_id"),
            len((e["b"] or {}).get("custom_step_results") or []),
        )
        for e in events
        if e["ep"].startswith("add_result_for_case/")
    }
    check("pytestrail: run completes at -n 3", "6 passed" in r.stdout, (r.stdout + r.stderr)[-500:])
    check(
        "pytestrail: one run created, closed once",
        len(runs) == 1 and closes == ["101"],
        f"runs={len(runs)} closes={closes}",
    )
    expected = {
        ("101", "1"): (200, 1, 0),
        ("101", "2"): (200, 1, 0),
        ("101", "3"): (200, 5, 0),
        ("101", "4"): (200, 1, 0),
        ("101", "7"): (200, 1, 3),
    }
    check(
        "pytestrail: every result in that run, all 3 steps",
        results == expected,
        f"results={results}",
    )


def gate_silent_master_warning(g, args, binary):
    print("== report plugin flags under the pool: no warning ==")
    # rstest used to warn that a report plugin goes dark under the pool; the
    # replay writes its file now, so the warning is gone.
    gp = _plugin_gate(binary, args, "-agg-reportlog", ["pytest-reportlog"])
    gp.write("wn/test_wn.py", "def test_a():\n    assert True\n")
    rl = gp.tmp / "r.jsonl"
    r = gp.run("wn", "-n", "2", f"--report-log={rl}")
    out = r.stdout + r.stderr
    check(
        "no warning at -n>=2, and the report is written",
        "warning:" not in out and "1 passed" in r.stdout and rl.exists(),
        out[-400:],
    )
    # rstest OWNS --junitxml (rendered from merged results), no replay needed.
    rx = gp.tmp / "r.xml"
    r2 = gp.run("wn", "-n", "2", f"--junitxml={rx}")
    check(
        "warn: no false positive on rstest-owned --junitxml",
        "warning:" not in (r2.stdout + r2.stderr) and rx.exists(),
        f"file_exists={rx.exists()} " + (r2.stdout + r2.stderr)[-300:],
    )


def gate_dead_master_path_warning(g, args, binary):
    print("== --warn-on-dead-master-path (conftest reads a controller-only key) ==")
    # A conftest whose worker branch reads a workerinput key only an xdist
    # controller sets: with the flag rstest names it once (gw0) before the run;
    # without the flag it prints nothing.
    g.write(
        "deadmaster/conftest.py",
        "def pytest_configure(config):\n"
        "    if hasattr(config, 'workerinput'):\n"
        "        config.db_port = config.workerinput.get('db_port_fallback', 0)\n"
        "    port = getattr(config, 'workerinput', {}).get('x')\n"
        "\n"
        "def _later(config):\n"
        "    return config.workerinput['db_port']\n",
    )
    g.write("deadmaster/test_dm.py", "def test_a(): pass\ndef test_b(): pass\n")
    needle = 'deadmaster/conftest.py:7 reads workerinput["db_port"]'
    r = g.run("deadmaster", "-n", "2", "--warn-on-dead-master-path")
    check(
        "dead-master: warned once with path:line and key",
        r.stderr.count(needle) == 1 and "pytest_configure_node" in r.stderr,
        r.stderr[-400:],
    )
    check("dead-master: run unaffected", "2 passed" in r.stdout, r.stdout[-200:])
    r0 = g.run("deadmaster", "-n", "2")
    check("dead-master: silent without the flag", "workerinput" not in r0.stderr, r0.stderr[-300:])


def gate_pytest_random_order(g, args, binary):
    print("== pytest-random-order (seeded workerinput, no dead-master-path crash) ==")
    # pytest-random-order's pytest_configure reads workerinput["random_order_seed"]
    # unconditionally when workerinput exists (even with reordering off, its
    # default), so merely installing it KeyError'd every -n>=2 run. rstest now
    # seeds that key (shared across workers), closing the dead-master-path.
    gr = _plugin_gate(binary, args, "-randomorder", ["pytest-random-order"])
    gr.write(
        "ro/test_ro.py",
        "def test_1():\n    assert True\n"
        "def test_2():\n    assert True\n"
        "def test_3():\n    assert True\n"
        "def test_4():\n    assert True\n",
    )
    # Installed-but-not-enabled (the default): must no longer crash under the pool.
    r = gr.run("ro", "-n", "2")
    check(
        "random-order: installed plugin no longer KeyErrors at -n>=2",
        "4 passed" in r.stdout and "random_order_seed" not in (r.stdout + r.stderr),
        (r.stdout + r.stderr)[-400:],
    )
    # Explicitly enabled: all workers agree on the seeded value, so the shuffled
    # collection hashes match and the run completes.
    r = gr.run("ro", "-n", "2", "--random-order")
    check(
        "random-order: --random-order runs under the pool (workers agree on seed)",
        "4 passed" in r.stdout,
        (r.stdout + r.stderr)[-400:],
    )
    r = gr.run("ro", "-n", "0", "--random-order")
    check("random-order: honored at -n 0", "4 passed" in r.stdout, r.stdout[-300:])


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


def gate_pytest_dependency(g, args, binary):
    print("== pytest-dependency (chains kept on one worker, in order) ==")
    # pytest-dependency keeps outcomes per process: a dependent on another
    # worker than its dependency used to skip although the dependency passed.
    # Two repros that skipped on every run before chains were pinned: a
    # cross-file session-scope dependency (cold and warm), and a same-file
    # dependent slow enough (> 1s) that the warm duration cache sent it out
    # first, on its own worker.
    gd = _plugin_gate(binary, args, "-dependency", ["pytest-dependency"])
    gd.write(
        "dp/test_dp.py",
        "import pytest\n"
        "@pytest.mark.dependency()\n"
        "def test_a():\n    assert False\n"
        "@pytest.mark.dependency(depends=['test_a'])\n"
        "def test_b():\n    assert True\n",
    )
    r = gd.run("dp", "-n", "0")
    check(
        "dependency: dependent skipped when dep fails (-n 0)",
        "1 failed, 1 skipped" in r.stdout,
        r.stdout[-300:],
    )
    r = gd.run("dp", "-n", "2")
    check(
        "dependency: a failed dependency still skips its dependent (-n 2)",
        "1 failed, 1 skipped" in r.stdout,
        r.stdout[-300:],
    )
    mids = "".join(f"def test_mid{i}():\n    pass\n" for i in range(20))
    gd.write(
        "dc/test_a.py",
        "import pytest, time\n"
        "@pytest.mark.dependency()\n"
        "def test_base():\n    pass\n" + mids + "@pytest.mark.dependency(depends=['test_base'])\n"
        "def test_child():\n    time.sleep(1.1)\n",
    )
    gd.write(
        "dc/test_b.py",
        "import pytest\n"
        "@pytest.mark.dependency(depends=['dc/test_a.py::test_base'], scope='session')\n"
        "def test_cross():\n    pass\n",
    )
    gd.write(
        "dc/test_filler.py",
        "".join(f"def test_f{i}():\n    pass\n" for i in range(60)),
    )
    for run in ("cold", "warm", "warm again"):
        r = gd.run("dc", "-n", "4", "-rs")
        check(
            f"dependency: chains pass under the pool, {run} (-n 4)",
            "83 passed" in r.stdout and "skipped" not in r.stdout,
            r.stdout[-400:],
        )
    # Auto-lazy (a big warm suite) batches one file at a time; a cross-file
    # chain keeps it on full collection. Run 1 is cold (full), runs 2-3 are
    # where auto-lazy used to kick in and split the chain.
    gd.write(
        "al/test_a.py",
        "import pytest\n@pytest.mark.dependency()\ndef test_base():\n    pass\n",
    )
    gd.write(
        "al/test_z.py",
        "import pytest\n"
        "@pytest.mark.dependency(depends=['al/test_a.py::test_base'], scope='session')\n"
        "def test_cross():\n    pass\n",
    )
    for f in range(50):
        gd.write(f"al/test_f{f}.py", "".join(f"def test_{i}():\n    pass\n" for i in range(50)))
    for run in ("cold", "warm", "warm again"):
        r = gd.run("al", "-n", "8", "-rs")
        check(
            f"dependency: a cross-file chain keeps auto-lazy off, {run} (-n 8)",
            "2502 passed" in r.stdout and "skipped" not in r.stdout,
            r.stdout[-400:],
        )
    for dist in ("loadfile", "loadscope", "loadgroup"):
        r = gd.run("dc", "-n", "4", "-rs", "--dist", dist)
        check(
            f"dependency: chains pass under --dist {dist}",
            "83 passed" in r.stdout and "skipped" not in r.stdout,
            r.stdout[-400:],
        )


def _ordered_suite(gate, name, mark):
    """Ordered tests across two files plus filler, logging to a per-process
    list: a test whose predecessors ran on another worker sees them missing.
    `mark(n)` is the plugin's decorator for position n. The slow first test
    kept the next one off its worker before chains were pinned."""
    log = "import builtins, time\n_log = builtins.__dict__.setdefault('_rstest_order', [])\n"
    gate.write(
        "od/test_a.py",
        "import pytest\n" + log + f"{mark(2)}\n"
        "def test_second():\n    _log.append(2)\n    assert _log == [1, 2]\n"
        + "".join(f"def test_mid{i}():\n    pass\n" for i in range(30))
        + f"{mark(1)}\n"
        "def test_first():\n    time.sleep(0.5)\n    _log.append(1)\n    assert _log == [1]\n",
    )
    gate.write(
        "od/test_b.py",
        "import pytest\n" + log + f"{mark(3)}\n"
        "def test_third():\n    _log.append(3)\n    assert _log == [1, 2, 3]\n"
        + "".join(f"def test_f{i}():\n    pass\n" for i in range(30)),
    )
    r = gate.run("od", "-n", "0")
    check(f"{name}: order honored at -n 0", "63 passed" in r.stdout, r.stdout[-300:])
    for run in ("cold", "warm", "warm again"):
        r = gate.run("od", "-n", "4")
        check(
            f"{name}: ordered tests keep their order under the pool, {run} (-n 4)",
            "63 passed" in r.stdout,
            r.stdout[-400:],
        )
    for dist in ("loadfile", "loadscope", "loadgroup"):
        r = gate.run("od", "-n", "4", "--dist", dist)
        check(
            f"{name}: order holds under --dist {dist}",
            "63 passed" in r.stdout,
            r.stdout[-400:],
        )


def gate_pytest_ordering(g, args, binary):
    print("== pytest-ordering (ordered tests kept on one worker, in order) ==")
    go = _plugin_gate(binary, args, "-ordering", ["pytest-ordering"])
    _ordered_suite(
        go, "ordering", lambda n: "@pytest.mark.first" if n == 1 else f"@pytest.mark.run(order={n})"
    )


def gate_pytest_order(g, args, binary):
    print("== pytest-order (ordered tests kept on one worker, in order) ==")
    go = _plugin_gate(binary, args, "-order", ["pytest-order"])
    _ordered_suite(
        go,
        "order",
        lambda n: (
            '@pytest.mark.order("first")'
            if n == 1
            else "@pytest.mark.order(after='test_a.py::test_second')"
            if n == 3
            else f"@pytest.mark.order({n})"
        ),
    )


def gate_pytest_split(g, args, binary):
    print("== pytest-split (group selection honored; native --shard) ==")
    # pytest-split's --splits/--group is deselection; it is honored under the
    # pool (a subset runs). rstest's native sharding is --shard K/N (top-50 #14).
    gsp = _plugin_gate(binary, args, "-split", ["pytest-split"])
    gsp.write(
        "sp/test_sp.py",
        "def test_1():\n    assert True\ndef test_2():\n    assert True\n"
        "def test_3():\n    assert True\ndef test_4():\n    assert True\n",
    )
    r = gsp.run("sp", "-n", "2", "--splits", "2", "--group", "1")
    check(
        "split: group selection runs a subset under the pool",
        "2 passed" in r.stdout,
        r.stdout[-300:],
    )


def gate_pytest_testmon(g, args, binary):
    print("== pytest-testmon (single-worker; native incremental) ==")
    # testmon's shared .testmondata is not concurrency-safe, so it is an -n 0
    # feature (top-50 #37); rstest has native --changed/coverage selection. Verify
    # it runs single-worker without error.
    gt = _plugin_gate(binary, args, "-testmon", ["pytest-testmon"])
    gt.write("tm/test_tm.py", "def test_1():\n    assert True\ndef test_2():\n    assert True\n")
    r = gt.run("tm", "-n", "0", "--testmon")
    check("testmon: runs at -n 0", "2 passed" in r.stdout, r.stdout[-300:])


def gate_pytest_instafail(g, args, binary):
    print("== pytest-instafail (coexists; rstest streams failures natively) ==")
    gi = _plugin_gate(binary, args, "-instafail", ["pytest-instafail"])
    gi.write("if/test_if.py", _OK_BAD)
    r = gi.run("if", "-n", "2", "--instafail")
    check(
        "instafail: coexists under the pool",
        "1 failed, 1 passed" in r.stdout,
        r.stdout[-300:],
    )


def gate_pytest_durations(g, args, binary):
    print("== pytest-durations (coexists; native --durations/--doctor) ==")
    gd = _plugin_gate(binary, args, "-durations", ["pytest-durations"])
    gd.write("du/test_du.py", "def test_1():\n    assert True\ndef test_2():\n    assert True\n")
    r = gd.run("du", "-n", "2")
    check("durations: coexists under the pool", "2 passed" in r.stdout, r.stdout[-300:])


_DOCKER_CONFTEST = """
import os
from pytest_docker_tools import container

web = container(image="nginx:alpine", scope="session", ports={"80/tcp": None})


def record(kind, ident):
    with open(os.environ["DOCKER_GATE_LOG"], "a") as f:
        f.write(f"{os.environ['PYTEST_XDIST_WORKER']} {kind} {ident}\\n")
"""

_DOCKER_TESTS = """
import time
import urllib.request

import pytest
from conftest import record

HOLDS = [0.2, 0.5, 1.0, 2.5]


@pytest.mark.parametrize("hold", HOLDS)
def test_tools(web, hold):
    time.sleep(hold)
    web.reload()  # through this worker's own client; NotFound if removed early
    assert web.status == "running"
    port = web.ports["80/tcp"][0]
    assert urllib.request.urlopen(f"http://127.0.0.1:{port}").status == 200
    record("tools", web.id)


@pytest.mark.parametrize("hold", HOLDS)
def test_compose(docker_services, hold):
    time.sleep(hold)
    port = docker_services.port_for("web", 80)
    assert urllib.request.urlopen(f"http://127.0.0.1:{port}").status == 200
    record("compose", docker_services._docker_compose._compose_project_name)
"""


def _docker_running():
    if WINDOWS or shutil.which("docker") is None:
        return False
    r = subprocess.run(["docker", "info"], capture_output=True)
    return r.returncode == 0


def gate_shared_fixtures_docker(g, args, binary):
    print("== shared-fixtures @docker (pytest-docker, pytest-docker-tools) ==")
    # `shared-fixtures = ["@docker"]` sets one stack up for the whole run: one
    # docker-tools container and one compose project seen by both workers, and
    # none left after. Before: docker-tools values did not pickle (the Docker
    # client), and its addfinalizer teardown ran when the owner's session
    # ended, under the other worker.
    if not _services_enabled():
        print("  skip: set RSTEST_GATE_SERVICES=1 to run (needs a Docker daemon)")
        return
    # Asked for (the plugin-services CI job): no daemon is a failure, not a
    # skip, so the gate cannot go green without running.
    running = _docker_running()
    check("docker: daemon available (Linux containers)", running)
    if not running:
        return
    gd = _plugin_gate(binary, args, "-docker", ["pytest-docker", "pytest-docker-tools"])
    gd.write("dk/pyproject.toml", '[tool.rstest]\nshared-fixtures = ["@docker"]\n')
    gd.write(
        "dk/tests/docker-compose.yml",
        'services:\n  web:\n    image: nginx:alpine\n    ports: ["80"]\n',
    )
    gd.write("dk/tests/conftest.py", _DOCKER_CONFTEST)
    gd.write("dk/tests/test_stack.py", _DOCKER_TESTS)
    log = gd.tmp / "dk" / "log"

    def run():
        log.unlink(missing_ok=True)
        r = gd.run(
            "tests",
            "-n",
            "2",
            cwd=gd.tmp / "dk",
            env_extra={"DOCKER_GATE_LOG": str(log)},
            timeout=300,
        )
        rows = [line.split() for line in log.read_text().splitlines()] if log.exists() else []
        seen = {kind: {v for _, k, v in rows if k == kind} for kind in ("tools", "compose")}
        workers = {kind: {w for w, k, _ in rows if k == kind} for kind in ("tools", "compose")}
        return r, seen, workers

    r, seen, workers = run()
    check(
        "docker: 8 passed at -n 2 with @docker",
        "8 passed" in r.stdout,
        r.stdout[-600:] + r.stderr[-600:],
    )
    for kind in ("tools", "compose"):
        check(
            f"docker: one {kind} stack shared by both workers",
            len(seen[kind]) == 1 and len(workers[kind]) == 2,
            f"{seen[kind]} on {workers[kind]}",
        )
    left = subprocess.run(
        ["docker", "ps", "-aq", "--no-trunc", "--filter", "ancestor=nginx:alpine"],
        capture_output=True,
        text=True,
    ).stdout.split()
    check("docker: shared container removed after the run", not (seen["tools"] & set(left)), left)

    # Control: without the set each worker starts its own.
    gd.write("dk/pyproject.toml", "[tool.rstest]\n")
    r, seen, workers = run()
    check(
        "docker: without @docker, one stack per worker",
        "8 passed" in r.stdout and len(seen["tools"]) == 2 and len(seen["compose"]) == 2,
        f"{seen} {r.stdout[-300:]}",
    )


_TC_CONFTEST = """
import os
import time
import urllib.request

import pytest
from testcontainers.core.container import DockerContainer


@pytest.fixture(scope="session")
def web():
    with DockerContainer("nginx:alpine").with_exposed_ports(80) as c:
        url = f"http://{c.get_container_host_ip()}:{c.get_exposed_port(80)}"
        deadline = time.monotonic() + 30
        while True:
            try:
                urllib.request.urlopen(url)
                break
            except OSError:
                if time.monotonic() > deadline:
                    raise
                time.sleep(0.2)
        yield c


@pytest.fixture(scope="session")
def client(web):
    # Built on top of the shared container: per worker, never pickled.
    return lambda: urllib.request.urlopen(
        f"http://{web.get_container_host_ip()}:{web.get_exposed_port(80)}"
    )


def record(ident):
    with open(os.environ["TC_GATE_LOG"], "a") as f:
        f.write(f"{os.environ['PYTEST_XDIST_WORKER']} {ident}\\n")
"""

_TC_TESTS = """
import time

import pytest
from conftest import record


@pytest.mark.parametrize("hold", [0.2, 0.5, 1.0, 2.5])
def test_web(web, client, hold):
    time.sleep(hold)
    web.reload()  # through this worker's own client; NotFound if removed early
    assert web.status == "running"
    assert client().status == 200
    record(web.get_container_id())
"""


def gate_shared_fixtures_testcontainers(g, args, binary):
    print("== shared-fixtures @testcontainers (testcontainers-python) ==")
    # `shared-fixtures = ["@testcontainers"]` starts one container for the run:
    # both workers see the same container id, reach it through their own
    # Docker client, and it is gone after. Before: no set matched testcontainers
    # fixtures, so each worker started its own.
    if not _services_enabled():
        print("  skip: set RSTEST_GATE_SERVICES=1 to run (needs a Docker daemon)")
        return
    running = _docker_running()
    check("testcontainers: daemon available (Linux containers)", running)
    if not running:
        return
    gt = _plugin_gate(binary, args, "-testcontainers", ["testcontainers"])
    gt.write("tc/pyproject.toml", '[tool.rstest]\nshared-fixtures = ["@testcontainers"]\n')
    gt.write("tc/tests/conftest.py", _TC_CONFTEST)
    gt.write("tc/tests/test_web.py", _TC_TESTS)
    log = gt.tmp / "tc" / "log"

    def run():
        log.unlink(missing_ok=True)
        r = gt.run(
            "tests",
            "-n",
            "2",
            cwd=gt.tmp / "tc",
            env_extra={"TC_GATE_LOG": str(log)},
            timeout=300,
        )
        rows = [line.split() for line in log.read_text().splitlines()] if log.exists() else []
        return r, {c for _, c in rows}, {w for w, _ in rows}

    r, seen, workers = run()
    check(
        "testcontainers: 4 passed at -n 2 with @testcontainers",
        "4 passed" in r.stdout,
        r.stdout[-600:] + r.stderr[-600:],
    )
    check(
        "testcontainers: one container shared by both workers",
        len(seen) == 1 and len(workers) == 2,
        f"{seen} on {workers}",
    )
    left = subprocess.run(
        ["docker", "ps", "-aq", "--no-trunc"], capture_output=True, text=True
    ).stdout.split()
    check("testcontainers: shared container removed after the run", not (seen & set(left)), left)

    # Control: without the set each worker starts its own.
    gt.write("tc/pyproject.toml", "[tool.rstest]\n")
    r, seen, workers = run()
    check(
        "testcontainers: without @testcontainers, one container per worker",
        "4 passed" in r.stdout and len(seen) == 2,
        f"{seen} {r.stdout[-300:]}",
    )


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


def gate_pytest_gh_annotate(g, args, binary):
    print("== pytest-github-actions-annotate-failures (native --output github) ==")
    # The plugin coexists under the pool; rstest emits GitHub annotations natively
    # via --output github (top-50 #41), so that is the recommended path.
    gg = _plugin_gate(binary, args, "-ghannotate", ["pytest-github-actions-annotate-failures"])
    gg.write("gh/test_gh.py", _OK_BAD)
    r = gg.run("gh", "-n", "2", env_extra={"GITHUB_ACTIONS": "true"})
    check(
        "gh-annotate: plugin coexists under the pool",
        "1 failed, 1 passed" in r.stdout,
        r.stdout[-300:],
    )
    r = gg.run("gh", "-n", "2", "--output", "github")
    check(
        "gh-annotate: native --output github emits ::error",
        "::error" in r.stdout and "test_bad" in r.stdout,
        r.stdout[-400:],
    )


# --- Service-backed gates -------------------------------------------------
# These need an external resource (a postgres install, a playwright browser, the
# Home Assistant test stack) that the default offline gate run and most dev
# machines don't have. They are opt-in via RSTEST_GATE_SERVICES=1 (the CI
# `plugin-services` job sets it and provisions the resources) and self-skip
# otherwise, so a plain `python e2e/gate.py` never downloads a 95 MB browser or
# depends on postgres being installed.


def _services_enabled():
    return os.environ.get("RSTEST_GATE_SERVICES") == "1"


def gate_pytest_postgresql(g, args, binary):
    print("== pytest-postgresql (per-worker DB instance) ==")
    if not _services_enabled():
        print("  skip: set RSTEST_GATE_SERVICES=1 to run (needs a postgres install)")
        return
    if not (shutil.which("initdb") and shutil.which("pg_ctl")):
        print("  skip: postgres binaries (initdb/pg_ctl) not on PATH")
        return
    # pytest-postgresql's postgresql_proc spawns its own server on a free port
    # per process, so each worker gets an isolated instance — no shared master.
    gp = _plugin_gate(binary, args, "-postgresql", ["pytest-postgresql", "psycopg[binary]"])
    gp.write(
        "pg/test_pg.py",
        "def test_one(postgresql):\n"
        "    cur = postgresql.cursor()\n"
        "    cur.execute('SELECT 1')\n"
        "    assert cur.fetchone()[0] == 1\n"
        "def test_two(postgresql):\n"
        "    cur = postgresql.cursor()\n"
        "    cur.execute('CREATE TABLE t (id int); INSERT INTO t VALUES (7)')\n"
        "    cur.execute('SELECT id FROM t')\n"
        "    assert cur.fetchone()[0] == 7\n",
    )
    r = gp.run("pg", "-n", "2", timeout=180)
    check(
        "postgresql: per-worker instance works under the pool",
        "2 passed" in r.stdout,
        r.stdout[-400:],
    )


_DJ_SETTINGS = """\
import os
SECRET_KEY = "x"
INSTALLED_APPS = ["app"]
USE_TZ = True
if os.environ.get("PG_PORT"):
    DATABASES = {"default": {"ENGINE": "django.db.backends.postgresql", "NAME": "app",
        "HOST": "127.0.0.1", "PORT": os.environ["PG_PORT"], "USER": "postgres"}}
else:
    DATABASES = {"default": {"ENGINE": "django.db.backends.sqlite3",
        "NAME": os.path.abspath("real.sqlite3"),
        "TEST": {"NAME": os.path.abspath("test.sqlite3")}}}
"""

# Each run of this migration appends a line: the count of `migrate` runs. With
# MIGRATE_KILL set it then kills its worker, 0001 already applied.
_DJ_COUNT = """\
import os
from django.db import migrations
def count(apps, schema_editor):
    with open(os.environ["MIGRATE_LOG"], "a") as f:
        f.write("x\\n")
    if os.environ.get("MIGRATE_KILL"):
        os.kill(os.getpid(), 9)
class Migration(migrations.Migration):
    dependencies = [("app", "0001_initial")]
    operations = [migrations.RunPython(count)]
"""

_DJ_TEST = """\
import os, pytest
from django.db import connection
from app.models import Item
@pytest.mark.parametrize("i", range(8))
@pytest.mark.django_db
def test_item(i):
    name = connection.settings_dict["NAME"]
    # <template>_gwN (Postgres) or <template>_gwN.sqlite3
    assert "_" + os.environ["PYTEST_XDIST_WORKER"] in name, name
    Item.objects.create(name=str(i))
    assert Item.objects.count() == 1
"""


def _django_project(gd, sub):
    gd.write(f"{sub}/settings.py", _DJ_SETTINGS)
    gd.write(f"{sub}/app/__init__.py", "")
    gd.write(f"{sub}/app/migrations/__init__.py", "")
    gd.write(
        f"{sub}/app/models.py",
        "from django.db import models\n"
        "class Item(models.Model):\n"
        "    name = models.CharField(max_length=10)\n",
    )
    gd.write(
        f"{sub}/app/migrations/0001_initial.py",
        "from django.db import migrations, models\n"
        "class Migration(migrations.Migration):\n"
        "    initial = True\n"
        "    operations = [migrations.CreateModel('Item', [\n"
        "        ('id', models.AutoField(primary_key=True)),\n"
        "        ('name', models.CharField(max_length=10))])]\n",
    )
    gd.write(f"{sub}/app/migrations/0002_count.py", _DJ_COUNT)
    gd.write(f"{sub}/test_db.py", _DJ_TEST)
    gd.write(
        f"{sub}/pyproject.toml",
        '[tool.pytest.ini_options]\nDJANGO_SETTINGS_MODULE = "settings"\npythonpath = ["."]\n'
        '[tool.rstest]\nshared-fixtures = ["django_db_setup"]\n',
    )


def _django_clone_checks(gd, sub, label, databases, env=None):
    """`databases()`: the names of the test databases that exist now."""
    root = gd.tmp / sub
    log = root / "migrate.log"
    env = {"MIGRATE_LOG": str(log), **(env or {})}

    def run(**extra):
        log.unlink(missing_ok=True)
        r = gd.run("-n", "4", "test_db.py", cwd=str(root), env_extra={**env, **extra}, timeout=180)
        runs = len(log.read_text().splitlines()) if log.exists() else 0
        return r, runs

    r, runs = run()
    check(
        f"django-db-clone {label}: -n 4 passes on per-worker clones",
        "8 passed" in r.stdout,
        r.stdout[-600:],
    )
    check(
        f"django-db-clone {label}: migrate ran once, not once per worker", runs == 1, f"{runs} runs"
    )
    r, runs = run()
    check(
        f"django-db-clone {label}: an unchanged rerun reuses the template",
        "8 passed" in r.stdout and runs == 0,
        f"{runs} runs\n{r.stdout[-400:]}",
    )
    count = root / "app" / "migrations" / "0002_count.py"
    count.write_text(count.read_text() + "# edited\n")
    r, runs = run()
    check(
        f"django-db-clone {label}: an edited migration rebuilds once",
        "8 passed" in r.stdout and runs == 1,
        f"{runs} runs\n{r.stdout[-400:]}",
    )
    # Every worker that builds the template is killed mid-migrate. The edit
    # gives it a new hash, so the rerun looks for the template the crash was
    # building and finds the half-migrated `_building` database in its way.
    count.write_text(count.read_text() + "# edited again\n")
    before = databases()
    r, runs = run(MIGRATE_KILL="1")
    left = databases() - before
    check(
        f"django-db-clone {label}: a worker killed mid-migrate leaves no template",
        r.returncode != 0
        and runs >= 1
        and bool(left)
        and all("_building" in name for name in left),
        f"exit {r.returncode}, {runs} runs, left {sorted(left)}\n{r.stdout[-400:]}",
    )
    r, runs = run()
    left = {name for name in databases() if "_building" in name}
    check(
        f"django-db-clone {label}: the run after the kill migrates once and passes",
        "8 passed" in r.stdout and runs == 1 and not left,
        f"{runs} runs, left {sorted(left)}\n{r.stdout[-400:]}",
    )


def gate_django_db_clone(g, args, binary):
    # `shared-fixtures = ["django_db_setup"]`: one worker migrates a template
    # DB, every worker clones it; the template is reused while the migration
    # files are unchanged. Before: listing it was refused, and pytest-django
    # ran `migrate` once per worker.
    print("== django_db_setup in shared-fixtures (migrate once, clone per worker) ==")
    gd = _plugin_gate(binary, args, "-django", ["django", "pytest-django", "psycopg[binary]"])
    _django_project(gd, "sqlite")
    # `test_tpl<hash>.sqlite3`, `..._building` and a killed writer's `-journal`.
    _django_clone_checks(
        gd, "sqlite", "sqlite", lambda: {p.name for p in (gd.tmp / "sqlite").glob("test_tpl*")}
    )
    if not _services_enabled():
        print("  skip postgres: set RSTEST_GATE_SERVICES=1 to run (needs a postgres install)")
        return
    if not (shutil.which("initdb") and shutil.which("pg_ctl")):
        check("django-db-clone postgres: initdb/pg_ctl on PATH", False)
        return
    import socket

    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = str(sock.getsockname()[1])
    data = gd.tmp / "pgdata"
    subprocess.run(
        ["initdb", "-D", str(data), "-U", "postgres", "-A", "trust"],
        check=True,
        capture_output=True,
    )
    subprocess.run(
        [
            "pg_ctl",
            "-D",
            str(data),
            "-o",
            f"-p {port} -k {gd.tmp}",
            "-l",
            str(gd.tmp / "pg.log"),
            "-w",
            "start",
        ],
        check=True,
        capture_output=True,
    )

    def pg_databases():
        sql = "SELECT datname FROM pg_database WHERE starts_with(datname, 'test_app_tpl')"
        psql = ["psql", "-h", "127.0.0.1", "-p", port, "-U", "postgres", "-Atc", sql]
        return set(subprocess.run(psql, check=True, capture_output=True, text=True).stdout.split())

    try:
        _django_project(gd, "pg")
        _django_clone_checks(gd, "pg", "postgres", pg_databases, {"PG_PORT": port})
    finally:
        subprocess.run(["pg_ctl", "-D", str(data), "-m", "fast", "stop"], capture_output=True)


def gate_pytest_playwright(g, args, binary):
    print("== pytest-playwright (per-worker browser context) ==")
    if not _services_enabled():
        print("  skip: set RSTEST_GATE_SERVICES=1 to run (needs a playwright browser)")
        return
    gp = _plugin_gate(binary, args, "-playwright", ["pytest-playwright"])
    # Provision the chromium build into the venv (idempotent; cached after the
    # first download). Skip the gate if provisioning fails (offline runner).
    try:
        subprocess.run(
            [str(venv_bin(gp.venv, "playwright")), "install", "chromium"],
            check=True,
            capture_output=True,
            timeout=300,
        )
    except Exception as exc:  # any provisioning failure -> skip
        print(f"  skip: could not install chromium ({exc})")
        return
    gp.write(
        "pw/test_pw.py",
        "def test_a(page):\n"
        "    page.set_content('<h1>hello</h1>')\n"
        "    assert page.text_content('h1') == 'hello'\n"
        "def test_b(page):\n"
        "    page.set_content(\"<div id='x'>42</div>\")\n"
        "    assert page.text_content('#x') == '42'\n",
    )
    r = gp.run("pw", "-n", "2", timeout=180)
    check(
        "playwright: per-worker browser context under the pool",
        "2 passed" in r.stdout,
        r.stdout[-400:],
    )


def gate_pytest_homeassistant(g, args, binary):
    print("== pytest-homeassistant-custom-component (per-worker hass fixture) ==")
    if not _services_enabled():
        print("  skip: set RSTEST_GATE_SERVICES=1 to run (heavy Home Assistant deps)")
        return
    gh = _plugin_gate(binary, args, "-homeassistant", ["pytest-homeassistant-custom-component"])
    gh.write("ha/pytest.ini", "[pytest]\nasyncio_mode = auto\n")
    gh.write(
        "ha/test_ha.py",
        "async def test_hass_a(hass, enable_custom_integrations):\n"
        "    assert hass is not None\n"
        "    assert hass.states is not None\n"
        "async def test_hass_b(hass, enable_custom_integrations):\n"
        "    hass.states.async_set('sensor.x', '42')\n"
        "    assert hass.states.get('sensor.x').state == '42'\n",
    )
    r = gh.run(".", "-n", "2", cwd=gh.tmp / "ha", timeout=300)
    check(
        "homeassistant: per-worker hass fixture under the pool",
        "2 passed" in r.stdout,
        r.stdout[-400:],
    )
