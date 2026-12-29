"""e2e gate sections: plugins, reporters and result exporters."""

import contextlib
import json
import shutil
import subprocess
import time

from _harness import (
    check,
    venv_bin,
)

from gates.plugins import _OK_BAD, _plugin_gate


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
        "pypi/pytest-html" in doc,
        f"exists={passed.exists()} {r.stdout[-200:]}",
    )
    # The plugin's footer link: its bare name is in the native report too, whose
    # embedded run data lists the loaded plugins.
    native = hp / "native.html"
    r = gh.run("-n", "0", "--html", str(native), cwd=hp)
    doc = native.read_text() if native.exists() else ""
    check(
        "html plugin: a command-line --html is rstest's native report, even at -n 0",
        native.exists() and "pypi/pytest-html" not in doc,
        f"exists={native.exists()}",
    )


# The report-plugin gates' suite: a pass, a failure, a skip, spread over workers.
_SUITE = (
    "import pytest\n"
    "def test_ok():\n    assert True\n"
    "def test_bad():\n    assert False\n"
    "@pytest.mark.skip(reason='no')\ndef test_skipped():\n    pass\n"
)
_SUITE_TOTAL = 3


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
import json, sys, threading, uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

lock = threading.Lock()  # appends are not atomic on Windows


class H(BaseHTTPRequestHandler):
    def _do(self):
        n = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(n) if n else b""
        try:
            data = json.loads(body) if body.startswith(b"{") else None
        except ValueError:
            data = None
        with lock, open(sys.argv[2], "a") as f:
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
