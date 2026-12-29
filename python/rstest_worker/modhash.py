"""Module-level hashes for `--incremental`'s import-closure guard.

A test is skipped only while every module its test file imports is unchanged,
because a module's import-time code (a constant, a registry) runs under no
test's coverage. Hashing those modules whole made any function-body edit in a
package whose `__init__` imports its submodules re-run the whole suite. A
module-level hash leaves out the bodies of functions, which do not run at
import, so it only moves when import-time behaviour can.

Kept in the hash: everything outside function bodies (module and class
statements, decorators, def headers with their defaults and annotations), and
the whole body of any function that ran outside a test's own call phase (at
import, or in a fixture's setup or teardown, which several tests may share).
Those are named by qualified name (`Class.method`, `#1`, `#2`... for repeats
of one name) so a later check keeps the same bodies even when lines move.

Reads a JSON request on stdin and writes the answer on stdout:

    {"root": "<dir>", "files": {"<rel>": {"lines": [<shared lines>]}
                                        | {"keep": ["<qualname>", ...]}}}
    -> {"<rel>": {"hash": "<sha256>", "keep": ["<qualname>", ...],
                  "defs": {"<qualname>": [<first>, <last>, "<sha256>"], ...}}}

`lines` (when recording) picks the bodies to keep from the lines that ran
outside a call phase; `keep` (when checking) reuses the recorded names. A file
that can't be read or parsed is left out of the answer: the caller falls back
to the whole-file hash.

`--stress-new` asks a second question, which functions of a file are new or
edited since a base revision ([`changed_defs`]); `null` is a file the base
does not have:

    {"root": "<dir>", "base": {"<rel>": "<source at the base>" | null}}
    -> {"<rel>": ["<qualname>", ...]}
"""

from __future__ import annotations

import ast
import hashlib
import io
import json
import os
import re
import sys
import tokenize

_COMPOUND = (ast.If, ast.Try, ast.With, ast.AsyncWith, ast.For, ast.AsyncFor, ast.While)
if sys.version_info >= (3, 11):
    _COMPOUND += (ast.TryStar,)


_CODING = re.compile(r"^[ \t\f]*#.*?coding[:=]")


def _code_lines(src: str, text: list[str]) -> list[str]:
    """`text` (the lines of `src`) with comments removed and trailing
    whitespace stripped, so an edit to a comment or to blank lines moves no
    hash. A `#` inside a string is not a comment (tokenize knows), docstrings
    stay, and an encoding declaration in the first two lines is kept (it
    changes how the file decodes). If `src` can't be tokenized, `text` is
    returned unchanged."""
    out = [line.replace("\r\n", "\n").rstrip() for line in text]
    try:
        tokens = list(tokenize.generate_tokens(io.StringIO(src).readline))
    except (tokenize.TokenError, SyntaxError, IndentationError):
        return [line.replace("\r\n", "\n") for line in text]
    for tok in tokens:
        if tok.type != tokenize.COMMENT:
            continue
        row, col = tok.start
        if row <= 2 and _CODING.match(text[row - 1]):
            continue
        out[row - 1] = out[row - 1][:col].rstrip()
    return out


def module_hash(
    src: str, keep: set[str] | None = None, lines: set[int] | None = None
) -> tuple[str, list[str]]:
    """The module-level hash of `src` and the qualified names whose bodies it
    kept: those in `keep`, plus any function whose body holds one of `lines`."""
    digest, kept, _ = analyze(src, keep, lines)
    return digest, kept


def analyze(
    src: str, keep: set[str] | None = None, lines: set[int] | None = None
) -> tuple[str, list[str], dict[str, tuple[int, int, str]]]:
    """[`module_hash`], plus each left-out function body: qualified name ->
    (first body line, last line, hash of those lines). A test that covered
    lines in a body depends on that body's hash and the module-level hash."""
    tree = ast.parse(src)
    text = src.splitlines(keepends=True)
    keep = keep or set()
    lines = lines or set()
    drop: list[tuple[str, int, int]] = []
    kept: list[str] = []
    seen: dict[str, int] = {}

    def visit(body: list[ast.stmt], prefix: str) -> None:
        for node in body:
            if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
                # Repeats of one name (a property's getter and setter, typing
                # overloads, conditional defs) are numbered in source order, so
                # a recorded name keeps exactly the body it named.
                name = prefix + node.name
                n = seen.get(name, 0)
                seen[name] = n + 1
                if n:
                    name = f"{name}#{n}"
                first, last = node.body[0].lineno, node.end_lineno or node.body[-1].lineno
                # A body that starts on its header's line (`def f(): return 1`)
                # can't be cut without the header: keep the whole def.
                same_line = text[first - 1][: node.body[0].col_offset].strip() != ""
                # Calling a docstring-only body records just the header line,
                # so no test would look like it ran it: keep it whole too.
                doc_only = len(node.body) == 1 and ast.get_docstring(node, clean=False) is not None
                if (
                    same_line
                    or doc_only
                    or name in keep
                    or any(first <= ln <= last for ln in lines)
                ):
                    kept.append(name)
                else:
                    drop.append((name, first, last))
            elif isinstance(node, ast.ClassDef):
                visit(node.body, f"{prefix}{node.name}.")
            elif isinstance(node, _COMPOUND):
                for field in ("body", "orelse", "finalbody"):
                    visit(getattr(node, field, []), prefix)
                for handler in getattr(node, "handlers", []):
                    visit(handler.body, prefix)

    visit(tree.body, "")
    code = _code_lines(src, text)
    cut = set()
    defs: dict[str, tuple[int, int, str]] = {}
    for name, first, last in drop:
        cut.update(range(first, last + 1))
        body = hashlib.sha256()
        for line in code[first - 1 : last]:
            if line:
                body.update(line.encode() + b"\n")
        defs[name] = (first, last, body.hexdigest())
    digest = hashlib.sha256()
    for n, line in enumerate(code, 1):
        if n not in cut and line:
            digest.update(line.encode() + b"\n")
    return digest.hexdigest(), sorted(set(kept)), defs


def _def_hashes(src: str) -> dict[str, list[str]]:
    """Qualified name -> the hash of each whole def of that name (decorators,
    header and body), in source order. The decorators of the enclosing classes
    count too: a class-level `parametrize` adds cases to every method. A class
    itself maps to an empty list, so only its presence can differ."""
    code = _code_lines(src, src.splitlines(keepends=True))
    out: dict[str, list[str]] = {}

    def text_of(first: int, last: int) -> str:
        return "".join(line + "\n" for line in code[first - 1 : last] if line)

    def visit(body: list[ast.stmt], prefix: str, outer: str) -> None:
        for node in body:
            if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
                first = min([node.lineno, *(d.lineno for d in node.decorator_list)])
                hashes = out.setdefault(prefix + node.name, [])
                if isinstance(node, ast.ClassDef):
                    decorators = text_of(first, node.lineno - 1)
                    visit(node.body, f"{prefix}{node.name}.", outer + decorators)
                else:
                    whole = outer + text_of(first, node.end_lineno or node.lineno)
                    hashes.append(hashlib.sha256(whole.encode()).hexdigest())
            elif isinstance(node, _COMPOUND):
                for field in ("body", "orelse", "finalbody"):
                    visit(getattr(node, field, []), prefix, outer)
                for handler in getattr(node, "handlers", []):
                    visit(handler.body, prefix, outer)

    visit(ast.parse(src).body, "", "")
    return out


def changed_defs(base: str | None, src: str) -> list[str]:
    """The functions of `src` that are new or edited since `base`, and its new
    classes (whose tests may be inherited, so have no def of their own here).
    Everything is new when there is no base or it does not parse."""
    try:
        old = _def_hashes(base) if base is not None else {}
    except (SyntaxError, ValueError):
        old = {}
    return sorted(name for name, h in _def_hashes(src).items() if old.get(name) != h)


def code_lines(src: str) -> list[int]:
    """The numbers of the lines the hashes read: those left once comments and
    blank lines are stripped. A part of the file whose hash is unchanged
    across an edit has the same code lines in the same order, so coverage
    recorded against its k-th code line can be moved onto the new k-th."""
    code = _code_lines(src, src.splitlines(keepends=True))
    return [n for n, line in enumerate(code, 1) if line]


def main() -> None:
    request = json.load(sys.stdin)
    root = request["root"]
    if "base" in request:
        changed: dict[str, list[str]] = {}
        for rel, base in request["base"].items():
            try:
                with open(os.path.join(root, rel), encoding="utf-8") as fh:
                    changed[rel] = changed_defs(base, fh.read())
            except (OSError, UnicodeDecodeError, SyntaxError, ValueError):
                continue
        json.dump(changed, sys.stdout)
        return
    out: dict[str, dict[str, object]] = {}
    for rel, spec in request["files"].items():
        try:
            with open(os.path.join(root, rel), encoding="utf-8") as fh:
                src = fh.read()
            digest, kept, defs = analyze(src, set(spec.get("keep", [])), set(spec.get("lines", [])))
        except (OSError, UnicodeDecodeError, SyntaxError, ValueError):
            continue
        out[rel] = {"hash": digest, "keep": kept, "defs": defs}
    json.dump(out, sys.stdout)


if __name__ == "__main__":
    main()
