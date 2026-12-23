"""Cross-language guard: the Python worker's wire messages must match the Rust
orchestrator's. The Rust enums in proto.rs are the source of truth;
python/rstest_worker/_internal/messages.py mirrors them as TypedDicts.

Two committed goldens bridge the languages (python/tests/data/):
- `protocol.schema.json`, written by Rust (`proto/tests.rs`): the JSON Schema of
  `Event` (what Rust accepts) and `Command` (what Rust sends). Checked here
  against every payload TypedDict: kinds, keys and required-ness, nested
  structs included.
- `protocol.frames.json`, written here: one fully populated frame per event
  kind, built from the TypedDicts. Rust decodes each strictly (a key it drops
  or a field Python never sends fails `python_frames_decode_strictly`).

After changing either side, regenerate both, Rust first:
    RSTEST_BLESS_SCHEMAS=1 cargo test -p rstest-cli proto
    RSTEST_BLESS_SCHEMAS=1 pytest python/tests/test_protocol_parity.py
"""

import json
import os
import re
import types
import typing
from pathlib import Path
from typing import Literal, get_args, get_origin, get_type_hints, is_typeddict

from rstest_worker._internal import messages

DATA = Path(__file__).parent / "data"
SCHEMA = json.loads((DATA / "protocol.schema.json").read_text(encoding="utf-8"))
FRAMES = DATA / "protocol.frames.json"
PROTOCOL_PY = Path(__file__).parents[1] / "rstest_worker" / "_internal" / "protocol.py"


def _rust_variants(enum: str) -> dict[str, dict | None]:
    """kind -> the Rust payload object schema (None for a unit variant)."""
    out = {}
    for v in SCHEMA[enum]["oneOf"]:
        props = v["properties"]
        out[props["kind"]["const"]] = (
            _object(enum, props["payload"]) if "payload" in props else None
        )
    return out


def _object(enum: str, schema: dict) -> dict | None:
    """The first object schema in `schema`, refs resolved."""
    if "$ref" in schema:
        return _object(enum, SCHEMA[enum]["definitions"][schema["$ref"].rsplit("/", 1)[1]])
    if "properties" in schema or schema.get("type") == "object":
        return schema
    for sub in [schema.get("items"), *schema.get("anyOf", []), *schema.get("oneOf", [])]:
        if isinstance(sub, dict) and (found := _object(enum, sub)) is not None:
            return found
    return None


def _event_payloads() -> dict[str, type]:
    """kind -> payload TypedDict, from `Connection.send`'s @overload stubs."""
    src = PROTOCOL_PY.read_text(encoding="utf-8")
    pairs = re.findall(r'def send\(self, kind: Literal\["([^"]+)"\], payload: m\.(\w+)\)', src)
    return {kind: getattr(messages, name) for kind, name in pairs}


def _command_payloads() -> dict[str, type | None]:
    """kind -> payload TypedDict (None for a unit command), from `messages.Command`."""
    out = {}
    for envelope in get_args(messages.Command):
        hints = get_type_hints(envelope)
        (kind,) = get_args(hints["kind"])
        out[kind] = hints.get("payload")
    return out


def _typeddict_in(hint) -> type | None:
    """The TypedDict a field's annotation holds (`X`, `list[X]`, `X | None`)."""
    if is_typeddict(hint):
        return hint
    for arg in get_args(hint):
        if (td := _typeddict_in(arg)) is not None:
            return td
    return None


def _mismatch(path: str, python: set[str], rust: set[str]) -> str:
    return f"{path}: python-only {sorted(python - rust)}, rust-only {sorted(rust - python)}"


def _diff(enum: str, td: typing.Any, rust: dict, path: str, sender_is_python: bool) -> list[str]:
    """Key and required-ness mismatches between `td` and the Rust object schema."""
    py_keys = set(td.__required_keys__) | set(td.__optional_keys__)
    rust_keys = set(rust.get("properties", {}))
    errs = []
    if py_keys != rust_keys:
        errs.append(_mismatch(path, py_keys, rust_keys))
    # The receiver's required keys must be ones the sender always sends.
    if sender_is_python:
        unsure = set(rust.get("required", [])) - set(td.__required_keys__)
    else:
        unsure = set(td.__required_keys__) - set(rust.get("required", []))
    if unsure:
        errs.append(f"{path}: receiver requires {sorted(unsure)}, sender may omit them")
    hints = get_type_hints(td)
    for key in sorted(py_keys & rust_keys):
        sub = _typeddict_in(hints[key])
        if sub is not None:
            nested = _object(enum, rust["properties"][key])
            if nested is None:
                errs.append(f"{path}.{key}: a TypedDict in python, not an object in rust")
            else:
                errs.extend(_diff(enum, sub, nested, f"{path}.{key}", sender_is_python))
    return errs


def _check(enum: str, payloads: dict, sender_is_python: bool) -> list[str]:
    rust = _rust_variants(enum)
    errs = []
    if set(payloads) != set(rust):
        errs.append(_mismatch("kinds", set(payloads), set(rust)))
    for kind in sorted(set(payloads) & set(rust)):
        td, obj = payloads[kind], rust[kind]
        if td is None or obj is None:
            if (td is None) != (obj is None):
                errs.append(f"{kind}: payload in only one language")
            continue
        errs.extend(_diff(enum, td, obj, kind, sender_is_python))
    return errs


def test_event_payloads_match_rust():
    assert _check("event", _event_payloads(), sender_is_python=True) == []


def test_command_payloads_match_rust():
    assert _check("command", _command_payloads(), sender_is_python=False) == []


def test_kind_literals_match_payload_maps():
    # EventKind/CommandKind are what the worker matches on; each must name
    # exactly the kinds the payload maps above were checked for.
    assert set(get_args(messages.EventKind)) == set(_event_payloads())
    assert set(get_args(messages.CommandKind)) == set(_command_payloads())


def test_kind_literals_are_nonempty():
    # Guards against get_args returning () if EventKind/CommandKind stop being
    # Literal aliases (which would make the parity asserts vacuously pass).
    assert len(get_args(messages.EventKind)) == 25
    assert len(get_args(messages.CommandKind)) == 11


def test_parity_check_catches_drift():
    # The checker itself: a renamed key, an extra key and a dropped required
    # key must each be reported.
    rust = {"properties": {"index": {}, "timeout": {}}, "required": ["index"]}

    class Renamed(typing.TypedDict):
        idx: int
        timeout: float

    class Optional_(typing.TypedDict, total=False):
        index: int
        timeout: float

    assert _diff("event", Renamed, rust, "k", True)
    assert _diff("event", Optional_, rust, "k", True)
    assert not _diff("event", messages.ItemStartPayload, rust, "k", True)


# ---- frames: a fully populated example of every event, for Rust to decode ---

# Fields whose Python annotation is looser than the wire shape (msgpack has no
# tuples, so Rust tuples arrive as fixed-length lists).
_SHAPED = {
    "sections": [["Captured stdout call", "out"]],
    "skip_location": ["tests/test_a.py", 3],
    "locations": [["tests/test_a.py", 3]],
}


def _example(hint, key: str = ""):
    """A non-default value of `hint`, so Rust re-serializes every field."""
    if key in _SHAPED:
        return _SHAPED[key]
    if is_typeddict(hint):
        return {k: _example(h, k) for k, h in sorted(get_type_hints(hint).items())}
    origin, args = get_origin(hint), get_args(hint)
    if origin is list:
        return [_example(args[0])]
    if origin is dict:
        return {"k": _example(args[1])}
    if origin is Literal:
        return args[0]
    if origin in (typing.Union, types.UnionType):
        return _example(next(a for a in args if a is not type(None)))
    return {str: "s", int: 3, float: 1.5, bool: True, object: "v"}[hint]


def _frames() -> str:
    frames = [{"kind": k, "payload": _example(td)} for k, td in sorted(_event_payloads().items())]
    return json.dumps(frames, indent=1, sort_keys=True) + "\n"


def test_frames_match_committed():
    want = _frames()
    if os.environ.get("RSTEST_BLESS_SCHEMAS"):
        FRAMES.write_text(want, encoding="utf-8")
    have = FRAMES.read_text(encoding="utf-8").replace("\r\n", "\n") if FRAMES.exists() else ""
    assert have == want, (
        f"{FRAMES} is stale; regenerate with "
        "RSTEST_BLESS_SCHEMAS=1 pytest python/tests/test_protocol_parity.py, "
        "then run `cargo test -p rstest-cli proto` so Rust decodes the new frames"
    )
