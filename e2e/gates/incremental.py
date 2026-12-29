"""e2e gate sections: incremental."""

import json
import subprocess

from _harness import check, git, git_commit, git_init_commit


def _since_green_baseline(proj):
    """The recorded last-green commit sha, or None if no baseline file yet."""
    p = proj / ".rstest_cache" / "since_green_baseline.json"
    if not p.exists():
        return None
    return json.loads(p.read_text())["sha"]


def _head_sha(proj):
    return subprocess.run(
        ["git", "rev-parse", "HEAD"], cwd=proj, capture_output=True, text=True, check=True
    ).stdout.strip()


def gate_since_green_incremental(g, args, binary):
    print("== since-green incremental ==")
    sp = g.tmp / "incrproj"
    g.write("incrproj/test_alpha.py", "def test_a():\n    assert 1 == 1\n")
    g.write("incrproj/test_beta.py", "def test_b():\n    assert 2 == 2\n")
    g.write("incrproj/pyproject.toml", "[tool.pytest.ini_options]\n")
    git_init_commit(sp, "init")
    env = {"PYTHONPATH": str(sp)}

    # Run 1: no baseline -> establish it by running everything, then record HEAD.
    r = g.run("--since-green", "-n", "2", cwd=sp, env_extra=env)
    check(
        "since-green: first run has no baseline -> full run",
        "no prior green run recorded" in r.stderr and "2 passed" in r.stdout,
        r.stderr[-200:] + r.stdout[-200:],
    )
    check(
        "since-green: green run records baseline == HEAD",
        _since_green_baseline(sp) == _head_sha(sp),
        f"baseline={_since_green_baseline(sp)} head={_head_sha(sp)}",
    )

    # Run 2: nothing changed since the green baseline -> select nothing.
    r = g.run("--since-green", "-n", "2", cwd=sp, env_extra=env)
    check(
        "since-green: no changes since green -> nothing affected",
        r.returncode == 0
        and "selecting changes since last green run" in r.stderr
        and "no tests affected" in r.stdout,
        r.stderr[-200:] + r.stdout[-200:],
    )

    # Run 3: edit + commit one test -> only it is selected; baseline advances.
    g.write("incrproj/test_beta.py", "def test_b():\n    assert 2 + 0 == 2  # touched\n")
    git(sp, "add", "-A")
    git_commit(sp, "touch-beta")
    r = g.run("--since-green", "-n", "2", "-v", cwd=sp, env_extra=env)
    check(
        "since-green: only the changed test is selected",
        "1 affected test target(s)" in r.stderr
        and "test_b" in r.stdout
        and "test_a" not in r.stdout,
        r.stderr[-200:] + r.stdout[-300:],
    )
    check(
        "since-green: passing run advances baseline to new HEAD",
        _since_green_baseline(sp) == _head_sha(sp),
        f"baseline={_since_green_baseline(sp)} head={_head_sha(sp)}",
    )

    # Run 4: break the test -> failing run must NOT advance the baseline.
    baseline_before = _since_green_baseline(sp)
    g.write("incrproj/test_beta.py", "def test_b():\n    assert 2 == 3  # boom\n")
    git(sp, "add", "-A")
    git_commit(sp, "break-beta")
    r = g.run("--since-green", "-n", "2", cwd=sp, env_extra=env)
    check(
        "since-green: failing run holds the baseline",
        r.returncode == 1 and _since_green_baseline(sp) == baseline_before,
        f"rc={r.returncode} baseline={_since_green_baseline(sp)} before={baseline_before}",
    )

    # Run 5: fix the test -> green again advances the baseline to HEAD.
    g.write("incrproj/test_beta.py", "def test_b():\n    assert 2 == 2  # fixed\n")
    git(sp, "add", "-A")
    git_commit(sp, "fix-beta")
    r = g.run("--since-green", "-n", "2", cwd=sp, env_extra=env)
    check(
        "since-green: recovery run advances baseline again",
        r.returncode == 0 and _since_green_baseline(sp) == _head_sha(sp),
        f"rc={r.returncode} baseline={_since_green_baseline(sp)} head={_head_sha(sp)}",
    )

    # Run 6: an environment change git can't see (a new lockfile), with NO
    # source change, must bust the baseline -> full run, not a false
    # "nothing affected". This is the fingerprint guard against sticky
    # false-greens after a dependency upgrade.
    g.write("incrproj/uv.lock", "version = 1\n")
    r = g.run("--since-green", "-n", "2", cwd=sp, env_extra=env)
    check(
        "since-green: dependency change busts the baseline -> full run",
        r.returncode == 0 and "no prior green run recorded" in r.stderr and "2 passed" in r.stdout,
        r.stderr[-200:] + r.stdout[-200:],
    )

    # Run 7: --changed-strict must NOT hijack --since-green's diff base. Commit a
    # source change so the working tree is CLEAN; strict would otherwise imply a
    # "HEAD" (working-tree) base and see nothing. --since-green owns the base, so
    # the last-green baseline is still used -> the changed test is selected and
    # runs green. The "selecting changes since last green run" line proves the
    # baseline path was taken (it never prints when strict hijacks the base).
    git(sp, "add", "-A")
    git_commit(sp, "commit-lockfile")  # re-establishes baseline on the prior run's green
    r = g.run("--since-green", "-n", "2", cwd=sp, env_extra=env)  # advance baseline, clean tree
    g.write("incrproj/test_alpha.py", "def test_a():\n    assert 1 + 0 == 1  # touched\n")
    git(sp, "add", "-A")
    git_commit(sp, "touch-alpha")
    r = g.run("--since-green", "--changed-strict", "-n", "2", "-v", cwd=sp, env_extra=env)
    check(
        "since-green: --changed-strict does not hijack the since-green base",
        r.returncode == 0
        and "selecting changes since last green run" in r.stderr
        and "test_a" in r.stdout,
        r.stderr[-300:] + r.stdout[-300:],
    )

    # A green run the user narrowed (-k / -m / a path) proves nothing about the
    # tests it left out: it must not become the baseline, or a later plain
    # --since-green run skips the red ones as "unaffected".
    np = g.tmp / "sgnarrow"
    g.write("sgnarrow/test_fast.py", "def test_fast():\n    assert True\n")
    g.write("sgnarrow/test_slow.py", "def test_slow():\n    assert False\n")
    g.write("sgnarrow/pyproject.toml", "[tool.pytest.ini_options]\n")
    git_init_commit(np, "init")
    nenv = {"PYTHONPATH": str(np)}
    r = g.run("--since-green", "-n", "2", "-k", "fast", cwd=np, env_extra=nenv)
    check(
        "since-green: a green -k subset run does not record a baseline",
        r.returncode == 0 and _since_green_baseline(np) is None,
        f"rc={r.returncode} baseline={_since_green_baseline(np)} " + r.stderr[-200:],
    )
    r = g.run("--since-green", "-n", "2", "test_fast.py", cwd=np, env_extra=nenv)
    check(
        "since-green: a green path-subset run does not record a baseline",
        r.returncode == 0 and _since_green_baseline(np) is None,
        f"rc={r.returncode} baseline={_since_green_baseline(np)} " + r.stderr[-200:],
    )

    # One shard is part of the suite too: its green says nothing about the
    # tests on the other shards.
    hp = g.tmp / "sgshard"
    g.write("sgshard/test_one.py", "def test_one():\n    assert True\n")
    g.write("sgshard/test_two.py", "def test_two():\n    assert True\n")
    g.write("sgshard/pyproject.toml", "[tool.pytest.ini_options]\n")
    git_init_commit(hp, "init")
    henv = {"PYTHONPATH": str(hp)}
    r = g.run("--since-green", "-n", "2", "--shard", "1/2", cwd=hp, env_extra=henv)
    check(
        "since-green: a green shard does not record a baseline",
        r.returncode == 0
        and "1 passed" in r.stdout
        and _since_green_baseline(hp) is None
        and "baseline not advanced" in r.stderr,
        f"rc={r.returncode} baseline={_since_green_baseline(hp)} " + r.stderr[-200:],
    )
    # 1/1 is the whole suite, so it does record.
    r = g.run("--since-green", "-n", "2", "--shard", "1/1", cwd=hp, env_extra=henv)
    check(
        "since-green: --shard 1/1 records the baseline",
        r.returncode == 0 and "2 passed" in r.stdout and _since_green_baseline(hp) == _head_sha(hp),
        f"rc={r.returncode} baseline={_since_green_baseline(hp)} " + r.stderr[-200:],
    )

    # A gate that fails the run after the tests pass (--fail-on-leak here) makes
    # the run red: it must not advance the baseline either.
    lp = g.tmp / "sgleak"
    g.write(
        "sgleak/test_leak.py",
        "import threading\n"
        "def test_a_warmup():\n    assert True\n"
        # A thread, not an fd: fd leaks go unmeasured on Windows.
        "def test_b_thread_leak():\n"
        "    threading.Thread(target=__import__('time').sleep, args=(30,), daemon=True).start()\n",
    )
    g.write("sgleak/pyproject.toml", "[tool.pytest.ini_options]\n")
    git_init_commit(lp, "init")
    r = g.run(
        "--since-green", "-n", "1", "--fail-on-leak", cwd=lp, env_extra={"PYTHONPATH": str(lp)}
    )
    check(
        "since-green: a run failed by --fail-on-leak does not record a baseline",
        r.returncode == 1 and _since_green_baseline(lp) is None,
        f"rc={r.returncode} baseline={_since_green_baseline(lp)} " + r.stderr[-200:],
    )


def gate_since_green_dirty_tree(g, args, binary):
    """A green run over uncommitted edits proves the working tree green, not
    HEAD. Recording HEAD there let a later revert of the edit diff as "0
    changed" against a red commit: a false green."""
    print("== since-green dirty tree ==")
    sp = g.tmp / "sgdirty"
    g.write("sgdirty/mod.py", "def f():\n    return 1\n")
    g.write("sgdirty/test_mod.py", "import mod\ndef test_f():\n    assert mod.f() == 2\n")
    g.write("sgdirty/pyproject.toml", "[tool.pytest.ini_options]\n")
    g.write("sgdirty/.gitignore", ".rstest_cache/\n.pytest_cache/\n__pycache__/\n")
    git_init_commit(sp, "red")
    env = {"PYTHONPATH": str(sp)}

    # Fix HEAD's failure in the working tree only: green, but HEAD is red.
    # (Edits change file size so a same-second revert cannot reuse a stale .pyc.)
    g.write("sgdirty/mod.py", "def f():\n    return 1 + 1\n")
    r = g.run("--since-green", "-n", "2", cwd=sp, env_extra=env)
    check(
        "since-green dirty: green run on a dirty tree does not record HEAD",
        r.returncode == 0
        and _since_green_baseline(sp) is None
        and "working tree has uncommitted changes" in r.stderr,
        f"rc={r.returncode} baseline={_since_green_baseline(sp)} {r.stderr[-300:]}",
    )

    # Revert the fix: the tree now IS the red HEAD, which must be re-run.
    git(sp, "checkout", "-q", "mod.py")
    r = g.run("--since-green", "-n", "2", cwd=sp, env_extra=env)
    check(
        "since-green dirty: reverting to a red HEAD still runs and fails",
        r.returncode == 1 and "1 failed" in r.stdout,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-300:]}",
    )

    # Commit the fix: green on a clean tree now records HEAD.
    g.write("sgdirty/mod.py", "def f():\n    return 1 + 1\n")
    git(sp, "add", "-A")
    git_commit(sp, "fix")
    r = g.run("--since-green", "-n", "2", cwd=sp, env_extra=env)
    check(
        "since-green dirty: green run on a clean tree records HEAD",
        r.returncode == 0 and _since_green_baseline(sp) == _head_sha(sp),
        f"rc={r.returncode} baseline={_since_green_baseline(sp)} head={_head_sha(sp)}",
    )

    # "Nothing affected" also records only on a clean tree: commit a break, undo
    # it in the working tree, and the baseline..worktree diff is empty, so no
    # test runs. That must not advance the baseline to the red commit.
    base = _since_green_baseline(sp)
    g.write("sgdirty/test_mod.py", "import mod\ndef test_f():\n    assert mod.f() == 333\n")
    git(sp, "add", "-A")
    git_commit(sp, "break-test")
    g.write("sgdirty/test_mod.py", "import mod\ndef test_f():\n    assert mod.f() == 2\n")
    r = g.run("--since-green", "-n", "2", cwd=sp, env_extra=env)
    check(
        "since-green dirty: a masked red commit does not advance the baseline",
        r.returncode == 0 and _since_green_baseline(sp) == base,
        f"rc={r.returncode} baseline={_since_green_baseline(sp)} base={base} "
        f"{r.stderr[-300:]} {r.stdout[-300:]}",
    )
    git(sp, "checkout", "-q", "test_mod.py")
    r = g.run("--since-green", "-n", "2", cwd=sp, env_extra=env)
    check(
        "since-green dirty: the red HEAD is still selected after the revert",
        r.returncode == 1 and "1 failed" in r.stdout,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-300:]}",
    )


def gate_incremental_dispatch_skip(g, args, binary):
    print("== incremental dispatch skip (--incremental) ==")
    sp = g.tmp / "incrdisp"
    g.write("incrdisp/mod_a.py", "def a():\n    return 1\n")
    g.write("incrdisp/mod_b.py", "def b():\n    return 2\n")
    g.write("incrdisp/test_a.py", "import mod_a\ndef test_a():\n    assert mod_a.a() == 1\n")
    g.write("incrdisp/test_b.py", "import mod_b\ndef test_b():\n    assert mod_b.b() == 2\n")
    env = {"PYTHONPATH": str(sp)}
    cov = ["--cov=.", "--cov-context=test", "--cov-report="]

    def run():
        # Wipe only the coverage data (SQLite; a stale one can lock under the
        # parallel combine); KEEP .rstest_cache so the index + outcomes persist.
        for stale in sp.glob(".coverage*"):
            stale.unlink()
        return g.run(
            "test_a.py", "test_b.py", "-n", "2", *cov, "--incremental", cwd=sp, env_extra=env
        )

    idx = sp / ".rstest_cache" / "coverage_index.json"

    # Run 1: no baseline -> everything runs, warming the index + green outcomes.
    r = run()
    check(
        "incremental: first run warms index + records green",
        r.returncode == 0 and idx.exists() and "2 passed" in r.stdout,
        f"rc={r.returncode} idx={idx.exists()} " + r.stdout[-200:],
    )

    # Run 2: nothing changed -> BOTH tests skipped as cached.
    r = run()
    check(
        "incremental: unchanged suite -> all cached",
        r.returncode == 0 and "2 of 2 test(s) unchanged" in r.stderr and "(2 cached)" in r.stdout,
        r.stderr[-200:] + r.stdout[-200:],
    )

    # Run 3: edit a dependency of ONE test -> only that test runs; the other is
    # cached (per-test granularity).
    # A code change (comments move no hash), still returning 1.
    g.write("incrdisp/mod_a.py", "def a():\n    x = 1\n    return x\n")
    r = run()
    check(
        "incremental: changed dependency reruns only the affected test",
        r.returncode == 0 and "1 of 2 test(s) unchanged" in r.stderr,
        r.stderr[-200:] + r.stdout[-200:],
    )

    # Run 4: nothing changed since the partial run -> BOTH cached again. This is
    # the carry-forward guard: the cached test's coverage was folded back into
    # the index covtool rewrote from only the test that ran.
    r = run()
    check(
        "incremental: carry-forward keeps cached tests skippable",
        r.returncode == 0 and "2 of 2 test(s) unchanged" in r.stderr,
        r.stderr[-200:] + r.stdout[-200:],
    )

    # Run 5: edit a test's OWN file (its dependency is unchanged) -> it reruns,
    # proving the test-file hash gate (test files aren't always in the index).
    g.write(
        "incrdisp/test_b.py",
        "import mod_b\ndef test_b():\n    assert mod_b.b() == 1 + 1\n",
    )
    r = run()
    check(
        "incremental: editing the test file reruns it",
        r.returncode == 0 and "1 of 2 test(s) unchanged" in r.stderr,
        r.stderr[-200:] + r.stdout[-200:],
    )

    # Run 6: break a dependency -> the affected test reruns and FAILS; it is
    # never skipped, and the failure surfaces.
    g.write("incrdisp/mod_a.py", "def a():\n    return 999  # broken\n")
    r = run()
    check(
        "incremental: a failing test is rerun, not skipped",
        r.returncode == 1 and "1 failed" in r.stdout and "test_a" in r.stdout,
        r.stderr[-200:] + r.stdout[-300:],
    )


def gate_incremental_closure_function_bodies(g, args, binary):
    """The import-closure guard hashes a module at module level: a function
    body that only runs inside a test's call phase is left out, so editing it
    re-runs the tests that cover it, not every importer. Bodies that run at
    import, or in a fixture's setup (shared by every test using the fixture,
    though coverage credits only the first on each worker), still count."""
    print("== incremental import closure: function bodies ==")
    sp = g.tmp / "incrbody"
    core = (
        "def build():\n"
        "    return {'a': 1}\n"
        "\n"
        "TABLE = build()\n"
        "\n"
        "def compute(x):\n"
        "    return x + 1\n"
    )
    fix = "def via_fixture():\n    return 5\n"
    g.write(
        "incrbody/pkg/__init__.py",
        "from pkg.core import TABLE, compute\nfrom pkg.fix import via_fixture\n",
    )
    g.write("incrbody/pkg/core.py", core)
    g.write("incrbody/pkg/fix.py", fix)
    g.write(
        "incrbody/tests/test_compute.py",
        "import pkg\ndef test_compute():\n    assert pkg.compute(1) == 2\n",
    )
    g.write(
        "incrbody/tests/test_table.py",
        "import pkg\ndef test_table():\n    assert pkg.TABLE == {'a': 1}\n",
    )
    # Six users of one module fixture on two workers: coverage credits its setup
    # to at most two of them (the first on each worker).
    users = "".join(f"def test_f{i}(five):\n    assert five == 5\n" for i in range(6))
    g.write(
        "incrbody/tests/test_fix.py",
        "import pkg, pytest\n"
        "@pytest.fixture(scope='module')\n"
        "def five():\n"
        "    return pkg.via_fixture()\n" + users,
    )
    env = {"PYTHONPATH": str(sp)}
    cov = ["--cov=.", "--cov-context=test", "--cov-report="]

    def run():
        for stale in sp.glob(".coverage*"):
            stale.unlink()
        return g.run("tests", "-n", "2", *cov, "--incremental", cwd=sp, env_extra=env)

    r = run()
    check(
        "incremental bodies: warm run passes",
        r.returncode == 0 and "8 passed" in r.stdout,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-300:]}",
    )
    r = run()
    check(
        "incremental bodies: unchanged suite is all cached",
        r.returncode == 0 and "8 of 8 test(s) unchanged" in r.stderr,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-300:]}",
    )

    # A body the module fixture calls: all six use what it returns. (Edits
    # change the file's size: a same-size rewrite in the same second as the
    # warm runs can reuse the stale .pyc.)
    g.write("incrbody/pkg/fix.py", fix.replace("return 5", "return 50"))
    r = run()
    check(
        "incremental bodies: a body run in fixture setup reruns every test using it",
        r.returncode == 1 and "6 failed" in r.stdout,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-300:]}",
    )
    # Revert with a different size, so a same-second rewrite can't reuse the
    # stale .pyc; then settle (the revert is a change too).
    g.write("incrbody/pkg/fix.py", fix.replace("return 5", "return 5  # back"))
    r = run()

    # A body only test_compute's call runs: the other seven stay cached, though
    # every test imports pkg (whose __init__ imports core).
    g.write("incrbody/pkg/core.py", core.replace("    return x + 1", "    y = x + 1\n    return y"))
    r = run()
    check(
        "incremental bodies: a function-body edit reruns only the test covering it",
        r.returncode == 0 and "7 of 8 test(s) unchanged" in r.stderr,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-300:]}",
    )

    # A body called at import time feeds a module constant: every importer runs.
    g.write("incrbody/pkg/core.py", core.replace("{'a': 1}", "{'a': 22}"))
    r = run()
    check(
        "incremental bodies: a body run at import time reruns every importer",
        r.returncode == 1
        and "1 failed" in r.stdout
        and "test_table" in r.stdout
        and "unchanged" not in r.stderr,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-300:]}",
    )


def gate_incremental_shared_fixture_bodies(g, args, binary):
    """A shared fixture's body is credited to the first test using it on each
    worker; the others are guarded only by their import closure. That guard
    holds (a) after a run that set up no fixture (most tests cached), which
    sees fewer shared lines than the run that recorded the fixture body, and
    (b) when only a conftest, not the test file, imports the fixture's
    helper."""
    print("== incremental: shared fixture bodies ==")
    fix = "def via_fixture():\n    return 5\n"
    users = "".join(f"def test_f{i}(five):\n    assert five == 5\n" for i in range(6))
    cov = ["--cov=.", "--cov-context=test", "--cov-report="]

    def run(sp):
        for stale in sp.glob(".coverage*"):
            stale.unlink()
        env = {"PYTHONPATH": str(sp)}
        return g.run("tests", "-n", "2", *cov, "--incremental", cwd=sp, env_extra=env)

    # (a) The test file imports the helper; the fixture is set up in the
    # warm run only.
    sp = g.tmp / "incrsticky"
    g.write("incrsticky/pkg/__init__.py", "from pkg.fix import via_fixture\n")
    g.write("incrsticky/pkg/fix.py", fix)
    g.write(
        "incrsticky/tests/test_fix.py",
        "import pkg, pytest\n"
        "@pytest.fixture(scope='module')\n"
        "def five():\n"
        "    return pkg.via_fixture()\n" + users,
    )
    other = "import pkg\ndef test_other():\n    assert pkg.via_fixture is not None\n"
    g.write("incrsticky/tests/test_other.py", other)
    r = run(sp)
    check(
        "shared fixture: warm run passes",
        r.returncode == 0 and "7 passed" in r.stdout,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-300:]}",
    )
    g.write("incrsticky/tests/test_other.py", other.replace("is not None", "is not 0"))
    r = run(sp)
    check(
        "shared fixture: a run that sets up no fixture reruns only the edited test",
        r.returncode == 0 and "6 of 7 test(s) unchanged" in r.stderr,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-300:]}",
    )
    g.write("incrsticky/pkg/fix.py", fix.replace("return 5", "return 50"))
    r = run(sp)
    check(
        "shared fixture: after that run, a fixture body edit reruns every user",
        r.returncode == 1 and "6 failed" in r.stdout,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-300:]}",
    )

    # (b) Only the conftest imports the helper.
    sp = g.tmp / "incrconftest"
    g.write("incrconftest/pkg/__init__.py", "")
    g.write("incrconftest/pkg/fix.py", fix)
    g.write(
        "incrconftest/tests/conftest.py",
        "import pytest\n"
        "from pkg.fix import via_fixture\n"
        "@pytest.fixture(scope='session')\n"
        "def five():\n"
        "    return via_fixture()\n",
    )
    g.write("incrconftest/tests/test_fix.py", users)
    r = run(sp)
    check(
        "conftest fixture: warm run passes",
        r.returncode == 0 and "6 passed" in r.stdout,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-300:]}",
    )
    r = run(sp)
    check(
        "conftest fixture: unchanged suite is all cached",
        r.returncode == 0 and "6 of 6 test(s) unchanged" in r.stderr,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-300:]}",
    )
    g.write("incrconftest/pkg/fix.py", fix.replace("return 5", "return 50"))
    r = run(sp)
    check(
        "conftest fixture: editing a helper only the conftest imports reruns every user",
        r.returncode == 1 and "6 failed" in r.stdout,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-300:]}",
    )


def gate_incremental_closure_imported_before_coverage(g, args, binary):
    """A package a conftest imports loads before pytest-cov's worker
    coverage starts. The worker keeps that early data, so the package's
    import-time lines are measured and its modules are keyed per function: an
    import-time body edit reruns the importer, an unrun function's doesn't."""
    print("== incremental import closure: imported before coverage ==")
    sp = g.tmp / "incrpre"
    core = (
        "def build():\n"
        "    return {'a': 1}\n"
        "\n"
        "TABLE = build()\n"
        "\n"
        "def compute(x):\n"
        "    return x + 1\n"
        "\n"
        "def unused():\n"
        "    return 1\n"
    )
    g.write("incrpre/pkg/__init__.py", "from pkg.core import TABLE, compute\n")
    g.write("incrpre/pkg/core.py", core)
    g.write(
        "incrpre/tests/conftest.py",
        "import pkg\nimport pytest\n@pytest.fixture\ndef zero():\n    return pkg.compute(-1)\n",
    )
    g.write(
        "incrpre/tests/test_uses_fixture.py",
        "def test_zero(zero):\n    assert zero == 0\n",
    )
    # Reads TABLE but runs no line of core.py: only the closure guards it.
    g.write(
        "incrpre/tests/test_table.py",
        "import pkg\ndef test_table():\n    assert pkg.TABLE == {'a': 1}\n",
    )
    env = {"PYTHONPATH": str(sp)}
    cov = ["--cov=.", "--cov-context=test", "--cov-report="]

    def run():
        for stale in sp.glob(".coverage*"):
            stale.unlink()
        return g.run("tests", "-n", "2", *cov, "--incremental", cwd=sp, env_extra=env)

    run()
    r = run()
    check(
        "incremental pre-imported: unchanged suite is all cached",
        r.returncode == 0 and "2 of 2 test(s) unchanged" in r.stderr,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-300:]}",
    )
    g.write("incrpre/pkg/core.py", core.replace("return 1\n", "return 100\n"))
    r = run()
    check(
        "incremental pre-imported: an unrun function's edit keeps the suite cached",
        r.returncode == 0 and "2 of 2 test(s) unchanged" in r.stderr,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-300:]}",
    )
    g.write("incrpre/pkg/core.py", core.replace("{'a': 1}", "{'a': 22}"))
    r = run()
    check(
        "incremental pre-imported: an import-time body edit reruns the importer",
        r.returncode == 1 and "test_table" in r.stdout and "1 failed" in r.stdout,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-300:]}",
    )


def gate_incremental_covered_function_bodies(g, args, binary):
    """A covered file is keyed per function: a test depends on the module-level
    part of the file and on the bodies of the functions it ran there, so an
    edit to another function in the same file leaves it cached."""
    print("== incremental covered file: per-function keys ==")
    sp = g.tmp / "incrfunc"
    core = (
        "LIMIT = 10\n"
        "\n"
        "def g(x):\n"
        "    return x * 2\n"
        "\n"
        "def f_a(x):\n"
        "    return g(x) + 1\n"
        "\n"
        "def f_b(x):\n"
        "    return x - 1\n"
        "\n"
        "def under_limit(x):\n"
        "    return x < LIMIT\n"
        "\n"
        "class Box:\n"
        "    def area(self, n):\n"
        "        return n * n\n"
        "\n"
        "def stub():\n"
        '    """Does nothing yet."""\n'
    )
    g.write("incrfunc/pkg/__init__.py", "")
    g.write("incrfunc/pkg/core.py", core)
    tests = {
        "test_a": "assert core.f_a(1) == 3",
        "test_b": "assert core.f_b(1) == 0",
        "test_c": "core.stub(); assert core.Box().area(3) == 9",
        "test_k": "assert core.under_limit(5)",
    }
    for name, body in tests.items():
        g.write(
            f"incrfunc/tests/{name}.py",
            f"from pkg import core\ndef {name}():\n    {body}\n",
        )
    env = {"PYTHONPATH": str(sp)}
    cov = ["--cov=.", "--cov-context=test", "--cov-report="]

    def run():
        for stale in sp.glob(".coverage*"):
            stale.unlink()
        return g.run("tests", "-n", "2", *cov, "--incremental", cwd=sp, env_extra=env)

    run()
    r = run()
    check(
        "incremental functions: unchanged suite is all cached",
        r.returncode == 0 and "4 of 4 test(s) unchanged" in r.stderr,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-300:]}",
    )

    # Edits change the file's size, so a same-second rewrite can't reuse a
    # stale .pyc.
    edits = [
        (
            "an edit to one function reruns only the test that ran it",
            core.replace("return x - 1", "return x - 11"),
            "test_b",
            "3 of 4 test(s) unchanged",
        ),
        (
            "an edit to a helper reruns the test whose function called it",
            core.replace("return x * 2", "return x * 22"),
            "test_a",
            "3 of 4 test(s) unchanged",
        ),
        (
            "a method edit reruns only the test that ran it",
            core.replace("return n * n", "return n * n * 1"),
            None,
            "3 of 4 test(s) unchanged",
        ),
    ]
    for label, text, failing, cached in edits:
        g.write("incrfunc/pkg/core.py", text)
        r = run()
        ok = cached in r.stderr and (
            (r.returncode == 1 and f"{failing} " in r.stdout and "1 failed" in r.stdout)
            if failing
            else r.returncode == 0
        )
        check(
            f"incremental functions: {label}",
            ok,
            f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-400:]}",
        )
        g.write("incrfunc/pkg/core.py", core)
        run()  # settle back to green

    # The tests skipped under a changed file keep their coverage, moved onto
    # the new lines, so the run after the edit skips them again: test_c's call
    # to the docstring-only stub, a module-level line, moves too.
    g.write("incrfunc/pkg/core.py", "\n\n" + core.replace("return x * 2", "return x * 2 + 0"))
    run()
    r = run()
    check(
        "incremental functions: the run after an edit keeps the moved tests cached",
        r.returncode == 0 and "4 of 4 test(s) unchanged" in r.stderr,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-400:]}",
    )
    g.write("incrfunc/pkg/core.py", core)
    run()  # settle back to green

    # A call to a docstring-only body records only its header line, so it is
    # keyed with the module level: an edit to it reruns the test calling it.
    g.write("incrfunc/pkg/core.py", core + "    raise ValueError\n")
    r = run()
    check(
        "incremental functions: an edit to a docstring-only body reruns its caller",
        r.returncode == 1 and "test_c" in r.stdout and "1 failed" in r.stdout,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-400:]}",
    )
    g.write("incrfunc/pkg/core.py", core)
    run()  # settle back to green

    # A module-level edit: every test that covered the file runs.
    g.write("incrfunc/pkg/core.py", core.replace("LIMIT = 10", "LIMIT = 1"))
    r = run()
    check(
        "incremental functions: a module-level edit reruns every test covering the file",
        r.returncode == 1 and "test_k" in r.stdout and "unchanged" not in r.stderr,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-400:]}",
    )


def gate_incremental_comments_and_test_files(g, args, binary):
    """Comments and blank lines move no hash, and a measured test file is
    keyed per function like any covered file: editing one test re-runs it,
    not its neighbours, while an edit to a fixture or import in the file
    (module-level) re-runs every test there."""
    print("== incremental: comments and test files ==")
    sp = g.tmp / "incrtf"
    core = "def f_a(x):\n    return x + 1\n\ndef f_b(x):\n    return x - 1\n"
    ab = (
        "import pytest\n"
        "from pkg import core\n"
        "\n"
        "@pytest.fixture\n"
        "def base():\n"
        "    return 1\n"
        "\n"
        "def test_a(base):\n"
        "    assert core.f_a(base) == 2\n"
        "\n"
        "def test_b(base):\n"
        "    assert core.f_b(base) == 0\n"
    )
    g.write("incrtf/pkg/__init__.py", "")
    g.write("incrtf/pkg/core.py", core)
    g.write("incrtf/tests/test_ab.py", ab)
    g.write("incrtf/tests/test_c.py", "def test_c():\n    assert True\n")
    env = {"PYTHONPATH": str(sp)}
    cov = ["--cov=.", "--cov-context=test", "--cov-report="]

    def run():
        for stale in sp.glob(".coverage*"):
            stale.unlink()
        return g.run("tests", "-n", "2", *cov, "--incremental", cwd=sp, env_extra=env)

    def settle():
        g.write("incrtf/pkg/core.py", core)
        g.write("incrtf/tests/test_ab.py", ab)
        run()
        run()

    run()
    r = run()
    check(
        "incremental tests+comments: unchanged suite is all cached",
        r.returncode == 0 and "3 of 3 test(s) unchanged" in r.stderr,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-300:]}",
    )

    # Comments and blank lines, in a covered body, at module level and in the
    # test file: nothing runs.
    g.write(
        "incrtf/pkg/core.py",
        "# helpers\n\n" + core.replace("return x + 1", "return x + 1  # add one"),
    )
    g.write("incrtf/tests/test_ab.py", ab.replace("def test_a", "# the a case\ndef test_a"))
    r = run()
    check(
        "incremental tests+comments: comment-only edits keep every test cached",
        r.returncode == 0 and "3 of 3 test(s) unchanged" in r.stderr,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-300:]}",
    )
    settle()

    # One test's body: only it runs (and fails); its neighbour stays cached.
    g.write("incrtf/tests/test_ab.py", ab.replace("== 0", "== 100"))
    r = run()
    check(
        "incremental tests+comments: editing one test reruns only that test",
        r.returncode == 1
        and "test_b" in r.stdout
        and "1 failed" in r.stdout
        and "2 of 3 test(s) unchanged" in r.stderr,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-400:]}",
    )
    settle()

    # A fixture in the test file is module-level: every test in the file runs.
    g.write("incrtf/tests/test_ab.py", ab.replace("    return 1\n", "    return 10\n"))
    r = run()
    check(
        "incremental tests+comments: a fixture edit reruns every test in the file",
        r.returncode == 1 and "2 failed" in r.stdout and "1 of 3 test(s) unchanged" in r.stderr,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-400:]}",
    )


def gate_incremental_follow_up_moves_lines(g, args, binary):
    """The tests an edit run skipped keep their coverage, moved onto the
    edited file: past a comment added inside the body they ran, and on
    module-level lines (a body that also ran at import). So the run after
    the edit, with nothing new, reruns nothing."""
    print("== incremental: follow-up run after an edit ==")
    sp = g.tmp / "incrfollow"
    core = (
        "def helper():\n"
        "    return 1\n"
        "\n"
        "H = helper()\n"
        "\n"
        "def f_a(x):\n"
        "    y = x + helper()\n"
        "    return y\n"
        "\n"
        "def f_b(x):\n"
        "    return x - 1\n"
    )
    g.write("incrfollow/pkg/__init__.py", "")
    g.write("incrfollow/pkg/core.py", core)
    g.write(
        "incrfollow/tests/test_ab.py",
        "from pkg import core\n"
        "def test_a():\n"
        "    assert core.f_a(1) == 2\n"
        "def test_b():\n"
        "    assert core.f_b(1) == 0\n",
    )
    env = {"PYTHONPATH": str(sp)}
    cov = ["--cov=.", "--cov-context=test", "--cov-report="]

    def run():
        for stale in sp.glob(".coverage*"):
            stale.unlink()
        return g.run("tests", "-n", "2", *cov, "--incremental", cwd=sp, env_extra=env)

    run()
    edited = "# helpers\n" + core.replace(
        "    y = x + helper()\n", "    y = x + helper()\n    # one more\n"
    ).replace("return x - 1", "return x - 1 + 0")
    g.write("incrfollow/pkg/core.py", edited)
    r = run()
    check(
        "incremental follow-up: the edit reruns only the test of the edited body",
        r.returncode == 0 and "1 of 2 test(s) unchanged" in r.stderr,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-300:]}",
    )
    r = run()
    check(
        "incremental follow-up: the next run reruns nothing",
        r.returncode == 0 and "2 of 2 test(s) unchanged" in r.stderr,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-300:]}",
    )


def gate_incremental_docs_and_repo_files(g, args, binary):
    """Docs and repo metadata no test reads stay out of the config
    fingerprint: editing a changelog or a CI workflow reruns no test that
    could not have read it. A doc a test opens, a doc added under a directory
    a test lists, and any doc a test that spawns a process might read still
    rerun the tests that need them."""
    print("== incremental: docs and repo files ==")
    sp = g.tmp / "incrdocs"
    g.write("incrdocs/CHANGELOG.md", "# Changelog\n")
    g.write("incrdocs/.github/workflows/ci.yml", "on: push\n")
    g.write("incrdocs/docs/guide.md", "hello\n")
    g.write("incrdocs/examples/one.md", "x\n")
    g.write("incrdocs/tests/test_plain.py", "def test_plain():\n    assert True\n")
    g.write(
        "incrdocs/tests/test_reads.py",
        "import pathlib\n"
        "ROOT = pathlib.Path(__file__).parent.parent\n"
        "def test_reads_guide():\n"
        "    assert (ROOT / 'docs' / 'guide.md').read_text() == 'hello\\n'\n"
        "def test_counts_examples():\n"
        "    assert len(list((ROOT / 'examples').glob('*.md'))) == 1\n",
    )
    g.write(
        "incrdocs/tests/test_spawns.py",
        "import pathlib, subprocess, sys\n"
        "ROOT = pathlib.Path(__file__).parent.parent\n"
        "def test_spawns():\n"
        "    out = subprocess.run([sys.executable, '-c', 'import sys; "
        "print(open(sys.argv[1]).read())', str(ROOT / 'CHANGELOG.md')],\n"
        "                         capture_output=True, text=True).stdout\n"
        "    assert 'BROKEN' not in out\n",
    )
    g.write("incrdocs/.gitignore", ".rstest_cache/\n.pytest_cache/\n__pycache__/\n.coverage*\n")
    git_init_commit(sp, "base")
    env = {"PYTHONPATH": str(sp)}
    cov = ["--cov=.", "--cov-context=test", "--cov-report="]

    def run():
        for stale in sp.glob(".coverage*"):
            stale.unlink()
        return g.run("tests", "-n", "2", *cov, "--incremental", cwd=sp, env_extra=env)

    def commit(msg):
        git(sp, "add", "-A")
        git_commit(sp, msg)

    # The first run records what the tests read.
    run()
    r = run()
    check(
        "incremental docs: unchanged suite is all cached",
        r.returncode == 0 and "4 of 4 test(s) unchanged" in r.stderr,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-300:]}",
    )

    g.write("incrdocs/.github/workflows/ci.yml", "on: [push, pull_request]\n")
    commit("ci")
    r = run()
    check(
        "incremental docs: a CI workflow edit reruns only the test that spawns a process",
        r.returncode == 0 and "3 of 4 test(s) unchanged" in r.stderr,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-300:]}",
    )

    g.write("incrdocs/docs/guide.md", "changed\n")
    commit("guide")
    r = run()
    check(
        "incremental docs: editing a doc a test reads reruns it",
        r.returncode == 1 and "test_reads_guide" in r.stdout and "1 failed" in r.stdout,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-400:]}",
    )
    g.write("incrdocs/docs/guide.md", "hello\n")
    commit("guide back")
    run()

    # A listing sees names: editing a listed file's content is not seen.
    g.write("incrdocs/examples/one.md", "edited\n")
    commit("example edit")
    r = run()
    check(
        "incremental docs: editing a doc in a directory a test lists reruns only the spawner",
        r.returncode == 0 and "3 of 4 test(s) unchanged" in r.stderr,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-400:]}",
    )

    g.write("incrdocs/examples/two.md", "y\n")
    commit("example")
    r = run()
    check(
        "incremental docs: adding a doc under a directory a test lists reruns it",
        r.returncode == 1 and "test_counts_examples" in r.stdout and "1 failed" in r.stdout,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-400:]}",
    )
    (sp / "examples" / "two.md").unlink()
    commit("example back")
    run()
    run()

    g.write("incrdocs/CHANGELOG.md", "# Changelog\nBROKEN\n")
    commit("changelog")
    r = run()
    check(
        "incremental docs: a changelog edit reruns only the test that spawns a process",
        r.returncode == 1
        and "test_spawns" in r.stdout
        and "1 failed" in r.stdout
        and "3 of 4 test(s) unchanged" in r.stderr,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-400:]}",
    )


def gate_incremental_import_time_and_data(g, args, binary):
    """Changes per-test coverage cannot see: import-time lines run under the
    empty coverage context (no test owns them), and a data file read by a test
    is never measured. Either must re-run the test, not cache a stale pass."""
    print("== incremental import-time + data files ==")
    sp = g.tmp / "incrimp"
    # Transitive: test_const -> wrap -> consts (LIMIT is set at import time).
    g.write("incrimp/consts.py", "LIMIT = 5\n")
    g.write("incrimp/wrap.py", "from consts import LIMIT\ndef limit():\n    return LIMIT\n")
    g.write(
        "incrimp/test_const.py", "import wrap\ndef test_const():\n    assert wrap.limit() == 5\n"
    )
    # Implicit package init: `import pkg.calc` also runs pkg/__init__.py.
    g.write("incrimp/pkg/__init__.py", "FACTOR = 2\n")
    g.write("incrimp/pkg/calc.py", "def calc(x):\n    return x\n")
    g.write(
        "incrimp/test_pkg.py",
        "import pkg.calc\ndef test_pkg():\n    assert pkg.calc.calc(1) * pkg.FACTOR == 2\n",
    )
    # A data file only the test reads (never measured by coverage).
    g.write("incrimp/data.json", '{"n": 1}\n')
    g.write(
        "incrimp/test_data.py",
        "import json, pathlib\n"
        "def test_data():\n"
        "    p = pathlib.Path(__file__).with_name('data.json')\n"
        "    assert json.loads(p.read_text())['n'] == 1\n",
    )
    g.write("incrimp/test_other.py", "def test_other():\n    assert True\n")
    g.write("incrimp/.gitignore", ".rstest_cache/\n.pytest_cache/\n__pycache__/\n.coverage*\n")
    git_init_commit(sp, "base")
    env = {"PYTHONPATH": str(sp)}
    cov = ["--cov=.", "--cov-context=test", "--cov-report="]

    def run():
        for stale in sp.glob(".coverage*"):
            stale.unlink()
        return g.run("-n", "2", *cov, "--incremental", cwd=sp, env_extra=env)

    r = run()
    check(
        "incremental import-time: warm run passes",
        r.returncode == 0 and "4 passed" in r.stdout,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-300:]}",
    )
    r = run()
    check(
        "incremental import-time: unchanged suite is all cached",
        r.returncode == 0 and "4 of 4 test(s) unchanged" in r.stderr,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-300:]}",
    )

    # Edits change file size so a same-second rewrite cannot reuse a stale .pyc.
    g.write("incrimp/consts.py", "LIMIT = 50\n")
    r = run()
    check(
        "incremental import-time: a transitively imported constant reruns its test",
        r.returncode == 1
        and "1 failed" in r.stdout
        and "test_const" in r.stdout
        and "3 of 4 test(s) unchanged" in r.stderr,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-300:]}",
    )

    g.write("incrimp/consts.py", "LIMIT = 5\n")
    g.write("incrimp/pkg/__init__.py", "FACTOR = 20\n")
    r = run()
    check(
        "incremental import-time: a package __init__ constant reruns its test",
        r.returncode == 1
        and "1 failed" in r.stdout
        and "test_pkg" in r.stdout
        and "2 of 4 test(s) unchanged" in r.stderr,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-300:]}",
    )

    g.write("incrimp/pkg/__init__.py", "FACTOR = 2\n")
    r = run()
    check(
        "incremental import-time: reverting both goes green",
        r.returncode == 0 and "4 passed" in r.stdout,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-300:]}",
    )

    # A tracked data file edit busts skipping wholesale.
    g.write("incrimp/data.json", '{"n": 22}\n')
    r = run()
    check(
        "incremental data file: editing a tracked data file reruns the suite",
        r.returncode == 1
        and "1 failed" in r.stdout
        and "test_data" in r.stdout
        and "unchanged" not in r.stderr,
        f"rc={r.returncode} {r.stderr[-300:]} {r.stdout[-300:]}",
    )


def gate_incremental_guards(g, args, binary):
    print("== incremental guards (conftest / mutual-exclusion / no-cov) ==")
    sp = g.tmp / "incrguard"
    # A package under --cov=pkg, with tests and a conftest.py at the ROOT — both
    # OUTSIDE the coverage scope, so covtool never measures the conftest.
    g.write("incrguard/pkg/__init__.py", "")
    g.write("incrguard/pkg/mod_a.py", "def a():\n    return 1\n")
    g.write("incrguard/pkg/mod_b.py", "def b():\n    return 2\n")
    g.write(
        "incrguard/test_a.py",
        "from pkg import mod_a\ndef test_a():\n    assert mod_a.a() == 1\n",
    )
    g.write(
        "incrguard/test_b.py",
        "from pkg import mod_b\ndef test_b():\n    assert mod_b.b() == 2\n",
    )
    g.write(
        "incrguard/conftest.py",
        "import pytest\n@pytest.fixture(autouse=True)\ndef _f():\n    yield\n",
    )
    env = {"PYTHONPATH": str(sp)}
    cov = ["--cov=pkg", "--cov-context=test", "--cov-report="]

    def run(*extra, with_cov=True):
        for stale in sp.glob(".coverage*"):
            stale.unlink()
        flags = ["test_a.py", "test_b.py", "-n", "2", "--incremental", *extra]
        if with_cov:
            flags = ["test_a.py", "test_b.py", "-n", "2", *cov, "--incremental", *extra]
        return g.run(*flags, cwd=sp, env_extra=env)

    # Warm the index + green outcomes, then confirm both tests cache.
    run()
    r = run()
    check(
        "incremental: unchanged suite caches under scoped --cov=pkg",
        r.returncode == 0 and "2 of 2 test(s) unchanged" in r.stderr,
        r.stderr[-200:] + r.stdout[-200:],
    )

    # Finding 1: edit the ROOT conftest.py — invisible to --cov=pkg. Source is
    # byte-identical, yet the behavior-bearing conftest changed; skipping must be
    # busted (no cached passes), not a sticky false-green.
    g.write(
        "incrguard/conftest.py",
        "import pytest\n@pytest.fixture(autouse=True)\ndef _f():\n    yield  # edited\n",
    )
    r = run()
    check(
        "incremental: conftest edit outside cov scope busts the skip",
        r.returncode == 0
        and "unchanged since last green" not in r.stderr
        and "2 passed" in r.stdout,
        r.stderr[-200:] + r.stdout[-200:],
    )

    # Finding 3: --incremental and --since-green are mutually exclusive.
    r = g.run(
        "test_a.py",
        "test_b.py",
        "-n",
        "2",
        *cov,
        "--incremental",
        "--since-green",
        cwd=sp,
        env_extra=env,
    )
    check(
        "incremental: mutually exclusive with --since-green",
        "mutually exclusive" in r.stderr,
        r.stderr[-300:],
    )

    # Finding 2: --incremental WITHOUT --cov (index stays warm from above but is
    # never refreshed) must warn.
    r = run(with_cov=False)
    check(
        "incremental: warns when run without --cov",
        "without --cov" in r.stderr,
        r.stderr[-300:],
    )

    # Review finding 1: a NARROWED --cov=pkg leaves first-party source outside
    # the scope coverage-invisible, so skipping can go stale. The run must warn.
    # (The whole gate here runs under --cov=pkg, so the scoped-cov warning fires
    # on every `run()` above; assert it explicitly.)
    r = run()
    check(
        "incremental: warns on a scoped --cov (invisible first-party source)",
        "scoped --cov" in r.stderr,
        r.stderr[-300:],
    )


def gate_incremental_out_of_scope_source(g, args, binary):
    print("== incremental out-of-scope source (fold + test-file exclusion) ==")
    sp = g.tmp / "incroos"
    # pkg/ is the ONLY thing --cov=pkg measures. helper.py lives OUTSIDE it, so
    # covtool never records coverage for it — yet test_b depends on it. test_b
    # ALSO touches pkg/mod_b (in scope) so it is present in the coverage index
    # and thus normally cacheable; that is what makes the helper.py edit a
    # genuine false-green vector: every tracked hash stays byte-identical, and
    # only the config-fingerprint fold of out-of-scope first-party source busts
    # the skip. (A test that touched NO in-scope code would never be indexed, so
    # it could never be cached in the first place — nothing to falsely keep.)
    g.write("incroos/pkg/__init__.py", "")
    g.write("incroos/pkg/mod_a.py", "def a():\n    return 1\n")
    g.write("incroos/pkg/mod_b.py", "def b():\n    return 2\n")
    g.write("incroos/helper.py", "def h():\n    return 10\n")
    g.write(
        "incroos/test_a.py",
        "from pkg import mod_a\ndef test_a():\n    assert mod_a.a() == 1\n",
    )
    g.write(
        "incroos/test_b.py",
        "import helper\nfrom pkg import mod_b\n"
        "def test_b():\n    assert mod_b.b() + helper.h() == 12\n",
    )
    env = {"PYTHONPATH": str(sp)}
    cov = ["--cov=pkg", "--cov-context=test", "--cov-report="]

    def run():
        for stale in sp.glob(".coverage*"):
            stale.unlink()
        return g.run(
            "test_a.py", "test_b.py", "-n", "2", *cov, "--incremental", cwd=sp, env_extra=env
        )

    # Warm the index + green outcomes, then confirm both tests cache unchanged.
    run()
    r = run()
    check(
        "incremental(oos): unchanged suite caches under scoped --cov=pkg",
        r.returncode == 0 and "2 of 2 test(s) unchanged" in r.stderr and "(2 cached)" in r.stdout,
        r.stderr[-200:] + r.stdout[-200:],
    )

    # CORE of the branch: edit helper.py — first-party SOURCE outside --cov=pkg,
    # so coverage never measured it. Pre-fix this stayed a sticky false-green
    # (test_b cached despite its dependency changing); the config-fingerprint
    # fold now busts skipping wholesale, so BOTH tests re-run (0 cached).
    g.write("incroos/helper.py", "def h():\n    return 10  # edited\n")
    r = run()
    check(
        "incremental(oos): out-of-scope source edit busts the skip",
        r.returncode == 0
        and "unchanged since last green" not in r.stderr
        and "cached)" not in r.stdout
        and "2 passed" in r.stdout,
        r.stderr[-200:] + r.stdout[-200:],
    )

    # Re-establish green (the edited helper is now the recorded baseline), then
    # edit an out-of-scope TEST file. Test files are EXCLUDED from the fold (they
    # are guarded per-test by their own file hash), so this must re-run ONLY
    # test_b and keep test_a cached — NOT bust the whole suite.
    r = run()
    check(
        "incremental(oos): re-caches after the out-of-scope source settles",
        r.returncode == 0 and "2 of 2 test(s) unchanged" in r.stderr,
        r.stderr[-200:] + r.stdout[-200:],
    )
    g.write(
        "incroos/test_b.py",
        "import helper\nfrom pkg import mod_b\n"
        "def test_b():\n    assert mod_b.b() + helper.h() == 12  # touched\n",
    )
    r = run()
    check(
        "incremental(oos): out-of-scope test-file edit reruns only that test",
        r.returncode == 0 and "1 of 2 test(s) unchanged" in r.stderr,
        r.stderr[-200:] + r.stdout[-200:],
    )

    # A test-NAMED helper that defines no tests (test_helpers.py) is guarded by no
    # per-test hash, so it must fold like any other out-of-scope source: editing
    # it busts the skip instead of leaving test_a cached on a stale pass.
    g.write(
        "incroos/test_helpers.py",
        "class TestMixin:\n    EXPECTED = 1\ndef expected():\n    return TestMixin.EXPECTED\n",
    )
    g.write(
        "incroos/test_a.py",
        "from pkg import mod_a\nfrom test_helpers import expected\n"
        "def test_a():\n    assert mod_a.a() == expected()\n",
    )
    run()
    r = run()
    check(
        "incremental(oos): re-caches with the test-named helper in place",
        r.returncode == 0 and "2 of 2 test(s) unchanged" in r.stderr,
        r.stderr[-200:] + r.stdout[-200:],
    )
    g.write(
        "incroos/test_helpers.py",
        "class TestMixin:\n    EXPECTED = 2  # edited\n"
        "def expected():\n    return TestMixin.EXPECTED\n",
    )
    r = run()
    check(
        "incremental(oos): test-named helper (TestMixin, no tests) edit busts the skip",
        r.returncode != 0 and "cached)" not in r.stdout and "test_a" in r.stdout,
        r.stderr[-200:] + r.stdout[-200:],
    )

    # A bare --cov narrowed by `[run] source = pkg` in .coveragerc is just as
    # scoped as --cov=pkg: helper.py stays coverage-invisible, so editing it
    # must bust the skip rather than leave test_b cached.
    # Different length from the edit above: CPython's .pyc check is mtime+size,
    # and a same-size rewrite within one second would reuse the stale bytecode.
    g.write(
        "incroos/test_helpers.py",
        "class TestMixin:\n    EXPECTED = 1  # restored\n"
        "def expected():\n    return TestMixin.EXPECTED\n",
    )
    g.write("incroos/.coveragerc", "[run]\nsource = pkg\n")

    def run_bare():
        for stale in sp.glob(".coverage.*"):
            stale.unlink()
        stale = sp / ".coverage"
        if stale.exists():
            stale.unlink()
        return g.run(
            "test_a.py",
            "test_b.py",
            "-n",
            "2",
            "--cov",
            "--cov-context=test",
            "--cov-report=",
            "--incremental",
            cwd=sp,
            env_extra=env,
        )

    run_bare()
    r = run_bare()
    check(
        "incremental(oos): bare --cov + .coveragerc source caches unchanged suite",
        r.returncode == 0 and "2 of 2 test(s) unchanged" in r.stderr and "scoped --cov" in r.stderr,
        r.stderr[-300:] + r.stdout[-200:],
    )
    g.write("incroos/helper.py", "def h():\n    return 10  # edited again\n")
    r = run_bare()
    check(
        "incremental(oos): bare --cov + .coveragerc source: out-of-scope edit busts",
        r.returncode == 0 and "cached)" not in r.stdout and "2 passed" in r.stdout,
        r.stderr[-300:] + r.stdout[-200:],
    )

    def run_plain(*cov_args):
        for stale in [*sp.glob(".coverage.*"), sp / ".coverage"]:
            if stale.exists():
                stale.unlink()
        return g.run(
            "test_a.py",
            "test_b.py",
            "-n",
            "2",
            *cov_args,
            "--cov-context=test",
            "--cov-report=",
            "--incremental",
            cwd=sp,
            env_extra=env,
        )

    # --cov=pkg living ONLY in the ini addopts narrows coverage just the same:
    # the CLI carries no --cov at all, yet helper.py must still fold.
    (sp / ".coveragerc").unlink()
    g.write("incroos/pytest.ini", "[pytest]\naddopts = --cov=pkg\n")
    run_plain()
    r = run_plain()
    check(
        "incremental(oos): addopts-only --cov=pkg caches unchanged suite",
        r.returncode == 0
        and "2 of 2 test(s) unchanged" in r.stderr
        and "scoped --cov" in r.stderr
        and "without --cov" not in r.stderr,
        r.stderr[-300:] + r.stdout[-200:],
    )
    # pytest-cov's own start-up erase is a parallel one (every .coverage.*):
    # in the pool it deleted the data file a sibling worker was writing, which
    # then died with "no such table: file". A planted sibling file stands in
    # for that in-flight one: an addopts-only pool run must leave it alone.
    sibling = sp / ".coverage.sibling.pid1.Xsiblingx"
    for stale in [*sp.glob(".coverage.*"), sp / ".coverage"]:
        if stale.exists():
            stale.unlink()
    sibling.write_bytes(b"")
    r = g.run("test_a.py", "test_b.py", "-n", "2", "--cov-report=", cwd=sp, env_extra=env)
    check(
        "incremental(oos): addopts-only --cov pool run keeps a sibling's data file",
        r.returncode == 0 and sibling.exists(),
        r.stderr[-300:] + r.stdout[-200:],
    )
    g.write("incroos/helper.py", "def h():\n    return 10  # edited via addopts\n")
    r = run_plain()
    check(
        "incremental(oos): addopts-only --cov=pkg: out-of-scope edit busts",
        r.returncode == 0 and "cached)" not in r.stdout and "2 passed" in r.stdout,
        r.stderr[-300:] + r.stdout[-200:],
    )

    # Whole-tree --cov=. but `omit = helper.py`: coverage never measures the
    # helper, so editing it must bust just as under a narrowed scope.
    (sp / "pytest.ini").unlink()
    g.write("incroos/.coveragerc", "[run]\nomit = helper.py\n")
    run_plain("--cov=.")
    r = run_plain("--cov=.")
    check(
        "incremental(oos): --cov=. + omit caches unchanged suite",
        r.returncode == 0 and "2 of 2 test(s) unchanged" in r.stderr,
        r.stderr[-300:] + r.stdout[-200:],
    )
    g.write("incroos/helper.py", "def h():\n    return 10  # edited under omit\n")
    r = run_plain("--cov=.")
    check(
        "incremental(oos): --cov=. + omit: omitted-file edit busts",
        r.returncode == 0 and "cached)" not in r.stdout and "2 passed" in r.stdout,
        r.stderr[-300:] + r.stdout[-200:],
    )

    # A run WITHOUT --cov after a --cov=pkg run reuses that run's coverage index,
    # so it must reuse its scope too: helper.py (never measured) still folds.
    (sp / ".coveragerc").unlink()
    run_plain("--cov=pkg")
    run_plain("--cov=pkg")
    run_plain()
    r = run_plain()
    check(
        "incremental(oos): no-cov run after --cov=pkg caches unchanged suite",
        r.returncode == 0 and "2 of 2 test(s) unchanged" in r.stderr,
        r.stderr[-300:] + r.stdout[-200:],
    )
    g.write("incroos/helper.py", "def h():\n    return 10  # edited with no --cov\n")
    r = run_plain()
    check(
        "incremental(oos): no-cov run after --cov=pkg: out-of-scope edit busts",
        r.returncode == 0 and "cached)" not in r.stdout and "2 passed" in r.stdout,
        r.stderr[-300:] + r.stdout[-200:],
    )


def gate_explain(g, args, binary):
    print("== explain <nodeid> (reads real run caches) ==")
    sp = g.tmp / "explainproj"
    g.write("explainproj/mod_a.py", "def a():\n    return 1\n")
    g.write("explainproj/mod_b.py", "def b():\n    return 2\n")
    g.write(
        "explainproj/test_e.py",
        "import mod_a\n\n\ndef test_green():\n    assert mod_a.a() == 1\n\n\n"
        "def test_red():\n    assert False\n",
    )
    env = {"PYTHONPATH": str(sp)}
    for stale in sp.glob(".coverage*"):
        stale.unlink()
    # One real run populates all four caches explain merges: durations,
    # flakes (test_red's hard failure), incremental outcomes, coverage index.
    g.run(
        "test_e.py",
        "-n",
        "2",
        "--cov=.",
        "--cov-context=test",
        "--cov-report=",
        "--incremental",
        cwd=sp,
        env_extra=env,
    )

    def explain(nodeid, *extra):
        return g.run("explain", nodeid, *extra, cwd=sp, env_extra=env)

    r = explain("test_e.py::test_green", "--json")
    try:
        doc = json.loads(r.stdout)
    except ValueError:
        doc = {}
    check(
        "explain: --json dossier for a green test merges every cache",
        r.returncode == 0
        and doc.get("found") is True
        and doc.get("meta", {}).get("kind") == "explain"
        and isinstance(doc.get("duration_seconds"), float)
        and doc.get("last_outcome") == "passed"
        and doc.get("source_line") == 4
        and doc.get("flakes") is None
        and "mod_a.py" in (doc.get("coverage") or {}).get("files", [])
        and "mod_b.py" not in (doc.get("coverage") or {}).get("files", []),
        f"rc={r.returncode} out={r.stdout[-600:]} err={r.stderr[-200:]}",
    )

    r = explain("test_e.py::test_red", "--json")
    try:
        doc = json.loads(r.stdout)
    except ValueError:
        doc = {}
    check(
        "explain: failing test shows fail history, no last-green",
        r.returncode == 0
        and doc.get("last_outcome") is None
        and (doc.get("flakes") or {}).get("failed") == 1
        and (doc.get("history") or {}).get("outcomes") == ["failed"],
        f"rc={r.returncode} out={r.stdout[-600:]}",
    )

    r = explain("test_e.py::test_green")
    check(
        "explain: human report exits 0 with every section",
        r.returncode == 0
        and "test: test_e.py::test_green" in r.stdout
        and "test_e.py:4" in r.stdout
        and "passed" in r.stdout
        and "mod_a.py" in r.stdout,
        f"rc={r.returncode} out={r.stdout[-400:]} err={r.stderr[-200:]}",
    )

    r = explain("test_green")
    check(
        "explain: partial id exits 1 and suggests the full nodeid",
        r.returncode == 1 and "no cached data" in r.stderr and "test_e.py::test_green" in r.stderr,
        f"rc={r.returncode} err={r.stderr[-400:]}",
    )

    # A second run appends to the per-test history instead of overwriting it.
    g.run("test_e.py", "-n", "2", cwd=sp, env_extra=env)
    r = explain("test_e.py::test_red", "--json")
    try:
        doc = json.loads(r.stdout)
    except ValueError:
        doc = {}
    check(
        "explain: history keeps one entry per run",
        (doc.get("history") or {}).get("outcomes") == ["failed", "failed"],
        f"rc={r.returncode} out={r.stdout[-600:]}",
    )

    # The history stamps each run with HEAD, `-dirty` only when the tree had
    # uncommitted changes before the run: a report the run itself writes into
    # the checkout (--junitxml) must not mark it dirty.
    gp = g.tmp / "explaingit"
    g.write("explaingit/test_g.py", "def test_g():\n    pass\n")
    git_init_commit(gp, "init")
    sha = _head_sha(gp)

    def last_pass_commit():
        r = g.run(
            "explain", "test_g.py::test_g", "--json", cwd=gp, env_extra={"PYTHONPATH": str(gp)}
        )
        try:
            return (json.loads(r.stdout).get("history") or {}).get("last_pass_commit")
        except ValueError:
            return f"rc={r.returncode} out={r.stdout[-300:]}"

    g.run("test_g.py", "--junitxml=report.xml", cwd=gp, env_extra={"PYTHONPATH": str(gp)})
    got = last_pass_commit()
    check(
        "explain: clean run records plain HEAD despite its own junit report",
        got == sha,
        f"{got} != {sha}",
    )

    # Run 1's report is still untracked in the checkout; rerunning with the
    # same --junitxml must not read it as a change.
    g.run("test_g.py", "--junitxml=report.xml", cwd=gp, env_extra={"PYTHONPATH": str(gp)})
    got = last_pass_commit()
    check(
        "explain: leftover own junit report does not mark the next run dirty",
        got == sha,
        f"{got} != {sha}",
    )

    g.write("explaingit/test_g.py", "def test_g():\n    assert True\n")
    g.run("test_g.py", cwd=gp, env_extra={"PYTHONPATH": str(gp)})
    got = last_pass_commit()
    check("explain: run with uncommitted edits records HEAD-dirty", got == f"{sha}-dirty", f"{got}")


def gate_what_changed_since_green(g, args, binary):
    print("== what changed since green ==")
    # A green run records its environment; a red run after a commit and an
    # environment change names both; `rstest since-green` shows the same diff.
    sg = g.tmp / "since_green_diff"
    g.write(
        "since_green_diff/test_s.py",
        "import os\ndef test_tz(): assert os.environ.get('SG_FAIL') != '1'\n",
    )
    git_init_commit(sg)
    r = g.run(".", "-n", "2", cwd=sg, env_extra={"TZ": "UTC"})
    check(
        "since-green: a green run records its environment",
        r.returncode == 0 and (sg / ".rstest_cache" / "green_env.json").exists(),
        f"rc={r.returncode} " + r.stderr[-300:],
    )
    git(sg, "commit", "-q", "--allow-empty", "-m", "bump the clock config")
    r = g.run(".", "-n", "2", cwd=sg, env_extra={"TZ": "Asia/Tokyo", "SG_FAIL": "1"})
    check(
        "since-green: a red run prints the commits and environment changed since green",
        r.returncode == 1
        and "rstest: changed since the last green run" in r.stderr
        and "1 commit(s):" in r.stderr
        and "bump the clock config" in r.stderr
        and "TZ UTC -> Asia/Tokyo" in r.stderr
        and "changed since" not in r.stdout,
        f"rc={r.returncode} " + r.stderr[-500:],
    )
    r = g.run("since-green", "--json", cwd=sg, env_extra={"TZ": "Asia/Tokyo"})
    doc = json.loads(r.stdout) if r.returncode == 0 else {}
    check(
        "since-green --json: run-less diff against the last green run",
        doc.get("found") is True
        and [c["subject"] for c in doc.get("commits") or []] == ["bump the clock config"]
        and {"name": "TZ", "green": "UTC", "now": "Asia/Tokyo"} in doc.get("env", [])
        and doc.get("packages") == [],
        f"rc={r.returncode} " + r.stdout[-400:] + r.stderr[-200:],
    )
    # A new green run moves the snapshot; a red run with nothing changed since
    # stays quiet (no block on every red cycle of a local edit loop).
    g.run(".", "-n", "2", cwd=sg, env_extra={"TZ": "Asia/Tokyo"})
    r = g.run(".", "-n", "2", cwd=sg, env_extra={"TZ": "Asia/Tokyo", "SG_FAIL": "1"})
    check(
        "since-green: a red run with nothing changed prints no block",
        r.returncode == 1 and "changed since the last green run" not in r.stderr,
        f"rc={r.returncode} " + r.stderr[-300:],
    )
    # A green run over part of the suite (-k) is no baseline: it must not
    # overwrite the snapshot, so the TZ change still shows against Tokyo.
    r = g.run(".", "-n", "2", "-k", "test_tz", cwd=sg, env_extra={"TZ": "Europe/Paris"})
    r2 = g.run("since-green", "--json", cwd=sg, env_extra={"TZ": "Europe/Paris"})
    doc = json.loads(r2.stdout) if r2.returncode == 0 else {}
    check(
        "since-green: a narrowed green run (-k) doesn't move the baseline",
        r.returncode == 0
        and {"name": "TZ", "green": "Asia/Tokyo", "now": "Europe/Paris"} in doc.get("env", []),
        f"rc={r.returncode} " + r2.stdout[-300:],
    )


def gate_since_green_sharded(g, args, binary):
    print("== since green: sharded runs through the shared cache ==")
    # Two CI runners (separate caches), one shard each, push to one remote. A
    # sharded run is green only once every shard of the same commit is.
    sh = g.tmp / "since_green_shards"
    remote = g.tmp / "since_green_shards_remote"
    g.write(
        "since_green_shards/test_s.py",
        "import os\n\n"
        + "".join(
            f"def test_{i}(): assert os.environ.get('SG_FAIL') != '{i % 2}'\n" for i in range(6)
        ),
    )
    git_init_commit(sh)
    head = subprocess.run(
        ["git", "rev-parse", "HEAD"], cwd=sh, capture_output=True, text=True
    ).stdout.strip()

    def shard(k, cache, fail=""):
        return g.run(
            ".",
            "-n",
            "2",
            "--shard",
            f"{k}/2",
            "--cache-remote",
            str(remote),
            "--cache-push",
            cwd=sh,
            env_extra={"RSTEST_CACHE": str(g.tmp / cache), "SG_FAIL": fail},
        )

    def pulled(cache):
        # A run that selects nothing: it pulls, then records nothing of its own.
        g.run(
            ".",
            "-k",
            "no_such_test",
            "--cache-remote",
            str(remote),
            "--cache-pull",
            cwd=sh,
            env_extra={"RSTEST_CACHE": str(g.tmp / cache)},
        )
        r = g.run("since-green", "--json", cwd=sh, env_extra={"RSTEST_CACHE": str(g.tmp / cache)})
        return json.loads(r.stdout) if r.returncode == 0 else {}

    r1 = shard(1, "sgs_runner1")
    # Shard 2 fails on its runner: the run isn't green.
    r2 = shard(2, "sgs_runner2", fail="1")
    doc = pulled("sgs_puller1")
    check(
        "since-green sharded: a red shard means no green run",
        r1.returncode == 0 and r2.returncode == 1 and doc.get("found") is False,
        f"rc={r1.returncode},{r2.returncode} doc={str(doc)[:200]}",
    )
    # Re-run shard 2 green: every shard of the commit is green now.
    r2 = shard(2, "sgs_runner2b")
    doc = pulled("sgs_puller2")
    check(
        "since-green sharded: every shard green -> the pull records it",
        r2.returncode == 0 and doc.get("found") is True and doc.get("green_commit") == head,
        f"rc={r2.returncode} doc={str(doc)[:300]}",
    )
    # A run whose tests pass but a post-run gate fails (--fail-on-leak) is red:
    # its pushed segment must not tell other runners this commit went green.
    lk = g.tmp / "since_green_push_leak"
    lremote = g.tmp / "since_green_push_leak_remote"
    g.write(
        "since_green_push_leak/test_leak.py",
        "import threading\n"
        "def test_a_warmup():\n    assert True\n"
        # A thread, not an fd: fd leaks go unmeasured on Windows.
        "def test_b_thread_leak():\n"
        "    threading.Thread(target=__import__('time').sleep, args=(30,), daemon=True).start()\n",
    )
    git_init_commit(lk)
    r = g.run(
        ".",
        "-n",
        "1",
        "--fail-on-leak",
        "--cache-remote",
        str(lremote),
        "--cache-push",
        cwd=lk,
        env_extra={"RSTEST_CACHE": str(g.tmp / "sgpl_runner")},
    )
    pull_env = {"RSTEST_CACHE": str(g.tmp / "sgpl_puller")}
    g.run(
        ".",
        "-k",
        "no_such_test",
        "--cache-remote",
        str(lremote),
        "--cache-pull",
        cwd=lk,
        env_extra=pull_env,
    )
    r2 = g.run("since-green", "--json", cwd=lk, env_extra=pull_env)
    doc = json.loads(r2.stdout) if r2.returncode == 0 else {}
    check(
        "cache-push: a run failed by --fail-on-leak is not pushed as green",
        r.returncode == 1 and doc.get("found") is False,
        f"rc={r.returncode} doc={str(doc)[:200]} " + r.stderr[-200:],
    )


def gate_incremental_midrun_save(g, args, binary):
    print("== incremental: a save during the run is not recorded green ==")
    # The run tests a file's old content while the hashes stored for the next
    # run are read afterwards (the --watch case: save while a cycle runs).
    # test_w rewrites its own file to a failing body while it runs, so the
    # edit lands mid-run deterministically. It must rerun (and fail) next time.
    sp = g.tmp / "incrmidrun"
    g.write("incrmidrun/test_other.py", "def test_other():\n    pass\n")
    g.write(
        "incrmidrun/test_w.py",
        "def test_w():\n"
        "    with open(__file__, 'w') as f:\n"
        "        f.write('def test_w():\\n    assert 0\\n')\n",
    )
    cov = ["--cov=.", "--cov-context=test", "--cov-report="]

    def run():
        for stale in sp.glob(".coverage*"):
            stale.unlink()
        return g.run("-n", "2", *cov, "--incremental", cwd=sp)

    r = run()
    check(
        "incremental mid-run save: the run that saw the old body passes",
        r.returncode == 0,
        r.stdout[-200:],
    )
    r = run()
    check(
        "incremental mid-run save: the edited test reruns and fails",
        r.returncode != 0 and "1 failed" in r.stdout,
        r.stderr[-200:] + r.stdout[-200:],
    )


def gate_since_green_keeps_quarantined_failures(g, args, binary):
    print("== since-green keeps quarantined failures ==")
    # A quarantined failure exits 0 and moves the baseline past the change that
    # broke the test. The test must stay selected until it passes.
    sp = g.tmp / "sgquar"
    g.write("sgquar/test_ok.py", "def test_ok():\n    pass\n")
    g.write("sgquar/test_q.py", "def test_q():\n    assert 0\n")
    g.write("sgquar/q.txt", "test_q.py::test_q\n")
    g.write("sgquar/pyproject.toml", "[tool.pytest.ini_options]\n")
    git_init_commit(sp, "init")
    r = g.run("--since-green", "-n", "2", "--quarantine", "q.txt", cwd=sp)
    check(
        "since-green + quarantine: the run is green and records the baseline",
        r.returncode == 0 and _since_green_baseline(sp) == _head_sha(sp),
        f"rc={r.returncode} {(r.stdout + r.stderr)[-300:]}",
    )
    for n in ("2", "0"):
        r = g.run("--since-green", "-n", n, "--quarantine", "q.txt", cwd=sp)
        check(
            f"since-green + quarantine: the red test runs again at -n {n}, alone",
            # -n 0 prints pytest's own "1 failed" summary.
            r.returncode == 0
            and ("1 quarantined" if n == "2" else "1 failed") in r.stdout
            and "passed" not in r.stdout,
            f"rc={r.returncode} {(r.stdout + r.stderr)[-300:]}",
        )
    r = g.run("--since-green", "-n", "2", cwd=sp)
    check(
        "since-green + quarantine: off the list, the red test fails the run",
        r.returncode == 1 and "1 failed" in r.stdout,
        f"rc={r.returncode} {(r.stdout + r.stderr)[-300:]}",
    )
    g.write("sgquar/test_q.py", "def test_q():\n    pass\n")
    git(sp, "add", "-A")
    git_commit(sp, "fix")
    g.run("--since-green", "-n", "2", cwd=sp)
    r = g.run("--since-green", "-n", "2", cwd=sp)
    check(
        "since-green + quarantine: once it passes, nothing is selected",
        r.returncode == 0 and "no tests affected" in r.stdout,
        f"rc={r.returncode} {(r.stdout + r.stderr)[-300:]}",
    )
