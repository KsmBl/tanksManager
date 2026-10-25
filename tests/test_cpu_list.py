"""The kernel's CPU list format, as /sys/devices/cpu_atom/cpus hands it over
to tell the E-cores of a hybrid CPU apart."""

import pytest

from tanksmanager.backend.sampler import _cpu_list


@pytest.mark.parametrize("text,expected", [
    ("16-27\n", set(range(16, 28))),
    ("0-3,8,10-11", {0, 1, 2, 3, 8, 10, 11}),
    ("5", {5}),
    ("\n", set()),
])
def test_cpu_list(text, expected):
    assert _cpu_list(text) == expected
