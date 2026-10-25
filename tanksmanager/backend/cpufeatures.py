"""What the processor can do, from the flags line of /proc/cpuinfo.

The kernel lists well over a hundred flags, most of them interesting only to
the kernel. This picks out the ones a person asks about - which vector
extensions, whether virtualisation is there, what the crypto instructions
are - and gives them the names they are known by rather than the kernel's
(pni is SSE3, abm is LZCNT, sha_ni is SHA).
"""

from __future__ import annotations

# (flag, name) in the order they were introduced, roughly.
INSTRUCTION_SETS = [
    ("mmx", "MMX"), ("sse", "SSE"), ("sse2", "SSE2"), ("pni", "SSE3"),
    ("ssse3", "SSSE3"), ("sse4_1", "SSE4.1"), ("sse4_2", "SSE4.2"),
    ("sse4a", "SSE4a"), ("avx", "AVX"), ("avx2", "AVX2"), ("fma", "FMA3"),
    ("fma4", "FMA4"), ("f16c", "F16C"), ("avx_vnni", "AVX-VNNI"),
    ("avx_ifma", "AVX-IFMA"), ("avx_vnni_int8", "AVX-VNNI-INT8"),
    ("popcnt", "POPCNT"), ("abm", "LZCNT"), ("bmi1", "BMI1"),
    ("bmi2", "BMI2"), ("adx", "ADX"), ("movbe", "MOVBE"), ("gfni", "GFNI"),
]
CRYPTO = [
    ("aes", "AES-NI"), ("vaes", "VAES"), ("sha_ni", "SHA"),
    ("pclmulqdq", "CLMUL"), ("vpclmulqdq", "VPCLMULQDQ"),
    ("rdrand", "RDRAND"), ("rdseed", "RDSEED"),
]
SECURITY = [
    ("nx", "NX"), ("smep", "SMEP"), ("smap", "SMAP"), ("umip", "UMIP"),
    ("pku", "Protection keys"), ("user_shstk", "CET shadow stack"),
    ("ibt", "CET IBT"), ("sgx", "SGX"), ("sev", "SEV"), ("sev_es", "SEV-ES"),
    ("sev_snp", "SEV-SNP"), ("tme", "TME"),
]

# psABI microarchitecture levels; each includes the one before it.
X86_64_LEVELS = [
    ("x86-64", {"lm", "cmov", "cx8", "fpu", "fxsr", "mmx", "syscall", "sse",
                "sse2"}),
    ("x86-64-v2", {"cx16", "lahf_lm", "popcnt", "sse4_1", "sse4_2", "ssse3",
                   "pni"}),
    ("x86-64-v3", {"avx", "avx2", "bmi1", "bmi2", "f16c", "fma", "abm",
                   "movbe", "xsave"}),
    ("x86-64-v4", {"avx512f", "avx512bw", "avx512cd", "avx512dq", "avx512vl"}),
]


def read_flags(path: str = "/proc/cpuinfo") -> list[str]:
    """The first processor's flags (x86) or features (Arm), as listed."""
    try:
        with open(path, "rb") as fh:
            for line in fh:
                key, _, value = line.partition(b":")
                if key.strip() in (b"flags", b"Features"):
                    return value.decode(errors="replace").split()
    except OSError:
        pass
    return []


def _named(flags: set, table) -> list[str]:
    return [name for flag, name in table if flag in flags]


def _avx512(flags: set) -> str:
    """AVX-512 comes in a dozen subsets; name the family once with them."""
    if "avx512f" not in flags:
        return ""
    subsets = sorted(f[len("avx512"):].lstrip("_").upper()
                     for f in flags
                     if f.startswith("avx512") and f != "avx512f")
    return f"AVX-512 ({', '.join(['F'] + subsets)})" if subsets else "AVX-512"


def _amx(flags: set) -> str:
    if "amx_tile" not in flags:
        return ""
    kinds = [f[len("amx_"):].upper() for f in sorted(flags)
             if f.startswith("amx_") and f != "amx_tile"]
    return f"AMX ({', '.join(kinds)})" if kinds else "AMX"


def level(flags: set) -> str:
    reached = ""
    for name, needs in X86_64_LEVELS:
        if not needs <= flags:
            break
        reached = name
    return reached


def virtualisation(flags: set) -> str:
    if "vmx" in flags:
        extra = " with EPT" if "ept" in flags else ""
        text = f"Intel VT-x{extra}"
    elif "svm" in flags:
        extra = " with NPT" if "npt" in flags else ""
        text = f"AMD-V{extra}"
    elif "hypervisor" in flags:
        return "Running in a virtual machine"
    else:
        # The flags disappear when the firmware has switched it off.
        return "Not available (off in firmware?)"
    if "hypervisor" in flags:
        text += ", running in a virtual machine"
    return text


def describe(raw: list[str]) -> dict:
    """Group the flags into what the Features frame shows.

    Keys are the row captions; a row with nothing in it is left out, so an
    Arm machine gets its own feature list instead of a page of dashes.
    """
    flags = set(raw)
    rows = {}
    arch = level(flags)
    if arch:
        rows["Architecture"] = arch
    if arch or "vmx" in flags or "svm" in flags:
        rows["Virtualisation"] = virtualisation(flags)
    vector = _named(flags, INSTRUCTION_SETS)
    vector += [text for text in (_avx512(flags), _amx(flags)) if text]
    if vector:
        rows["Instructions"] = ", ".join(vector)
    crypto = _named(flags, CRYPTO)
    if crypto:
        rows["Cryptography"] = ", ".join(crypto)
    security = _named(flags, SECURITY)
    if security:
        rows["Security"] = ", ".join(security)
    if not rows and raw:
        rows["Features"] = " ".join(raw)
    return rows
