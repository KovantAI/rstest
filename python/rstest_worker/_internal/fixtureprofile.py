"""Fixture profiling for `StreamPlugin`: per-fixture setup / teardown times
(`fixture_times`), wide-scope setup costs per scope node (`scope_costs`), each
test's declared fixtures, and the doctor's scope-promotion advisor (which
function-scoped fixtures return the same immutable value every call)."""

from __future__ import annotations

import hashlib
import inspect
import time
from typing import TYPE_CHECKING, Any

import pytest

from rstest_worker._internal import pytest_private as pp
from rstest_worker._internal.leakcheck import _fixture_key

if TYPE_CHECKING:
    from rstest_worker._internal import messages as m


# Sentinel for "no value fingerprinted yet" in the scope-promotion tracker.
_UNSET = object()

# Fixture scopes whose setup is costed per scope node (`scope_costs`). The
# session's nodeid is "" (a rootdir package's too), so its cost is what each
# worker pays once.
_COSTED_SCOPES = ("session", "package", "module", "class")

# Scope-promotion fingerprinting only accepts immutable builtin values:
# exact scalar types, and tuples/frozensets of them. Anything else (a fresh
# `[]`, a mock, a DataFrame, a lazy QuerySet, a user object) can't be proven
# safe to share by looking at it, and calling its repr runs user code.
_FP_SCALARS = frozenset({str, bytes, int, float, bool, complex, type(None)})
# Total items walked per value (cost cap).
_FP_MAX_ITEMS = 10_000


def _fp_encode(value: Any, budget: list[int]) -> str | None:
    t = type(value)
    if t in _FP_SCALARS:
        # Type-tagged so 1, 1.0 and True stay distinct; builtin reprs are
        # deterministic and run no user code.
        return f"{t.__name__}:{value!r}"
    if t is tuple or t is frozenset:
        budget[0] -= len(value)
        if budget[0] < 0:
            return None
        parts = []
        for item in value:
            enc = _fp_encode(item, budget)
            if enc is None:
                return None
            parts.append(enc)
        if t is frozenset:
            parts.sort()  # iteration order is not part of the value
        return f"{t.__name__}({','.join(parts)})"
    return None


def _fixture_fingerprint(value: Any) -> str | None:
    """A stable-across-calls fingerprint of a fixture's produced value, for
    the scope-promotion advisor, or None when the value can't be proven safe
    to share. Only immutable builtin values qualify (see ``_FP_SCALARS``);
    everything else, and ``None`` itself, returns None. ``None`` is excluded
    because side-effect-only fixtures (reset a global, truncate tables)
    return it every call. None is conservative: the fixture is then never
    flagged constant."""
    if value is None:
        return None
    try:
        enc = _fp_encode(value, [_FP_MAX_ITEMS])
    except (RecursionError, ValueError):
        # ValueError: int repr past sys.get_int_max_str_digits() (3.11+).
        return None
    if enc is None:
        return None
    return hashlib.blake2b(enc.encode("utf-8", "surrogatepass"), digest_size=16).hexdigest()


def _promotable_setup(fixturedef: Any, request: Any, finalizers_before: int | None) -> bool:
    """Whether this successful function-scoped setup could run once per
    session instead: no per-test teardown and no narrower-scoped inputs."""
    # cached_result is (value, cache_key, exc_info). A failed or skipped
    # setup stores (None, key, exc_info): no real value to judge.
    cached = getattr(fixturedef, "cached_result", None)
    if cached is None or cached[2] is not None:
        return False
    func = getattr(fixturedef, "func", None)
    if _is_param_arg(fixturedef):
        return False
    # Per-test teardown (yield, or request.addfinalizer) does work a constant
    # value can't vouch for. pytest queues both on fixturedef._finalizers
    # during setup; fall back to the yield check if that's unavailable.
    if inspect.isgeneratorfunction(func) or inspect.isasyncgenfunction(func):
        return False
    finalizers = pp.fixture_finalizers(fixturedef)
    if (
        finalizers_before is not None
        and finalizers is not None
        and len(finalizers) != finalizers_before
    ):
        return False
    # Promoting to session scope requires session-scoped inputs; anything
    # narrower (monkeypatch, tmp_path, a per-test DB) would raise
    # ScopeMismatch, and its per-test effects are the point.
    active = pp.active_fixture_defs(request)
    for name in getattr(fixturedef, "argnames", ()):
        if name == "request":
            continue
        dep = active.get(name) if isinstance(active, dict) else None
        if dep is None or dep.scope != "session":
            return False
    return True


def _is_param_arg(fixturedef: Any) -> bool:
    """`@pytest.mark.parametrize` args are served by a synthetic
    function-scoped fixturedef: not a fixture anyone wrote."""
    func = getattr(fixturedef, "func", None)
    return getattr(func, "__name__", "") == "get_direct_param_fixture_func"


def _declared_fixtures(item: Any) -> list[str]:
    """The fixtures `item` requests (its closure, autouse included), as
    `baseid::argname`: the definition that wins the override chain, plus each
    overridden one it reaches by requesting its own name (`def db(db)`), so
    an overridden autouse fixture still counts the tests it serves. A
    fixture fetched with `request.getfixturevalue` is not listed, nor are
    parametrize args."""
    info = pp.fixtureinfo(item)
    if info is None:
        return []
    out = []
    for name in info.names_closure:
        defs = info.name2fixturedefs.get(name)
        if not defs or name == "request" or _is_param_arg(defs[-1]):
            continue
        i = len(defs) - 1
        out.append(_fixture_key(defs[i])[0])
        while i > 0 and name in defs[i].argnames:
            i -= 1
            out.append(_fixture_key(defs[i])[0])
    return out


def _spy_dynamic_fetches(request: Any, frame: list[bool]) -> bool:
    """Shadow ``request.getfixturevalue`` so a fixture body fetching a
    narrower-scoped fixture taints ``frame``. The nested-setup check in
    ``pytest_fixture_setup`` misses a fetch pytest serves from its cache (the
    test already requested ``tmp_path``), since no setup hook fires. Returns
    whether the spy was installed (undo with ``del request.getfixturevalue``)."""
    orig = getattr(request, "getfixturevalue", None)
    if not callable(orig):
        return False

    def getfixturevalue(argname: str) -> Any:
        value = orig(argname)
        if argname != "request":
            active = pp.active_fixture_defs(request)
            dep = active.get(argname) if isinstance(active, dict) else None
            if dep is None or dep.scope != "session":
                frame[0] = True
        return value

    try:
        request.getfixturevalue = getfixturevalue
    except AttributeError:
        return False
    return True


class FixtureProfileMixin:
    """`StreamPlugin`'s fixture profiling. A mixin, not a plugin of its own, so
    its hooks stay on the one registered StreamPlugin instance, in the same
    order relative to each other and to third-party plugins. Expects
    `self._conn` and `self._doctor` from StreamPlugin."""

    _conn: Any
    _doctor: bool

    def _init_fixture_profile_state(self) -> None:
        # (baseid::argname, scope) -> [count, secs, all_constant, first_fingerprint].
        # all_constant/first_fingerprint track the scope-promotion advisor:
        # only function-scoped fixtures whose value fingerprints identically on
        # every call stay `all_constant`.
        self._fixtures: dict[tuple[str, str], list[Any]] = {}
        # Always on: module/class nodeid -> argname -> [setups, secs] of its
        # module- and class-scoped fixtures. The orchestrator keeps the tests
        # of a costly scope on one worker (fixture-cost-aware dispatch).
        self._scope_costs: dict[str, dict[str, list[Any]]] = {}
        # Always on: (baseid::argname, scope) -> [setups, setup secs, teardown
        # secs], sent at session finish for the run history (fixture_times).
        self._fixture_times: dict[tuple[str, str], list[Any]] = {}
        # id(fixturedef) -> perf_counter at the start of its teardown.
        self._teardown_started: dict[int, float] = {}
        # nodeid -> its declared fixtures (baseid::argname), for its setup report.
        self._uses: dict[str, list[str]] = {}
        # Seconds the doctor's own bookkeeping took inside fixture setup hooks
        # (fingerprinting the value, mostly), kept out of fixture_times.
        self._overhead = 0.0
        # Seconds of those setups since the current item's logstart, shipped
        # on its setup report so the orchestrator learns the test's own
        # (function fixture) setup apart from the wide fixtures it set up first.
        self._wide_setup = 0.0
        # Wide setups in progress: one fetched from another's body (a dynamic
        # request.getfixturevalue) is already inside the outer one's time.
        self._wide_depth = 0
        # The same for teardown: seconds since the last non-teardown report,
        # shipped on the teardown report, and wide teardowns in progress.
        self._wide_teardown = 0.0
        self._wide_teardown_depth = 0
        # Doctor: one frame per fixture setup in progress, innermost last. A
        # frame is [tainted]; a narrower-than-session setup starting inside it
        # (request.getfixturevalue in the body) taints every enclosing frame.
        self._setup_stack: list[list[bool]] = []

    @pytest.hookimpl(wrapper=True)
    def pytest_fixture_setup(self, fixturedef, request):
        if fixturedef.argname == "request":
            return (yield)
        if _is_param_arg(fixturedef):
            return (yield from self._fixture_setup(fixturedef, request))
        t0 = time.perf_counter()
        overhead0 = self._overhead
        try:
            return (yield from self._fixture_setup(fixturedef, request))
        finally:
            spent = time.perf_counter() - t0 - (self._overhead - overhead0)
            self._time_fixture(fixturedef, spent)

    def _time_fixture(self, fixturedef, secs: float) -> None:
        # Every run, every scope: per fixture `baseid::argname` (so same-named
        # fixtures from two conftests stay apart), setups, setup and teardown
        # seconds. Setup is self time except for fixtures it fetched with
        # request.getfixturevalue. Teardown starts with a finalizer added after
        # the fixture's own (finalizers run last-added first) and ends at
        # pytest_fixture_post_finalizer, which pytest runs after all of them.
        key = _fixture_key(fixturedef)
        entry = self._fixture_times.setdefault(key, [0, 0.0, 0.0])
        entry[0] += 1
        entry[1] += secs
        fixturedef.addfinalizer(lambda: self._start_teardown(fixturedef))

    def _start_teardown(self, fixturedef) -> None:
        self._wide_teardown_depth += fixturedef.scope in _COSTED_SCOPES
        self._teardown_started[id(fixturedef)] = time.perf_counter()

    def pytest_fixture_post_finalizer(self, fixturedef, request):
        t0 = self._teardown_started.pop(id(fixturedef), None)
        if t0 is None:
            return
        secs = time.perf_counter() - t0
        if fixturedef.scope in _COSTED_SCOPES:
            self._wide_teardown_depth -= 1
            # One finished from another's teardown is inside the outer's time.
            if not self._wide_teardown_depth:
                self._wide_teardown += secs
        entry = self._fixture_times.get(_fixture_key(fixturedef))
        if entry is not None:
            entry[2] += secs

    def _fixture_setup(self, fixturedef, request):
        if not self._doctor:
            if fixturedef.scope not in _COSTED_SCOPES:
                return (yield)
            t0 = time.perf_counter()
            self._wide_depth += 1
            try:
                return (yield)
            finally:
                self._wide_depth -= 1
                self._add_scope_cost(fixturedef, request, time.perf_counter() - t0)
        t_book = time.perf_counter()
        fins = pp.fixture_finalizers(fixturedef)
        fins_before = len(fins) if fins is not None else None
        # Declared argnames are set up before this hook runs, so anything that
        # starts while a frame is open was fetched dynamically from its body.
        if fixturedef.scope != "session":
            for frame in self._setup_stack:
                frame[0] = True
        frame = [False]
        self._setup_stack.append(frame)
        spied = fixturedef.scope == "function" and _spy_dynamic_fetches(request, frame)
        wide = fixturedef.scope in _COSTED_SCOPES
        self._wide_depth += wide
        t0 = time.perf_counter()
        self._overhead += t0 - t_book
        try:
            return (yield)
        finally:
            t_book = time.perf_counter()
            self._wide_depth -= wide
            if spied:
                del request.getfixturevalue
            self._setup_stack.pop()
            self._add_scope_cost(fixturedef, request, time.perf_counter() - t0)
            # Keyed like fixture_times, which the doctor joins this onto.
            key = _fixture_key(fixturedef)
            entry = self._fixtures.setdefault(key, [0, 0.0, True, _UNSET])
            entry[0] += 1
            entry[1] += time.perf_counter() - t0
            # Value-identity tracking only matters for function-scoped fixtures
            # (the only promotion candidates); wider scopes are already shared.
            if fixturedef.scope != "function":
                entry[2] = False
            elif entry[2]:
                ok = not frame[0] and _promotable_setup(fixturedef, request, fins_before)
                fp = _fixture_fingerprint(fixturedef.cached_result[0]) if ok else None
                if fp is None:
                    entry[2] = False
                elif entry[3] is _UNSET:
                    entry[3] = fp
                elif entry[3] != fp:
                    entry[2] = False
            self._overhead += time.perf_counter() - t_book

    def _add_scope_cost(self, fixturedef, request, secs: float) -> None:
        if fixturedef.scope not in _COSTED_SCOPES:
            return
        if not self._wide_depth:
            self._wide_setup += secs
        node = getattr(request, "node", None)
        if node is None:
            return
        entry = self._scope_costs.setdefault(node.nodeid, {}).setdefault(
            fixturedef.argname, [0, 0.0]
        )
        entry[0] += 1
        entry[1] += secs

    def _send_fixture_profile(self) -> None:
        if self._scope_costs:
            # A scope with two costly fixtures is set up once, not twice: count
            # its setups by its most-set-up fixture, add up their seconds.
            costs: list[m.ScopeCost] = [
                {
                    "key": key,
                    "total": round(sum(t for _, t in fx.values()), 4),
                    "count": max(c for c, _ in fx.values()),
                }
                for key, fx in self._scope_costs.items()
            ]
            self._conn.send("scope_costs", {"costs": costs})
        if self._doctor and self._fixtures:
            fixtures: list[m.FixtureStat] = [
                {
                    "name": name,
                    "scope": scope,
                    "count": c,
                    "total": round(t, 4),
                    # Function-scoped and the value never varied across the
                    # calls this worker saw. Not gated on c >= 2: a worker that
                    # ran it once has no evidence against, and must not veto
                    # the merge; `repeated` carries the evidence instead.
                    # An _UNSET fingerprint means tracking never completed
                    # (setup interrupted): no evidence, and not serializable.
                    "constant": (cand := bool(scope == "function" and const and fp is not _UNSET)),
                    # This session compared at least two values.
                    "repeated": cand and c >= 2,
                    # Setup seconds session scope would have skipped in this
                    # session: every call after the first.
                    "redundant": (c - 1) * t / c if cand and c >= 2 else 0.0,
                    # The value itself, so the CLI can veto a fixture whose
                    # value differs between workers (e.g. derived from
                    # request.module under --dist loadfile). Deterministic
                    # across processes: a digest of builtin values only.
                    "fingerprint": fp if cand else None,
                }
                for (name, scope), (c, t, const, fp) in self._fixtures.items()
            ]
            self._conn.send("doctor_fixtures", {"fixtures": fixtures})
        if self._fixture_times:
            times: list[m.FixtureTime] = [
                {
                    "fixture": name,
                    "scope": scope,
                    "count": c,
                    "setup": round(su, 6),
                    "teardown": round(td, 6),
                }
                for (name, scope), (c, su, td) in self._fixture_times.items()
            ]
            self._conn.send("fixture_times", {"fixtures": times})
