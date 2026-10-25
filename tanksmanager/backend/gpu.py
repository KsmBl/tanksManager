"""GPU telemetry.

Linux has no single source for this, so three are tried in order:

  1. ``device/gpu_busy_percent``  - amdgpu exposes it directly, no root needed
  2. DRM ``fdinfo`` accounting    - i915/xe/amdgpu/panfrost and friends publish
                                    per-engine busy nanoseconds per open client
  3. ``nvidia-smi``               - the proprietary stack

The fdinfo route only sees processes this user is allowed to inspect, which on
a desktop is the interesting ones. A full scan of /proc measures about 7ms, so
it is cheap enough to do on every sample from the worker thread.
"""

from __future__ import annotations

import functools
import os
import shutil
import subprocess
import time
from dataclasses import dataclass, field

VENDORS = {
    "0x8086": "Intel", "0x1002": "AMD", "0x1022": "AMD",
    "0x10de": "NVIDIA", "0x15ad": "VMware", "0x1af4": "Red Hat",
    "0x1414": "Microsoft", "0x13b5": "ARM", "0x5143": "Qualcomm",
}

# Windows names the engines 3D / Copy / Video Decode / Video Encode; the
# kernel uses the driver's own vocabulary. Intel's video engines (vcs) do
# both directions, so they get a label that says so; AMD and NVIDIA report
# the two separately.
ENGINE_LABELS = {
    "render": "3D", "rcs": "3D", "gfx": "3D",
    "compute": "Compute", "ccs": "Compute",
    "copy": "Copy", "bcs": "Copy", "blitter": "Copy", "dma": "Copy",
    "video-enhance": "Video Enhance", "vecs": "Video Enhance",
    "vpe": "Video Enhance",
    "video": "Video Encode/Decode", "vcs": "Video Encode/Decode",
    "dec": "Video Decode", "enc": "Video Encode",
    "jpeg": "JPEG", "ofa": "Optical Flow",
}
# The order the engine graphs are laid out in; anything else follows.
ENGINE_ORDER = ["3D", "3D / Compute", "Compute", "Copy", "Video Decode",
                "Video Encode", "Video Encode/Decode", "Video Enhance", "JPEG",
                "Optical Flow"]

# What nvidia-smi is asked for, and the engine each utilisation reads into.
NVIDIA_FIELDS = ("pci.bus_id", "utilization.gpu", "memory.used",
                 "memory.total", "clocks.sm", "temperature.gpu",
                 "utilization.encoder", "utilization.decoder",
                 "utilization.jpeg", "utilization.ofa")
NVIDIA_ENGINES = {
    # utilization.gpu is any kernel running at all - graphics or CUDA.
    "utilization.gpu": "3D / Compute",
    "utilization.encoder": "Video Encode",
    "utilization.decoder": "Video Decode",
    "utilization.jpeg": "JPEG",
    "utilization.ofa": "Optical Flow",
}


def engine_sort_key(label: str):
    try:
        return (ENGINE_ORDER.index(label), label)
    except ValueError:
        return (len(ENGINE_ORDER), label)


@dataclass(slots=True)
class GpuInfo:
    key: str
    name: str
    driver: str
    pdev: str
    busy: float = 0.0                       # headline utilisation, 0..100
    engines: dict = field(default_factory=dict)   # label -> percent
    mem_used: int = 0
    mem_total: int = 0
    freq: float = 0.0
    freq_max: float = 0.0
    temp: float = 0.0
    clients: int = 0
    source: str = ""                        # how busy was measured
    note: str = ""


def _read(path, default=""):
    try:
        with open(path, "r", encoding="utf-8", errors="replace") as fh:
            return fh.read().strip()
    except OSError:
        return default


def _read_int(path, default=0):
    value = _read(path)
    try:
        return int(value.split()[0])
    except (ValueError, IndexError):
        return default


# Where distributions keep the PCI ID database lspci itself reads.
PCI_IDS = ("/usr/share/hwdata/pci.ids", "/usr/share/misc/pci.ids",
           "/usr/share/pci.ids")


@functools.lru_cache(maxsize=None)
def _pci_name(vendor: str, device: str, paths=PCI_IDS) -> str:
    """Human readable name for a PCI vendor/device pair, "" if unknown.

    This used to come from `lspci`, but lspci reads every device's config
    space, and on a laptop that wakes a discrete GPU out of runtime suspend:
    two seconds and more of startup spent waiting for the card to power up,
    and battery spent on it too. The IDs are in sysfs and the names in the
    same database lspci uses, so looking them up never touches the hardware.
    """
    vendor = vendor.lower().removeprefix("0x")
    device = device.lower().removeprefix("0x")
    for path in paths:
        try:
            fh = open(path, encoding="utf-8", errors="replace")
        except OSError:
            continue
        with fh:
            vendor_name = None
            for line in fh:
                if vendor_name is None:
                    if line.startswith(vendor + "  "):
                        vendor_name = line[len(vendor):].strip()
                    continue
                if line.startswith("#"):
                    continue                # comments sit inside vendor blocks
                if not line.startswith("\t"):
                    break                   # past this vendor's devices
                if line.startswith("\t" + device + "  "):
                    vendor_name = (vendor_name.replace(" Corporation", "")
                                   .replace(" Inc.", ""))
                    return f"{vendor_name} {line[len(device) + 1:].strip()}"
            if vendor_name is not None:
                return ""                   # known vendor, unknown device
    return ""


def _engine_label(raw: str) -> str:
    key = raw.lower()
    if key in ENGINE_LABELS:
        return ENGINE_LABELS[key]
    for prefix, label in ENGINE_LABELS.items():
        if key.startswith(prefix):
            return label
    return raw.replace("-", " ").title()


_UNITS = {"": 1, "B": 1, "KIB": 1 << 10, "MIB": 1 << 20, "GIB": 1 << 30}


def parse_nvidia_smi(out: str) -> dict:
    """nvidia-smi CSV, one line per card, in NVIDIA_FIELDS order.

    Older drivers and smaller cards answer [N/A] for the engines they do not
    have or cannot meter; those are left out rather than read as zero.
    """
    stats = {}
    for line in out.splitlines():
        parts = [p.strip() for p in line.split(",")]
        if len(parts) < 6:
            continue
        row = dict(zip(NVIDIA_FIELDS, parts))

        def number(field):
            try:
                return float(row.get(field, ""))
            except ValueError:
                return None

        busy = number("utilization.gpu")
        if busy is None:
            continue
        engines = {}
        for field, label in NVIDIA_ENGINES.items():
            value = number(field)
            if value is not None:
                engines[label] = value
        # nvidia-smi writes the PCI domain with eight digits
        # (00000000:01:00.0) where sysfs uses four (0000:01:00.0).
        stats[parts[0].lower()[-12:]] = {
            "busy": busy,
            "mem_used": int(number("memory.used") or 0) << 20,
            "mem_total": int(number("memory.total") or 0) << 20,
            "freq": number("clocks.sm") or 0.0,
            "temp": number("temperature.gpu") or 0.0,
            "engines": engines,
        }
    return stats


def _fdinfo_bytes(value: str) -> int:
    """'13752 KiB' -> bytes. The DRM fdinfo spec allows a unit suffix."""
    number, _, unit = value.partition(" ")
    try:
        return int(number) * _UNITS.get(unit.strip().upper(), 1)
    except ValueError:
        return 0


def scan_fdinfo(proc_root="/proc") -> tuple:
    """Walk /proc/*/fdinfo once and total up the DRM engine counters.

    Returns (per_dev, per_pid):
      per_dev  pdev -> {"engines": {name: ns}, "capacity": {name: n},
                        "mem": bytes, "clients": n}
      per_pid  pid  -> {engine name: ns}

    `capacity` is how many engines of a class the device has (i915 has two
    video engines on many parts) - the busy time is summed over all of them,
    so it has to be divided by this to stay a percentage.

    Memory is what the clients have allocated (drm-total-*), falling back to
    what is resident where a driver does not report the total.

    Several file descriptors can share one drm-client-id and each reports the
    same running totals, so clients are de-duplicated before summing.  A
    client inherited across a fork is attributed to whichever process we
    reach first, which is the only attribution the kernel makes available.
    """
    per_dev = {}
    per_pid = {}
    seen = {}
    for pid in os.listdir(proc_root):
        if not pid.isdigit():
            continue
        directory = f"{proc_root}/{pid}/fdinfo"
        try:
            entries = os.listdir(directory)
        except OSError:
            continue                        # gone, or not ours to look at
        for fd in entries:
            try:
                with open(f"{directory}/{fd}", "rb") as fh:
                    blob = fh.read(8192)
            except OSError:
                continue
            if b"drm-engine" not in blob:
                continue
            pdev = ""
            client = ""
            engines = {}
            capacity = {}
            total = resident = 0
            for line in blob.decode("utf-8", "replace").splitlines():
                key, _, value = line.partition(":")
                value = value.strip()
                if key == "drm-pdev":
                    pdev = value
                elif key == "drm-client-id":
                    client = value
                elif key.startswith("drm-engine-capacity-"):
                    try:
                        capacity[key[len("drm-engine-capacity-"):]] = int(value)
                    except ValueError:
                        pass
                elif key.startswith("drm-engine-"):
                    try:
                        engines[key[len("drm-engine-"):]] = int(value.split()[0])
                    except (ValueError, IndexError):
                        pass
                elif key.startswith("drm-total-"):
                    total += _fdinfo_bytes(value)
                elif key.startswith(("drm-resident-", "drm-memory-")):
                    resident += _fdinfo_bytes(value)
            if not pdev or not engines:
                continue
            memory = total or resident
            ident = (pdev, client or f"{pid}/{fd}")
            if ident in seen:
                continue
            seen[ident] = True
            bucket = per_dev.setdefault(
                pdev, {"engines": {}, "capacity": {}, "mem": 0, "clients": 0})
            bucket["clients"] += 1
            for name, count in capacity.items():
                bucket["capacity"][name] = max(bucket["capacity"].get(name, 1), count)
            bucket["mem"] += memory
            for name, ns in engines.items():
                bucket["engines"][name] = bucket["engines"].get(name, 0) + ns
            mine = per_pid.setdefault(int(pid), {})
            for name, ns in engines.items():
                mine[name] = mine.get(name, 0) + ns
    return per_dev, per_pid


class GpuSampler:
    def __init__(self):
        self._cards = self._detect()
        self._prev = {}                     # pdev -> {engine: ns}
        self._prev_proc = {}                # pid -> {engine: ns}
        self._prev_ts = time.monotonic()
        self._nvidia = shutil.which("nvidia-smi")
        self._mem_total = {}                # pdev -> VRAM size, kept over sleep
        # pdev -> engine labels this device is known to have. Kept once
        # seen, so an engine nothing is using reads 0 % rather than
        # vanishing from the pane.
        self._engines = {}
        self.proc_busy = {}                 # pid -> 0..100, last per-process pass

    def _detect(self):
        cards = []
        try:
            entries = sorted(os.listdir("/sys/class/drm"))
        except OSError:
            return cards
        for entry in entries:
            # Connectors are named card1-HDMI-A-1 and are not devices.
            if not entry.startswith("card") or "-" in entry:
                continue
            base = f"/sys/class/drm/{entry}"
            try:
                pdev = os.path.basename(os.path.realpath(f"{base}/device"))
            except OSError:
                continue
            driver = ""
            try:
                driver = os.path.basename(os.path.realpath(f"{base}/device/driver"))
            except OSError:
                pass
            vendor = _read(f"{base}/device/vendor")
            device = _read(f"{base}/device/device")
            name = (_pci_name(vendor, device)
                    or f"{VENDORS.get(vendor, 'Unknown')} GPU")
            asleep = _read(f"{base}/device/power/runtime_status") == "suspended"
            cards.append({"card": entry, "base": base, "pdev": pdev,
                          "driver": driver, "name": name, "asleep": asleep})
        return cards

    def _known_engines(self, card):
        """The engines a device has, whether or not anything is using them.

        i915 lists them in sysfs and NVIDIA's are fixed; for the rest the set
        is learnt from fdinfo as clients use them.
        """
        known = self._engines.get(card["pdev"])
        if known is None:
            known = set()
            try:
                known.update(_engine_label(e)
                             for e in os.listdir(f"{card['base']}/engine"))
            except OSError:
                pass
            if card["driver"] == "nvidia":
                known.update(NVIDIA_ENGINES.values())
            self._engines[card["pdev"]] = known
        return known

    def _hwmon_temp(self, base):
        hwmon = f"{base}/device/hwmon"
        try:
            for entry in os.listdir(hwmon):
                value = _read_int(f"{hwmon}/{entry}/temp1_input")
                if value:
                    return value / 1000.0
        except OSError:
            pass
        return 0.0

    def _nvidia_stats(self):
        if not self._nvidia:
            return {}
        try:
            out = subprocess.run(
                [self._nvidia, "--query-gpu=" + ",".join(NVIDIA_FIELDS),
                 "--format=csv,noheader,nounits"],
                capture_output=True, text=True, timeout=5).stdout
        except (OSError, subprocess.SubprocessError):
            return {}
        return parse_nvidia_smi(out)

    def _update_proc_busy(self, per_pid, elapsed):
        """Turn per-PID engine counters into a percentage.

        A process can keep several engines busy at once, so taking the sum
        would let it read well over 100 %.  The device total takes the
        busiest engine and so does this, which keeps the column comparable
        with the card it belongs to.
        """
        busy = {}
        for pid, engines in per_pid.items():
            prev = self._prev_proc.get(pid, {})
            worst = 0.0
            for name, ns in engines.items():
                delta = ns - prev.get(name, ns)
                if delta < 0:               # counters reset when a client exits
                    delta = 0
                worst = max(worst, min(100.0, delta / (elapsed * 1e9) * 100.0))
            if worst > 0.0:
                busy[pid] = worst
        self.proc_busy = busy
        self._prev_proc = per_pid

    def sample(self, per_process: bool = False) -> list:
        """Sample every adapter.

        `per_process` additionally fills `self.proc_busy` with a percentage
        per PID.  That needs a full walk of /proc/*/fdinfo (about 7 ms on a
        busy desktop), which is why it is only done when something is
        actually showing the figure - the device totals themselves usually
        come from a single sysfs read instead.
        """
        # Re-detected every sample (well under a millisecond) so an adapter
        # that appears or disappears - an eGPU, a USB display adapter - is
        # picked up the same way a hotplugged drive is.
        self._cards = self._detect()
        live = {card["pdev"] for card in self._cards}
        for gone in set(self._prev) - live:
            self._prev.pop(gone, None)
        if not self._cards:
            return []
        now = time.monotonic()
        elapsed = max(1e-6, now - self._prev_ts)
        self._prev_ts = now

        # The engine breakdown comes from fdinfo for every driver except
        # NVIDIA's, so the walk is needed whenever such a card is awake.
        need_fdinfo = any(c["driver"] != "nvidia" and not c["asleep"]
                          for c in self._cards)
        if need_fdinfo or per_process:
            fdinfo, per_pid = scan_fdinfo()
        else:
            fdinfo, per_pid = {}, {}
        if per_process:
            self._update_proc_busy(per_pid, elapsed)
        else:
            self.proc_busy = {}
            self._prev_proc = {}
        nvidia = self._nvidia_stats() if any(
            c["driver"] == "nvidia" and not c["asleep"]
            for c in self._cards) else {}

        out = []
        for card in self._cards:
            base, pdev = card["base"], card["pdev"]
            known = self._known_engines(card)
            info = GpuInfo(key=pdev or card["card"], name=card["name"],
                           driver=card["driver"] or "unknown", pdev=pdev)
            if card["asleep"]:
                # A discrete GPU in runtime suspend is idle by definition,
                # and asking it anything - nvidia-smi, or the driver's own
                # sysfs counters - powers it back up. That took two seconds
                # every time, and polling it twice a second meant the card
                # never got to sleep while this app was open.
                info.mem_total = self._mem_total.get(pdev, 0)
                info.engines = dict.fromkeys(known, 0.0)
                info.source = "power state (asleep)"
                info.note = "The GPU is powered down, so it is not doing anything."
                self._prev.pop(pdev, None)
                out.append(info)
                continue
            info.freq = float(_read_int(f"{base}/gt_act_freq_mhz")
                              or _read_int(f"{base}/device/pp_dpm_sclk", 0))
            info.freq_max = float(_read_int(f"{base}/gt_max_freq_mhz"))
            info.temp = self._hwmon_temp(base)

            engines = {}
            bucket = fdinfo.get(pdev)
            if bucket:
                prev = self._prev.get(pdev, {})
                for name, ns in bucket["engines"].items():
                    delta = ns - prev.get(name, ns)
                    if delta < 0:               # a client exited; totals reset
                        delta = 0
                    # Busy time is summed over every engine of the class.
                    capacity = max(1, bucket["capacity"].get(name, 1))
                    pct = min(100.0, delta / (elapsed * 1e9 * capacity) * 100.0)
                    label = _engine_label(name)
                    engines[label] = max(engines.get(label, 0.0), pct)
                info.mem_used = bucket["mem"]
                info.clients = bucket["clients"]
                self._prev[pdev] = dict(bucket["engines"])
            else:
                self._prev.pop(pdev, None)

            busy_path = f"{base}/device/gpu_busy_percent"
            nv = nvidia.get(pdev.lower())
            if os.path.exists(busy_path):
                info.busy = float(_read_int(busy_path))
                info.source = "gpu_busy_percent"
                info.mem_used = _read_int(f"{base}/device/mem_info_vram_used")
                info.mem_total = _read_int(f"{base}/device/mem_info_vram_total")
            elif nv:
                info.busy = nv["busy"]
                engines.update(nv["engines"])
                info.mem_used, info.mem_total = nv["mem_used"], nv["mem_total"]
                info.freq = info.freq or nv["freq"]
                info.temp = info.temp or nv["temp"]
                info.source = "nvidia-smi"
                self._mem_total[pdev] = info.mem_total
            else:
                info.source = "drm fdinfo"
                info.note = ("Engine time and memory are summed from the "
                             "processes this user may inspect.")
                info.busy = max(engines.values(), default=0.0)
            known.update(engines)
            info.engines = {label: engines.get(label, 0.0) for label in known}
            out.append(info)
        return out
