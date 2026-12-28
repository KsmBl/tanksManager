"""Another machine's processes and performance, over a pipe such as ssh.

`tanksmanager --serve` samples the machine it runs on and writes what it sees as
JSON lines; `--remote HOST` reads them through `ssh HOST tanksmanager --serve`
and shows them in the same window. These tests run the serving end as a real
process, with a plain pipe standing in for ssh.
"""

import os
import signal
import subprocess
import sys
import time

import psutil
import pytest

from tanksmanager.backend import machine, remote, wire
from tanksmanager.backend.drives import DriveInfo
from tanksmanager.backend.gpu import GpuInfo
from tanksmanager.backend.sampler import NicInfo, ProcInfo, Snapshot, SystemSnapshot

SERVE = [sys.executable, "-m", "tanksmanager", "--serve"]


def _proc(pid=42, name="worker"):
    return ProcInfo(pid=pid, ppid=1, name=name, username="dev", status="running",
                    cpu=12.5, cpu_raw=50.0, rss=1 << 20, vms=1 << 22, shared=4096,
                    threads=3, nice=5, create_time=1.5e9, cpu_time=7.25, read_bps=0.0,
                    write_bps=10.0, cmdline="worker --fast", exe="/usr/bin/worker",
                    terminal="pts/1", unit="app.service", gpu=0.0, is_own=True)


def test_a_snapshot_comes_back_as_the_same_records():
    system = SystemSnapshot(
        cpu_total=33.0, cpu_cores=[10.0, 56.0], load_avg=(1.0, 0.5, 0.25),
        mem=psutil.virtual_memory(), swap=psutil.swap_memory(),
        temps={"coretemp": [("Package", 51.0)]},
        nics=[NicInfo("eth0", 1000, True, "full", "10.0.0.2", 5, 6, 1.0, 2.0, 0.1)],
        drives=[DriveInfo("nvme0n1", "Disk", "NVMe SSD", 1 << 40,
                          mounts=[("/", "btrfs", 100, 50, 50.0)])],
        gpus=[GpuInfo("card0", "GPU", "i915", "0000:00:02.0", busy=7.0,
                      engines={"Render": 7.0})])
    snap = wire.decode(wire.encode(Snapshot(system=system, procs=[_proc()])))
    assert isinstance(snap, Snapshot) and isinstance(snap.system, SystemSnapshot)
    assert snap.procs == [_proc()]
    assert snap.system.cpu_cores == [10.0, 56.0] and tuple(snap.system.load_avg) == (1, .5, .25)
    assert snap.system.mem.total == psutil.virtual_memory().total  # read as attributes
    assert snap.system.swap.total == psutil.swap_memory().total
    assert snap.system.temps == {"coretemp": [["Package", 51.0]]}
    assert isinstance(snap.system.nics[0], NicInfo)
    assert isinstance(snap.system.drives[0], DriveInfo)
    assert snap.system.drives[0].total_bps == 0.0  # a real DriveInfo, its properties too
    assert snap.system.gpus[0].engines == {"Render": 7.0}


def test_only_known_records_are_rebuilt():
    """What the other end sends is data: it never names a class to make."""
    with pytest.raises(ValueError):
        wire.decode({"@": "Popen", "args": ["rm", "-rf", "/"]})
    with pytest.raises(ValueError):
        wire.decode({"@": "ProcInfo", "__class__": "x"})


@pytest.fixture
def served():
    """The serving end as its own process, reached through a pipe."""
    seen = []
    other = remote.Remote("test", argv=SERVE)
    sampler = other.sampler(seen.append, 0.2)
    sampler.start()
    yield other, seen
    sampler.stop()
    other.close()


def _wait(test, seconds=10.0):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if test():
            return True
        time.sleep(0.05)
    return False


def test_the_other_machine_says_what_it_is_once(served):
    other, _ = served
    assert other.remote and other.name == os.uname().nodename
    assert other.nproc == (psutil.cpu_count(logical=True) or 1)
    assert other.nproc_phys >= 1 and isinstance(other.ecores, frozenset)
    assert isinstance(other.cpu_flags(), list)


def test_its_snapshots_arrive_with_its_processes(served):
    _, seen = served
    assert _wait(lambda: len(seen) >= 2), "no snapshots from the serving end"
    snap = seen[-1]
    assert isinstance(snap, Snapshot) and snap.system.mem.total > 0
    assert len(snap.system.cpu_cores) == (psutil.cpu_count(logical=True) or 1)
    assert os.getpid() in {p.pid for p in snap.procs}  # the machine it runs on: this one


def test_its_processes_are_ended_there(served):
    other, _ = served
    child = subprocess.Popen(["sleep", "60"])
    try:
        assert other.actions.get_affinity(child.pid) == psutil.Process(child.pid).cpu_affinity()
        assert other.actions.set_nice([child.pid], 7) == []
        assert psutil.Process(child.pid).nice() == 7
        assert other.actions.send_signal([child.pid], signal.SIGSTOP) == []
        assert _wait(lambda: psutil.Process(child.pid).status() == psutil.STATUS_STOPPED)
        assert other.actions.send_signal([child.pid], signal.SIGCONT) == []
        assert other.actions.end_task([child.pid]) == []
        assert child.wait(timeout=5) == -signal.SIGTERM
    finally:
        child.kill()
    assert other.actions.end_task([2**22 + 1]) == []  # gone already: what was wanted
    assert other.actions.PRIORITIES and other.actions.SIGNALS


def test_an_action_it_does_not_know_is_refused():
    out = subprocess.run(SERVE, input=b'{"t": "act", "id": 1, "op": "run_new_task", '
                         b'"args": {"command": "touch /tmp/x"}}\n',
                         capture_output=True, timeout=30)
    lines = [wire.loads(line) for line in out.stdout.splitlines()]
    answer = next(m for m in lines if m.get("t") == "res")
    assert answer["id"] == 1 and "error" in answer


def test_a_failed_action_is_answered_under_its_own_id():
    out = subprocess.run(SERVE, input=b'{"t": "act", "id": 7, "op": "end_task", "args": {}}\n',
                         capture_output=True, timeout=30)
    lines = [wire.loads(line) for line in out.stdout.splitlines()]
    answer = next(m for m in lines if m.get("t") == "res")
    assert answer["id"] == 7 and answer["error"]


def test_a_machine_that_does_not_answer_is_said_so():
    with pytest.raises(remote.RemoteError):
        remote.Remote("nowhere", argv=[sys.executable, "-c", "pass"])


def test_this_machine_is_the_default():
    assert machine.current.remote is False
    assert machine.current.nproc == (psutil.cpu_count(logical=True) or 1)
