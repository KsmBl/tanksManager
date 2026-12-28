//! What the processor can do, from the flags line of /proc/cpuinfo.
//!
//! The kernel lists well over a hundred flags, most of them interesting only
//! to the kernel. This picks out the ones a person asks about and gives them
//! the names they are known by rather than the kernel's (pni is SSE3, abm is
//! LZCNT, sha_ni is SHA).

use std::collections::BTreeSet;

type Table = &'static [(&'static str, &'static str)];

const INSTRUCTION_SETS: Table = &[
    ("mmx", "MMX"),
    ("sse", "SSE"),
    ("sse2", "SSE2"),
    ("pni", "SSE3"),
    ("ssse3", "SSSE3"),
    ("sse4_1", "SSE4.1"),
    ("sse4_2", "SSE4.2"),
    ("sse4a", "SSE4a"),
    ("avx", "AVX"),
    ("avx2", "AVX2"),
    ("fma", "FMA3"),
    ("fma4", "FMA4"),
    ("f16c", "F16C"),
    ("avx_vnni", "AVX-VNNI"),
    ("avx_ifma", "AVX-IFMA"),
    ("avx_vnni_int8", "AVX-VNNI-INT8"),
    ("popcnt", "POPCNT"),
    ("abm", "LZCNT"),
    ("bmi1", "BMI1"),
    ("bmi2", "BMI2"),
    ("adx", "ADX"),
    ("movbe", "MOVBE"),
    ("gfni", "GFNI"),
];
const CRYPTO: Table = &[
    ("aes", "AES-NI"),
    ("vaes", "VAES"),
    ("sha_ni", "SHA"),
    ("pclmulqdq", "CLMUL"),
    ("vpclmulqdq", "VPCLMULQDQ"),
    ("rdrand", "RDRAND"),
    ("rdseed", "RDSEED"),
];
const SECURITY: Table = &[
    ("nx", "NX"),
    ("smep", "SMEP"),
    ("smap", "SMAP"),
    ("umip", "UMIP"),
    ("pku", "Protection keys"),
    ("user_shstk", "CET shadow stack"),
    ("ibt", "CET IBT"),
    ("sgx", "SGX"),
    ("sev", "SEV"),
    ("sev_es", "SEV-ES"),
    ("sev_snp", "SEV-SNP"),
    ("tme", "TME"),
];

/// psABI microarchitecture levels; each includes the one before it.
const LEVELS: &[(&str, &[&str])] = &[
    (
        "x86-64",
        &[
            "lm", "cmov", "cx8", "fpu", "fxsr", "mmx", "syscall", "sse", "sse2",
        ],
    ),
    (
        "x86-64-v2",
        &[
            "cx16", "lahf_lm", "popcnt", "sse4_1", "sse4_2", "ssse3", "pni",
        ],
    ),
    (
        "x86-64-v3",
        &[
            "avx", "avx2", "bmi1", "bmi2", "f16c", "fma", "abm", "movbe", "xsave",
        ],
    ),
    (
        "x86-64-v4",
        &["avx512f", "avx512bw", "avx512cd", "avx512dq", "avx512vl"],
    ),
];

type Flags<'a> = BTreeSet<&'a str>;

/// The first processor's flags (x86) or features (Arm), as listed.
pub fn read_flags(path: &str) -> Vec<String> {
    let bytes = std::fs::read(path).unwrap_or_default();
    String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(|l| l.split_once(':'))
        .find(|(key, _)| matches!(key.trim(), "flags" | "Features"))
        .map(|(_, value)| value.split_whitespace().map(String::from).collect())
        .unwrap_or_default()
}

fn named(flags: &Flags, table: Table) -> Vec<String> {
    table
        .iter()
        .filter(|(flag, _)| flags.contains(flag))
        .map(|(_, name)| name.to_string())
        .collect()
}

/// A family that comes in many subsets: name it once, with them.
fn family(
    flags: &Flags,
    base: &str,
    prefix: &str,
    name: &str,
    first: Option<&str>,
) -> Option<String> {
    if !flags.contains(base) {
        return None;
    }
    let mut subsets: Vec<String> = flags
        .iter()
        .filter(|f| **f != base)
        .filter_map(|f| f.strip_prefix(prefix))
        .map(|f| f.trim_start_matches('_').to_uppercase())
        .collect();
    if subsets.is_empty() {
        return Some(name.into());
    }
    subsets.sort();
    if let Some(first) = first {
        subsets.insert(0, first.into());
    }
    Some(format!("{name} ({})", subsets.join(", ")))
}

fn level(flags: &Flags) -> &'static str {
    LEVELS
        .iter()
        .take_while(|(_, needs)| needs.iter().all(|f| flags.contains(f)))
        .last()
        .map_or("", |(name, _)| name)
}

fn virtualisation(flags: &Flags) -> String {
    let mut text = if flags.contains("vmx") {
        String::from("Intel VT-x")
            + if flags.contains("ept") {
                " with EPT"
            } else {
                ""
            }
    } else if flags.contains("svm") {
        String::from("AMD-V")
            + if flags.contains("npt") {
                " with NPT"
            } else {
                ""
            }
    } else if flags.contains("hypervisor") {
        return "Running in a virtual machine".into();
    } else {
        // The flags disappear when the firmware has switched it off.
        return "Not available (off in firmware?)".into();
    };
    if flags.contains("hypervisor") {
        text += ", running in a virtual machine";
    }
    text
}

/// Group the flags into the rows of the Features frame. A row with nothing in
/// it is left out, so an Arm machine gets its own list instead of dashes.
pub fn describe(raw: &[String]) -> Vec<(&'static str, String)> {
    let flags: Flags = raw.iter().map(String::as_str).collect();
    let mut rows = Vec::new();
    let arch = level(&flags);
    if !arch.is_empty() {
        rows.push(("Architecture", arch.to_string()));
    }
    if !arch.is_empty() || flags.contains("vmx") || flags.contains("svm") {
        rows.push(("Virtualisation", virtualisation(&flags)));
    }
    let mut vector = named(&flags, INSTRUCTION_SETS);
    vector.extend(family(&flags, "avx512f", "avx512", "AVX-512", Some("F")));
    vector.extend(family(&flags, "amx_tile", "amx_", "AMX", None));
    for (caption, names) in [
        ("Instructions", vector),
        ("Cryptography", named(&flags, CRYPTO)),
        ("Security", named(&flags, SECURITY)),
    ] {
        if !names.is_empty() {
            rows.push((caption, names.join(", ")));
        }
    }
    if rows.is_empty() && !raw.is_empty() {
        rows.push(("Features", raw.join(" ")));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::testing::Tree;

    const V3: &str = "fpu cx8 cmov mmx fxsr sse sse2 syscall lm cx16 lahf_lm popcnt sse4_1 \
                      sse4_2 ssse3 pni avx avx2 bmi1 bmi2 f16c fma abm movbe xsave vmx ept \
                      aes sha_ni nx";

    fn rows(text: &str) -> std::collections::HashMap<&'static str, String> {
        let raw: Vec<String> = text.split_whitespace().map(String::from).collect();
        describe(&raw).into_iter().collect()
    }

    #[test]
    fn flags_are_read_from_the_first_processor() {
        let tree = Tree::new();
        let path = tree.write(
            "a",
            "processor\t: 0\nflags\t\t: fpu sse\n\nflags\t\t: other\n",
        );
        assert_eq!(read_flags(&path), ["fpu", "sse"]);
        let path = tree.write("b", "processor\t: 0\nFeatures\t: fp asimd aes\n");
        assert_eq!(read_flags(&path), ["fp", "asimd", "aes"]);
    }

    #[test]
    fn kernel_names_become_familiar_ones() {
        let r = rows(V3);
        assert_eq!(r["Architecture"], "x86-64-v3");
        assert_eq!(r["Virtualisation"], "Intel VT-x with EPT");
        assert!(r["Instructions"].contains("SSE3") && !r["Instructions"].contains("pni"));
        assert!(r["Instructions"].contains("LZCNT"));
        assert_eq!(r["Cryptography"], "AES-NI, SHA");
    }

    #[test]
    fn the_level_stops_at_the_first_missing_flag() {
        assert_eq!(rows(&V3.replace("avx2 ", ""))["Architecture"], "x86-64-v2");
    }

    #[test]
    fn subsets_are_named_once() {
        let r = rows(&format!(
            "{V3} avx512f avx512bw avx512_vnni amx_tile amx_int8"
        ));
        assert!(r["Instructions"].contains("AVX-512 (F, BW, VNNI)"));
        assert!(r["Instructions"].contains("AMX (INT8)"));
    }

    #[test]
    fn virtualisation_switched_off_in_firmware() {
        assert!(rows(&V3.replace("vmx ept ", ""))["Virtualisation"].starts_with("Not available"));
    }

    #[test]
    fn unrecognised_architectures_get_the_raw_list() {
        assert_eq!(rows("fp asimd")["Features"], "fp asimd");
    }
}
