"""e2e gate sections: plugins, pytest-xdist alongside rstest, and the hooks it owns."""

from pathlib import Path

from _harness import (
    NODECRASH_CONFTEST,
    NODECRASH_TEST,
    NODEHOOKS_CONFTEST,
    NODEHOOKS_TEST,
    NODEONEARG_CONFTEST,
    Gate,
    check,
    clear_hook_log,
    make_venv,
    read_hook_log,
)

from gates.plugins import _plugin_gate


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


def gate_addopts_flags_ignored_in_the_pool(g, args, binary):
    """A flag rstest owns, set only in addopts, does nothing in the pool: say so."""
    print("== ignored addopts flags warn ==")
    rf_venv = Path(args.venv + "-rerunfailures").resolve()
    make_venv(rf_venv, extra_deps=["pytest-rerunfailures", "pytest-xdist"])
    grf = Gate(binary, rf_venv)
    grf.write("ao/test_ao.py", "def test_a(): assert True\ndef test_b(): assert True\n")
    adir = grf.tmp / "ao"
    note = "in addopts/PYTEST_ADDOPTS has no effect in a parallel run"

    def warned(r):
        return [line for line in r.stderr.splitlines() if note in line]

    for addopts, own, fix in (
        ("--junitxml=r.xml", "--junitxml=own.xml", "pass it on the rstest command line"),
        ("--reruns 2", "--reruns=1", "[tool.rstest] reruns = 2"),
        ("--dist loadfile", "--dist=load", '[tool.rstest] dist = "loadfile"'),
    ):
        grf.write("ao/pytest.ini", f"[pytest]\naddopts = {addopts}\n")
        r = grf.run("-n", "2", cwd=adir)
        lines = warned(r)
        check(
            f"addopts {addopts}: one warning at -n 2, exit 0",
            r.returncode == 0 and len(lines) == 1 and addopts in lines[0] and fix in lines[0],
            f"rc={r.returncode} {r.stderr[-400:]}",
        )
        for quiet in (("-n", "0"), ("-n", "2", own)):
            r = grf.run(*quiet, cwd=adir)
            check(
                f"addopts {addopts}: silent with {' '.join(quiet)}",
                r.returncode == 0 and not warned(r),
                f"rc={r.returncode} {r.stderr[-400:]}",
            )
    grf.write("ao/pytest.ini", "[pytest]\n")
    r = grf.run("-n", "2", cwd=adir, env_extra={"PYTEST_ADDOPTS": "--reruns 2"})
    check("PYTEST_ADDOPTS --reruns 2 warns", len(warned(r)) == 1, r.stderr[-400:])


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


def gate_identity_fixtures_raise_no_deprecation(g, args, binary):
    print("== worker_id / testrun_uid under -W error ==")
    # With and without pytest-xdist, whose fixtures of the same names lose to
    # rstest's: at -n 0 --reruns xdist's would say gw0 instead of master.
    xdist_venv = Path(args.venv + "-xdist").resolve()
    make_venv(xdist_venv, extra_deps=["pytest-xdist"])
    for label, gx in (("no xdist", g), ("xdist", Gate(binary, xdist_venv))):
        gx.write("ident/pytest.ini", "[pytest]\n")
        gx.write(
            "ident/test_ident.py",
            "import os\n"
            "def test_ids(worker_id, testrun_uid):\n"
            "    assert testrun_uid\n"
            "    assert worker_id == os.environ['WANT'] or worker_id[:2] == os.environ['WANT']\n"
            "def test_other(worker_id): pass\n",
        )
        for want, opts in (
            ("gw", ("-n", "2")),
            ("master", ("-n", "0")),
            ("master", ("-n", "0", "--reruns", "1")),
        ):
            r = gx.run(
                *opts,
                "-W",
                "error::pytest.PytestDeprecationWarning",
                cwd=str(gx.tmp / "ident"),
                env_extra={"WANT": want},
            )
            check(
                f"identity fixtures under -W error ({label}, {' '.join(opts)})",
                r.returncode == 0 and "2 passed" in r.stdout,
                f"rc={r.returncode} {(r.stdout + r.stderr)[-400:]}",
            )
