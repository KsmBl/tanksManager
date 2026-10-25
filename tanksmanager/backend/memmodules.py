"""The installed memory modules: type, speed, slots.

This lives in the SMBIOS tables, which only root may read directly. systemd's
udev decodes the memory entries into properties on the dmi device and leaves
them in its database, readable by anyone - the same figures dmidecode prints,
without the privileges.
"""

from __future__ import annotations

import re
from dataclasses import dataclass

UDEV_DMI = "/run/udev/data/+dmi:id"

_DEVICE = re.compile(r"MEMORY_DEVICE_(\d+)_(\w+)")
_UNSET = {"", "Unknown", "Not Specified", "None", "Other"}


@dataclass(slots=True)
class Module:
    locator: str = ""
    size: int = 0
    type: str = ""                  # DDR4, DDR5, LPDDR5 ...
    form: str = ""                  # DIMM, SODIMM ...
    speed: int = 0                  # rated, MT/s
    configured: int = 0             # actually running at, MT/s
    part: str = ""


@dataclass(slots=True)
class MemoryHardware:
    modules: list
    slots: int = 0

    @property
    def type(self) -> str:
        return " / ".join(sorted({m.type for m in self.modules if m.type}))

    @property
    def form(self) -> str:
        return " / ".join(sorted({m.form for m in self.modules if m.form}))

    @property
    def speed(self) -> int:
        """The speed the memory runs at; mixed modules run at the slowest."""
        running = [m.configured or m.speed for m in self.modules]
        return min((s for s in running if s), default=0)

    @property
    def rated(self) -> int:
        return min((m.speed for m in self.modules if m.speed), default=0)


def read_memory_hardware(path: str = UDEV_DMI) -> MemoryHardware | None:
    """None when udev has not recorded anything (no systemd, a VM without
    SMBIOS memory entries) - the caller shows dashes."""
    try:
        with open(path, encoding="utf-8", errors="replace") as fh:
            text = fh.read()
    except OSError:
        return None
    props = {}
    for line in text.splitlines():
        if line.startswith("E:"):
            key, _, value = line[2:].partition("=")
            props[key] = value.strip()

    fields = {}
    for key, value in props.items():
        match = _DEVICE.fullmatch(key)
        if match:
            fields.setdefault(int(match[1]), {})[match[2]] = value

    def number(value):
        try:
            return int(value)
        except (TypeError, ValueError):
            return 0

    modules = []
    for index in sorted(fields):
        f = fields[index]
        # Empty slots are listed too, as PRESENT=0 or with no size.
        if f.get("PRESENT") == "0" or not number(f.get("SIZE")):
            continue

        def clean(name):
            value = f.get(name, "")
            return "" if value in _UNSET else value

        modules.append(Module(
            locator=clean("LOCATOR"), size=number(f.get("SIZE")),
            type=clean("TYPE"), form=clean("FORM_FACTOR"),
            speed=number(f.get("SPEED_MTS")),
            configured=number(f.get("CONFIGURED_SPEED_MTS")),
            part=clean("PART_NUMBER")))
    if not modules:
        return None
    slots = number(props.get("MEMORY_ARRAY_NUM_DEVICES")) or len(fields)
    return MemoryHardware(modules=modules, slots=slots)
