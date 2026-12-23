#!/usr/bin/env python3
"""Who uses rstest, from public data only (no telemetry).

    python3 corpus/usage_scan.py pypi     # PyPI downloads: CI share, Python, OS, versions
    python3 corpus/usage_scan.py github   # repos depending on rstest, and their pytest plugins

`pypi` queries the public BigQuery dataset `bigquery-public-data.pypi.file_downloads`
through `bq` (needs `gcloud auth login` and a project). It dry-runs first and
refuses to run above --max-gb (the free tier is 1 TB of scans a month).

`github` runs `gh search code` over pyproject.toml and uv.lock files, keeps the
repos whose file really depends on the `rstest` package (the name also matches
the Rust crate), and lists the top-100 pytest plugins each one declares. It only
sees default branches of repos the `gh` account can read.

Background and the 2026-12-22 results: dev-notes/BACKLOG.md, "Usage data research".
"""

import argparse
import base64
import collections
import json
import re
import subprocess
import sys
from pathlib import Path

TOP100 = Path(__file__).resolve().parent.parent / "docs" / "reference" / "top-100-plugins.md"

SQL = """
SELECT details.ci AS ci,
       REGEXP_EXTRACT(details.python, r'^\\d+\\.\\d+') AS py,
       details.system.name AS os,
       details.installer.name AS installer,
       file.version AS version,
       country_code AS country,
       COUNT(*) AS n
FROM `bigquery-public-data.pypi.file_downloads`
WHERE file.project = 'rstest'
  AND DATE(timestamp) BETWEEN DATE_SUB(CURRENT_DATE(), INTERVAL {days} DAY) AND CURRENT_DATE()
GROUP BY ci, py, os, installer, version, country
"""

# Not people installing rstest: mirrors, browsers, scripted fetches.
MIRRORS = {"bandersnatch", "Browser", "Nexus", "devpi", "requests", "Artifactory", "z3c.pypimirror"}

_DEP = re.compile(r"""["']rstest\s*[<>=!~\[;"']""")
_PIN = re.compile(r"""["']rstest\s*([<>=!~][^"';]*)""")
_LOCK = re.compile(r'^name = "rstest"$', re.M)


def summarize(rows):
    """{total, real, ci, by: {field: [(value, share%), ...]}} from the grouped rows."""
    total = sum(int(r["n"]) for r in rows)
    real = [r for r in rows if r.get("installer") not in MIRRORS]
    n_real = sum(int(r["n"]) for r in real)
    by = {}
    for field in ("ci", "installer", "py", "os", "version", "country"):
        c = collections.Counter()
        for r in rows if field == "installer" else real:
            c[r.get(field) or "?"] += int(r["n"])
        base = total if field == "installer" else n_real
        by[field] = [(k, round(v * 100 / base)) for k, v in c.most_common(8)] if base else []
    ci = sum(int(r["n"]) for r in real if r.get("ci") == "true")
    return {"total": total, "real": n_real, "ci": ci, "by": by}


def scan_file(path, text, plugins):
    """(depends, pins, plugins) for one pyproject.toml or uv.lock text."""
    if path.endswith("uv.lock"):
        return bool(_LOCK.search(text)), [], []
    if not _DEP.search(text):
        return False, [], []
    found = [p for p in plugins if re.search(rf"""["']{re.escape(p)}\s*[<>=!~\[;"']""", text, re.I)]
    return True, sorted(set(_PIN.findall(text))), found


def top100():
    return re.findall(r"^\| \d+ \| ([^ |]+) \|", TOP100.read_text(), re.M)


def sh(*args):
    r = subprocess.run(args, capture_output=True, text=True)
    if r.returncode:
        sys.exit(f"{args[0]} failed: {r.stderr.strip()[-400:]}")
    return r.stdout


def cmd_pypi(a):
    sql = SQL.format(days=a.days)
    dry = sh("bq", "query", "--use_legacy_sql=false", "--dry_run", sql)
    m = re.search(r"(\d+) bytes", dry)
    if not m:
        sys.exit(f"can't read bytes from bq dry run: {dry.strip()[-400:]}")
    gb = int(m.group(1)) / 1e9
    print(f"dry run: {gb:.1f} GB to scan")
    if gb > a.max_gb:
        sys.exit(f"over --max-gb {a.max_gb}; not running")
    rows = json.loads(
        sh("bq", "query", "--use_legacy_sql=false", "--format=json", "--max_rows=1000000", sql)
    )
    s = summarize(rows)
    print(f"{s['total']} downloads in {a.days} days; {s['real']} real installs ({s['ci']} in CI)")
    for field, parts in s["by"].items():
        print(f"  {field}: " + ", ".join(f"{k} {v}%" for k, v in parts))


def cmd_github(a):
    plugins = top100()
    repos = {}
    for query, filename in (("rstest", "pyproject.toml"), ('name = "rstest"', "uv.lock")):
        hits = json.loads(
            sh(
                "gh",
                "search",
                "code",
                query,
                "--filename",
                filename,
                "--limit",
                "100",
                "--json",
                "repository,path",
            )
        )
        for h in hits:
            repo, path = h["repository"]["nameWithOwner"], h["path"]
            blob = json.loads(sh("gh", "api", f"repos/{repo}/contents/{path}"))
            text = base64.b64decode(blob["content"]).decode("utf-8", "replace")
            depends, pins, found = scan_file(path, text, plugins)
            if depends:
                r = repos.setdefault(repo, {"pins": set(), "plugins": set()})
                r["pins"] |= set(pins)
                r["plugins"] |= set(found)
    for repo, r in sorted(repos.items()):
        print(f"{repo}: pins={sorted(r['pins'])} plugins={sorted(r['plugins'])}")
    c = collections.Counter(p for r in repos.values() for p in r["plugins"])
    print(
        f"\n{len(repos)} repos; plugins by repo count: "
        + ", ".join(f"{p} {n}" for p, n in c.most_common())
    )


def main():
    ap = argparse.ArgumentParser(description=(__doc__ or "").split("\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("pypi")
    p.add_argument("--days", type=int, default=30)
    p.add_argument("--max-gb", type=float, default=50)
    p.set_defaults(fn=cmd_pypi)
    sub.add_parser("github").set_defaults(fn=cmd_github)
    a = ap.parse_args()
    a.fn(a)


if __name__ == "__main__":
    main()
