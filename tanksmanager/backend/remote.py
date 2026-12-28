"""Another machine's processes and performance, through a pipe such as ssh.

`tanksmanager --serve` (serve below) samples the machine it runs on and writes
JSON lines to stdout: first what the machine is, then a snapshot each interval.
It reads requests from stdin: the interval, pause, the GPU column, and the
process actions of the window, answered by id. `Remote` is the other end: it
starts `ssh HOST tanksmanager --serve` and stands in for this machine.
"""

from __future__ import annotations

import os
import select
import signal
import socket
import subprocess
import sys
import threading

from . import actions, cpufeatures, wire
from .memmodules import read_memory_hardware
from .sampler import ECORES, NPROC, NPROC_PHYS, Sampler

PROTOCOL = 1
HELLO_SECONDS = 30.0
ANSWER_SECONDS = 15.0


class RemoteError(Exception):
    pass


# -- the serving end ------------------------------------------------------------

def _signal(pids, sig):
    return actions.send_signal(pids, signal.Signals(int(sig)))


# What a window may ask of the machine; nothing else is done.
ACTIONS = {
    "end_task": lambda a: actions.end_task(_pids(a)),
    "end_tree": lambda a: actions.end_tree(_pids(a)),
    "send_signal": lambda a: _signal(_pids(a), a["sig"]),
    "set_nice": lambda a: actions.set_nice(_pids(a), int(a["nice"])),
    "set_affinity": lambda a: actions.set_affinity(_pids(a), [int(c) for c in a["cpus"]]),
    "get_affinity": lambda a: actions.get_affinity(int(a["pid"])),
}


def _pids(args):
    return [int(p) for p in args["pids"]]


def serve(inp=None, out=None, interval: float = 1.0) -> int:
    inp = inp or sys.stdin.buffer
    out = out or sys.stdout.buffer
    lock = threading.Lock()

    def send(message):
        data = wire.dumps(message)
        with lock:
            try:
                out.write(data)
                out.flush()
            except (BrokenPipeError, ValueError):
                os._exit(0)  # the window went away

    send({"t": "hello", "v": PROTOCOL, "name": socket.gethostname(), "nproc": NPROC,
          "nproc_phys": NPROC_PHYS, "ecores": sorted(ECORES),
          "flags": cpufeatures.read_flags(), "memory": wire.encode(read_memory_hardware())})
    sampler = Sampler(lambda snap: send({"t": "snap", "s": wire.encode(snap)}), interval)
    sampler.start()
    for line in inp:
        ident = None
        try:
            msg = wire.loads(line)
            if not isinstance(msg, dict):
                continue
            ident = msg.get("id")
            kind = msg.get("t")
            if kind == "interval":
                sampler.set_interval(max(0.05, float(msg["s"])))
            elif kind == "paused":
                sampler.set_paused(bool(msg["on"]))
            elif kind == "gpu":
                sampler.set_gpu_per_process(bool(msg["on"]))
            elif kind == "refresh":
                sampler.refresh_now()
            elif kind == "act":
                op = ACTIONS.get(msg.get("op"))
                if op is None:
                    send({"t": "res", "id": msg.get("id"), "error": "not an action"})
                else:
                    send({"t": "res", "id": msg.get("id"), "r": op(msg.get("args") or {})})
        except (ValueError, KeyError, TypeError) as exc:
            send({"t": "res", "id": ident, "error": str(exc) or type(exc).__name__})
    sampler.stop()
    return 0


# -- the window's end -----------------------------------------------------------

class _Answer:
    def __init__(self):
        self.done = threading.Event()
        self.value = None
        self.error = None


class Remote:
    """The machine at `host`, as the window asks of `machine.current`."""

    remote = True

    def __init__(self, host: str, argv=None, on_lost=None):
        self.host = host
        self.on_lost = on_lost
        argv = argv or ["ssh", "-T", "-o", "BatchMode=yes", host, "tanksmanager", "--serve"]
        try:
            self._proc = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        except OSError as exc:
            raise RemoteError(f"{host}: {exc}") from exc
        self._lock = threading.Lock()
        self._answers: dict[int, _Answer] = {}
        self._next = 0
        self._deliver = None
        hello = self._hello()
        self.name = str(hello.get("name") or host)
        self.nproc = int(hello["nproc"])
        self.nproc_phys = int(hello["nproc_phys"])
        self.ecores = frozenset(int(c) for c in hello["ecores"])
        self._flags = [str(f) for f in hello.get("flags") or []]
        self._memory = wire.decode(hello.get("memory"))
        self.actions = _Actions(self)
        threading.Thread(target=self._read, daemon=True, name="remote").start()

    def _hello(self):
        ready, _, _ = select.select([self._proc.stdout], [], [], HELLO_SECONDS)
        line = self._proc.stdout.readline() if ready else b""
        try:
            hello = wire.loads(line) if line else {}
        except ValueError:
            hello = {}
        if hello.get("t") != "hello" or hello.get("v") != PROTOCOL:
            self.close()
            raise RemoteError(f"{self.host} does not answer as tanksmanager --serve "
                              "(is tanksManager installed there?)")
        return hello

    def _read(self):
        for line in self._proc.stdout:
            try:
                msg = wire.loads(line)
                if msg.get("t") == "snap" and self._deliver is not None:
                    self._deliver(wire.decode(msg["s"]))
                elif msg.get("t") == "res":
                    answer = self._answers.pop(msg.get("id"), None)
                    if answer is not None:
                        answer.value, answer.error = msg.get("r"), msg.get("error")
                        answer.done.set()
            except (ValueError, KeyError, TypeError):
                continue  # one bad line: the next snapshot is another chance
        for answer in list(self._answers.values()):
            answer.error = "the connection was lost"
            answer.done.set()
        if self.on_lost is not None:
            self.on_lost()

    def _send(self, message):
        with self._lock:
            try:
                self._proc.stdin.write(wire.dumps(message))
                self._proc.stdin.flush()
            except (BrokenPipeError, OSError, ValueError) as exc:
                raise RemoteError(f"{self.host}: the connection was lost") from exc

    def call(self, op, **args):
        with self._lock:
            self._next += 1
            ident = self._next
        answer = self._answers[ident] = _Answer()
        self._send({"t": "act", "id": ident, "op": op, "args": args})
        if not answer.done.wait(ANSWER_SECONDS):
            self._answers.pop(ident, None)
            raise RemoteError(f"{self.host} did not answer")
        if answer.error:
            raise RemoteError(f"{self.host}: {answer.error}")
        return answer.value

    def sampler(self, deliver, interval):
        self._deliver = deliver
        return _Sampler(self, interval)

    def cpu_flags(self):
        return list(self._flags)

    def memory_hardware(self):
        return self._memory

    def close(self):
        try:
            self._proc.stdin.close()
        except OSError:
            pass
        try:
            self._proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self._proc.kill()


class _Sampler:
    """The serving end samples; this only passes the window's wishes on."""

    def __init__(self, other: Remote, interval: float):
        self._other = other
        self._interval = interval

    def _try(self, message):
        try:
            self._other._send(message)
        except RemoteError:
            pass  # on_lost says so

    def start(self):
        self._try({"t": "interval", "s": self._interval})

    def set_interval(self, seconds):
        self._interval = seconds
        self._try({"t": "interval", "s": seconds})

    def set_paused(self, paused):
        self._try({"t": "paused", "on": bool(paused)})

    def set_gpu_per_process(self, enabled):
        self._try({"t": "gpu", "on": bool(enabled)})

    def refresh_now(self):
        self._try({"t": "refresh"})

    def stop(self):
        self._other._deliver = None


class _Actions:
    """actions, done on the other machine; failures come back as the local ones do."""

    SIGNALS = actions.SIGNALS
    PRIORITIES = actions.PRIORITIES

    def __init__(self, other: Remote):
        self._other = other

    def _call(self, op, **args):
        try:
            return self._other.call(op, **args)
        except RemoteError as exc:
            return [str(exc)]

    def send_signal(self, pids, sig):
        return self._call("send_signal", pids=list(pids), sig=int(sig))

    def end_task(self, pids):
        return self._call("end_task", pids=list(pids))

    def end_tree(self, pids):
        return self._call("end_tree", pids=list(pids))

    def set_nice(self, pids, nice):
        return self._call("set_nice", pids=list(pids), nice=int(nice))

    def set_affinity(self, pids, cpus):
        return self._call("set_affinity", pids=list(pids), cpus=[int(c) for c in cpus])

    def get_affinity(self, pid):
        try:
            return self._other.call("get_affinity", pid=int(pid))
        except RemoteError:
            return None

    def open_location(self, pid):
        return ["Open File Location only works for this computer"]

    def run_new_task(self, command, as_shell=False, cwd=None):
        return ["Run new task only works for this computer"]
