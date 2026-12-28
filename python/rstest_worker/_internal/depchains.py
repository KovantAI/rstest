"""pytest-dependency chains: tests linked by `@pytest.mark.dependency(depends=...)`.

pytest-dependency keeps each test's outcome in the process that ran it, so a
dependent test on another worker than its dependency is skipped even when the
dependency passed. The orchestrator keeps each chain on one worker, in
collection order; this module finds the chains, mirroring the plugin's own
name rules (`pytest_dependency.DependencyManager`):

- a test registers its outcome only if it carries the `dependency` mark (or
  the `automark_dependency` ini option is on), under `name=` if given, else
  under a per-scope name: the nodeid for session and package, the part after
  `file.py::` for module, the part after `Class::` for class;
- a dependent's `depends` names are looked up among the tests that share its
  scope node (the whole session, its package, module or class).

Only tests a `depends` entry actually names are linked, so one dependency
doesn't pin a whole file to one worker. pytest-order / pytest-ordering links
(`orderchains`) join the same chains.
"""

from __future__ import annotations

import sys
from typing import Any

from rstest_worker._internal import orderchains


def _scope_classes() -> dict[str, Any]:
    import pytest

    return {
        "session": pytest.Session,
        "package": pytest.Package,
        "module": pytest.Module,
        "class": pytest.Class,
    }


def _automark(config: Any) -> bool:
    """The plugin's `automark_dependency` ini: every test registers."""
    try:
        return bool(config.getini("automark_dependency"))
    except ValueError:  # an older plugin without the ini key
        return False


def _name(nodeid: str, scope: str) -> str | None:
    """The plugin's default name for a test in `scope`."""
    nodeid = nodeid.replace("::()::", "::")
    if scope in ("session", "package"):
        return nodeid
    parts = nodeid.split("::", 2 if scope == "class" else 1)
    want = 3 if scope == "class" else 2
    return parts[-1] if len(parts) == want else None


def chains(items: list[Any], config: Any) -> dict[str, int]:  # noqa: C901 - one union-find
    """`{index: chain root index}` for the linked tests in `items`, empty when
    neither pytest-dependency nor an ordering plugin is loaded. Keys are
    stringified indices (the wire format of `groups`); only tests that share
    a chain with at least one other test appear. A `depends` name that matches no test (deselected,
    `--changed`, a typo) links nothing: the plugin skips that dependent, with
    a reason naming the missing test, as under plain pytest."""
    order_links = orderchains.links(items, config)
    dependency = "pytest_dependency" in sys.modules
    if not dependency and not order_links:
        return {}
    automark = dependency and _automark(config)
    classes = _scope_classes()
    parent = list(range(len(items)))

    def find(i: int) -> int:
        while parent[i] != i:
            parent[i] = parent[parent[i]]
            i = parent[i]
        return i

    def union(a: int, b: int) -> None:
        ra, rb = find(a), find(b)
        if ra != rb:
            # The earlier test is the root: chain order is collection order.
            parent[max(ra, rb)] = min(ra, rb)

    def scope_node(item: Any, scope: str) -> Any:
        return item.getparent(classes[scope]) if scope in classes else None

    # (scope, id(scope node), name) -> indices registering under that name.
    registry: dict[tuple[str, int, str], list[int]] = {}
    marks: list[Any] = []
    for i, item in enumerate(items):
        mark = item.get_closest_marker("dependency") if dependency else None
        marks.append(mark)
        if mark is None and not automark:
            continue
        given = mark.kwargs.get("name") if mark is not None else None
        for scope in classes:
            node = scope_node(item, scope)
            if node is None:
                continue
            name = given if given is not None else _name(item.nodeid, scope)
            if name is not None:
                registry.setdefault((scope, id(node), name), []).append(i)

    for i, (item, mark) in enumerate(zip(items, marks, strict=True)):
        if mark is None:
            continue
        depends = mark.kwargs.get("depends") or []
        if not depends:
            continue
        scope = mark.kwargs.get("scope", "module")
        node = scope_node(item, scope)
        if node is None:
            continue
        for name in depends:
            for t in registry.get((scope, id(node), name), ()):
                union(i, t)

    for a, b in order_links:
        union(a, b)

    roots = [find(i) for i in range(len(items))]
    sizes: dict[int, int] = {}
    for r in roots:
        sizes[r] = sizes.get(r, 0) + 1
    return {str(i): r for i, r in enumerate(roots) if sizes[r] > 1}
