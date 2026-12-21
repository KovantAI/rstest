"""pytest-order / pytest-ordering / pytest-pytestrail chains: tests whose run
order a plugin sets.

Both plugins sort the items in `pytest_collection_modifyitems`, so every
worker collects the sorted list, but under the pool the order only holds
among the tests one worker runs. Each pair returned here joins one chain
(see `depchains.chains`), which the orchestrator keeps on one worker in
collection order, i.e. the plugin's sorted order:

- pytest-ordering: every test with a `run(order=N)` mark (the plugin turns
  `first`, `last`, ... into one) is in one session-wide chain;
- pytest-order: tests with an index (`order(N)`, `order("first")`, an
  `--order-marker-prefix` mark) form one chain per `--order-scope` unit
  (session, module or class); a `before=`/`after=` mark, or a
  pytest-dependency mark the plugin orders, links the two tests it names, as
  the plugin's own `Sorter` resolves them;
- pytest-pytestrail: the steps of one `steps_case` (`pytestrail_case(id,
  step=N)` marks), which the plugin sorts by step and reports as one result
  when the last step's report arrives, so all of them must be in one process.

Order relative to unmarked tests (`last` after every other test) is not kept
under the pool: the chain runs on one worker while the rest run on others.
"""

from __future__ import annotations

import contextlib
import io
import itertools
import sys
import warnings
from typing import Any


def _chain(indices: list[int]) -> list[tuple[int, int]]:
    return list(itertools.pairwise(indices))


def _ordering_links(items: list[Any]) -> list[tuple[int, int]]:
    def ordered(item: Any) -> bool:
        mark = item.get_closest_marker("run")
        return mark is not None and mark.kwargs.get("order") is not None

    return _chain([i for i, item in enumerate(items) if ordered(item)])


def _order_links(items: list[Any], config: Any) -> list[tuple[int, int]]:
    try:
        from pytest_order.settings import Scope
        from pytest_order.sorter import Sorter, class_item_groups, module_item_groups

        with warnings.catch_warnings(), contextlib.redirect_stdout(io.StringIO()):
            # The plugin already warned (or failed) about these at
            # modifyitems; with its error flags on, `collect_markers` would
            # also add a failing fixture to the items a second time.
            warnings.simplefilter("ignore")
            sorter = Sorter(config, items)
            # pytest-order annotates this `str`, but it is a store_true bool.
            sorter.settings.error_on_failed_ordering = False  # ty: ignore[invalid-assignment]
            sorter.settings.fail_all_on_failed_ordering = False
            sorter.collect_markers()
        pos = {id(w): i for i, w in enumerate(sorter.items)}
        out = [
            (pos[id(m.item)], pos[id(m.item_to_move)]) for m in sorter.rel_marks + sorter.dep_marks
        ]
        groups = {
            Scope.MODULE: module_item_groups,
            Scope.CLASS: class_item_groups,
        }.get(sorter.settings.scope, lambda ws: {"": ws})(sorter.items)
        for ws in groups.values():
            out += _chain([pos[id(w)] for w in ws if w.order is not None])
        return out
    except Exception:  # a pytest-order internals change
        # Coarser fallback: every test with an `order` mark in one chain.
        return _chain([i for i, it in enumerate(items) if it.get_closest_marker("order")])


def _pytestrail_links(items: list[Any]) -> list[tuple[int, int]]:
    # The plugin's modifyitems sets `pytestrail_case` on each marked item.
    steps: dict[Any, list[int]] = {}
    for i, item in enumerate(items):
        case = getattr(item, "pytestrail_case", None)
        if case is not None and getattr(case, "step", None) is not None:
            steps.setdefault(case.case_id, []).append(i)
    return [pair for indices in steps.values() for pair in _chain(indices)]


def links(items: list[Any], config: Any) -> list[tuple[int, int]]:
    """Index pairs of `items` that must run on one worker, in collection order.
    Empty when none of the plugins is loaded."""
    out = []
    if "pytest_pytestrail" in sys.modules:
        out += _pytestrail_links(items)
    if "pytest_ordering" in sys.modules:
        out += _ordering_links(items)
    if "pytest_order" in sys.modules:
        out += _order_links(items, config)
    return out
