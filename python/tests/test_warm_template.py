"""Warm-template workers (`--fork-pool=app`): the manifest filter, the guarded
template imports and the forked-child fixups."""

from __future__ import annotations

import json
import os
import sys
import textwrap
import threading
from types import ModuleType, SimpleNamespace

import pytest
from rstest_worker._internal import warm

# ── record: the manifest filter ─────────────────────────────────────────────


def _mod(name, path):
    m = ModuleType(name)
    if path is not None:
        m.__file__ = path
    return m


def test_filter_keeps_app_and_third_party_modules_in_import_order():
    root = "/proj"
    modules = {
        "django": _mod("django", "/venv/django/__init__.py"),
        "builtin_thing": _mod("builtin_thing", None),  # no __file__
        "pytest": _mod("pytest", "/v/pytest/__init__.py"),
        "_pytest.fixtures": _mod("_pytest.fixtures", "/v/_pytest/fixtures.py"),
        "rstest_worker._internal.stream": _mod("x", "/r/stream.py"),
        "myapp.settings": _mod("myapp.settings", "/proj/myapp/settings.py"),
        "tests.test_views": _mod("tests.test_views", "/proj/tests/test_views.py"),
        "conftest": _mod("conftest", "/proj/conftest.py"),
        "pytest_django.plugin": _mod("pytest_django.plugin", "/venv/pytest_django/plugin.py"),
        "helpers_test": _mod("helpers_test", "/proj/helpers_test.py"),  # python_files match
        "myhelpers.asserts": _mod("myhelpers.asserts", "/proj/myhelpers/asserts.py"),
        "numpy": _mod("numpy", "/venv/numpy/__init__.py"),
        "ctypes._endian": _mod("ctypes._endian", "/lib/ctypes/_endian.py"),  # the guards'
        # ...and its C extension: a file on python.org's macOS build, builtin on uv's.
        "_ctypes": _mod("_ctypes", "/lib/lib-dynload/_ctypes.cpython-313-darwin.so"),
    }
    out = warm.filter_modules(
        modules,
        skip={"tests.test_views", "conftest"},
        rewrite={"pytest_django", "myhelpers"},
        pats=["test_*.py", "*_test.py"],
        rootdir=root,
    )
    assert out == ["django", "myapp.settings", "numpy"]


def test_record_takes_test_modules_conftests_and_rewrite_marks_from_the_session(monkeypatch):
    test_mod = _mod("t_mod", "/elsewhere/check_views.py")
    conftest = _mod("conftest", "/proj/conftest.py")
    hook = SimpleNamespace(_rewritten_names={"rewritten_one": None}, _must_rewrite={"plug"})
    from _pytest.assertion import assertstate_key

    config = SimpleNamespace(
        pluginmanager=SimpleNamespace(get_plugins=lambda: [conftest, object()]),
        stash={assertstate_key: SimpleNamespace(hook=hook)},
        getini=lambda name: ["check_*.py"],
        rootpath="/proj",
    )
    session = SimpleNamespace(config=config, items=[SimpleNamespace(module=test_mod)])
    fake = {
        "t_mod": test_mod,
        "conftest": conftest,
        "rewritten_one": _mod("rewritten_one", "/x/r.py"),
        "plug.sub": _mod("plug.sub", "/x/plug/sub.py"),
        "keep": _mod("keep", "/x/keep.py"),
    }
    monkeypatch.setattr(sys, "modules", fake)
    assert warm.record(session) == ["keep"]


# ── prewarm: guarded template imports ───────────────────────────────────────


@pytest.fixture
def app(tmp_path, monkeypatch):
    """Write modules into a fresh import dir; prewarm them; clean up after."""
    pkg = tmp_path / "pkgs"
    pkg.mkdir()
    created: list[str] = []
    cleanup: list = []

    def write(name, src):
        (pkg / f"{name}.py").write_text(textwrap.dedent(src))
        created.append(name)

    def run(modules, deny=None, rewrite=(), env=()):
        manifest = tmp_path / "manifest.json"
        manifest.write_text(
            json.dumps(
                {
                    "modules": modules,
                    "deny": deny or {},
                    "rewrite": list(rewrite),
                    "env": list(env),
                    "sys_path": [str(pkg)],
                }
            )
        )
        result = tmp_path / "result.json"
        clean = warm.prewarm(str(manifest), str(result))
        return clean, json.loads(result.read_text())

    yield SimpleNamespace(write=write, run=run, cleanup=cleanup)
    for fn in cleanup:
        fn()
    for name in created:
        sys.modules.pop(name, None)


def test_imports_the_manifest_and_restores_sys_path_and_environ(app):
    import gc

    app.write("wt_plain", "VALUE = 1\nHELD = [object()]\n")
    path, env = list(sys.path), os.environ
    gc.unfreeze()
    clean, result = app.run(["wt_plain"])
    # Corpus regression (anyio on Linux): a frozen template hides its objects
    # from gc.get_referrers in every worker, which Hypothesis' register_random
    # uses to tell a kept object from garbage.
    assert gc.get_freeze_count() == 0
    held = sys.modules["wt_plain"].HELD
    assert any(r is held for r in gc.get_referrers(held[0]))
    assert clean
    assert result["imported"] == 1 and result["denied"] == {} and result["hazard"] is None
    assert sys.modules["wt_plain"].VALUE == 1
    assert sys.path == path
    assert os.environ is env


@pytest.mark.parametrize(
    "read", ['os.environ["PYTEST_XDIST_WORKER"]', 'os.getenv("PYTEST_VERSION")']
)
def test_a_per_worker_env_read_is_a_hazard(app, read):
    app.write("wt_envread", f"import os\nWID = {read}\n")
    app.write("wt_after", "X = 1\n")
    clean, result = app.run(["wt_envread", "wt_after"])
    # Stopped before the read returned: the import fails, nothing leaked, so
    # the template carries on (no cold restart per env hazard).
    assert clean and result["hazard"] is None
    assert result["denied"]["wt_envread"].startswith("reads PYTEST_")
    assert "wt_envread" not in sys.modules
    assert "wt_after" in sys.modules


def test_an_env_write_at_import_is_a_hazard(app, monkeypatch):
    # Corpus regression (pretix): celery_app.py does
    # os.environ.setdefault("DJANGO_SETTINGS_MODULE", "pretix.settings"). Set in
    # the template, every worker inherited it before pytest-django read its ini.
    monkeypatch.delenv("WT_SETTINGS", raising=False)
    app.write("wt_envwrite", "import os\nos.environ.setdefault('WT_SETTINGS', 'prod')\n")
    clean, result = app.run(["wt_envwrite"])
    assert clean
    assert result["denied"]["wt_envwrite"] == "sets WT_SETTINGS at import"
    assert "WT_SETTINGS" not in os.environ


def test_a_read_of_a_key_the_session_changes_is_a_hazard(app, monkeypatch):
    # pretix.settings reads PRETIX_CONFIG_FILE, which the test settings set
    # first: read in the template, it would see it unset.
    monkeypatch.delenv("WT_CONFIG_FILE", raising=False)
    app.write("wt_cfgread", "import os\nCFG = os.environ.get('WT_CONFIG_FILE')\n")
    clean, result = app.run(["wt_cfgread"], env=["WT_CONFIG_FILE"])
    assert clean
    assert result["denied"]["wt_cfgread"] == "reads WT_CONFIG_FILE at import"


def test_an_env_hazard_in_a_dependency_denies_the_entry_too(app):
    # pretix: one run per module reading DJANGO_SETTINGS_MODULE; denying the
    # entry with its dependency lets the template converge in one run.
    app.write("wt_reader", "import os\nS = os.environ.get('RSTEST_WORKER_ID')\n")
    app.write("wt_entry", "import wt_reader\n")
    clean, result = app.run(["wt_entry"])
    assert clean
    assert result["denied"]["wt_reader"] == "reads RSTEST_WORKER_ID at import"
    assert "imports wt_reader" in result["denied"]["wt_entry"]


def test_a_swallowed_env_hazard_restarts_the_template(app):
    # A bare `except:` catches the guard's exception and carries on with a
    # fallback value the workers must not inherit.
    app.write(
        "wt_bare",
        "import os\ntry:\n    W = os.environ['RSTEST_WORKER_ID']\nexcept:\n    W = 'gw?'\n",
    )
    clean, result = app.run(["wt_bare"])
    assert not clean
    assert result["denied"]["wt_bare"].endswith("(and catches the guard's exception)")


def test_record_lists_the_env_keys_the_session_changed(monkeypatch):
    monkeypatch.setenv("WT_KEEP", "1")
    monkeypatch.setenv("WT_CHANGED", "before")
    monkeypatch.delenv("WT_ADDED", raising=False)
    monkeypatch.setattr(warm, "env_at_start", dict(os.environ))
    monkeypatch.setenv("WT_CHANGED", "after")
    monkeypatch.setenv("WT_ADDED", "x")
    config = SimpleNamespace(
        pluginmanager=SimpleNamespace(get_plugins=lambda: []),
        stash={},
        getini=lambda name: [],
        rootpath="/proj",
    )
    monkeypatch.setattr(sys, "modules", {})
    warm.record(SimpleNamespace(config=config, items=[]))
    assert warm.env_changed == ["WT_ADDED", "WT_CHANGED"]


def test_an_ordinary_env_read_is_fine_and_the_recorder_goes_inert(app):
    app.write("wt_home", "import os\nHOME = os.environ.get('HOME')\nENV = os.environ\n")
    clean, result = app.run(["wt_home"])
    assert clean and result["denied"] == {}
    # A module that kept a reference to the recorder still reads normally later.
    sys.modules["wt_home"].ENV.get("PYTEST_XDIST_WORKER")


def test_the_reader_is_named_not_the_module_that_imported_it(app):
    app.write("wt_cfg", "import os\nW = os.environ.get('RSTEST_WORKER_ID')\n")
    app.write("wt_outer", "import wt_cfg\n")
    _, result = app.run(["wt_outer"])
    assert result["denied"]["wt_cfg"] == "reads RSTEST_WORKER_ID at import"
    assert result["denied"]["wt_outer"].startswith("import error (imports wt_cfg")


def test_a_thread_started_at_import_is_a_hazard(app):
    stop = threading.Event()
    app.cleanup.append(stop.set)
    sys.modules["wt_stop"] = SimpleNamespace(event=stop)  # ty: ignore[invalid-assignment]
    app.cleanup.append(lambda: sys.modules.pop("wt_stop", None))
    app.write(
        "wt_thread",
        "import threading, wt_stop\n"
        "threading.Thread(target=wt_stop.event.wait, daemon=True).start()\n",
    )
    clean, result = app.run(["wt_thread"])
    assert not clean
    assert "thread" in result["denied"]["wt_thread"]


def test_one_cold_run_finds_every_restart_hazard(app):
    # Corpus regression (fastapi on Linux): stopping at the first restart
    # hazard cost one cold run per module, and the template never settled in
    # 8 runs. The process is discarded anyway, so the rest is scanned too.
    app.write("wt_sock_a", "import socket\nS = socket.socket()\n")
    app.write("wt_ok_mid", "X = 1\n")
    app.write("wt_sock_b", "import socket\nS = socket.socket()\n")
    for m in ("wt_sock_a", "wt_sock_b"):
        app.cleanup.append(lambda m=m: sys.modules[m].S.close() if m in sys.modules else None)
    clean, result = app.run(["wt_sock_a", "wt_ok_mid", "wt_sock_b"])
    assert not clean
    assert result["hazard"].startswith("wt_sock_a")
    assert set(result["denied"]) == {"wt_sock_a", "wt_sock_b"}


def test_a_socket_opened_at_import_is_a_hazard(app):
    app.write("wt_sock", "import socket\nS = socket.socket()\n")
    app.cleanup.append(
        lambda: sys.modules["wt_sock"].S.close() if "wt_sock" in sys.modules else None
    )
    clean, result = app.run(["wt_sock"])
    assert not clean
    assert result["denied"]["wt_sock"] == "opens a socket at import"


def test_a_module_keeping_a_stdio_stream_is_a_hazard(app):
    # Corpus regression (structlog): `from sys import stdout` in the template
    # binds the stream from before pytest's capture; 18 tests then failed under
    # =app and passed under =core.
    app.write("wt_stdio", "from sys import stdout\n")
    clean, result = app.run(["wt_stdio"])
    assert not clean
    assert result["denied"]["wt_stdio"].startswith("keeps a reference to sys.stdout")


def test_configuring_the_root_logger_at_import_is_a_hazard(app):
    import logging

    root = logging.getLogger()
    level, handlers = root.level, list(root.handlers)
    app.cleanup.append(
        lambda: (root.setLevel(level), root.handlers.__setitem__(slice(None), handlers))
    )
    app.write(
        "wt_logcfg", "import logging\nlogging.getLogger().addHandler(logging.NullHandler())\n"
    )
    clean, result = app.run(["wt_logcfg"])
    assert not clean
    assert result["denied"]["wt_logcfg"] == "configures the root logger at import"


def test_a_library_logger_with_its_own_handler_is_fine(app):
    # The usual library idiom changes no root state.
    app.write(
        "wt_liblog",
        "import logging\nlogging.getLogger('wt_liblog').addHandler(logging.NullHandler())\n",
    )
    clean, result = app.run(["wt_liblog"])
    assert clean and result["denied"] == {}


def test_a_read_only_file_left_open_is_fine(app, tmp_path):
    data = tmp_path / "data.txt"
    data.write_text("x")
    app.write("wt_ro", f"F = open({str(data)!r})\n")
    app.cleanup.append(lambda: sys.modules["wt_ro"].F.close() if "wt_ro" in sys.modules else None)
    clean, result = app.run(["wt_ro"])
    assert clean and result["denied"] == {}


@pytest.mark.skipif(sys.platform != "darwin", reason="dyld images are macOS-only")
def test_a_system_framework_loaded_at_import_is_a_hazard(app):
    app.write(
        "wt_fw",
        "import ctypes\n"
        "ctypes.CDLL('/System/Library/Frameworks/AVFoundation.framework/AVFoundation')\n",
    )
    clean, result = app.run(["wt_fw"])
    assert not clean
    assert result["denied"]["wt_fw"].startswith("loads /System/Library/")


def test_an_import_error_is_denied_and_the_next_module_still_imports(app):
    app.write("wt_broken", "raise RuntimeError('settings not configured')\n")
    app.write("wt_ok", "X = 1\n")
    clean, result = app.run(["wt_broken", "wt_ok"])
    assert clean
    assert result["denied"]["wt_broken"].startswith("import error (RuntimeError")
    assert "wt_ok" in sys.modules and result["imported"] == 1


def test_a_module_importing_a_denied_one_is_denied_too(app):
    app.write("wt_bad", "X = 1\n")
    app.write("wt_user", "import wt_bad\n")
    clean, result = app.run(["wt_user"], deny={"wt_bad": "opens a socket at import"})
    assert clean
    assert "imports denied module wt_bad" in result["denied"]["wt_user"]
    assert "wt_bad" not in sys.modules


def test_a_partial_import_that_patched_a_kept_module_restarts_the_template(app):
    # R56, sqlmesh on agent-platform-backend: sqlmesh's __init__ patches
    # sqlglot's parser (through sqlmesh.core.dialect, which stays imported),
    # then fails on a denied import. Forking from that template gave every
    # worker a patched sqlglot without sqlmesh; each imported sqlmesh again,
    # patched twice and recursed forever.
    app.write("wt_lib", "PATCHES = 0\n")
    app.write("wt_ext", "import wt_lib\nwt_lib.PATCHES += 1\n")
    app.write("wt_patcher", "import wt_ext\nimport wt_denied_dep\n")
    app.write("wt_denied_dep", "X = 1\n")
    clean, result = app.run(
        ["wt_lib", "wt_patcher"], deny={"wt_denied_dep": "opens a socket at import"}
    )
    assert not clean
    assert "imports denied module wt_denied_dep" in result["denied"]["wt_patcher"]
    assert "leaving wt_ext imported" in result["hazard"]


def test_a_failed_import_that_left_nothing_behind_keeps_the_template(app):
    # The usual case stays warm: nothing ran far enough to change the process.
    app.write("wt_lone", "import wt_denied_dep2\n")
    app.write("wt_denied_dep2", "X = 1\n")
    clean, result = app.run(["wt_lone"], deny={"wt_denied_dep2": "opens a socket at import"})
    assert clean and result["hazard"] is None


def test_a_module_importing_a_rewrite_marked_one_is_denied(app):
    # Corpus regression (packaging, urllib3, sqlalchemy, trio): an app module
    # pulled in hypothesis's `_hypothesis_globals`, which pytest marks for
    # rewrite; imported by the template first, pytest raised
    # PytestAssertRewriteWarning, a session error under filterwarnings=error.
    app.write("wt_plugpkg", "X = 1\n")
    app.write("wt_plugpkg_sub", "Y = 1\n")
    app.write("wt_lib", "import wt_plugpkg\n")
    clean, result = app.run(["wt_lib"], rewrite=["wt_plugpkg"])
    assert clean
    assert "wt_plugpkg, which pytest rewrites" in result["denied"]["wt_lib"]
    assert "wt_plugpkg" not in sys.modules and "wt_lib" not in sys.modules
    # A sibling whose name merely starts the same way is not caught.
    clean, result = app.run(["wt_plugpkg_sub"], rewrite=["wt_plugpkg"])
    assert result["imported"] == 1


def test_record_keeps_the_rewrite_marks(monkeypatch):
    from _pytest.assertion import assertstate_key

    hook = SimpleNamespace(_rewritten_names={}, _must_rewrite={"plug", "_plug_globals"})
    config = SimpleNamespace(
        pluginmanager=SimpleNamespace(get_plugins=lambda: []),
        stash={assertstate_key: SimpleNamespace(hook=hook)},
        getini=lambda name: [],
        rootpath="/proj",
    )
    monkeypatch.setattr(sys, "modules", {})
    warm.record(SimpleNamespace(config=config, items=[]))
    assert warm.rewrite_marked == ["_plug_globals", "plug"]


def test_a_module_that_swallows_a_template_import_failure_is_a_hazard(app):
    # Corpus regression (langchain): httpcore does `try: import anyio /
    # except ImportError: anyio = None`. The template denied anyio, httpcore
    # carried on without it, and every forked worker inherited anyio = None.
    app.write("wt_dep", "X = 1\n")
    app.write("wt_optional", "try:\n    import wt_dep\nexcept ImportError:\n    wt_dep = None\n")
    clean, result = app.run(["wt_optional"], deny={"wt_dep": "opens a socket at import"})
    assert not clean
    assert result["denied"]["wt_optional"] == (
        "imports wt_dep, which fails in the template, and carries on"
    )


def test_a_cache_in_an_earlier_module_is_blamed_not_its_caller(app):
    # Corpus regression (fastapi on Linux): pydantic's plugin loader runs on
    # the first model class, swallows a template-only ImportError and caches
    # an empty plugin list. Blaming the model module (a different one each
    # run) never converged; the loader's module is the one to keep out.
    app.write("wt_plugmod", "X = 1\n")
    app.write(
        "wt_loader",
        "import importlib\nCACHE = None\n"
        "def get():\n    global CACHE\n    if CACHE is None:\n        CACHE = []\n"
        "        try:\n            CACHE.append(importlib.import_module('wt_plugmod'))\n"
        "        except ImportError:\n            pass\n    return CACHE\n",
    )
    app.write("wt_model", "import wt_loader\nPLUGINS = wt_loader.get()\n")
    clean, result = app.run(["wt_loader", "wt_model"], rewrite=["wt_plugmod"])
    assert not clean
    assert "wt_loader" in result["denied"]
    assert "wt_model" not in result["denied"]


def test_a_missing_optional_dependency_is_fine(app):
    app.write(
        "wt_soft",
        "try:\n    import wt_not_installed_anywhere\nexcept ImportError:\n    X = None\n",
    )
    clean, result = app.run(["wt_soft"])
    assert clean and result["denied"] == {} and result["imported"] == 1


def test_an_unreadable_manifest_is_skipped(tmp_path):
    (tmp_path / "m.json").write_text("{not json")
    assert warm.prewarm(str(tmp_path / "m.json"), str(tmp_path / "r.json"))
    assert "unreadable manifest" in json.loads((tmp_path / "r.json").read_text())["error"]


# ── forked child ─────────────────────────────────────────────────────────────


def test_reseed_after_fork_reseeds_numpy_and_torch(monkeypatch):
    calls = []
    monkeypatch.setitem(
        sys.modules, "numpy.random", SimpleNamespace(seed=lambda: calls.append("np"))
    )
    monkeypatch.setitem(sys.modules, "torch", SimpleNamespace(seed=lambda: calls.append("torch")))
    warm.reseed_after_fork()
    assert calls == ["np", "torch"]


def test_coverage_active_reads_the_running_coverage(monkeypatch):
    monkeypatch.setitem(
        sys.modules, "coverage", SimpleNamespace(Coverage=SimpleNamespace(current=lambda: object()))
    )
    assert warm.coverage_active()
    monkeypatch.setitem(
        sys.modules, "coverage", SimpleNamespace(Coverage=SimpleNamespace(current=lambda: None))
    )
    assert not warm.coverage_active()


def test_plugin_rewrite_names_covers_every_module_of_a_pytest11_dist(monkeypatch):
    import importlib.metadata

    ep = SimpleNamespace(group="pytest11", value="_hyp_plugin")
    plugin = SimpleNamespace(
        entry_points=[ep],
        files=["hyp/__init__.py", "_hyp_globals.py", "_hyp_plugin.py", "hyp-1.0.dist-info/RECORD"],
    )
    editable = SimpleNamespace(
        entry_points=[SimpleNamespace(group="pytest11", value="edit_pkg.plugin:Plugin")], files=[]
    )
    other = SimpleNamespace(entry_points=[], files=["numpy/__init__.py"])
    monkeypatch.setattr(importlib.metadata, "distributions", lambda: [plugin, editable, other])
    assert warm.plugin_rewrite_names() == {"hyp", "_hyp_globals", "_hyp_plugin", "edit_pkg"}


# ── guard edges ─────────────────────────────────────────────────────────────


def test_record_falls_back_to_default_python_files_when_getini_fails(monkeypatch):
    def getini(name):
        raise ValueError(name)

    config = SimpleNamespace(
        pluginmanager=SimpleNamespace(get_plugins=lambda: []),
        stash={},
        getini=getini,
        rootpath="/proj",
    )
    fake = {"x_test": _mod("x_test", "/proj/x_test.py"), "keep": _mod("keep", "/proj/keep.py")}
    monkeypatch.setattr(sys, "modules", fake)
    assert warm.record(SimpleNamespace(config=config, items=[])) == ["keep"]


def test_coverage_active_is_false_when_coverage_raises(monkeypatch):
    def current():
        raise RuntimeError

    monkeypatch.setitem(
        sys.modules, "coverage", SimpleNamespace(Coverage=SimpleNamespace(current=current))
    )
    assert not warm.coverage_active()


def test_a_membership_test_on_a_worker_key_is_a_hazard(app):
    app.write("wt_in", "import os\nHAS = 'RSTEST_WORKER_ID' in os.environ\n")
    clean, result = app.run(["wt_in"])
    assert clean
    assert result["denied"]["wt_in"] == "reads RSTEST_WORKER_ID at import"


def test_an_env_unset_at_import_is_a_hazard_and_the_recorder_writes_after(app, monkeypatch):
    monkeypatch.setenv("WT_DEL", "1")
    app.write("wt_unset", "import os\nENV = os.environ\ndel os.environ['WT_DEL']\n")
    app.write("wt_keep", "import os\nENV = os.environ\n")
    clean, result = app.run(["wt_unset", "wt_keep"])
    assert clean
    assert result["denied"]["wt_unset"] == "unsets WT_DEL at import"
    assert os.environ["WT_DEL"] == "1"
    # Disarmed, a kept recorder writes through to the real environment.
    env = sys.modules["wt_keep"].ENV
    env["WT_LATER"] = "x"
    assert os.environ["WT_LATER"] == "x"
    del env["WT_LATER"]
    assert "WT_LATER" not in os.environ


def test_a_manifest_module_already_imported_is_skipped(app):
    clean, result = app.run(["os"])
    assert clean and result["imported"] == 0 and result["denied"] == {}


def test_an_error_after_imports_began_makes_the_template_unfit(app, monkeypatch):
    class FailsOnSecondClear(list):
        calls = 0

        def clear(self):
            FailsOnSecondClear.calls += 1
            if FailsOnSecondClear.calls == 2:
                raise RuntimeError("guard state lost")
            super().clear()

    monkeypatch.setattr(warm, "_env_hazards", FailsOnSecondClear())
    app.write("wt_first", "X = 1\n")
    app.write("wt_second", "X = 1\n")
    clean, result = app.run(["wt_first", "wt_second"])
    assert not clean
    assert result["imported"] == 1
    assert result["error"] == "RuntimeError: guard state lost"


def test_an_error_before_any_import_keeps_the_template(app, monkeypatch):
    class AlwaysFails(list):
        def clear(self):
            raise RuntimeError("x")

    monkeypatch.setattr(warm, "_env_hazards", AlwaysFails())
    app.write("wt_never", "X = 1\n")
    clean, result = app.run(["wt_never"])
    assert clean and result["imported"] == 0


def test_hazard_flags_a_new_non_regular_fd():
    import stat

    before = (1, {}, 0, (0, ()))
    pipe = (1, {7: (stat.S_IFIFO, os.O_RDONLY)}, 0, (0, ()))
    writable = (1, {8: (stat.S_IFREG, os.O_WRONLY)}, 0, (0, ()))
    assert warm.hazard(before, pipe) == "leaves a file descriptor open at import"
    assert warm.hazard(before, writable) == "leaves a file descriptor open at import"


def test_hazard_ignores_a_new_image_that_is_not_a_system_framework(monkeypatch):
    import ctypes

    name = ctypes.c_char_p(b"/usr/lib/libfoo.dylib")
    dyld = SimpleNamespace(
        _dyld_image_count=lambda: 1,
        _dyld_get_image_name=lambda i: ctypes.cast(name, ctypes.c_void_p).value,
    )
    monkeypatch.setattr(warm, "_dyld", dyld)
    assert warm.hazard((1, {}, 0, (0, ())), (1, {}, 1, (0, ()))) is None


def test_threads_counts_proc_tasks_off_macos(monkeypatch):
    monkeypatch.setattr(warm.sys, "platform", "linux")
    monkeypatch.setattr(warm.os, "listdir", lambda p: ["1", "2", "3"])
    assert warm._threads() == 3

    def missing(p):
        raise FileNotFoundError(p)

    monkeypatch.setattr(warm.os, "listdir", missing)
    assert warm._threads() is None


def test_threads_is_unknown_when_proc_pidinfo_fails(monkeypatch):
    import ctypes

    monkeypatch.setattr(warm.sys, "platform", "darwin")
    monkeypatch.setattr(ctypes, "CDLL", lambda path: SimpleNamespace(proc_pidinfo=lambda *a: 0))
    assert warm._threads() is None


def test_binds_stdio_is_false_for_an_object_without_vars():
    assert not warm.binds_stdio(1, frozenset({id(sys.stdout)}))


def test_caller_module_is_none_past_the_last_frame():
    assert warm._caller_module(None) is None


def test_guarded_import_passes_through_when_disarmed():
    load = warm._guarded_find_and_load(lambda name, import_: ("orig", name))
    assert load("wt_whatever", None) == ("orig", "wt_whatever")


def test_prewarm_without_a_result_path_or_with_an_unwritable_one(tmp_path):
    manifest = tmp_path / "m.json"
    manifest.write_text(json.dumps({"modules": []}))
    assert warm.prewarm(str(manifest), None)
    assert warm.prewarm(str(manifest), str(tmp_path / "no" / "such" / "dir.json"))
    assert not (tmp_path / "no").exists()


# ── coverage (zygote) ───────────────────────────────────────────────────────


def test_cov_sources_follow_pytest_cov():
    assert warm.cov_sources(["--cov=a", "--cov", "b", "--cov-config", "c"]) == ["a", "b"]
    # A bare `--cov` anywhere measures everything, as in pytest-cov.
    assert warm.cov_sources(["--cov=a", "--cov"]) is None
    assert warm.cov_sources(["--cov", "--cov-config", "c"]) is None
    assert warm.cov_sources([]) is None


def test_template_coverage_saves_import_time_lines(tmp_path, monkeypatch):
    pytest.importorskip("coverage")
    import coverage

    pkg = tmp_path / "wt_covpkg.py"
    pkg.write_text("def used(x):\n    return x * 2\n")
    data = tmp_path / "warm.coverage"
    data.write_text("stale")  # a previous template's file goes first
    monkeypatch.syspath_prepend(str(tmp_path))
    monkeypatch.chdir(tmp_path)
    monkeypatch.setenv(warm.COV_ENV, json.dumps({"data": str(data), "args": [f"--cov={tmp_path}"]}))
    # Under this suite's own --cov, coverage pauses the outer collector while
    # this one runs and resumes it on stop: no need to stop it here (doing so
    # would leave start/stop_coverage themselves unmeasured).
    outer = coverage.Coverage.current()
    try:
        cov = warm.start_coverage()
        assert cov is not None
        __import__("wt_covpkg")  # written to tmp_path above, so not statically resolvable

        warm.stop_coverage(cov, save=True)
        assert coverage.Coverage.current() is outer
    finally:
        sys.modules.pop("wt_covpkg", None)
    got = coverage.CoverageData(str(data))
    got.read()
    assert got.lines(str(pkg)) == [1]


def test_template_coverage_is_off_without_the_env(monkeypatch):
    monkeypatch.delenv(warm.COV_ENV, raising=False)
    assert warm.start_coverage() is None
    warm.stop_coverage(None, save=True)  # no-op


def test_template_coverage_failures_are_a_note_not_a_crash(monkeypatch, capsys):
    monkeypatch.setenv(warm.COV_ENV, "{not json")
    assert warm.start_coverage() is None
    assert "not measuring the template's imports" in capsys.readouterr().err

    class Broken:
        closed = False

        def stop(self):
            raise RuntimeError("boom")

        def get_data(self):
            return self

        def close(self, force):
            self.closed = force

    cov = Broken()
    warm.stop_coverage(cov, save=True)
    assert "could not save the template's coverage (boom)" in capsys.readouterr().err
    assert cov.closed  # the data file is still closed before the fork
