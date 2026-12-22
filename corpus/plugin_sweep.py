#!/usr/bin/env python3
"""Run `rstest plugin-check` over the plugin repos in corpus/plugins.toml.

Each plugin is prepared like a corpus suite (corpus/run.py's Suite: pinned
clone, venv, its test extras, pytest pinned to the vendored version, the
rstest wheel, editable checkout verified), then `rstest plugin-check` runs in
its checkout. The pinned pytest matters: plugin-check's baseline leg uses the
venv's pytest, so a newer one would show up as version-skew diffs.

    python3 corpus/plugin_sweep.py                  # prepare + execute
    python3 corpus/plugin_sweep.py --only pytest-datadir,pytest-race
    python3 corpus/plugin_sweep.py --execute-only   # offline rerun

Writes corpus/plugin-sweep.json ({plugin: plugin-check JSON, or an error})
and prints the rows, ready to compare with docs/reference/top-100-plugins.md.
"""

import argparse
import glob
import json
import os
import sys
from pathlib import Path

import tomllib
from run import REPO, WORK, Suite, _private_tmp, _wipe, log, sh

HERE = Path(__file__).resolve().parent
PLUGINS = HERE / "plugins.toml"
LOCK = HERE / "plugins.lock.json"
OUT = HERE / "plugin-sweep.json"


class Plugin(Suite):
    """A Suite living under corpus/work/plugins/, apart from the corpus suites."""

    def __init__(self, name, cfg, wheel, rstest_bin):
        super().__init__(name, cfg, wheel, rstest_bin)
        self.dir = WORK / "plugins" / name
        self.src = self.dir / "src"
        self.venv = self.dir / "venv"

    def plugin_check(self):
        """plugin-check's JSON document, or {"error": ...} when it gave no verdict."""
        self.own_rootdir()
        out = self.dir / "plugin-check.json"
        out.unlink(missing_ok=True)
        env = self.env()
        cache = self.dir / "rstest_cache"
        _wipe(cache)
        env["RSTEST_CACHE"] = str(cache)
        argv = [self.rstest_bin, "plugin-check", "--plugin-check-json", str(out)]
        with _private_tmp(env):
            r = sh([*argv, *self.target_args()], cwd=self.cwd(), env=env)
        (self.dir / "plugin-check.log").write_text((r.stdout or "") + (r.stderr or ""))
        if not out.exists():
            return {"error": f"no verdict (exit {r.returncode}): {(r.stderr or '')[-400:]}"}
        return json.loads(out.read_text())


def row_of(name, doc):
    """The table row for one plugin: plugin-check's own row, or an error row."""
    if "row" in doc:
        return doc["row"]
    reason = " ".join(doc.get("error", "?").split())[:160].replace("|", "\\|")
    return f"| \u2013 | {name} | \u2013 | ⛔ no verdict | i | {reason} |"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--only", help="comma-separated plugin names")
    ap.add_argument("--wheel", default=None, help="rstest wheel (default: newest in target/wheels)")
    ap.add_argument("--rstest", default=str(REPO / "target" / "release" / "rstest"))
    ap.add_argument("--execute-only", action="store_true", help="offline (assumes prepared)")
    args = ap.parse_args()

    wheel = args.wheel or max(
        glob.glob(str(REPO / "target" / "wheels" / "rstest-*.whl")), key=os.path.getmtime
    )
    cfg = tomllib.loads(PLUGINS.read_text())
    if args.only:
        keep = set(args.only.split(","))
        cfg = {k: v for k, v in cfg.items() if k in keep}
    lock = json.loads(LOCK.read_text()) if LOCK.exists() else {}
    try:
        results = json.loads(OUT.read_text())
    except (FileNotFoundError, json.JSONDecodeError):
        results = {}

    for i, (name, c) in enumerate(cfg.items(), 1):
        p = Plugin(name, c, wheel, args.rstest)
        log(f"[{i}/{len(cfg)}] {name}")
        try:
            if not args.execute_only:
                if sha := p.fetch(lock):
                    lock[name] = sha
                    LOCK.write_text(json.dumps(lock, indent=1, sort_keys=True))
                p.install()
            doc = p.plugin_check()
        except Exception as e:  # a broken plugin records its error; the sweep goes on
            doc = {"error": str(e)[:600]}
        doc["commit"] = lock.get(name, "?")[:12]
        results[name] = doc
        OUT.write_text(json.dumps(results, indent=1, sort_keys=True))
        log(f"  {name}: {doc.get('verdict', 'no verdict')}")

    print("\n| # | Plugin | ~Downloads | Verdict | V | Note |\n|---|---|---|---|---|---|")
    for name in cfg:
        print(row_of(name, results[name]))
    verdicts = [results[n].get("verdict") for n in cfg]
    log(f"=== {sum(v is not None for v in verdicts)}/{len(cfg)} with a verdict ===")


if __name__ == "__main__":
    sys.exit(main())
