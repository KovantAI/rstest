import os

from rstest_worker._internal.inputs import InputTracker


def test_tracker_attributes_reads_listings_and_spawns(tmp_path):
    root = tmp_path / "proj"
    (root / "docs").mkdir(parents=True)
    doc = root / "docs" / "a.md"
    doc.write_text("x")
    outside = tmp_path / "elsewhere.md"
    outside.write_text("y")
    t = InputTracker()
    # At import / collection: reads count, listings and spawns are the run's.
    t.hook("open", (str(doc), "r", 0))
    t.hook("open", (str(root / "mod.py"), "r", 0))  # code: ignored
    t.hook("open", (str(outside), "r", 0))  # outside the root: dropped
    t.hook("os.listdir", (str(root),))  # pytest's own walk: ignored
    t.hook("sys._getframe", ())  # unwatched
    t.start("t.py::a")
    t.hook("os.scandir", (str(root / "docs"),))
    t.hook("os.scandir", (13,))  # by fd (rmtree of a temp dir): no path
    t.in_call = True
    t.hook("subprocess.Popen", ("echo",))
    t.stop()
    got = t.pop("t.py::a", str(root))
    real = os.path.realpath
    assert got == {
        "reads": [real(doc)],
        "dirs": [real(root / "docs")],
        "spawn": "call",
    }
    assert t.pop("t.py::a", str(root)) is None, "pop resets"
    # A spawn in setup (or outside any test) is the whole run's.
    t.start("t.py::b")
    t.hook("os.fork", ())
    t.stop()
    assert t.pop("t.py::b", str(root)) == {"spawn": "outside"}


def test_install_adds_one_hook_only_when_asked(monkeypatch):
    from rstest_worker._internal import inputs

    hooks = []
    monkeypatch.setattr(inputs.sys, "addaudithook", hooks.append)
    monkeypatch.setattr(inputs, "TRACKER", None)
    monkeypatch.delenv(inputs.ENV, raising=False)
    inputs.install()
    assert inputs.TRACKER is None and hooks == []
    monkeypatch.setenv(inputs.ENV, "1")
    inputs.install()
    inputs.install()
    assert inputs.TRACKER is not None
    assert hooks == [inputs.TRACKER.hook]
