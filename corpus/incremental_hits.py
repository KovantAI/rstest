"""How often does `--incremental` skip what it could, after a one-function edit?

For each suite: one green `--cov --cov-context=test` run warms the coverage
index, one `--incremental` run with no edit is the baseline (what always
runs: tests that were not green). Then, per probe, edit one function, run
`--incremental`, read which tests ran (report-json entries without
`"cached": true`), restore the file and the cache, and compare:

  needed   tests whose covered lines include the edited function (from the
           coverage index before the edit; for a test function, the tests
           that ran it, subclasses inheriting it included); none for a
           comment-only edit
  ran      tests executed this run, minus the baseline's always-run set
  excess   ran but not needed: what a finer cache key could still skip
  missed   needed but skipped: a false green, must be 0
  next     with --follow-up: tests the next run (edit kept, nothing new)
           executes, minus the always-run set; ideally 0

Strata (each source probe's `stratum`; --stratify samples them evenly and
reports one row per edit kind and stratum; test probes stay uniform):

  leaf     its body ran in <= 1% of the suite's tests
  mid      between leaf and core
  core     its body ran in >= 10% of the suite's tests
  module   keyed with the module level: its body also ran at import or in
           fixture setup (or the file has no per-function key)

Edit kinds:

  body     a statement added at the top of a source function's body
  comment  a comment line added at the same place (no code change)
  test     a statement added to one test function's body
  rename   a source function's `def` renamed (callers now fail)
  move     a source function (decorators included) moved to the end of its
           class or module, or above its previous sibling when already last
           (not for a function nested in another: no plain reorder there)
  delete   a source function replaced by `pass` (callers now fail)

For rename, move and delete, "needed" is ground truth instead of coverage:
the tests that fail in a full (non-incremental) run of the edited checkout,
in a throwaway cache. A probe that breaks collection (a renamed name imported
elsewhere) fails the incremental run too, so it is counted invalid, not
missed.

Each suite runs with its own cache (`RSTEST_CACHE`), snapshotted after the
warm-up and restored after every probe, so the corpus checkouts' caches are
untouched. pytest-cov is installed into the suite venv for the measurement and
uninstalled after. Edited files are restored even on error.

    python3 corpus/run.py --prepare-only --only click,itsdangerous
    python3 corpus/incremental_hits.py --only click,itsdangerous --probes 10
    python3 corpus/incremental_hits.py --only click \\
        --out corpus/bench-results/<date>-incremental-hits.json
"""

from __future__ import annotations

import argparse
import ast
import json
import random
import shutil
import signal
import statistics
import sys
import tempfile
from pathlib import Path

import tomllib
from run import HERE, REPO, Suite, log, sh

KINDS = ("body", "comment", "rename", "move", "delete", "test")
# Edits judged by a full run of the edited checkout, not by coverage.
TRUTH_KINDS = ("rename", "move", "delete")
SKIP_DIRS = {".git", "venv", ".venv", "node_modules", "build", "dist", ".tox", ".nox"}


def installed(suite, names):
    """Which of `names` are already installed in the suite venv."""
    r = sh(["uv", "pip", "list", "-p", str(suite.venv), "--format", "json"])
    present = {p["name"].lower() for p in json.loads(r.stdout or "[]")}
    return {n for n in names if n in present}


def run_incremental(suite, cache, extra, snap):
    """One rstest run on `suite` with its cache at `cache`; the report."""
    snap.unlink(missing_ok=True)
    env = dict(suite.env(), RSTEST_CACHE=str(cache))
    argv = [
        str(suite.rstest_bin),
        "-n",
        "4",
        "--report-json",
        str(snap),
        "--cov=.",
        "--cov-context=test",
        "--cov-report=",
        *extra,
        *suite.cfg.get("args", []),
    ]
    r = sh(argv, cwd=suite.cwd(), env=env)
    if not snap.exists():
        raise RuntimeError(f"no report (rc={r.returncode}): {(r.stdout or '')[-400:]}")
    # rstest's own account of what it skipped or why it skipped nothing.
    notes = [ln for ln in (r.stderr or "").splitlines() if "incremental" in ln]
    report = json.loads(snap.read_text())
    if report.get("collect_errors"):
        notes.append(f"collect errors: {report['collect_errors']}")
        return None, notes
    return report["tests"], notes


def ran(tests):
    return {t for t, e in tests.items() if not e.get("cached")}


def index_files(cache):
    """The coverage index: file -> {line: [nodeids]}."""
    raw = json.loads((cache / "coverage_index.json").read_text())
    return {
        f: {int(k): set(v) for k, v in d.get("lines", {}).items()} for f, d in raw["files"].items()
    }


def keyed_bodies(cache):
    """File -> first lines of the bodies keyed per function in the coverage
    index; a file without a per-function key is absent."""
    raw = json.loads((cache / "coverage_index.json").read_text())
    return {
        f: {d[0] for d in d_["module"]["defs"].values()}
        for f, d_ in raw["files"].items()
        if d_.get("module")
    }


STRATA = ("leaf", "mid", "core", "module")


def stratum(node, rel, covering, keyed, total):
    """Which kind of function a probe edits: `module` when rstest keys its body
    with the module level (it also ran at import or in fixture setup, or the
    file has no per-function key); else by how many tests ran its body:
    `leaf` <= 1% of the suite, `core` >= 10%, `mid` in between."""
    if node.body[0].lineno not in keyed.get(rel, set()):
        return "module"
    if len(covering) <= total * 0.01:
        return "leaf"
    return "core" if len(covering) >= total * 0.10 else "mid"


def is_test_file(p: Path):
    return p.name.startswith("test_") or p.name.endswith("_test.py") or p.name == "conftest.py"


def functions(root: Path):
    """(file, def node, nested) for every function in the checkout's Python
    files; `nested` when it is defined inside another function."""
    for p in sorted(root.rglob("*.py")):
        if SKIP_DIRS & set(p.relative_to(root).parts):
            continue
        try:
            tree = ast.parse(p.read_text())
        except (SyntaxError, UnicodeDecodeError):
            continue
        lines = p.read_text().splitlines()
        defs = (ast.FunctionDef, ast.AsyncFunctionDef)
        nested = {
            id(inner)
            for fn in ast.walk(tree)
            if isinstance(fn, defs)
            for inner in ast.walk(fn)
            if inner is not fn and isinstance(inner, defs)
        }
        for node in ast.walk(tree):
            if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) and node.body:
                # A body on the header's own line (`def f(): ...`) has no line
                # of its own to insert a probe above.
                first = node.body[0]
                if lines[first.lineno - 1][: first.col_offset].strip():
                    continue
                yield p, node, id(node) in nested


def insert_at(node):
    """1-based line to insert before: the first body statement after a
    docstring, above its decorators when it is a decorated def or class (a
    decorated statement's own line is its `def`, after the decorators)."""
    body = node.body
    first = body[0]
    if (
        len(body) > 1
        and isinstance(first, ast.Expr)
        and isinstance(getattr(first, "value", None), ast.Constant)
        and isinstance(first.value.value, str)
    ):
        first = body[1]
    line = min([first.lineno, *(d.lineno for d in getattr(first, "decorator_list", []))])
    return line, first.col_offset


def pick_probes(root, index, rng, n, keyed=None, total=0, stratify=False):
    """Up to `n` probes per kind: (kind, file, node, needed nodeids). Each
    source function's stratum is set on its node (`rstest_stratum`); with
    `stratify`, source functions are drawn evenly from the strata (round-robin,
    a short stratum gives way to the others) instead of uniformly."""
    keyed = keyed or {}
    src, tests = [], []
    for p, node, nested in functions(root):
        rel = str(p.relative_to(root))
        # Tests whose covered lines fall in this function: for a test function
        # that includes subclasses that inherit it (they run its lines).
        lines = index.get(rel, {})
        head = min([d.lineno for d in node.decorator_list] + [node.lineno])

        def covered(first, last=node.end_lineno, lines=lines):
            return set().union(*(lines.get(ln, set()) for ln in range(first, last + 1)))

        # Probes are picked by any covered line of the def (stable sample);
        # the tests that need to run are the ones that ran its body. A covered
        # header alone means the module was executed (a test re-importing it),
        # except for a docstring-only body, whose call records only the header.
        doc_only = len(node.body) == 1 and ast.get_docstring(node, clean=False) is not None
        covering = covered(head if doc_only else node.body[0].lineno)
        if is_test_file(p):
            if node.name.startswith("test") and covered(node.lineno):
                tests.append((p, node, covering))
            continue
        if covered(node.lineno):
            node.rstest_stratum = stratum(node, rel, covering, keyed, total)
            src.append((p, node, covering, nested))
    if stratify:
        pools = {st: [x for x in src if x[1].rstest_stratum == st] for st in STRATA}
        for pool in pools.values():
            rng.shuffle(pool)
        picked = []
        while len(picked) < n and any(pools.values()):
            for st in STRATA:
                if pools[st] and len(picked) < n:
                    picked.append(pools[st].pop())
    else:
        picked = rng.sample(src, min(n, len(src)))
    probes = []
    for p, node, covering, nested in picked:
        # A function defined inside another moves only within that body, where
        # it can land after the `return` or its use: not a plain reorder.
        kinds = ["body", "comment", *TRUTH_KINDS]
        if nested:
            kinds.remove("move")
        probes += [(k, p, node, covering) for k in kinds]
    for p, node, covering in rng.sample(tests, min(n, len(tests))):
        probes.append(("test", p, node, covering))
    return probes


def _head(node):
    """A statement's first line: its first decorator's, if any."""
    return min([node.lineno, *(d.lineno for d in getattr(node, "decorator_list", []))])


def _enclosing(tree, node):
    """(statement list holding the def, its index there), matched by line and name."""
    for parent in ast.walk(tree):
        for field in ("body", "orelse", "finalbody"):
            body = getattr(parent, field, None)
            if not isinstance(body, list):
                continue
            for i, stmt in enumerate(body):
                if getattr(stmt, "name", None) == node.name and stmt.lineno == node.lineno:
                    return body, i
    raise LookupError(f"{node.name} at line {node.lineno}")


def edit(p, node, kind):
    """Apply the probe's edit; returns the original text."""
    original = p.read_text()
    lines = original.splitlines(keepends=True)
    if lines and not lines[-1].endswith("\n"):
        lines[-1] += "\n"
    head, end, pad = _head(node), node.end_lineno, " " * node.col_offset
    if kind == "rename":
        i = node.lineno - 1
        lines[i] = lines[i].replace(f"def {node.name}", f"def {node.name}_rstest_renamed", 1)
    elif kind == "delete":
        lines[head - 1 : end] = [f"{pad}pass\n"]
    elif kind == "move":
        body, i = _enclosing(ast.parse(original), node)
        block = lines[head - 1 : end]
        if i < len(body) - 1:
            # To the end of the enclosing body.
            target = body[-1].end_lineno
            lines = lines[: head - 1] + lines[end:target] + block + lines[target:]
        elif i > 0:
            # Already last: above the previous sibling.
            prev = _head(body[i - 1])
            lines = lines[: prev - 1] + block + lines[prev - 1 : head - 1] + lines[end:]
        else:
            lines[head - 1 : end] = block  # alone in its block: nothing to move
    else:
        line, col = insert_at(node)
        new = (
            f"{' ' * col}# rstest incremental probe\n"
            if kind == "comment"
            else f"{' ' * col}_rstest_probe = None\n"
        )
        lines.insert(line - 1, new)
    p.write_text("".join(lines))
    return original


def needed_tests(kind, covering):
    if kind == "comment":
        return set()  # a comment changes no behaviour: nothing needs to run
    return covering


def failed(tests):
    """Tests that failed in any phase (or crashed) in a report's `tests`."""
    return {
        t
        for t, e in tests.items()
        if e.get("crashed") or "failed" in (e.get("setup"), e.get("call"), e.get("teardown"))
    }


def measure(suite, probes_per_kind, seed, follow_up=False, kinds=KINDS, stratify=False):
    work = Path(tempfile.mkdtemp(prefix=f"inc-{suite.name}-"))
    cache, snapshot, snap = work / "cache", work / "cache.snapshot", work / "report.json"
    root = suite.cwd()
    log(f"  {suite.name}: warming the coverage index")
    green, _ = run_incremental(suite, cache, [], snap)
    # The green set is recorded only by --incremental runs: this one records
    # it (and runs everything), the next is the no-edit baseline.
    run_incremental(suite, cache, ["--incremental"], snap)
    baseline = ran(run_incremental(suite, cache, ["--incremental"], snap)[0])
    total = len(green)
    log(f"  {suite.name}: {total} tests, {len(baseline)} always run with no edit")
    shutil.copytree(cache, snapshot)
    index = index_files(cache)
    probes = pick_probes(
        root,
        index,
        random.Random(seed),
        probes_per_kind,
        keyed_bodies(cache),
        len(green),
        stratify,
    )
    probes = [pr for pr in probes if pr[0] in kinds]
    rows, invalid = [], {}
    for kind, p, node, covering in probes:
        original = edit(p, node, kind)
        nxt = truth = None
        try:
            tests, notes = run_incremental(suite, cache, ["--incremental"], snap)
            if follow_up and tests is not None:
                # The run after, edit kept: what the first one left skippable.
                nxt = run_incremental(suite, cache, ["--incremental"], snap)[0]
            if kind in TRUTH_KINDS and tests is not None:
                # A full run of the edited checkout, in its own cache: the
                # tests that fail are the ones that had to run.
                truth_cache = work / "truth"
                truth = run_incremental(suite, truth_cache, [], snap)[0]
                shutil.rmtree(truth_cache, ignore_errors=True)
        finally:
            p.write_text(original)
            shutil.rmtree(cache)
            shutil.copytree(snapshot, cache)
        if tests is None or (kind in TRUTH_KINDS and truth is None):
            # The probe broke collection: not a measurement, report and skip it.
            log(f"    {kind:7} {p.relative_to(root)}::{node.name}: INVALID probe, {notes[-1]}")
            st = getattr(node, "rstest_stratum", None)
            label = f"{kind}/{st}" if stratify and st else kind
            invalid[label] = invalid.get(label, 0) + 1
            continue
        executed = ran(tests) - baseline
        if truth is not None:
            needed = failed(truth) - baseline
        else:
            needed = needed_tests(kind, covering) - baseline
        row = {
            "kind": kind,
            "where": f"{p.relative_to(root)}::{node.name}",
            "total": len(tests),
            "needed": len(needed),
            "ran": len(executed),
            "excess": len(executed - needed),
            "missed": sorted(needed - ran(tests)),
            "notes": notes,
            "stratum": getattr(node, "rstest_stratum", None),
        }
        if nxt is not None:
            row["next"] = len(ran(nxt) - baseline)
        rows.append(row)
        log(
            f"    {kind:7} {row['where']}: ran {row['ran']}, needed {row['needed']}, "
            f"excess {row['excess']}"
            + (f", next run {row['next']}" if "next" in row else "")
            + (f", MISSED {len(row['missed'])}" if row["missed"] else "")
        )
        for n in notes:
            log(f"        {n}")
    shutil.rmtree(work)
    return {
        "suite": suite.name,
        "tests": total,
        "always_run": len(baseline),
        "probes": rows,
        "invalid": invalid,
        "stratified": stratify,
    }


def summarize(result):
    out = []
    groups = [(k, None) for k in KINDS]
    if result.get("stratified"):
        groups = [(k, st) for k in KINDS for st in (STRATA if k != "test" else (None,))]
    for kind, st in groups:
        label = f"{kind}/{st}" if st else kind
        rows = [
            r for r in result["probes"] if r["kind"] == kind and (st is None or r["stratum"] == st)
        ]
        bad = result.get("invalid", {}).get(label, 0)
        if not rows:
            if bad:
                out.append(f"| {result['suite']} | {label} | 0 | | | | | {bad} |")
            continue
        t = result["tests"] - result["always_run"]
        ran_share = [r["ran"] / t for r in rows] if t else [0]
        ideal_share = [r["needed"] / t for r in rows] if t else [0]
        nxt = [r["next"] / t for r in rows if "next" in r and t]
        out.append(
            f"| {result['suite']} | {label} | {len(rows)} "
            f"| {statistics.median(ideal_share):.1%} | {statistics.median(ran_share):.1%} "
            f"| {sum(r['excess'] for r in rows) / len(rows):.0f} "
            f"| {sum(len(r['missed']) for r in rows)} | {bad} |"
            + (f" {statistics.median(nxt):.1%} |" if nxt else "")
        )
    return out


def main():
    # SIGTERM (a stopped run) goes through the `finally` blocks, so an edited
    # file and the venv's pytest-cov are restored.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--only", required=True, help="comma-separated corpus suites (prepared)")
    ap.add_argument("--probes", type=int, default=10, help="functions per edit kind (default 10)")
    ap.add_argument("--seed", type=int, default=0)
    ap.add_argument("--out", help="write the per-probe rows as JSON here")
    ap.add_argument("--binary", help="rstest binary (default: target/release/rstest)")
    ap.add_argument(
        "--follow-up",
        action="store_true",
        help="after each probe, run once more with the edit kept (should rerun nothing)",
    )
    ap.add_argument(
        "--stratify",
        action="store_true",
        help="draw source functions evenly from leaf / mid / core / module strata "
        "and report each stratum on its own row (test probes stay uniform)",
    )
    ap.add_argument(
        "--kinds",
        default=",".join(KINDS),
        help=f"comma-separated edit kinds (default: all of {','.join(KINDS)})",
    )
    args = ap.parse_args()
    cfg = tomllib.loads((HERE / "suites.toml").read_text())
    binary = Path(args.binary) if args.binary else REPO / "target" / "release" / "rstest"
    results = []
    for name in args.only.split(","):
        suite = Suite(name, cfg[name], None, binary)
        had = installed(suite, ("pytest-cov", "coverage"))
        log(f"{name}: installing pytest-cov for the measurement")
        suite.pip("pytest-cov")
        try:
            results.append(
                measure(
                    suite,
                    args.probes,
                    args.seed,
                    args.follow_up,
                    args.kinds.split(","),
                    args.stratify,
                )
            )
        finally:
            added = [p for p in ("pytest-cov", "coverage") if p not in had]
            if added:
                sh(["uv", "pip", "uninstall", "-p", str(suite.venv), *added])
    print(
        "\n| suite | edit | probes | must run (median) | ran (median) "
        "| excess tests (mean) | missed | invalid |"
        + (" next run (median) |" if args.follow_up else "")
    )
    print("|---|---|---:|---:|---:|---:|---:|---:|" + ("---:|" if args.follow_up else ""))
    for r in results:
        print("\n".join(summarize(r)))
    print("\nmust run / ran: share of the suite (always-run tests excluded). missed must be 0.")
    if args.out:
        Path(args.out).write_text(json.dumps(results, indent=1) + "\n")


if __name__ == "__main__":
    main()
