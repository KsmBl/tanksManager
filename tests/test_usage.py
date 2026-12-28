"""Attributing processes to applications, and adding them up."""

from types import SimpleNamespace

from tanksmanager.backend.usage import app_pids, total


def procs(*rows):
    return {pid: SimpleNamespace(pid=pid, ppid=ppid, cpu=cpu, cpu_raw=cpu * 4,
                                 rss=rss)
            for pid, ppid, cpu, rss in rows}


TREE = procs((1, 0, 0.0, 1), (10, 1, 1.0, 100), (11, 10, 2.0, 200),
             (12, 11, 3.0, 300), (20, 11, 4.0, 400), (21, 20, 5.0, 500),
             (30, 1, 6.0, 600))


def test_children_and_grandchildren_belong_to_the_window():
    assert app_pids(TREE, [10]) == {10: {10, 11, 12, 20, 21}}


def test_a_nested_window_is_its_own_application():
    assert app_pids(TREE, [10, 20]) == {10: {10, 11, 12}, 20: {20, 21}}


def test_unknown_window_pid_is_left_out():
    assert app_pids(TREE, [0, 999]) == {}


def test_parent_cycle_terminates():
    assert app_pids(procs((5, 6, 0, 0), (6, 5, 0, 0), (7, 1, 0, 0)), [7]) == {7: {7}}


def test_total_counts_each_pid_once_and_skips_the_dead():
    assert total(TREE, [10, 11, 11, 999]) == (3.0, 300)
    assert total(TREE, [10, 11], per_core=True) == (12.0, 300)
