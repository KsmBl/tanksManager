"""Adding up what several processes use between them."""

from __future__ import annotations


def app_pids(procs: dict, window_pids) -> dict:
    """Which processes belong to each window-owning process.

    `procs` maps pid to ProcInfo. An application is the process that owns the
    window plus everything it started - a browser does nearly all of its work
    in children. A descendant that owns a window of its own is a separate
    application, so what a terminal or a launcher started is not billed to
    both. Returns {window pid: set of pids}; no pid is in two of the sets.
    """
    out = {pid: {pid} for pid in window_pids if pid in procs}
    owner = {pid: pid for pid in out}       # pid -> window pid, or None
    for pid in procs:
        chain = []
        cur = pid
        while cur in procs and cur not in owner:
            owner[cur] = None               # also what stops a ppid cycle
            chain.append(cur)
            cur = procs[cur].ppid
        found = owner.get(cur)
        if found is not None:
            for member in chain:
                owner[member] = found
            out[found].update(chain)
    return out


def total(procs: dict, pids, per_core=False) -> tuple:
    """(CPU percent, resident bytes) over the pids, each counted once.

    Memory is the sum of the Memory column, so pages that processes share
    are counted in each of them.
    """
    cpu, rss = 0.0, 0
    for pid in set(pids):
        p = procs.get(pid)
        if p is not None:
            cpu += p.cpu_raw if per_core else p.cpu
            rss += p.rss
    return cpu, rss
