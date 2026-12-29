"""Every pytest-private name the worker touches, in one place.

pytest promises nothing about these, so a re-vendor that renames or reshapes
one must fail `python/tests/test_private_surface.py` (run against the vendored
copy in CI, and against PyPI's latest in `pytest-upgrade-watch`), not a user's
run. Unit tests elsewhere fake these objects with `SimpleNamespace`, which a
rename passes. The rest of the worker reaches pytest privates only through
this module; that test fails on a private name used anywhere else.
"""

from __future__ import annotations

from typing import Any

from _pytest import config as _config
from _pytest import fixtures as _fixtures
from _pytest.config import _iter_rewritable_modules as iter_rewritable_modules
from _pytest.fixtures import _teardown_yield_fixture as teardown_yield_fixture
from _pytest.terminal import _folded_skips as folded_skips

__all__ = ["folded_skips", "iter_rewritable_modules", "teardown_yield_fixture"]


def config_main() -> Any:
    """`_main(args, plugins, prog)`: pytest.main with the prog in usage
    errors; None if this pytest has none."""
    return getattr(_config, "_main", None)


# Session


def setupstate(session: Any) -> Any:
    """The SetupState: `.stack` is {node: ([finalizers], exc_info | None)},
    outermost first; `.teardown_exact(nextitem)` tears down what `nextitem`
    does not need."""
    return session._setupstate


def fixture_manager(session: Any) -> Any:
    """The FixtureManager, None before pytest's sessionstart."""
    return getattr(session, "_fixturemanager", None)


def collect_methods(session: Any) -> tuple[Any, Any]:
    """`(collect_path(path, path_cache), collect_one_node(node, handle_dupes))`."""
    return session._collect_path, session._collect_one_node


def set_collect_methods(session: Any, collect_path: Any, collect_one_node: Any) -> None:
    session._collect_path = collect_path
    session._collect_one_node = collect_one_node


# FixtureManager


def fixturedefs_by_node(fm: Any) -> dict[str, dict[Any, list[Any]]]:
    """{argname: {node: [FixtureDef]}}, the node a conftest/plugin was parsed under."""
    return fm._arg2node2fixturedefs


def fixturedefs_by_nodeid(fm: Any) -> dict[str, dict[str, list[Any]]]:
    """{argname: {nodeid: [FixtureDef]}}, legacy nodeid-keyed registrations."""
    return fm._arg2nodeid2fixturedefs


def pending_conftests(fm: Any) -> dict[Any, Any] | None:
    """{directory: conftest module} whose fixtures pytest >= 9.1 holds until
    the Directory is collected; None on older pytest."""
    return getattr(fm, "_pending_conftests", None)


def patch_fixture_lookups(getfixturedefs: Any, get_all_fixture_defs_for_node: Any) -> None:
    """Replace FixtureManager's node-keyed lookups (see fixturecompat)."""
    _fixtures.FixtureManager.getfixturedefs = getfixturedefs
    _fixtures.FixtureManager._get_all_fixture_defs_for_node = get_all_fixture_defs_for_node


def load_conftests(pm: Any, directory: Any, importmode: Any, rootpath: Any, namespace: Any) -> None:
    """Import `directory`'s conftest.py files (and its parents') as pytest's
    collection would."""
    pm._loadconftestmodules(
        directory, importmode, rootpath=rootpath, consider_namespace_packages=namespace
    )


# Fixtures, items, requests


def fixture_finalizers(fixturedef: Any) -> list[Any] | None:
    """The finalizers queued on a FixtureDef (yield teardown, addfinalizer)."""
    return getattr(fixturedef, "_finalizers", None)


def active_fixture_defs(request: Any) -> dict[str, Any] | None:
    """{argname: FixtureDef} set up so far for this request's item."""
    return getattr(request, "_fixture_defs", None)


def fixtureinfo(item: Any) -> Any:
    """The item's FuncFixtureInfo (`names_closure`, `name2fixturedefs`), or None."""
    return getattr(item, "_fixtureinfo", None)


# Hooks (pluggy)


def drop_hookimpls(hook: Any, keep: Any) -> None:
    """Remove every implementation of `hook` but `keep`'s; the plugins stay
    registered for their other hooks."""
    for impl in hook.get_hookimpls():
        if impl.plugin is not keep:
            hook._remove_plugin(impl.plugin)


# Other plugins' state


def cache_dir(cache: Any) -> Any:
    """The cacheprovider's `.pytest_cache` path."""
    return cache._cachedir


def terminal_writer(reporter: Any) -> Any:
    return reporter._tw


def set_terminal_writer(reporter: Any, writer: Any) -> None:
    reporter._tw = writer


def rewrite_names(hook: Any) -> tuple[set[str], set[str]]:
    """The AssertionRewritingHook's (already rewritten, marked for rewrite)."""
    return set(hook._rewritten_names), set(hook._must_rewrite)


def subtest_description(report: Any) -> Any:
    """A subtest report's description callable: pytest's own subtests
    (private) or the pytest-subtests plugin (public); None if neither."""
    return getattr(report, "_sub_test_description", None) or getattr(
        report, "sub_test_description", None
    )
