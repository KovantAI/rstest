"""e2e gate sections: plugins, test order, dependencies and selection."""

from pathlib import Path

from _harness import (
    Gate,
    check,
    make_venv,
)

from gates.plugins import _plugin_gate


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
