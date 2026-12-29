"""Unit tests for the module-level hash behind --incremental's import guard."""

import io
import json

from rstest_worker import modhash

BASE = '''import os

LIMIT = 3


def helper(x, default=LIMIT):
    """Doc."""
    y = x + 1
    return y


class Box:
    size = 2

    @staticmethod
    def area(n):
        return n * n


def one(): return 1
'''


def h(src, **kw):
    return modhash.module_hash(src, **kw)[0]


def test_function_body_edits_do_not_move_the_hash():
    assert h(BASE) == h(BASE.replace("y = x + 1", "y = x + 2"))
    assert h(BASE) == h(BASE.replace("return n * n", "return n ** 2"))
    # A line added to a body, not just changed.
    assert h(BASE) == h(BASE.replace("    return y\n", "    z = 0\n    return y\n"))


def test_import_time_code_moves_the_hash():
    for old, new in [
        ("LIMIT = 3", "LIMIT = 4"),  # module constant
        ("default=LIMIT", "default=5"),  # default arg: evaluated at def time
        ("def helper(x,", "def helper(xx,"),  # signature
        ("size = 2", "size = 3"),  # class body
        ("@staticmethod", "@classmethod"),  # decorator
        ("import os", "import sys"),
    ]:
        assert h(BASE) != h(BASE.replace(old, new)), old


def test_one_line_def_is_kept_whole():
    assert h(BASE) != h(BASE.replace("def one(): return 1", "def one(): return 2"))


def test_docstring_only_body_is_kept_whole():
    # Calling it records only its header line, never a body line, so no test
    # would look like it ran it: an edit to it must move the module hash.
    src = 'def stub():\n    """Doc."""\n'
    _, kept, defs = modhash.analyze(src)
    assert kept == ["stub"] and defs == {}
    assert h(src) != h(src + "    raise ValueError\n")


def test_bodies_that_ran_outside_a_call_phase_are_kept():
    # Line 8 (`y = x + 1`) ran at import or in a fixture: helper's body counts.
    digest, kept = modhash.module_hash(BASE, lines={8})
    assert kept == ["helper", "one"]
    edited = BASE.replace("y = x + 1", "y = x + 2")
    assert modhash.module_hash(edited, lines={8})[0] != digest
    # A later check names the function instead, so moved lines don't matter.
    moved = "# a new first line\n" + edited
    assert modhash.module_hash(moved, keep={"helper"})[0] != digest
    # A comment line is not code: it moves lines, not the hash.
    assert modhash.module_hash("# a new first line\n" + BASE, keep={"helper"})[0] == digest
    assert modhash.module_hash(BASE, keep={"helper"})[0] == digest
    # Methods are named through their class.
    assert "Box.area" in modhash.module_hash(BASE, lines={17})[1]


def test_same_named_defs_are_told_apart():
    # Property getter and setter share a qualified name; only the getter ran
    # outside a call phase. Checking by the recorded names must reproduce the
    # recorded hash, so the setter must not be kept by its namesake.
    src = (
        "class C:\n"
        "    @property\n"
        "    def value(self):\n"
        "        return 1\n"
        "\n"
        "    @value.setter\n"
        "    def value(self, v):\n"
        "        self.v = v\n"
    )
    digest, kept = modhash.module_hash(src, lines={4})
    assert modhash.module_hash(src, keep=set(kept))[0] == digest
    # The setter body is still left out: editing it doesn't move the hash.
    edited = src.replace("self.v = v", "self.v = v + 1")
    assert modhash.module_hash(edited, keep=set(kept))[0] == digest


def test_defs_under_compound_statements_are_found():
    src = (
        "import sys\n"
        "if sys.version_info > (3,):\n"
        "    def f():\n"
        "        return 1\n"
        "else:\n"
        "    def f():\n"
        "        return 2\n"
    )
    assert h(src) == h(src.replace("return 1", "return 3").replace("return 2", "return 4"))


def test_main_answers_per_file_and_leaves_out_unparseable(tmp_path, monkeypatch):
    (tmp_path / "a.py").write_text(BASE)
    (tmp_path / "bad.py").write_text("def broken(:\n")
    request = {
        "root": str(tmp_path),
        "files": {"a.py": {"lines": [8]}, "bad.py": {}, "missing.py": {"keep": []}},
    }
    monkeypatch.setattr("sys.stdin", io.StringIO(json.dumps(request)))
    out = io.StringIO()
    monkeypatch.setattr("sys.stdout", out)
    modhash.main()
    answer = json.loads(out.getvalue())
    assert list(answer) == ["a.py"]
    digest, kept, defs = modhash.analyze(BASE, lines={8})
    assert answer["a.py"] == {
        "hash": digest,
        "keep": kept,
        "defs": {k: list(v) for k, v in defs.items()},
    }


def test_analyze_hashes_each_left_out_body_on_its_own():
    _, kept, defs = modhash.analyze(BASE)
    assert kept == ["one"]
    assert sorted(defs) == ["Box.area", "helper"]
    # Body spans start after the header (docstring included) and end the def.
    assert defs["helper"][:2] == (7, 9)
    assert defs["Box.area"][:2] == (17, 17)
    # Editing one body moves only that body's hash, not the other's.
    _, _, edited = modhash.analyze(BASE.replace("return n * n", "return n ** 2"))
    assert edited["Box.area"][2] != defs["Box.area"][2]
    assert edited["helper"] == defs["helper"]
    # A body kept in the module-level hash is not listed on its own.
    assert "helper" not in modhash.analyze(BASE, keep={"helper"})[2]


def test_comments_and_blank_lines_move_no_hash():
    digest, _, defs = modhash.analyze(BASE)
    for edited in [
        BASE.replace("    y = x + 1", "    # bump it\n    y = x + 1  # by one"),
        BASE.replace("LIMIT = 3", "LIMIT = 3  # tuned"),
        BASE.replace("import os\n", "import os\n\n\n# helpers below\n"),
    ]:
        d2, _, defs2 = modhash.analyze(edited)
        assert d2 == digest, edited
        assert {k: v[2] for k, v in defs2.items()} == {k: v[2] for k, v in defs.items()}


def test_strings_docstrings_and_encoding_still_count():
    digest, _, defs = modhash.analyze(BASE)
    # A `#` inside a string is code.
    assert modhash.analyze(BASE.replace("import os", "import os\nTAG = 'a#b'"))[0] != digest
    tagged = modhash.analyze(BASE.replace("import os", "import os\nTAG = 'a#c'"))[0]
    assert tagged != modhash.analyze(BASE.replace("import os", "import os\nTAG = 'a#b'"))[0]
    # Docstrings stay: doctests and __doc__ read them.
    _, _, edited = modhash.analyze(BASE.replace('"""Doc."""', '"""Other doc."""'))
    assert edited["helper"][2] != defs["helper"][2]
    # An encoding declaration changes how the file decodes.
    latin = "# -*- coding: latin-1 -*-\n" + BASE
    utf8 = "# -*- coding: utf-8 -*-\n" + BASE
    assert modhash.analyze(latin)[0] != modhash.analyze(utf8)[0]


def test_code_lines_skip_comments_and_blanks_but_not_strings():
    src = 'x = 1\n\n# note\ns = """\n# not a comment\n"""\ndef f():\n    return x  # tail\n'
    assert modhash.code_lines(src) == [1, 4, 5, 6, 7, 8]
    # A comment added inside a body keeps the body's code-line count, so the
    # k-th code line still names the same statement.
    _, _, defs = modhash.analyze(src)
    edited = src.replace("    return x", "    # why\n    return x")
    _, _, edefs = modhash.analyze(edited)
    assert edefs["f"][2] == defs["f"][2]
    assert modhash.code_lines(edited) == [1, 4, 5, 6, 7, 9]


def test_defs_in_except_handlers_are_found():
    src = "try:\n    import fast\nexcept ImportError:\n    def f():\n        return 1\n"
    assert h(src) == h(src.replace("return 1", "return 2"))
    assert modhash.analyze(src)[2]["f"][:2] == (5, 5)


def test_code_lines_of_untokenizable_source_keep_every_nonblank_line():
    # An unclosed bracket stops tokenize: no comment is stripped.
    assert modhash.code_lines("x = (\n  1  # c\n") == [1, 2]


def test_changed_defs_names_edited_and_new_functions():
    def changed(old, new):
        return modhash.changed_defs(BASE, BASE.replace(old, new))

    assert modhash.changed_defs(BASE, BASE) == []
    assert changed("y = x + 1", "y = x + 2") == ["helper"]
    assert changed("default=LIMIT", "default=5") == ["helper"]
    assert changed("return n * n", "return n ** 2") == ["Box.area"]
    assert changed("@staticmethod", "@classmethod") == ["Box.area"]
    assert changed("def one()", "def two()") == ["two"]
    # Neither a comment, a blank line nor module-level code edits a function.
    assert changed("    y = x + 1\n", "    # why\n\n    y = x + 1  # note\n") == []
    assert changed("LIMIT = 3", "LIMIT = 4") == []


def test_changed_defs_sees_decorators():
    src = "@mark('a')\ndef test_x(v):\n    pass\n"
    assert modhash.changed_defs(src, src.replace("'a'", "'a', 'b'")) == ["test_x"]
    # On a class it applies to every method, not to the functions around it.
    cls = (
        "@mark('a')\nclass TestC:\n    def test_m(self):\n        pass\n\ndef test_f():\n    pass\n"
    )
    assert modhash.changed_defs(cls, cls.replace("'a'", "'b'")) == ["TestC.test_m"]


def test_changed_defs_reports_a_new_class_but_not_an_edited_one():
    # An inherited test has no def in the subclass: the new class stands for it.
    src = "class Base:\n    def test_m(self):\n        pass\n"
    assert modhash.changed_defs(src, src + "\nclass TestNew(Base):\n    pass\n") == ["TestNew"]
    assert modhash.changed_defs(src, src.replace("pass", "return")) == ["Base.test_m"]


def test_changed_defs_same_name_twice():
    src = "if A:\n    def f():\n        return 1\nelse:\n    def f():\n        return 2\n"
    assert modhash.changed_defs(src, src.replace("return 2", "return 3")) == ["f"]


def test_changed_defs_without_a_usable_base_is_everything():
    everything = ["Box", "Box.area", "helper", "one"]
    assert modhash.changed_defs(None, BASE) == everything
    assert modhash.changed_defs("def broken(:\n", BASE) == everything


def test_main_answers_changed_defs(tmp_path, monkeypatch):
    (tmp_path / "a.py").write_text(BASE)
    (tmp_path / "bad.py").write_text("def broken(:\n")
    base = {"a.py": BASE.replace("x + 1", "x"), "bad.py": None, "missing.py": None}
    request = {"root": str(tmp_path), "base": base}
    monkeypatch.setattr("sys.stdin", io.StringIO(json.dumps(request)))
    out = io.StringIO()
    monkeypatch.setattr("sys.stdout", out)
    modhash.main()
    assert json.loads(out.getvalue()) == {"a.py": ["helper"]}
