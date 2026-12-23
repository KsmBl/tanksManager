"""Snapshots as JSON lines, for a window showing another machine.

Only plain values travel. A record is rebuilt into one of the classes known
here, never into whatever the other end names, so a machine that sends data
cannot make this one run code. psutil's named tuples (memory, swap) come back
as plain records read by attribute, as the window reads them.
"""

from __future__ import annotations

import dataclasses
import json
import types

from .drives import DriveInfo
from .gpu import GpuInfo
from .memmodules import MemoryHardware, Module
from .sampler import NicInfo, ProcInfo, Snapshot, SwapDev, SystemSnapshot, ZramDev

KNOWN = {cls.__name__: cls for cls in (
    Snapshot, SystemSnapshot, ProcInfo, NicInfo, SwapDev, ZramDev,
    DriveInfo, GpuInfo, MemoryHardware, Module,
)}


def encode(obj):
    if dataclasses.is_dataclass(obj) and not isinstance(obj, type):
        out = {"@": type(obj).__name__}
        for f in dataclasses.fields(obj):
            out[f.name] = encode(getattr(obj, f.name))
        return out
    if isinstance(obj, tuple) and hasattr(obj, "_fields"):  # psutil's named tuples
        out = {"@": "record"}
        for key, value in zip(obj._fields, obj):
            out[key] = encode(value)
        return out
    if isinstance(obj, dict):
        return {"@": "dict", "items": [[encode(k), encode(v)] for k, v in obj.items()]}
    if isinstance(obj, (list, tuple, set, frozenset)):
        return [encode(v) for v in obj]
    return obj


def decode(value):
    if isinstance(value, list):
        return [decode(v) for v in value]
    if not isinstance(value, dict):
        return value
    kind = value.get("@")
    if kind == "dict":
        return {_key(decode(k)): decode(v) for k, v in value.get("items", [])}
    fields = {k: decode(v) for k, v in value.items() if k != "@"}
    if kind == "record":
        return types.SimpleNamespace(**{k: v for k, v in fields.items() if k.isidentifier()})
    cls = KNOWN.get(kind)
    if cls is None:
        raise ValueError(f"not a record this side knows: {kind!r}")
    names = {f.name for f in dataclasses.fields(cls)}
    if not set(fields) <= names:
        raise ValueError(f"{kind} has no fields {sorted(set(fields) - names)}")
    return cls(**fields)


def _key(key):
    return tuple(key) if isinstance(key, list) else key  # a dict key must stay hashable


def dumps(message) -> bytes:
    return json.dumps(message, separators=(",", ":")).encode() + b"\n"


def loads(line):
    return json.loads(line)
