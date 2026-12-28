//! The installed memory modules: type, speed, slots.
//!
//! This lives in the SMBIOS tables, which only root may read. systemd's udev
//! decodes the memory entries into properties on the dmi device and leaves
//! them in its database, readable by anyone - the same figures dmidecode
//! prints, without the privileges.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::model::{MemoryHardware, Module};

const UDEV_DMI: &str = "/run/udev/data/+dmi:id";

impl MemoryHardware {
    fn joined(&self, field: impl Fn(&Module) -> &String) -> String {
        let set: BTreeSet<&str> = self
            .modules
            .iter()
            .map(|m| field(m).as_str())
            .filter(|v| !v.is_empty())
            .collect();
        set.into_iter().collect::<Vec<_>>().join(" / ")
    }

    pub fn kind(&self) -> String {
        self.joined(|m| &m.kind)
    }

    pub fn form(&self) -> String {
        self.joined(|m| &m.form)
    }

    /// The speed the memory runs at; mixed modules run at the slowest.
    pub fn speed(&self) -> u64 {
        let running = |m: &Module| {
            if m.configured > 0 {
                m.configured
            } else {
                m.speed
            }
        };
        self.modules
            .iter()
            .map(running)
            .filter(|&s| s > 0)
            .min()
            .unwrap_or(0)
    }

    pub fn rated(&self) -> u64 {
        self.modules
            .iter()
            .map(|m| m.speed)
            .filter(|&s| s > 0)
            .min()
            .unwrap_or(0)
    }
}

/// None when udev has recorded nothing: no systemd, or a VM without SMBIOS
/// memory entries.
pub fn read_memory_hardware() -> Option<MemoryHardware> {
    read_from(UDEV_DMI)
}

fn read_from(path: &str) -> Option<MemoryHardware> {
    let bytes = std::fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let mut devices: BTreeMap<u32, HashMap<&str, &str>> = BTreeMap::new();
    let mut slots = 0;
    for line in text.lines() {
        let Some((key, value)) = line.strip_prefix("E:").and_then(|l| l.split_once('=')) else {
            continue;
        };
        let value = value.trim();
        if key == "MEMORY_ARRAY_NUM_DEVICES" {
            slots = value.parse().unwrap_or(0);
        } else if let Some((index, field)) = key
            .strip_prefix("MEMORY_DEVICE_")
            .and_then(|k| k.split_once('_'))
        {
            if let Ok(index) = index.parse() {
                devices.entry(index).or_default().insert(field, value);
            }
        }
    }
    let mut modules = Vec::new();
    for f in devices.values() {
        let number = |name: &str| f.get(name).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        let clean = |name: &str| match f.get(name).copied().unwrap_or("") {
            "Unknown" | "Not Specified" | "None" | "Other" => String::new(),
            value => value.to_string(),
        };
        // Empty slots are listed too, as PRESENT=0 or with no size.
        if f.get("PRESENT") == Some(&"0") || number("SIZE") == 0 {
            continue;
        }
        modules.push(Module {
            locator: clean("LOCATOR"),
            size: number("SIZE"),
            kind: clean("TYPE"),
            form: clean("FORM_FACTOR"),
            speed: number("SPEED_MTS"),
            configured: number("CONFIGURED_SPEED_MTS"),
            part: clean("PART_NUMBER"),
        });
    }
    if modules.is_empty() {
        return None;
    }
    if slots == 0 {
        slots = devices.len() as u64;
    }
    Some(MemoryHardware { modules, slots })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::testing::Tree;

    const UDEV: &str = "I:123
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
";

    #[test]
    fn empty_slots_are_skipped_but_counted() {
        let tree = Tree::new();
        let hw = read_from(&tree.write("dmi", UDEV)).unwrap();
        assert_eq!((hw.modules.len(), hw.slots), (1, 2));
        assert_eq!(hw.modules[0].locator, "DIMM B");
        assert_eq!(hw.modules[0].size, 64 << 30);
        assert_eq!((hw.kind().as_str(), hw.form().as_str()), ("DDR5", "SODIMM"));
        assert_eq!((hw.speed(), hw.rated()), (5200, 5600));
    }

    #[test]
    fn mixed_modules_run_at_the_slowest() {
        let tree = Tree::new();
        let text = UDEV.replace(
            "DEVICE_0_PRESENT=0",
            "DEVICE_0_SIZE=8589934592\nE:MEMORY_DEVICE_0_SPEED_MTS=4800",
        );
        assert_eq!(read_from(&tree.write("dmi", &text)).unwrap().speed(), 4800);
    }

    #[test]
    fn a_missing_database_is_none() {
        assert_eq!(read_from("/definitely/not/here"), None);
    }
}
