"""What `rstest plugin-check` needs to know about the plugin under test, as
JSON on stdout: its distribution, entry points, command-line flags and what it
paints on the terminal.

Run by rstest as `python -m rstest_worker.pluginprobe <name> <cwd>` with the
environment's own pytest (like `recorder.py`), one process per check. Prints
`{}` when no such distribution is installed.
"""

from __future__ import annotations

import contextlib
import json
import sys
from importlib import metadata
from pathlib import Path
from typing import Any
from urllib.parse import urlparse
from urllib.request import url2pathname


def _installed_from(dist: metadata.Distribution, cwd: str) -> bool:
    """PEP 610: `dist` was installed from the directory `cwd`."""
    try:
        url = json.loads(dist.read_text("direct_url.json") or "{}").get("url", "")
        path = Path(url2pathname(urlparse(url).path)).resolve()
        return url.startswith("file:") and path == Path(cwd).resolve()
    except Exception:
        return False


def _find(name: str, cwd: str) -> metadata.Distribution | None:
    """The distribution installed from `cwd`, else the one named `name`."""
    found = next((d for d in metadata.distributions() if _installed_from(d, cwd)), None)
    if found is not None:
        return found
    try:
        return metadata.distribution(name)
    except metadata.PackageNotFoundError:
        return None


class _FlagRecorder:
    """Stands in for pytest's `Parser` and its option groups, keeping only the
    flag names a `pytest_addoption` hook declares. Anything else the hook calls
    (`addini`, ...) does nothing."""

    def __init__(self) -> None:
        self.flags: set[str] = set()

    def getgroup(self, *_args: Any, **_kwargs: Any) -> _FlagRecorder:
        return self

    def addoption(self, *opts: Any, **_attrs: Any) -> None:
        self.flags.update(str(o) for o in opts)

    def __getattr__(self, name: str) -> Any:
        # `group._addoption` is the pre-8 private spelling some plugins use.
        return self.addoption if name.endswith("addoption") else lambda *_a, **_k: None


def _of(tops: set[str], hook: Any) -> list[Any]:
    """The implementations of `hook` that live in the packages `tops`."""
    return [i for i in hook.get_hookimpls() if i.function.__module__.split(".", 1)[0] in tops]


def _painters(tops: set[str], registered: bool) -> list[str]:
    """What in the packages `tops` draws on the terminal while tests run: a
    `pytest_report_teststatus` hook (its letters and words) or a
    `TerminalReporter` subclass (sugar, instafail, pretty). Classes count
    without being registered, since such plugins register them in
    `pytest_configure`. `pytest_terminal_summary` doesn't count: rstest prints
    what it writes at every worker count."""
    from _pytest.terminal import TerminalReporter

    hook = "pytest_report_teststatus"
    found = {hook} if registered else set()
    for mod_name, mod in list(sys.modules.items()):
        if mod_name.split(".", 1)[0] not in tops:
            continue
        for obj in list(vars(mod).values()):
            if not isinstance(obj, type) or obj.__module__ != mod_name:
                continue
            if issubclass(obj, TerminalReporter):
                found.add(obj.__name__)
            elif hook in vars(obj):
                found.add(hook)
    return sorted(found)


def inspect_plugin(entry_points: list[metadata.EntryPoint]) -> tuple[list[str], list[str]]:
    """The flags these entry points add to pytest's parser and what they paint.
    An entry point that fails to import or register adds what it managed to."""
    from _pytest.config import get_config

    pm = get_config().pluginmanager
    for ep in entry_points:
        # BaseException: a module may call pytest.skip/exit or sys.exit.
        with contextlib.suppress(BaseException):
            pm.register(ep.load(), ep.name)
    tops = {ep.value.split(":", 1)[0].split(".", 1)[0].strip() for ep in entry_points}
    recorder = _FlagRecorder()
    for impl in _of(tops, pm.hook.pytest_addoption):
        args = {"parser": recorder, "pluginmanager": pm}
        with contextlib.suppress(Exception):
            impl.function(*(args[a] for a in impl.argnames))
    painters = _painters(tops, bool(_of(tops, pm.hook.pytest_report_teststatus)))
    return sorted(recorder.flags), painters


def probe(name: str, cwd: str) -> dict[str, Any]:
    dist = _find(name, cwd)
    if dist is None:
        return {}
    eps = [e for e in dist.entry_points if e.group == "pytest11"]
    flags: list[str] = []
    terminal: list[str] = []
    # The identity must survive a pytest whose internals moved.
    with contextlib.suppress(Exception):
        flags, terminal = inspect_plugin(eps)
    return {
        "name": dist.metadata["Name"],
        "version": dist.version,
        "eps": [f"{e.name} = {e.value}" for e in eps],
        "flags": flags,
        "terminal": terminal,
    }


def main() -> None:
    # A plugin that prints on import must not corrupt the document.
    with contextlib.redirect_stdout(sys.stderr):
        doc = probe(sys.argv[1], sys.argv[2])
    print(json.dumps(doc))


if __name__ == "__main__":
    main()
