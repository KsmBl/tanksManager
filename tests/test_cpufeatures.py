"""CPU flags into the names people know them by."""

from tanksmanager.backend import cpufeatures

V3 = ("fpu cx8 cmov mmx fxsr sse sse2 syscall lm cx16 lahf_lm popcnt sse4_1 "
      "sse4_2 ssse3 pni avx avx2 bmi1 bmi2 f16c fma abm movbe xsave vmx ept "
      "aes sha_ni nx").split()


def test_flags_are_read_from_the_first_processor(fake_tree):
    path = fake_tree.write("cpuinfo", "processor\t: 0\nflags\t\t: fpu sse\n\n"
                                      "processor\t: 1\nflags\t\t: other\n")
    assert cpufeatures.read_flags(path) == ["fpu", "sse"]


def test_arm_features_line_is_read_too(fake_tree):
    path = fake_tree.write("cpuinfo", "processor\t: 0\nFeatures\t: fp asimd aes\n")
    assert cpufeatures.read_flags(path) == ["fp", "asimd", "aes"]


def test_kernel_names_become_familiar_ones():
    rows = cpufeatures.describe(V3)
    assert rows["Architecture"] == "x86-64-v3"
    assert rows["Virtualisation"] == "Intel VT-x with EPT"
    assert "SSE3" in rows["Instructions"] and "pni" not in rows["Instructions"]
    assert "LZCNT" in rows["Instructions"]
    assert rows["Cryptography"] == "AES-NI, SHA"


def test_level_stops_at_the_first_missing_flag():
    assert cpufeatures.level(set(V3) - {"avx2"}) == "x86-64-v2"


def test_avx512_subsets_are_named_once():
    flags = set(V3) | {"avx512f", "avx512bw", "avx512_vnni"}
    assert "AVX-512 (F, BW, VNNI)" in cpufeatures.describe(flags)["Instructions"]


def test_virtualisation_switched_off_in_firmware():
    rows = cpufeatures.describe([f for f in V3 if f not in ("vmx", "ept")])
    assert rows["Virtualisation"].startswith("Not available")


def test_unrecognised_architectures_get_the_raw_list():
    assert cpufeatures.describe(["fp", "asimd"]) == {"Features": "fp asimd"}
