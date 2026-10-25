"""Memory module details from udev's decoded SMBIOS tables."""

from tanksmanager.backend.memmodules import read_memory_hardware

UDEV = """\
I:123
E:MEMORY_ARRAY_NUM_DEVICES=2
E:MEMORY_DEVICE_0_PRESENT=0
E:MEMORY_DEVICE_0_LOCATOR=DIMM A
E:MEMORY_DEVICE_0_TYPE=Unknown
E:MEMORY_DEVICE_1_SIZE=68719476736
E:MEMORY_DEVICE_1_FORM_FACTOR=SODIMM
E:MEMORY_DEVICE_1_LOCATOR=DIMM B
E:MEMORY_DEVICE_1_TYPE=DDR5
E:MEMORY_DEVICE_1_SPEED_MTS=5600
E:MEMORY_DEVICE_1_CONFIGURED_SPEED_MTS=5200
E:MEMORY_DEVICE_1_PART_NUMBER=CT64G56C46S5.M16B1
"""


def test_empty_slots_are_skipped_but_counted(fake_tree):
    hw = read_memory_hardware(fake_tree.write("dmi", UDEV))
    assert len(hw.modules) == 1
    assert hw.slots == 2
    assert hw.modules[0].locator == "DIMM B"
    assert hw.modules[0].size == 64 << 30


def test_type_and_speeds(fake_tree):
    hw = read_memory_hardware(fake_tree.write("dmi", UDEV))
    assert (hw.type, hw.form) == ("DDR5", "SODIMM")
    # The speed shown is what it runs at; the rating is kept alongside.
    assert (hw.speed, hw.rated) == (5200, 5600)


def test_mixed_modules_run_at_the_slowest(fake_tree):
    extra = UDEV.replace("DEVICE_0_PRESENT=0", "DEVICE_0_SIZE=8589934592\n"
                         "E:MEMORY_DEVICE_0_SPEED_MTS=4800")
    hw = read_memory_hardware(fake_tree.write("dmi", extra))
    assert hw.speed == 4800


def test_missing_database_is_none(tmp_path):
    assert read_memory_hardware(str(tmp_path / "nope")) is None
