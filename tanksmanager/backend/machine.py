"""The machine the window shows: this one, or another one reached over ssh.

Everything the window asks of a machine goes through `current`: its samples,
its processes' actions and what it is (cores, CPU features, memory modules).
"""

from __future__ import annotations

import socket

from . import actions, cpufeatures
from .memmodules import read_memory_hardware
from .sampler import ECORES, NPROC, NPROC_PHYS, Sampler


class Local:
    remote = False

    def __init__(self):
        self.name = socket.gethostname()
        self.nproc = NPROC
        self.nproc_phys = NPROC_PHYS
        self.ecores = ECORES
        self.actions = actions

    def sampler(self, deliver, interval):
        return Sampler(deliver, interval)

    def cpu_flags(self):
        return cpufeatures.read_flags()

    def memory_hardware(self):
        return read_memory_hardware()

    def close(self):
        pass


current = Local()


def use(other) -> None:
    global current
    current = other
