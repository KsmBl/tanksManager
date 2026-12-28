#!/usr/bin/env python3
"""Compare the Rust version with the Python one it replaced: speed and memory.

    cargo build --release && python3 bench/compare.py [--quick] [--json FILE]

The Python version is taken out of git (5d181f2, the last commit that had it)
and needs PyGObject and psutil. A slow computer is simulated: the program is
pinned to one core and a systemd scope allows it only a share of that core's
time. That slows the program alone. The display server, the disk and the
kernel's own work outside the program stay as fast as they are.

Windows open and close by themselves while this runs. "Window opens" needs
sway, i3 or something that speaks their IPC; without it that row stays empty.
"""

import argparse
import json
import os
import socket
import statistics
import struct
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PYTHON_COMMIT = "5d181f2"
# Name, and the percentage of one core; None is the computer as it is.
MACHINES = [("full speed", None), ("slow, 25 % of one core", 25)]


class Windows:
    """When windows appear, by process, from the window manager's events."""

    def __init__(self):
        self.seen = {}
        path = os.environ.get("SWAYSOCK") or os.environ.get("I3SOCK")
        self.sock = None
        if not path:
            return
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.connect(path)
        payload = b'["window"]'
        self.sock.sendall(b"i3-ipc" + struct.pack("=II", len(payload), 2) + payload)
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self):
        stream = self.sock.makefile("rb")
        while head := stream.read(14):
            size, kind = struct.unpack("=II", head[6:])
            body = stream.read(size)
            now = time.time()
            if kind == 0x80000003:
                event = json.loads(body)
                if event.get("change") == "new":
                    self.seen.setdefault(event["container"].get("pid"), now)

    def wait(self, pid, timeout):
        end = time.time() + timeout
        while self.sock and time.time() < end:
            if pid in self.seen:
                return self.seen[pid]
            time.sleep(0.002)
        return None


class Run:
    """One program in a scope of its own, so that its children count too."""

    def __init__(self, argv, share, core, env, **popen):
        self.stamp = tempfile.NamedTemporaryFile("r", prefix="tm-bench-")
        limits = []
        if share:
            # Short periods: slow all the time rather than in bursts.
            limits = [f"-pCPUQuota={share}%", "-pCPUQuotaPeriodSec=25ms"]
        inner = ["bash", "-c", 'echo $EPOCHREALTIME > "$0"; exec "$@"', self.stamp.name]
        if share:
            inner = ["taskset", "-c", str(core), *inner]
        self.proc = subprocess.Popen(
            ["systemd-run", "--user", "--scope", "-q", *limits, "--", *inner, *argv],
            env={**os.environ, **env}, stderr=subprocess.DEVNULL, **popen)
        while not (text := Path(self.stamp.name).read_text().strip()):
            if self.proc.poll() is not None:
                sys.exit("could not start a systemd user scope")
            time.sleep(0.001)
        self.started = float(text.replace(",", "."))
        line = Path(f"/proc/{self.proc.pid}/cgroup").read_text().strip()
        self.group = Path("/sys/fs/cgroup" + line.split(":", 2)[2])

    def cpu(self):
        stat = dict(l.split() for l in (self.group / "cpu.stat").read_text().splitlines())
        return int(stat["usage_usec"]) / 1e6

    def memory(self):
        """(proportional, private) memory in MiB."""
        pss = private = 0
        for pid in (self.group / "cgroup.procs").read_text().split():
            try:
                rollup = Path(f"/proc/{pid}/smaps_rollup").read_text()
            except OSError:
                continue
            for line in rollup.splitlines()[1:]:
                key, value = line.split()[:2]
                if key == "Pss:":
                    pss += int(value)
                elif key in ("Private_Clean:", "Private_Dirty:"):
                    private += int(value)
        return pss / 1024, private / 1024

    def stop(self):
        self.proc.terminate()
        try:
            self.proc.wait(20)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()


def serve(argv, share, core, env, seconds):
    """Start --serve; then ask for ten samples a second and count them."""
    run = Run([*argv, "--serve"], share, core, env,
              stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    stamps = []

    def read():
        for line in run.proc.stdout:
            if b'"procs"' in line:
                stamps.append((time.time(), run.cpu()))

    threading.Thread(target=read, daemon=True).start()
    end = time.time() + 180
    while not stamps and time.time() < end:
        time.sleep(0.002)
    if not stamps:
        sys.exit("no snapshot arrived; has the protocol changed?")
    out = {"first_sample": stamps[0][0] - run.started}
    if seconds:
        run.proc.stdin.write(b'{"t": "interval", "s": 0.1}\n')
        run.proc.stdin.flush()
        time.sleep(3)
        # From one sample to another: a slow run has only a handful.
        first, end = len(stamps), time.time() + seconds
        while time.time() < end or len(stamps) < first + 3:
            time.sleep(0.05)
        (begin, cpu), (stop, used), done = stamps[first], stamps[-1], len(stamps) - 1 - first
        out["samples_per_s"] = done / (stop - begin)
        out["cpu_ms_per_sample"] = (used - cpu) * 1000 / done
        out["serve_pss"], out["serve_private"] = run.memory()
    run.stop()
    return out


def window(argv, tab, share, core, env, windows, settle, seconds):
    """Open the window on a tab; then watch it at the normal speed."""
    run = Run([*argv, "--tab", tab], share, core, env)
    shown = windows.wait(run.proc.pid, 120)
    out = {"window": shown - run.started if shown else None}
    if seconds:
        time.sleep(settle)
        if run.proc.poll() is not None:
            sys.exit(f"the window closed by itself: {argv}")
        cpu, begin = run.cpu(), time.time()
        time.sleep(seconds)
        out[f"{tab}_cpu"] = (run.cpu() - cpu) / (time.time() - begin) * 100
        out[f"{tab}_pss"], out[f"{tab}_private"] = run.memory()
    run.stop()
    return out


ROWS = [
    ("Window opens", "window", "s", 2),
    ("First sample (`--serve`)", "first_sample", "s", 2),
    ("CPU time per sample", "cpu_ms_per_sample", "ms", 1),
    ("Samples per second, 10 asked for", "samples_per_s", "", 2),
    ("CPU, Processes tab open", "processes_cpu", "% of a core", 1),
    ("CPU, Performance tab open", "performance_cpu", "% of a core", 1),
    ("Memory, Processes tab open (PSS)", "processes_pss", "MiB", 0),
    ("Memory, same, private only", "processes_private", "MiB", 0),
    ("Memory, `--serve` (PSS)", "serve_pss", "MiB", 0),
]


def already_running():
    for path in Path("/proc").glob("[0-9]*/cmdline"):
        try:
            argv = path.read_bytes().split(b"\0")
        except OSError:
            continue
        name = os.path.basename(argv[0])
        if name == b"tanksmanager" or (name.startswith(b"python")
                                       and b"tanksmanager" in b" ".join(argv[1:3])):
            return True
    return False


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--quick", action="store_true", help="fewer and shorter runs")
    parser.add_argument("--core", type=int, default=os.cpu_count() - 1,
                        help="the core the slow computer gets (default: the last)")
    parser.add_argument("--json", type=Path, help="also write every reading here")
    args = parser.parse_args()
    rust = ROOT / "target/release/tanksmanager"
    if not rust.exists():
        sys.exit("run cargo build --release first")
    if already_running():
        sys.exit("close Tanks Manager first: a second one hands over to the first")
    repeats, seconds, settle = (2, 8, 5) if args.quick else (5, 20, 10)
    windows = Windows()
    readings = {}
    with tempfile.TemporaryDirectory(prefix="tm-bench-") as tmp:
        archive = subprocess.run(["git", "-C", str(ROOT), "archive", PYTHON_COMMIT, "tanksmanager"],
                                 check=True, stdout=subprocess.PIPE).stdout
        subprocess.run(["tar", "-x", "-C", tmp], input=archive, check=True)
        # x11: a Wayland window that is not in view is never asked to draw.
        env = {"PYTHONPATH": tmp, "GDK_BACKEND": "x11"}
        programs = [("python", [sys.executable, "-m", "tanksmanager"]), ("rust", [str(rust)])]
        # Once unmeasured each: byte code, disk cache.
        for name, argv in programs:
            env["XDG_CONFIG_HOME"] = f"{tmp}/config-{name}"
            serve(argv, None, args.core, env, 0)
            window(argv, "processes", None, args.core, env, windows, 1, 1)
        for machine, share in MACHINES:
            for i in range(repeats):
                # Taking turns, so that a busy moment does not hit one alone.
                for name, argv in programs:
                    env["XDG_CONFIG_HOME"] = f"{tmp}/config-{name}"
                    got = readings.setdefault(machine, {}).setdefault(name, {})
                    last = i == repeats - 1
                    wait = settle * (3 if share else 1)
                    parts = [serve(argv, share, args.core, env,
                                   seconds * (3 if share else 1) if last else 0)]
                    for tab in ["processes", "performance"] if last else ["processes"]:
                        parts.append(window(argv, tab, share, args.core, env,
                                            windows, wait, seconds if last else 0))
                    for part in parts:
                        for key, value in part.items():
                            if value is not None:
                                got.setdefault(key, []).append(value)
                    print(f"{machine}: {name} {i + 1}/{repeats}", file=sys.stderr)
    if args.json:
        args.json.write_text(json.dumps(readings, indent=1))
    print(f"{sum(p.isdigit() for p in os.listdir('/proc'))} processes; medians")
    for machine, _ in MACHINES:
        print(f"\n| {machine} | Python | Rust | |\n| --- | ---: | ---: | ---: |")
        for label, key, unit, digits in ROWS:
            pair = [readings[machine][n].get(key) for n in ("python", "rust")]
            if not all(pair):
                continue
            old, new = map(statistics.median, pair)
            ratio = f"{max(old, new) / min(old, new):.1f}×" if min(old, new) else ""
            print(f"| {label} | {old:.{digits}f} {unit} | {new:.{digits}f} {unit} | {ratio} |")


if __name__ == "__main__":
    main()
