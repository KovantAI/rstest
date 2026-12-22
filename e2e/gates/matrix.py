"""e2e gate sections: --python list (one run per interpreter)."""

import json
import shutil
from pathlib import Path

from _harness import check, make_venv


def gate_python_matrix(g, args, binary):
    print("== python matrix ==")
    # A second venv next to the gate's: a different Python when the launcher
    # differs from the one that built the gate venv, else the same one (the
    # label then gets a clash suffix). One test fails only under venv B.
    venv_b = Path(args.venv + "-matrix").resolve()
    make_venv(venv_b)
    proj = g.tmp / "matrix"
    shutil.rmtree(proj, ignore_errors=True)
    g.write("matrix/pytest.ini", "[pytest]\n")
    g.write(
        "matrix/test_m.py",
        "import sys\n"
        "def test_ok(): pass\n"
        "def test_only_a(): assert not sys.prefix.endswith('-matrix')\n",
    )
    rep = proj / "report.json"
    r = g.run(
        "-n",
        "2",
        "--python",
        f"{g.venv},{venv_b}",
        "--junitxml",
        "junit.xml",
        "--report-json",
        str(rep),
        cwd=proj,
    )
    out = r.stdout
    check(
        "matrix: banner names both interpreters", "python matrix: 2 interpreters" in out, out[:300]
    )
    check("matrix: worst exit wins", r.returncode == 1, f"rc={r.returncode} {r.stderr[-300:]}")
    doc = {"meta": {}, "tests": {}}
    if rep.exists():
        doc = json.loads(rep.read_text(encoding="utf-8"))
    labels = list(doc["meta"].get("interpreters", {}))
    check(
        "matrix: one label per interpreter",
        len(labels) == 2 and labels[0] != labels[1],
        str(labels),
    )
    if len(labels) != 2:
        return
    a, b = labels
    check(
        "matrix: per-interpreter verdicts",
        doc["meta"]["interpreters"][a]["exitstatus"] == 0
        and doc["meta"]["interpreters"][b]["exitstatus"] == 1
        and f"{a} " in out
        and "FAILED (exit 1)" in out,
        out[-400:],
    )
    check(
        "matrix: merged report keys carry the label",
        doc["tests"].get(f"{b}/test_m.py::test_only_a", {}).get("call") == "failed"
        and doc["tests"].get(f"{a}/test_m.py::test_only_a", {}).get("call") == "passed",
        str(list(doc["tests"])),
    )
    check(
        "matrix: one junit per interpreter",
        (proj / f"junit.{a}.xml").exists() and (proj / f"junit.{b}.xml").exists(),
        str(sorted(p.name for p in proj.iterdir())),
    )
    check(
        "matrix: one cache dir per interpreter",
        all((proj / ".rstest_cache" / "matrix" / lbl).is_dir() for lbl in labels),
    )
    r = g.run("--python", "3.10,3.12", "since-green", cwd=proj)
    check(
        "matrix: a subcommand refuses a list",
        r.returncode != 0 and "only applies to a test run" in r.stderr,
        r.stderr[-300:],
    )
    r = g.run("--python", f"{g.venv},{venv_b}", "--output", "json", cwd=proj)
    check(
        "matrix: unmergeable output refused",
        r.returncode != 0 and "with a --python list" in r.stderr,
        r.stderr[-300:],
    )
