"""DRM fdinfo parsing and the per-process GPU figure.

The kernel exposes GPU work as monotonically rising per-engine nanosecond
counters, once per open file description.  Turning that into a percentage
means de-duplicating the clients and differencing against the last pass,
which is where the interesting mistakes live.
"""

from tanksmanager.backend import gpu

FDINFO = """\
pos:\t0
flags:\t02100002
drm-driver:\tamdgpu
drm-pdev:\t0000:03:00.0
drm-client-id:\t{client}
drm-engine-gfx:\t{gfx} ns
drm-engine-compute:\t{compute} ns
drm-resident-vram:\t{vram} KiB
"""


def _client(tree, pid, fd, client, gfx=0, compute=0, vram=0):
    tree.write(f"proc/{pid}/fdinfo/{fd}",
               FDINFO.format(client=client, gfx=gfx, compute=compute, vram=vram))


def test_engine_counters_are_summed_per_device(fake_tree):
    _client(fake_tree, 100, 3, client=1, gfx=5_000_000)
    _client(fake_tree, 200, 3, client=2, gfx=7_000_000)

    per_dev, _ = gpu.scan_fdinfo(fake_tree.path("proc"))

    assert per_dev["0000:03:00.0"]["engines"]["gfx"] == 12_000_000
    assert per_dev["0000:03:00.0"]["clients"] == 2


def test_descriptors_sharing_a_client_id_are_counted_once(fake_tree):
    # Two fds onto the same DRM client each report the same running totals.
    # Summing them blind would double every figure on the card.
    _client(fake_tree, 100, 3, client=7, gfx=5_000_000)
    _client(fake_tree, 100, 4, client=7, gfx=5_000_000)

    per_dev, per_pid = gpu.scan_fdinfo(fake_tree.path("proc"))

    assert per_dev["0000:03:00.0"]["engines"]["gfx"] == 5_000_000
    assert per_dev["0000:03:00.0"]["clients"] == 1
    assert per_pid[100]["gfx"] == 5_000_000


def test_per_pid_totals_are_reported_separately(fake_tree):
    _client(fake_tree, 100, 3, client=1, gfx=4_000_000, compute=1_000_000)
    _client(fake_tree, 200, 3, client=2, gfx=9_000_000)

    _, per_pid = gpu.scan_fdinfo(fake_tree.path("proc"))

    assert per_pid[100] == {"gfx": 4_000_000, "compute": 1_000_000}
    assert per_pid[200] == {"gfx": 9_000_000, "compute": 0}


def test_descriptors_without_drm_engines_are_ignored(fake_tree):
    fake_tree.write("proc/100/fdinfo/3", "pos:\t0\nflags:\t02\n")

    assert gpu.scan_fdinfo(fake_tree.path("proc")) == ({}, {})


def test_non_numeric_directories_in_proc_are_skipped(fake_tree):
    fake_tree.write("proc/self/fdinfo/3", FDINFO.format(
        client=1, gfx=1, compute=0, vram=0))

    assert gpu.scan_fdinfo(fake_tree.path("proc")) == ({}, {})


# -- turning counters into a percentage -------------------------------------

def test_busy_percent_is_the_busiest_engine_not_the_sum():
    # A process keeping two engines busy at once must not read over 100 %,
    # and the column has to stay comparable with the card's own figure.
    sampler = gpu.GpuSampler.__new__(gpu.GpuSampler)
    sampler._prev_proc = {42: {"gfx": 0, "compute": 0}}

    sampler._update_proc_busy({42: {"gfx": 800_000_000, "compute": 900_000_000}}, 1.0)

    assert sampler.proc_busy[42] == 90.0


def test_a_reset_counter_does_not_produce_a_negative_reading():
    # Counters restart when a client exits and its id is reused.
    sampler = gpu.GpuSampler.__new__(gpu.GpuSampler)
    sampler._prev_proc = {42: {"gfx": 900_000_000}}

    sampler._update_proc_busy({42: {"gfx": 1_000_000}}, 1.0)

    assert 42 not in sampler.proc_busy


def test_readings_are_capped_at_one_hundred_percent():
    sampler = gpu.GpuSampler.__new__(gpu.GpuSampler)
    sampler._prev_proc = {}

    sampler._update_proc_busy({42: {"gfx": 5_000_000_000}}, 1.0)

    # First sight of a process has no baseline, so it reads zero rather than
    # attributing every nanosecond since boot to this one second.
    assert sampler.proc_busy == {}


def test_idle_processes_are_left_out_of_the_map():
    sampler = gpu.GpuSampler.__new__(gpu.GpuSampler)
    sampler._prev_proc = {42: {"gfx": 1_000}}

    sampler._update_proc_busy({42: {"gfx": 1_000}}, 1.0)

    assert sampler.proc_busy == {}


PCI_IDS = """\
# comment at the top
10de  NVIDIA Corporation
\t1234  Some Other Card
# a comment in the middle of a vendor's devices
\t27bb  AD104GLM [RTX 3500 Ada Generation Laptop GPU]
\t\t1028 0c4a  Subsystem line
10df  Emulex Corporation
\t27bb  Not the NVIDIA one
"""


def test_pci_name_reads_the_id_database(tmp_path):
    ids = tmp_path / "pci.ids"
    ids.write_text(PCI_IDS)
    paths = (str(tmp_path / "missing"), str(ids))
    assert (gpu._pci_name("0x10de", "0x27bb", paths)
            == "NVIDIA AD104GLM [RTX 3500 Ada Generation Laptop GPU]")
    assert gpu._pci_name("0x10de", "0xffff", paths) == ""
    assert gpu._pci_name("0xabcd", "0x27bb", paths) == ""


# -- engine capacity, memory units, nvidia-smi ------------------------------

I915 = """\
drm-driver:\ti915
drm-pdev:\t0000:00:02.0
drm-client-id:\t{client}
drm-total-system0:\t13752 KiB
drm-resident-system0:\t0
drm-engine-render:\t100 ns
drm-engine-video:\t{video} ns
drm-engine-capacity-video:\t2
"""


def test_capacity_is_not_an_engine_and_memory_has_units(fake_tree):
    fake_tree.write("proc/100/fdinfo/3", I915.format(client=1, video=0))
    per_dev, per_pid = gpu.scan_fdinfo(fake_tree.path("proc"))
    bucket = per_dev["0000:00:02.0"]
    assert "capacity-video" not in bucket["engines"]
    assert bucket["capacity"] == {"video": 2}
    assert bucket["mem"] == 13752 * 1024
    assert "capacity-video" not in per_pid[100]


NVIDIA_SMI = """\
00000000:01:00.0, 37, 11595, 12282, 2100, 51, 4, 12, [N/A], 0
"""


def test_nvidia_smi_rows_are_keyed_by_the_sysfs_address():
    stats = gpu.parse_nvidia_smi(NVIDIA_SMI)
    card = stats["0000:01:00.0"]
    assert card["busy"] == 37.0
    assert card["mem_used"] == 11595 << 20
    assert card["engines"] == {"3D / Compute": 37.0, "Video Encode": 4.0,
                               "Video Decode": 12.0, "Optical Flow": 0.0}


def test_engines_are_laid_out_in_a_stable_order():
    names = ["Video Enhance", "Copy", "Zebra", "3D", "Video Encode/Decode"]
    assert sorted(names, key=gpu.engine_sort_key) == [
        "3D", "Copy", "Video Encode/Decode", "Video Enhance", "Zebra"]
