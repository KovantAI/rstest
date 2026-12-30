"""e2e gate sections: reporting."""

import itertools
import json
import os
import re
import xml.etree.ElementTree as ET

from _harness import (
    BASIC,
    CRASH,
    DISCO,
    DOCTOR,
    DURATIONS_FIXTURE,
    MAXFAIL,
    SECTIONS,
    SHORT_SUMMARY,
    WARN,
    WINDOWS,
    check,
    parse_ndjson,
)


def gate_output_styles(g, args, binary):
    print("== output styles ==")
    g.write("basic/test_basic.py", BASIC)  # self-contained (also written by gate_basics)
    # --output bar (pytest-sugar-style): per-test lines + inline failures.
    # Non-tty here, so the live footer self-disables; the per-test lines and
    # summary must still appear, and failures must NOT be double-printed.
    r = g.run("basic/test_basic.py", "-n", "2", "--output", "bar", "--color=yes")
    bar_ok = (
        "✓" in r.stdout  # ✓ pass
        and "✗" in r.stdout  # ✗ fail
        and "test_basic.py::test_passes" in r.stdout
        and "AssertionError" in r.stdout  # failure repr shown inline
        and "2 failed" in r.stdout
        and "2 passed" in r.stdout
    )
    # inline only - the batched "--- FAILED ---" block must NOT also print
    no_dup = r.stdout.count("--- FAILED") == 0
    check("output bar: per-test lines + summary, failures once", bar_ok and no_dup, r.stdout[-400:])
    # A value that is not an rstest style goes to pytest (a plugin such as
    # pytest-playwright may own --output); with no such plugin pytest rejects
    # it (exit 4) and rstest names its own styles.
    r = g.run("basic/test_basic.py", "-n", "0", "--output", "nope")
    check(
        "output: non-style value reaches pytest, exit 4 with a style hint",
        r.returncode == 4 and "is not an rstest output style" in r.stderr,
        f"rc={r.returncode} " + r.stderr[-200:],
    )
    # --output github: the normal human log PLUS a ::error workflow command
    # per failing test (GitHub renders them as inline PR annotations).
    r = g.run("basic/test_basic.py", "-n", "2", "--output", "github")
    ann = [ln for ln in r.stdout.splitlines() if ln.startswith("::error ")]
    gh_ok = (
        "2 passed" in r.stdout
        and "2 failed" in r.stdout  # human summary intact
        and len(ann) == 2  # one per failed test (deduped by nodeid)
        and all("file=" in a and "title=" in a and "line=" in a for a in ann)
        # title carries the nodeid; its `::` is percent-escaped (%3A%3A), so
        # match the file path the title embeds instead.
        and all("test_basic.py" in a for a in ann)
    )
    check("output github: human log + ::error per failure", gh_ok, r.stdout[-400:])

    # --output azure: human log PLUS an Azure Pipelines `##vso[task.logissue]`
    # command per failing test (rendered as inline issues on the PR).
    r = g.run("basic/test_basic.py", "-n", "2", "--output", "azure")
    az = [ln for ln in r.stdout.splitlines() if ln.startswith("##vso[task.logissue ")]
    az_ok = (
        "2 passed" in r.stdout
        and "2 failed" in r.stdout  # human summary intact
        and sum("type=error" in ln for ln in az) == 2  # one per failed test
        and all("sourcepath=" in ln for ln in az if "type=error" in ln)
        and any("test_basic.py" in ln for ln in az)
    )
    check("output azure: human log + logissue per failure", az_ok, r.stdout[-400:])

    # --output json: stdout is PURE NDJSON - no banner, every line parses,
    # closed by exactly one sessionfinish envelope. The machine-readable
    # inverse of the bar CI-stability rule: consumers must see no human chrome.
    r = g.run("basic/test_basic.py", "-n", "2", "--output", "json")
    ok, objs = parse_ndjson(r.stdout)
    reports = [o for o in objs if o.get("event") == "testreport"]
    finishes = [o for o in objs if o.get("event") == "sessionfinish"]
    json_ok = (
        ok
        and not r.stdout.startswith("rstest ")  # banner suppressed
        and "✓" not in r.stdout
        and "passed in" not in r.stdout  # no bar/summary chrome
        and reports
        and any(o["when"] == "call" and o["outcome"] == "failed" for o in reports)
        and any("worker" in o for o in reports)  # pool run → gwN tagged
        and len(finishes) == 1
        and finishes[0]["counts"]["failed"] == 2
        and finishes[0]["counts"]["passed"] == 2
        and finishes[0]["exitstatus"] == 1
    )
    check("output json: pure NDJSON + sessionfinish envelope", json_ok, r.stdout[-400:])

    def timeline_ok(reports):
        # Every phase carries start <= stop, and on each worker the phases
        # never overlap (one test at a time) and run setup, call, teardown.
        lanes = {}
        for o in reports:
            if not ("start" in o and o["start"] <= o["stop"]):
                return False, o
            lanes.setdefault(o.get("worker"), []).append(o)
        order = {"setup": 0, "call": 1, "teardown": 2}
        for lane in lanes.values():
            lane.sort(key=lambda o: (o["start"], order[o["when"]]))
            for a, b in itertools.pairwise(lane):
                if b["start"] < a["stop"] - 1e-6:
                    return False, (a, b)
                if a["nodeid"] == b["nodeid"] and order[a["when"]] > order[b["when"]]:
                    return False, (a, b)
        return True, sorted(lanes, key=str)

    ok, why = timeline_ok(reports)
    check("output json: per-worker timeline from start/stop (-n 2)", ok, str(why)[:400])
    r = g.run("basic/test_basic.py", "-n", "0", "--output", "json")
    _, objs = parse_ndjson(r.stdout)
    ok, why = timeline_ok([o for o in objs if o.get("event") == "testreport"])
    check("output json: one-lane timeline from start/stop (-n 0)", ok, str(why)[:400])

    # json + --doctor: the doctor's human report must NOT corrupt the stream.
    r = g.run("basic/test_basic.py", "-n", "2", "--output", "json", "--doctor")
    ok, _ = parse_ndjson(r.stdout)
    check(
        "output json + --doctor: stream stays pure",
        ok and "===" not in r.stdout and "wait-bound" not in r.stdout,
        r.stdout[-300:],
    )

    # --output tap: pure TAP stream - version header, one point per test,
    # failure text as `#` diagnostics, trailing plan matching the count.
    r = g.run("basic/test_basic.py", "-n", "2", "--output", "tap")
    lines = [ln for ln in r.stdout.splitlines() if ln]
    oks = [ln for ln in lines if ln.startswith("ok ")]
    notoks = [ln for ln in lines if ln.startswith("not ok ")]
    tap_ok = (
        lines
        and lines[0] == "TAP version 13"
        and len(oks) == 2
        and len(notoks) == 2
        and lines[-1] == "1..4"
        and any(ln.startswith("# ") for ln in lines)  # failure diagnostics
        and "passed in" not in r.stdout  # no human chrome
    )
    check("output tap: pure stream + trailing plan", tap_ok, r.stdout[-400:])

    # --output teamcity: a service-message group per test; failures carry
    # escaped details. Human summary stays (TeamCity ignores plain lines).
    r = g.run("basic/test_basic.py", "-n", "2", "--output", "teamcity")
    tc = [ln for ln in r.stdout.splitlines() if ln.startswith("##teamcity[")]
    tc_ok = (
        sum("testStarted" in ln for ln in tc) == 4
        and sum("testFinished" in ln for ln in tc) == 4
        and sum("testFailed" in ln for ln in tc) == 2
        and any("|n" in ln for ln in tc if "testFailed" in ln)  # escaping
        and "2 passed" in r.stdout
    )
    check("output teamcity: service messages + summary", tc_ok, r.stdout[-400:])

    # --output gitlab: dots log; each failure folded in a collapsed section.
    r = g.run("basic/test_basic.py", "-n", "2", "--output", "gitlab")
    gl_ok = (
        r.stdout.count("section_start:") == 2
        and r.stdout.count("section_end:") == 2
        and "[collapsed=true]" in r.stdout
        and "2 passed" in r.stdout
    )
    check("output gitlab: failures in collapsed sections", gl_ok, r.stdout[-400:])

    # --output buildkite: each failure under an auto-expanded +++ group.
    r = g.run("basic/test_basic.py", "-n", "2", "--output", "buildkite")
    bk = [ln for ln in r.stdout.splitlines() if ln.startswith("+++ ")]
    check(
        "output buildkite: failures under +++ groups",
        len(bk) == 2 and "2 passed" in r.stdout,
        r.stdout[-400:],
    )


def gate_report_json_contract(g, args, binary):
    print("== report-json contract ==")
    rj = g.tmp / "contract.json"
    g.write("basic/test_basic.py", BASIC)  # self-contained (also written by gate_basics)
    g.write("crash/test_crash.py", CRASH)  # self-contained (also written by gate_crash_handling)
    g.run("basic/test_basic.py", "-n", "2", "--report-json", str(rj))
    doc = json.loads(rj.read_text(encoding="utf-8"))
    check("report-json schema version", doc["meta"].get("schema") == 5, str(doc["meta"])[:200])
    # schema 4: per-test source line (0-based, pytest report.location). BASIC
    # has a leading newline, so `test_passes` def sits on 0-based line 1.
    lines = {k.split("::")[-1]: v.get("lineno") for k, v in doc["tests"].items()}
    check(
        "report-json carries 0-based source lineno",
        lines.get("test_passes") == 1
        and all(isinstance(n, int) and n >= 0 for n in lines.values())
        and lines["test_passes"] < lines["test_fails"] < lines["test_also_passes"],
        str(lines),
    )
    check(
        "report-json envelope counts match outcomes",
        doc["meta"]["counts"]["passed"] == 2
        and doc["meta"]["counts"]["failed"] == 2
        and doc["meta"]["counts"]["errors"] == 0
        and doc["meta"]["workers"] == 2
        and doc["meta"]["duration_seconds"] > 0
        and doc["meta"]["started_at_epoch"] > 1_700_000_000,
        str(doc["meta"])[:300],
    )
    failed = [v for v in doc["tests"].values() if v.get("call") == "failed"]
    check(
        "report-json carries failure text",
        failed and all("longrepr" in v and v["longrepr"] for v in failed),
        str(failed[:1]),
    )
    rj2 = g.tmp / "contract_crash.json"
    g.run("crash", "-n", "2", "--report-json", str(rj2))
    doc2 = json.loads(rj2.read_text(encoding="utf-8"))
    crashed = [k for k, v in doc2["tests"].items() if v.get("crashed")]
    check(
        "report-json marks crash-fabricated outcomes",
        len(crashed) == 1 and "test_killer" in crashed[0],
        str(crashed),
    )


def gate_collect_only_discovery_json(g, args, binary):
    print("== collect-only discovery json ==")
    g.write("disco/test_disco.py", DISCO)
    dj = g.tmp / "disco.json"
    g.run("disco", "--collect-only", "--report-json", str(dj))
    ddoc = json.loads(dj.read_text(encoding="utf-8"))
    byid = {t["nodeid"].split("::")[-1]: t for t in ddoc["tests"]}
    check(
        "discovery: kind + schema + count",
        ddoc["meta"]["kind"] == "discovery"
        and ddoc["meta"]["schema"] == 1
        and ddoc["meta"]["count"] == len(ddoc["tests"]) == 5,
        str(ddoc["meta"]),
    )
    check(
        "discovery: abs file + 0-based lineno in source order",
        all(os.path.isabs(t["file"]) and t["file"].endswith("test_disco.py") for t in ddoc["tests"])
        and all(isinstance(t["lineno"], int) and t["lineno"] >= 0 for t in ddoc["tests"])
        and byid["test_one"]["lineno"] < byid["test_two"]["lineno"] < byid["test_ser"]["lineno"],
        str(byid.get("test_one")),
    )
    check(
        "discovery: all marker names surfaced (sorted, deduped)",
        byid["test_one"]["markers"] == []
        and byid["test_ser"]["markers"] == ["serial"]
        and "test_p[1]" in byid
        and "test_p[2]" in byid
        and byid["test_p[1]"]["markers"] == ["parametrize"],
        str({k: v["markers"] for k, v in byid.items()}),
    )
    # pytest's rootdir can sit above the cwd where rstest's own config
    # discovery would stop (a setup.py-only project run from tests/): `file`
    # must resolve against pytest's rootdir, never cwd + a rootdir-relative path.
    g.write("disco_setup/setup.py", "")
    g.write("disco_setup/tests/test_x.py", "def test_x():\n    pass\n")
    dj2 = g.tmp / "disco_setup.json"
    g.run("--collect-only", "--report-json", str(dj2), cwd=g.tmp / "disco_setup" / "tests")
    ddoc2 = json.loads(dj2.read_text(encoding="utf-8"))
    files = [t["file"] for t in ddoc2["tests"]]
    check(
        "discovery: file resolves against pytest's rootdir, not the cwd",
        len(files) == 1
        and os.path.isfile(files[0])
        and os.path.samefile(ddoc2["meta"]["rootdir"], g.tmp / "disco_setup"),
        f"rootdir={ddoc2['meta']['rootdir']} files={files}",
    )
    g.write(
        "xdistenv/test_env.py",
        "import os\n"
        "def test_env():\n"
        "    assert os.environ['PYTEST_XDIST_WORKER'].startswith('gw')\n"
        "    assert os.environ['PYTEST_XDIST_WORKER_COUNT'] == '2'\n"
        "def test_uid(request):\n"
        "    assert request.config.workerinput['testrun_uid']\n"
        # pytest-randomly reads this master-injected key; rstest derives a
        # single run-level seed from the shared run uid so every worker agrees.
        "def test_randomly_seed(request):\n"
        "    wi = request.config.workerinput\n"
        "    assert wi['randomly_seed'] == (int(wi['testrun_uid'], 16) & 0xFFFFFFFF)\n",
    )
    r = g.run("xdistenv", "-n", "2")
    check("PYTEST_XDIST_WORKER + testrun_uid", "3 passed" in r.stdout, r.stdout[-300:])
    # A conftest that picks a per-worker resource at import (a database name)
    # must see the identity there too, as under xdist, however workers start.
    g.write(
        "xdistimport/conftest.py",
        "import os\n"
        "KEYS = ('WORKER', 'WORKER_COUNT', 'TESTRUNUID')\n"
        "AT_IMPORT = [os.environ.get(f'PYTEST_XDIST_{k}') for k in KEYS]\n"
        "def pytest_configure(config):\n"
        "    config.at_import = AT_IMPORT\n",
    )
    g.write(
        "xdistimport/test_import.py",
        "import os, pytest\n"
        "@pytest.mark.parametrize('i', range(4))\n"
        "def test_import(request, i):\n"
        "    wid = os.environ.get('RSTEST_WORKER_ID')\n"
        "    uid = os.environ['RSTEST_RUN_UID'] if wid else None\n"
        "    count = os.environ.get('RSTEST_WORKER_COUNT')\n"
        "    assert request.config.at_import == [wid, count, uid]\n",
    )
    modes = [
        ("spawn", ("-n", "2")),
        ("lazy", ("-n", "2", "--collect", "lazy")),
        ("-n 0", ("-n", "0")),
    ]
    if not WINDOWS:
        modes.append(("fork-pool", ("-n", "2", "--fork-pool")))
        modes.append(("fork-pool=app", ("-n", "2", "--fork-pool=app")))
    for label, extra in modes:
        r = g.run("xdistimport", *extra)
        check(
            f"PYTEST_XDIST_WORKER while conftest imports ({label})",
            "4 passed" in r.stdout,
            r.stdout[-300:],
        )


def gate_failure_output(g, args, binary):
    print("== failure output ==")
    g.write("sections/test_sections.py", SECTIONS)
    r = g.run("sections", "-n", "2")
    check(
        "captured stdout section",
        "Captured stdout call" in r.stdout and "the database said no" in r.stdout,
    )

    # R23: setup/teardown errors are headed by phase, and the short test
    # summary at -n 2 lists what pytest's own (-n 0) lists for the same -r.
    g.write("shortsum/test_shortsum.py", SHORT_SUMMARY)
    r = g.run("shortsum", "-n", "2", env_extra={"CI": "1"})
    check(
        "errors headed by phase",
        "--- ERROR at teardown of [gw" in r.stdout and "--- ERROR at setup of [gw" in r.stdout,
        r.stdout[-600:],
    )

    def short_summary(out):
        lines = out.splitlines()
        if "short test summary info" not in out:
            return []
        start = next(i for i, ln in enumerate(lines) if "short test summary info" in ln) + 1
        body = []
        for ln in lines[start:]:
            plain = re.sub(r"\x1b\[[0-9;]*m", "", ln)
            if not plain.strip() or plain[0].isdigit() or plain.startswith("="):
                break
            body.append(ln)
        return body

    ci = ({"CI": "1"}, ())
    # Off CI pytest trims each message to the terminal by wcswidth (wide
    # chars), and --color bolds the nodeid's test part.
    tty = ({"COLUMNS": "80"}, ("CI", "BUILD_NUMBER"))
    for args, (extra, drop) in (
        (("-rfE",), ci),
        (("-rA",), ci),
        (("-rfE",), tty),
        (("-rfE", "--color=yes"), tty),
    ):
        ref, got = (
            short_summary(g.run("shortsum", "-n", n, *args, env_extra=extra, env_drop=drop).stdout)
            for n in ("0", "2")
        )
        check(
            f"short test summary at -n 2 matches pytest ({' '.join(args)}"
            f"{'' if extra is ci[0] else ', off CI'})",
            ref and got == ref,
            f"{ref}\n{got}",
        )


def gate_verbose_skip_reasons(g, args, binary):
    # pytest -v prints `SKIPPED (reason)` / `XFAIL (reason)`, trimmed to the
    # terminal at -v and whole at -vv; the parallel -v lines must carry the
    # same reasons (worker prefix and percentage aside).
    print("== verbose skip reasons ==")
    g.write(
        "vskip/test_v.py",
        "import pytest\n"
        "def test_ok(): pass\n"
        "@pytest.mark.skip(reason='no db')\n"
        "def test_skip_mark(): pass\n"
        "def test_skip_call(): pytest.skip('not on this platform')\n"
        "def test_skip_bare(): pytest.skip()\n"
        "@pytest.mark.xfail(reason='upstream bug')\n"
        "def test_xfail(): assert 0\n"
        "@pytest.mark.xfail(reason='maybe fixed')\n"
        "def test_xpass(): pass\n"
        "def test_skip_long():\n"
        "    pytest.skip('a fairly long reason that will certainly not fit in eighty "
        "columns of terminal width once the node id is in front of it')\n",
    )
    line = re.compile(r"^(?:\[gw\d+\] )?(\S+::\S+) (SKIPPED|XFAIL|XPASS)(.*?)\s*\[\s*\d+%\]$")

    # At -vv pytest wraps a long reason over several lines (its percentage
    # on the last); rstest keeps it on one. Join pytest's back up.
    def reasons(out):
        lines = []
        for ln in out.splitlines():
            if (
                lines
                and re.search(r" (SKIPPED|XFAIL|XPASS) \(", lines[-1])
                and not lines[-1].endswith("%]")
            ):
                lines[-1] += " " + ln.strip()
            else:
                lines.append(ln)
        return sorted(m.groups() for m in map(line.match, lines) if m)

    for v in ("-v", "-vv"):
        ref, got = (
            reasons(
                g.run(
                    "vskip",
                    "-n",
                    n,
                    v,
                    env_extra={"COLUMNS": "80"},
                    env_drop=("CI", "BUILD_NUMBER"),
                ).stdout
            )
            for n in ("0", "2")
        )
        check(
            f"{v} skip/xfail reasons at -n 2 match pytest",
            len(ref) == 6 and got == ref,
            f"{ref}\n{got}",
        )


def gate_session_error_output(g, args, binary):
    print("== session error output ==")
    # A warning raised at unconfigure under `filterwarnings = error` escapes the
    # worker's pytest session after pytest printed its summary. Plain pytest
    # dumps that traceback; rstest exited 1 with no word of why (corpus
    # flask/click/jinja2, 2026-11-02).
    g.write(
        "sesserr/conftest.py",
        "import warnings, pytest\n"
        "def pytest_unconfigure(config):\n"
        "    warnings.warn(pytest.PytestWarning('boom at unconfigure'))\n",
    )
    g.write("sesserr/pytest.ini", "[pytest]\nfilterwarnings = error\n")
    g.write("sesserr/test_ok.py", "def test_ok(): pass\n")
    r = g.run("--report-json", "report.json", cwd=g.tmp / "sesserr")
    check(
        "session error: exits 1 and shows the escaped traceback",
        r.returncode == 1
        and "1 passed" in r.stdout
        and "ERROR <session: PytestWarning>" in r.stdout
        and "boom at unconfigure" in r.stdout,
        f"rc={r.returncode} " + r.stdout[-300:] + r.stderr[-200:],
    )
    # CI reads the report, not the terminal: the traceback must ride along.
    doc = json.loads((g.tmp / "sesserr" / "report.json").read_text())
    check(
        "session error: report-json carries the traceback",
        "boom at unconfigure"
        in doc.get("collect_error_reprs", {}).get("<session: PytestWarning>", ""),
        json.dumps(doc.get("collect_error_reprs"))[:200],
    )
    # The pools exit 1 too. The lazy pool took the session error for a
    # mid-run collection error and forced exit 2 (corpus urllib3: leaked
    # sockets GC'd at unconfigure, 2026-12-20).
    for mode in (("-n", "2"), ("-n", "2", "--collect", "lazy")):
        tag = " ".join(mode)
        r = g.run(*mode, cwd=g.tmp / "sesserr", timeout=60)
        check(
            f"session error {tag}: exits 1 and shows the escaped traceback",
            r.returncode == 1
            and "1 passed" in r.stdout
            and "ERROR <session: PytestWarning>" in r.stdout,
            f"rc={r.returncode} " + r.stdout[-300:] + r.stderr[-200:],
        )


def gate_html_report(g, args, binary):
    print("== html report ==")
    hp = g.tmp / "htmlproj"
    g.write(
        "htmlproj/test_h.py",
        "def test_ok(): assert True\n"
        'def test_bad(): assert 1 == 2, "values <differ> & <script>x</script>"\n',
    )
    out = hp / "report.html"
    # -n 2: the case pytest-html can't do (no writer registered on any worker).
    r = g.run("test_h.py", "-n", "2", "--html", str(out), cwd=hp, env_extra={"PYTHONPATH": str(hp)})
    doc = out.read_text() if out.exists() else ""
    check(
        "html: written at -n 2 with a valid document",
        r.returncode == 1 and out.exists() and doc.startswith("<!doctype html>"),
        f"rc={r.returncode} exists={out.exists()}",
    )
    check(
        "html: summary reflects merged counts",
        "1 passed" in doc and "1 failed" in doc,
        doc[:400],
    )
    check(
        "html: failing nodeid + its traceback are present",
        "test_h.py::test_bad" in doc and "AssertionError" in doc,
        "",
    )
    check(
        "html: untrusted traceback markup is escaped, not live",
        "&lt;differ&gt;" in doc
        and "&lt;script&gt;x&lt;/script&gt;" in doc
        and "<script>x</script>" not in doc,
        "escaping breach",
    )
    check(
        "html: self-contained (embedded data, no external asset refs)",
        'id="data"' in doc and "src=" not in doc and 'href="http' not in doc,
        "",
    )
    # Report write failure must surface as a nonzero exit, not a silent green:
    # the run completes, then the post-run report writer errors and that error
    # propagates out of execute() (run.rs write_run_reports `?`). Point --html
    # under a regular file so no parent directory can be created.
    blocker = hp / "not-a-dir"
    blocker.write_text("")
    bad = blocker / "report.html"
    r = g.run("test_h.py", "-n", "2", "--html", str(bad), cwd=hp, env_extra={"PYTHONPATH": str(hp)})
    check(
        "html: unwritable report path fails the run (error propagated, not swallowed)",
        r.returncode != 0 and not bad.exists() and "Error:" in r.stderr,
        f"rc={r.returncode} stderr={r.stderr[-200:]}",
    )


def gate_junitxml(g, args, binary):
    print("== junitxml ==")
    xml_path = g.tmp / "junit.xml"
    g.write("maxfail/test_maxfail.py", MAXFAIL)  # self-contained (also written by gate_x_maxfail)
    g.run("maxfail", "-n", "2", "--junitxml", str(xml_path), timeout=60)
    ts = ET.parse(xml_path).getroot().find("testsuite")
    check(
        "junit counts",
        ts is not None and ts.get("tests") == "9" and ts.get("failures") == "1",
        str(dict(ts.attrib) if ts is not None else None),
    )
    # CI recipes point --junitxml into a fresh directory (test-results/); like
    # pytest, rstest creates it rather than failing the run after the tests.
    nested = g.tmp / "fresh-results" / "junit.xml"
    r = g.run("maxfail", "-n", "2", "--junitxml", str(nested), timeout=60)
    check(
        "junit: missing parent directory is created",
        nested.exists() and r.returncode == 1,  # 1 = the suite's known failure
        f"rc={r.returncode} stderr={r.stderr[-200:]}",
    )


def gate_durations(g, args, binary):
    print("== --durations ==")
    g.write("dur/test_dur.py", DURATIONS_FIXTURE)
    r = g.run("dur", "-n", "2", "--durations=5")
    check("durations block in pool", "slowest 5 durations" in r.stdout, r.stdout[-300:])
    check(
        "durations slow test listed",
        "call" in r.stdout and "test_sleepy" in r.stdout.split("slowest")[-1],
        r.stdout[-300:],
    )
    check("durations hidden note", "durations < 0.005s hidden" in r.stdout, r.stdout[-300:])
    r = g.run("dur", "-n", "0", "--durations=0", "-vv")
    check(
        "durations -n0, 0=all, -vv unhides",
        "slowest durations" in r.stdout and "hidden" not in r.stdout,
        r.stdout[-300:],
    )
    r = g.run("dur", "-n", "2")
    check("no durations block unrequested", "slowest" not in r.stdout, r.stdout[-200:])


def gate_warnings(g, args, binary):
    print("== warnings ==")
    g.write("warn/test_warn.py", WARN)
    r = g.run("warn", "-n", "2")
    check("warnings summary section", "warnings summary" in r.stdout and "UserWarning" in r.stdout)
    # pytest's noun: "1 warning", "2 warnings".
    check("warnings in counts", "1 warning in" in r.stdout, r.stdout[-120:])


def gate_doctor(g, args, binary):
    print("== doctor ==")
    g.write("doc/test_doc.py", DOCTOR)
    r = g.run("doc", "-n", "2", "--doctor")
    check("doctor renders", "rstest doctor" in r.stdout and "SLOWEST FILES" in r.stdout)
    check("doctor wait-bound", "WAIT-BOUND" in r.stdout, r.stdout[-400:])
    dj = g.tmp / "doctor.json"
    g.run("doc", "-n", "2", "--doctor-json", str(dj))
    d = json.loads(dj.read_text(encoding="utf-8"))
    check(
        "doctor json schema",
        d.get("schema") == 4
        and "startup_seconds" in d
        and d.get("wait_bound")
        and any("test_sleepy" in t["nodeid"] for t in d["wait_bound"]["tests"]),
        str(d)[:200],
    )
    # schema 4: fixtures[].name is `baseid::argname` (was the bare argname)
    # and each row carries teardown_seconds.
    g.write(
        "docfx/conftest.py",
        "import time, pytest\n@pytest.fixture\ndef db():\n    yield 1\n    time.sleep(0.3)\n",
    )
    g.write("docfx/test_fx.py", "def test_a(db):\n    pass\n")
    fj = g.tmp / "doctor_fx.json"
    r = g.run("docfx", "-n", "2", "--doctor-json", str(fj))
    rows = json.loads(fj.read_text(encoding="utf-8"))["fixtures"] if fj.exists() else []
    db = next((f for f in rows if f["name"] == "docfx::db"), None)
    check(
        "doctor json schema 4 fixture rows",
        db is not None and db.get("teardown_seconds", 0) >= 0.3,
        str(rows)[:300] if rows else r.stderr[-300:],
    )
    dm = g.tmp / "doctor.md"
    summ = g.tmp / "summary.md"
    g.run(
        "doc",
        "-n",
        "2",
        "--doctor-md",
        str(dm),
        env_extra={"GITHUB_STEP_SUMMARY": str(summ)},
    )
    md = dm.read_text(encoding="utf-8")
    check(
        "doctor markdown",
        md.startswith("## rstest doctor")
        and "**Wait-bound:**" in md
        and "### Slowest files" in md
        and "test_sleepy" in md,
        md[:300],
    )
    check(
        "doctor auto-appends job summary",
        summ.exists() and "## rstest doctor" in summ.read_text(encoding="utf-8"),
    )

    # Coverage waste: two tests hit the same product line; one is slow and adds
    # no unique coverage, so with a warm per-test index --doctor flags it as a
    # delete/merge candidate. The fast, equally-redundant test is below the
    # duration floor and must NOT appear.
    g.write("cw/mod.py", "def f(x):\n    return x + 1\n")
    g.write(
        "cw/test_cw.py",
        "import time\n"
        "from mod import f\n"
        "def test_thorough():\n"
        "    assert f(1) == 2\n"
        "def test_redundant_slow():\n"
        "    time.sleep(0.9)\n"
        "    assert f(1) == 2\n",
    )
    cov = ["--cov=.", "--cov-context=test", "--cov-report="]
    g.run("cw", *cov)  # warm the per-test coverage index
    cwj = g.tmp / "cw.json"
    r = g.run("cw", *cov, "--doctor", "--doctor-json", str(cwj))
    check(
        "doctor coverage-waste flags the redundant slow test",
        "COVERAGE WASTE" in r.stdout and "test_redundant_slow" in r.stdout,
        r.stdout[-600:],
    )
    d = json.loads(cwj.read_text(encoding="utf-8"))
    cwd = d.get("coverage_waste") or {}
    nodeids = [t["nodeid"] for t in cwd.get("tests", [])]
    check(
        "doctor json coverage_waste",
        cwd.get("redundant_tests", 0) >= 1
        and any("test_redundant_slow" in n for n in nodeids)
        and not any("test_thorough" in n for n in nodeids),
        str(d.get("coverage_waste"))[:300],
    )

    # Without coverage in the doctor run itself, the index left by the runs
    # above may be stale, so the section must be omitted rather than trusted.
    r = g.run("cw", "--doctor")
    check(
        "doctor coverage-waste ignores an index from an earlier run",
        "COVERAGE WASTE" not in r.stdout and "DOCTOR" in r.stdout.upper(),
        r.stdout[-400:],
    )

    # --doctor-fail-on: turn the doctor signal into a CI gate. The DOCTOR
    # suite is ~all wait (test_sleepy), so wait_pct is high.
    r = g.run("doc", "-n", "2", "--doctor-fail-on", "wait_pct>50")
    check(
        "doctor-fail-on: breach fails the run (exit 1)",
        # Failure block goes to STDERR so --output json/tap stay pure.
        r.returncode == 1 and "doctor gate failures" in r.stderr and "wait_pct" in r.stderr,
        f"rc={r.returncode} " + r.stderr[-300:],
    )
    # A gate breach under --output json must NOT corrupt the pure NDJSON stream:
    # the failure block is stderr-only.
    r = g.run("doc", "-n", "2", "--output", "json", "--doctor-fail-on", "wait_pct>1")
    ok, _objs = parse_ndjson(r.stdout)
    check(
        "doctor-fail-on: breach keeps --output json pure (stderr only)",
        r.returncode == 1
        and ok
        and "doctor gate failures" not in r.stdout
        and "doctor gate failures" in r.stderr,
        f"rc={r.returncode} ndjson_ok={ok} " + r.stdout[-200:],
    )
    # A threshold the run clears: gate passes, exit stays 0.
    r = g.run("doc", "-n", "2", "--doctor-fail-on", "wall_seconds>1000")
    check(
        "doctor-fail-on: within threshold passes (exit 0)",
        r.returncode == 0 and "condition(s) passed" in r.stderr,
        f"rc={r.returncode} " + r.stderr[-200:],
    )
    # A metric whose section didn't apply to this run (single-worker has no
    # parallel efficiency) is skipped, never failed.
    r = g.run("doc", "-n", "0", "--doctor-fail-on", "parallel_efficiency<1")
    check(
        "doctor-fail-on: absent metric skipped, not failed",
        r.returncode == 0 and "not measured" in r.stderr,
        f"rc={r.returncode} " + r.stderr[-200:],
    )
    # A typo'd metric aborts up front (before the run) rather than silently
    # never firing - the exact dead-gate bug this feature exists to kill.
    r = g.run("doc", "-n", "2", "--doctor-fail-on", "bogus<1")
    check(
        "doctor-fail-on: bad metric aborts loudly",
        r.returncode != 0 and "unknown metric" in r.stderr,
        f"rc={r.returncode} " + r.stderr[-200:],
    )


def gate_resource_leak_detection(g, args, binary):
    print("== resource leak detection ==")
    lp = g.tmp / "leakproj"
    # fds are listed via /proc/self/fd or /dev/fd; Windows tracks threads only.
    fds = not WINDOWS
    # test_a is the warm-up (first test, first-touch imports skipped); the
    # leakers come after so their deltas are attributed.
    g.write(
        "leakproj/test_leaks.py",
        "import threading\n"
        "def test_a_warmup(): assert True\n"
        "def test_b_clean(): assert True\n"
        "def test_c_thread_leak():\n"
        "    threading.Thread(target=lambda: __import__('time').sleep(30), daemon=True).start()\n"
        "    assert True\n"
        "def test_d_fd_leak():\n"
        "    test_d_fd_leak.f = open(__import__('os').devnull)  # never closed\n"
        "    assert True\n",
    )
    # -n 1 keeps collection order deterministic so the warm-up is test_a.
    r = g.run("test_leaks.py", "-n", "1", "--doctor", cwd=lp, env_extra={"PYTHONPATH": str(lp)})
    check(
        "leak: --doctor names the thread + fd leakers",
        "RESOURCE LEAKS" in r.stdout
        and "test_c_thread_leak" in r.stdout
        and ("test_d_fd_leak" in r.stdout) == fds,
        r.stdout[-400:],
    )
    leak_rj = lp / "leaks.json"
    r = g.run(
        "test_leaks.py",
        "-n",
        "1",
        "--fail-on-leak",
        "--report-json",
        str(leak_rj),
        cwd=lp,
        env_extra={"PYTHONPATH": str(lp)},
    )
    check(
        "leak: --fail-on-leak fails the run (exit 1)",
        r.returncode == 1 and "leaked threads/fds" in r.stderr,
        f"rc={r.returncode} " + r.stderr[-300:],
    )
    tests = json.loads(leak_rj.read_text())["tests"]
    by = {k.split("::")[-1]: v for k, v in tests.items()}
    check(
        "leak: report-json puts `leaked` on the leakers only",
        by["test_c_thread_leak"].get("leaked", {}).get("threads", 0) >= 1
        and ("leaked" in by["test_d_fd_leak"]) == fds
        and "leaked" not in by["test_b_clean"],
        json.dumps(tests)[:600],
    )
    # A clean suite: no leaks, exit 0.
    g.write(
        "leakproj/test_ok.py",
        "def test_a(): assert True\ndef test_b(): assert True\ndef test_c(): assert True\n",
    )
    r = g.run("test_ok.py", "-n", "1", "--fail-on-leak", cwd=lp, env_extra={"PYTHONPATH": str(lp)})
    check(
        "leak: clean suite passes the gate (exit 0, warm-up caveat noted)",
        r.returncode == 0 and "no thread/fd leaks" in r.stderr and "warm-up" in r.stderr,
        f"rc={r.returncode} " + r.stderr[-200:],
    )
    # Warm-up skip: the FIRST test each worker runs is not leak-checked, so a
    # test that leaks but happens to run first is not flagged (first-touch
    # imports aren't a per-test leak). test_a leaks + runs first under -n 1.
    g.write(
        "leakproj/test_warmup.py",
        "import threading\n"
        "def test_a_leaks_but_is_warmup():\n"
        "    threading.Thread(target=lambda: __import__('time').sleep(30), daemon=True).start()\n"
        "    assert True\n"
        "def test_b_clean(): assert True\n",
    )
    r = g.run(
        "test_warmup.py", "-n", "1", "--fail-on-leak", cwd=lp, env_extra={"PYTHONPATH": str(lp)}
    )
    check(
        "leak: first test is an unchecked warm-up (its leak not flagged)",
        r.returncode == 0 and "no thread/fd leaks" in r.stderr,
        f"rc={r.returncode} " + r.stderr[-200:],
    )
    # An xfailed test that leaks (raised before its cleanup) is an expected
    # leak: listed as xleaked, not gated. An xpassed leaker still gates.
    g.write(
        "leakproj/test_xfail_leak.py",
        "import threading, pytest\n"
        "def test_a_warmup(): assert True\n"
        "@pytest.mark.xfail(reason='bug 12')\n"
        "def test_b_xfail_leaks():\n"
        "    threading.Thread(target=lambda: __import__('time').sleep(30), daemon=True).start()\n"
        "    assert False\n",
    )
    r = g.run(
        "test_xfail_leak.py",
        "-n",
        "1",
        "--fail-on-leak",
        "--report-json",
        str(leak_rj),
        cwd=lp,
        env_extra={"PYTHONPATH": str(lp)},
    )
    check(
        "leak: an xfailed test's leak is xleaked, not gated (exit 0)",
        r.returncode == 0
        and "1 expected leak(s) not gated" in r.stderr
        and "test_b_xfail_leaks  (xleaked, xfail: bug 12)" in r.stderr
        and "no unexpected thread/fd leaks" in r.stderr,
        f"rc={r.returncode} " + r.stderr[-400:],
    )
    entry = json.loads(leak_rj.read_text())["tests"]["test_xfail_leak.py::test_b_xfail_leaks"]
    check(
        "leak: report-json marks an expected leak `allowed`",
        entry.get("leaked", {}).get("allowed") == "xfail: bug 12",
        json.dumps(entry)[:300],
    )
    g.write(
        "leakproj/test_xpass_leak.py",
        "import threading, pytest\n"
        "def test_a_warmup(): assert True\n"
        "@pytest.mark.xfail(reason='bug 12')\n"
        "def test_b_xpass_leaks():\n"
        "    threading.Thread(target=lambda: __import__('time').sleep(30), daemon=True).start()\n",
    )
    r = g.run(
        "test_xpass_leak.py", "-n", "1", "--fail-on-leak", cwd=lp, env_extra={"PYTHONPATH": str(lp)}
    )
    check(
        "leak: an xpassed test's leak still fails the gate (exit 1)",
        r.returncode == 1 and "leaked threads/fds" in r.stderr and "xleaked" not in r.stderr,
        f"rc={r.returncode} " + r.stderr[-400:],
    )
    # @pytest.mark.xleak: a covered leak is xleaked, not gated; one past the
    # marker's cap still gates; a marked test that leaks nothing is stale.
    leak_thread = (
        "    threading.Thread(target=lambda: __import__('time').sleep(30), daemon=True).start()\n"
    )
    g.write(
        "leakproj/test_xleak.py",
        "import threading, pytest\n"
        "def test_a_warmup(): assert True\n"
        "@pytest.mark.xleak(reason='tqdm monitor', threads=1)\n"
        "def test_b_covered():\n" + leak_thread,
    )
    r = g.run(
        "test_xleak.py",
        "-n",
        "1",
        "--fail-on-leak",
        "--strict-markers",
        cwd=lp,
        env_extra={"PYTHONPATH": str(lp)},
    )
    check(
        "leak: an xleak-marked leak is xleaked, not gated (exit 0)",
        r.returncode == 0
        and "test_b_covered  (xleaked, xleak: tqdm monitor)" in r.stderr
        and "no unexpected thread/fd leaks" in r.stderr,
        f"rc={r.returncode} " + r.stderr[-400:],
    )
    g.write(
        "leakproj/test_xleak_over.py",
        "import threading, pytest\n"
        "def test_a_warmup(): assert True\n"
        "@pytest.mark.xleak(threads=1)\n"
        "def test_b_over_cap():\n" + leak_thread + leak_thread,
    )
    r = g.run(
        "test_xleak_over.py", "-n", "1", "--fail-on-leak", cwd=lp, env_extra={"PYTHONPATH": str(lp)}
    )
    check(
        "leak: a leak past the xleak cap still fails the gate (exit 1)",
        r.returncode == 1 and "leaked threads/fds" in r.stderr and "xleaked" not in r.stderr,
        f"rc={r.returncode} " + r.stderr[-400:],
    )
    stale_src = (
        "import pytest\n"
        "def test_a_warmup(): assert True\n"
        "@pytest.mark.xleak(reason='fixed upstream')\n"
        "def test_b_stale(): assert True\n"
    )
    g.write("leakproj/test_xleak_stale.py", stale_src)
    r = g.run(
        "test_xleak_stale.py",
        "-n",
        "1",
        "--fail-on-leak",
        cwd=lp,
        env_extra={"PYTHONPATH": str(lp)},
    )
    # Without fd tracking, "leaked nothing" is unprovable: never stale.
    check(
        "leak: a stale xleak marker warns (exit 0)",
        r.returncode == 0
        and ("1 test(s) marked xleak leaked nothing" in r.stderr) == fds
        and ("test_b_stale" in r.stderr) == fds,
        f"rc={r.returncode} " + r.stderr[-400:],
    )
    g.write("leakstrict/pyproject.toml", "[tool.rstest]\nxleak-strict = true\n")
    g.write("leakstrict/test_xleak_stale.py", stale_src)
    r = g.run("test_xleak_stale.py", "-n", "1", "--fail-on-leak", cwd=g.tmp / "leakstrict")
    check(
        "leak: a stale xleak marker fails under xleak-strict (exit 1)",
        r.returncode == int(fds) and ("(xleak-strict)" in r.stderr) == fds,
        f"rc={r.returncode} " + r.stderr[-400:],
    )
    # xleak patterns: --xleak and [tool.rstest] xleak mark matching nodeids'
    # leaks as expected; the unmatched leaker still gates.
    r = g.run(
        "test_leaks.py",
        "-n",
        "1",
        "--fail-on-leak",
        "--xleak",
        "test_leaks.py::test_c_*",
        cwd=lp,
        env_extra={"PYTHONPATH": str(lp)},
    )
    check(
        "leak: --xleak expects a matching leak, others still gate (exit 1)",
        r.returncode == int(fds)
        and "test_c_thread_leak  (xleaked, xleak pattern: test_leaks.py::test_c_*)" in r.stderr
        and ("1 test(s)/fixture(s) leaked" in r.stderr) == fds,
        f"rc={r.returncode} " + r.stderr[-400:],
    )
    g.write("leakpat/pyproject.toml", '[tool.rstest]\nxleak = ["test_other.py::*", "*_leak"]\n')
    g.write("leakpat/test_leaks.py", (lp / "test_leaks.py").read_text())
    r = g.run("test_leaks.py", "-n", "1", "--fail-on-leak", cwd=g.tmp / "leakpat")
    check(
        "leak: [tool.rstest] xleak patterns expect every leak (exit 0)",
        r.returncode == 0
        and f"{1 + fds} expected leak(s) not gated" in r.stderr
        and "xleak pattern: *_leak" in r.stderr,
        f"rc={r.returncode} " + r.stderr[-400:],
    )
    # The marker is registered without leak checking too (--strict-markers).
    r = g.run(
        "test_xleak.py", "-n", "1", "--strict-markers", cwd=lp, env_extra={"PYTHONPATH": str(lp)}
    )
    check(
        "leak: --strict-markers accepts xleak without --fail-on-leak",
        r.returncode == 0,
        f"rc={r.returncode} " + (r.stdout + r.stderr)[-400:],
    )
    # `[tool.rstest] fail-on-leak = true` gates without the flag.
    g.write("leakcfg/pyproject.toml", "[tool.rstest]\nfail-on-leak = true\n")
    g.write("leakcfg/test_leaks.py", (lp / "test_leaks.py").read_text())
    r = g.run("test_leaks.py", "-n", "1", cwd=g.tmp / "leakcfg")
    check(
        "leak: [tool.rstest] fail-on-leak = true fails the run (exit 1)",
        r.returncode == 1 and "leaked threads/fds" in r.stderr,
        f"rc={r.returncode} " + r.stderr[-300:],
    )
    # --doctor + --fail-on-leak together: the RESOURCE LEAKS table is rendered
    # once (by doctor), not repeated by the gate; gate still fails the run.
    r = g.run(
        "test_leaks.py",
        "-n",
        "1",
        "--doctor",
        "--fail-on-leak",
        cwd=lp,
        env_extra={"PYTHONPATH": str(lp)},
    )
    check(
        "leak: --doctor + --fail-on-leak fails once, no double table",
        r.returncode == 1
        and "leaked threads/fds" in r.stderr
        and (r.stdout + r.stderr).count("test_c_thread_leak") == 1,
        f"rc={r.returncode} " + (r.stdout + r.stderr)[-400:],
    )
    # Passthrough (-s): no instrumentation, so --fail-on-leak is ignored with a
    # warning rather than passing silently (exit reflects the tests, not a gate).
    r = g.run("test_leaks.py", "-s", "--fail-on-leak", cwd=lp, env_extra={"PYTHONPATH": str(lp)})
    check(
        "leak: --fail-on-leak ignored (with warning) in passthrough mode",
        "has no effect in passthrough mode" in r.stderr and "leaked threads/fds" not in r.stderr,
        f"rc={r.returncode} " + r.stderr[-300:],
    )
    # R16: a module fixture that never stops its thread leaks past every
    # module's end; the gate names the fixture, not a test. Its well-behaved
    # sibling (joined in teardown) is clean.
    fp = g.tmp / "fixleak"
    g.write(
        "fixleak/conftest.py",
        "import threading, pytest\n"
        "_never = threading.Event()\n"
        "@pytest.fixture(scope='module')\n"
        "def server():\n"
        "    t = threading.Thread(target=_never.wait, daemon=True); t.start()\n"
        "    yield t\n"
        "@pytest.fixture(scope='module')\n"
        "def good():\n"
        "    ev = threading.Event()\n"
        "    t = threading.Thread(target=ev.wait, daemon=True); t.start()\n"
        "    yield t\n"
        "    ev.set(); t.join()\n",
    )
    for m in "abc":
        g.write(f"fixleak/test_{m}.py", "def test_x(server, good): pass\n")
    for mode in (("-n", "0"), ("-n", "2")):
        r = g.run(*mode, "-p", "no:randomly", "--fail-on-leak", cwd=fp)
        check(
            f"leak: a module fixture leaking past its scope fails the gate ({' '.join(mode)})",
            r.returncode == 1 and "[module fixture] server" in r.stderr and "good" not in r.stderr,
            f"rc={r.returncode} " + r.stderr[-300:],
        )


def gate_fixture_times(g, args, binary):
    """Every run records each fixture's setup and teardown time in the run
    history; `rstest explain` shows the fixtures a test declares with their
    medians, and `rstest report` lists the slowest fixtures."""
    print("== fixture times in the history ==")
    sp = g.tmp / "fxtimes"
    g.write(
        "fxtimes/tests/conftest.py",
        "import time, pytest\n"
        "@pytest.fixture(scope='module')\n"
        "def db():\n"
        "    time.sleep(0.05)\n"
        "    yield 1\n"
        "    time.sleep(0.1)\n",
    )
    g.write(
        "fxtimes/tests/test_a.py",
        "def test_a(db, tmp_path):\n    assert db == 1\n",
    )
    g.write("fxtimes/tests/test_b.py", "def test_b(db):\n    assert db == 1\n")
    for _ in range(3):
        r = g.run("tests", "-n", "2", cwd=sp)
    check(
        "fixture times: the runs pass",
        r.returncode == 0 and "2 passed" in r.stdout,
        f"rc={r.returncode} {r.stdout[-300:]} {r.stderr[-300:]}",
    )
    r = g.run("explain", "tests/test_a.py::test_a", "--json", cwd=sp)
    doc = json.loads(r.stdout or "{}")
    fx = {f["fixture"]: f for f in doc.get("fixtures", [])}
    db = fx.get("tests::db", {})
    check(
        "fixture times: explain lists the declared fixtures with setup and teardown medians",
        db.get("scope") == "module"
        and db.get("runs") == 3
        and (db.get("setup_median") or 0) >= 0.04
        and (db.get("teardown_median") or 0) >= 0.09
        and "tmp_path" in fx,
        r.stdout[-600:],
    )
    page = g.tmp / "fxtimes_report.html"
    r = g.run("report", "--out", str(page), cwd=sp)
    html = page.read_text(encoding="utf-8") if page.exists() else ""
    slow = html[html.find("<h2>Slowest fixtures</h2>") :]
    check(
        "fixture times: report lists the slowest fixtures",
        r.returncode == 0 and "<h2>Slowest fixtures</h2>" in html and "tests::db" in slow,
        f"rc={r.returncode} {r.stdout[-300:]} {r.stderr[-300:]}",
    )


def gate_run_cost(g, args, binary):
    """Every run records its wall, workers, cores and per-worker busy time in
    the run history; `rstest report --cost` groups the runs by runner size."""
    print("== run cost in the history ==")
    sp = g.tmp / "runcost"
    for i in range(4):
        g.write(
            f"runcost/tests/test_{i}.py",
            f"import time\ndef test_{i}():\n    time.sleep(0.1)\n",
        )
    for _ in range(2):
        r = g.run("tests", "-n", "2", cwd=sp)
    check(
        "run cost: the runs pass",
        r.returncode == 0 and "4 passed" in r.stdout,
        f"rc={r.returncode} {r.stdout[-300:]} {r.stderr[-300:]}",
    )
    r = g.run("report", "--cost", "--json", cwd=sp)
    doc = json.loads(r.stdout or "{}")
    groups = doc.get("groups", [])
    grp = groups[0] if groups else {}
    # available_parallelism follows cgroup quotas; cpu_count is the ceiling.
    check(
        "run cost: report --cost --json shows one -n 2 group on this host",
        r.returncode == 0
        and doc.get("meta", {}).get("kind") == "cost"
        and len(groups) == 1
        and grp.get("workers") == 2
        and grp.get("runs") == 2
        and 1 <= grp.get("cores", 0) <= (os.cpu_count() or 1)
        and grp.get("wall_seconds", 0) >= 0.2
        and grp.get("busy_seconds", 0) >= 0.4,
        r.stdout[-800:] + r.stderr[-300:],
    )
    r = g.run("report", "--cost", cwd=sp)
    check(
        "run cost: report --cost prints the group",
        r.returncode == 0 and "cores, -n 2: 2 run(s)" in r.stdout,
        r.stdout[-600:] + r.stderr[-300:],
    )
