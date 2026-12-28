//! Per-physical-drive statistics for the Disk cards.
//!
//! Only real hardware is listed: a /sys/block entry counts as a drive when it
//! has a `device` symlink, which excludes loop, zram and device-mapper nodes.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::CString;

use super::model::DriveInfo;
use super::util::{exists, list_dir, read_int, read_or_empty, real_basename};

const SYS_BLOCK: &str = "/sys/block";

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Counter {
    pub reads: u64,
    pub read_bytes: u64,
    pub read_ms: u64,
    pub writes: u64,
    pub write_bytes: u64,
    pub write_ms: u64,
    pub busy_ms: u64,
}

pub fn parse_diskstats(text: &str) -> HashMap<String, Counter> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        let num = |i: usize| f.get(i).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        if f.len() >= 13 {
            // Sectors here are always 512 bytes, whatever the drive uses.
            out.insert(
                f[2].to_string(),
                Counter {
                    reads: num(3),
                    read_bytes: num(5) * 512,
                    read_ms: num(6),
                    writes: num(7),
                    write_bytes: num(9) * 512,
                    write_ms: num(10),
                    busy_ms: num(12),
                },
            );
        }
    }
    out
}

/// Partition -> parent disk, and device-mapper node -> what it sits on.
#[derive(Default)]
struct Topology {
    parts: HashMap<String, String>,
    dm: HashMap<String, Vec<String>>,
}

impl Topology {
    fn read(root: &str) -> Self {
        let mut out = Topology::default();
        for disk in list_dir(root) {
            let base = format!("{root}/{disk}");
            if disk.starts_with("dm-") {
                out.dm.insert(disk, list_dir(&format!("{base}/slaves")));
                continue;
            }
            for entry in list_dir(&base) {
                if exists(&format!("{base}/{entry}/partition")) {
                    out.parts.insert(entry, disk.clone());
                }
            }
        }
        out
    }

    /// The physical drive underneath a kernel device name.
    fn disk_of(&self, name: &str, disks: &BTreeMap<String, DriveInfo>) -> Option<String> {
        let mut seen = HashSet::new();
        let mut stack = vec![name.to_string()];
        while let Some(current) = stack.pop() {
            if !seen.insert(current.clone()) {
                continue;
            }
            if disks.contains_key(&current) {
                return Some(current);
            }
            if let Some(parent) = self.parts.get(&current) {
                return Some(parent.clone());
            }
            if let Some(below) = self.dm.get(&current) {
                stack.extend(below.iter().cloned());
            }
        }
        None
    }
}

/// /proc/mounts writes spaces and the like as octal escapes.
fn unescape(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let octal = text
            .get(i + 1..i + 4)
            .filter(|_| bytes[i] == b'\\')
            .and_then(|o| u8::from_str_radix(o, 8).ok());
        if let Some(byte) = octal {
            out.push(byte);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// (device, mount point, filesystem) of everything backed by a block device.
fn block_mounts() -> Vec<(String, String, String)> {
    let kinds = std::fs::read_to_string("/proc/filesystems").unwrap_or_default();
    let real: HashSet<&str> = kinds
        .lines()
        .filter(|l| !l.starts_with("nodev"))
        .map(str::trim)
        .chain(["zfs"])
        .collect();
    let bytes = std::fs::read("/proc/self/mounts").unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    text.lines()
        .filter_map(|line| {
            let mut f = line.split(' ');
            let (device, mount, kind) = (f.next()?, f.next()?, f.next()?);
            real.contains(kind)
                .then(|| (unescape(device), unescape(mount), kind.to_string()))
        })
        .collect()
}

/// (total, used, percent) the way df counts: against what users may fill.
fn usage(mount: &str) -> Option<(u64, u64, f64)> {
    let path = CString::new(mount).ok()?;
    // SAFETY: statvfs fills the plain struct it is given.
    let st = unsafe {
        let mut st: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(path.as_ptr(), &mut st) != 0 {
            return None;
        }
        st
    };
    let unit = st.f_frsize as u64;
    let total = st.f_blocks as u64 * unit;
    let used = total.saturating_sub(st.f_bfree as u64 * unit);
    let usable = used + st.f_bavail as u64 * unit;
    let percent = super::model::ratio(used, usable) * 100.0;
    Some((total, used, (percent * 10.0).round() / 10.0))
}

/// Re-read on every sample (about 0.1 ms), so a drive plugged in or pulled
/// out turns up, or goes away, on the next tick.
fn detect(root: &str) -> BTreeMap<String, DriveInfo> {
    let mut found = BTreeMap::new();
    for name in list_dir(root) {
        let base = format!("{root}/{name}");
        if !exists(&format!("{base}/device")) {
            continue;
        }
        // A card reader with no card in it reports zero sectors. Treating
        // that as "not there" makes inserting a card behave like plugging in
        // a drive.
        let size = read_int(&format!("{base}/size")).unwrap_or(0).max(0) as u64 * 512;
        if size == 0 {
            continue;
        }
        let model = ["model", "name", "id"]
            .iter()
            .map(|f| read_or_empty(&format!("{base}/device/{f}")))
            .find(|v| !v.is_empty())
            .unwrap_or_else(|| name.clone());
        let flag = |path: &str, or| read_int(&format!("{base}/{path}")).unwrap_or(or) != 0;
        let kind = if name.starts_with("nvme") {
            "NVMe SSD"
        } else if name.starts_with("mmcblk") {
            "SD card"
        } else if flag("removable", 0) {
            "Removable drive"
        } else if flag("queue/rotational", 1) {
            "Hard disk"
        } else {
            "SSD"
        };
        found.insert(
            name.clone(),
            DriveInfo {
                name,
                model,
                kind: kind.into(),
                size,
                ..Default::default()
            },
        );
    }
    found
}

#[derive(Default)]
pub struct DriveSampler {
    prev: HashMap<String, Counter>,
}

impl DriveSampler {
    pub fn sample(&mut self, interval: f64, counters: &HashMap<String, Counter>) -> Vec<DriveInfo> {
        self.sample_at(SYS_BLOCK, interval, counters)
    }

    fn sample_at(
        &mut self,
        root: &str,
        interval: f64,
        counters: &HashMap<String, Counter>,
    ) -> Vec<DriveInfo> {
        let mut drives = detect(root);
        // Drop the counters of a drive that left: if the kernel hands its
        // name to another device, a stale baseline would invent a huge delta.
        self.prev.retain(|name, _| drives.contains_key(name));
        if drives.is_empty() {
            return Vec::new();
        }
        let topology = Topology::read(root);
        for (device, mount, kind) in block_mounts() {
            let Some(owner) =
                real_basename(&device).and_then(|name| topology.disk_of(&name, &drives))
            else {
                continue;
            };
            if let (Some(drive), Some((total, used, pct))) = (drives.get_mut(&owner), usage(&mount))
            {
                drive.mounts.push((mount, kind, total, used, pct));
            }
        }
        for (name, info) in &mut drives {
            info.mounts.sort_by(|a, b| a.0.cmp(&b.0));
            let Some(&now) = counters.get(name) else {
                continue;
            };
            let Some(prev) = self.prev.insert(name.clone(), now) else {
                continue;
            };
            if interval <= 0.0 {
                continue;
            }
            let per_s = |a: u64, b: u64| a.saturating_sub(b) as f64 / interval;
            info.read_bps = per_s(now.read_bytes, prev.read_bytes);
            info.write_bps = per_s(now.write_bytes, prev.write_bytes);
            info.read_iops = per_s(now.reads, prev.reads);
            info.write_iops = per_s(now.writes, prev.writes);
            info.active = (per_s(now.busy_ms, prev.busy_ms) / 10.0).min(100.0);
            let served =
                now.reads.saturating_sub(prev.reads) + now.writes.saturating_sub(prev.writes);
            if served > 0 {
                let spent = now.read_ms.saturating_sub(prev.read_ms)
                    + now.write_ms.saturating_sub(prev.write_ms);
                info.response_ms = spent as f64 / served as f64;
            }
        }
        drives.into_values().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::testing::Tree;

    fn add(tree: &Tree, name: &str, sectors: &str, rotational: &str, device: bool) {
        tree.write(&format!("{name}/size"), sectors);
        tree.write(&format!("{name}/queue/rotational"), rotational);
        if device {
            tree.write(&format!("{name}/device/model"), "Samsung SSD 860\n");
        }
    }

    #[test]
    fn only_hardware_counts() {
        let tree = Tree::new();
        add(&tree, "sda", "1000215216\n", "0", true);
        for name in ["loop0", "zram0", "dm-0"] {
            add(&tree, name, "1000", "0", false);
        }
        add(&tree, "mmcblk0", "0", "0", true); // a reader with no card in it
        let found = detect(&tree.path(""));
        assert_eq!(found.keys().collect::<Vec<_>>(), ["sda"]);
        assert_eq!(found["sda"].model, "Samsung SSD 860");
        assert_eq!(found["sda"].size, 1000215216 * 512);
        assert_eq!(found["sda"].kind, "SSD");
    }

    #[test]
    fn kinds() {
        let tree = Tree::new();
        add(&tree, "sda", "1", "1", true);
        add(&tree, "nvme0n1", "1", "0", true);
        add(&tree, "mmcblk0", "1", "0", true);
        let found = detect(&tree.path(""));
        assert_eq!(found["sda"].kind, "Hard disk");
        assert_eq!(found["nvme0n1"].kind, "NVMe SSD");
        assert_eq!(found["mmcblk0"].kind, "SD card");
    }

    #[test]
    fn rates_and_dropped_counters() {
        let tree = Tree::new();
        add(&tree, "sdz", "1000", "0", true);
        let stats = |r: u64, busy: u64| {
            parse_diskstats(&format!("8 0 sdz {r} 0 {r} {r} 0 0 0 0 0 {busy} 0\n"))
        };
        let mut sampler = DriveSampler::default();
        let root = tree.path("");
        assert_eq!(
            sampler.sample_at(&root, 1.0, &stats(100, 0))[0].read_bps,
            0.0
        );
        let d = &sampler.sample_at(&root, 2.0, &stats(300, 1000))[0];
        assert_eq!(d.read_bps, 200.0 * 512.0 / 2.0);
        assert_eq!((d.read_iops, d.active, d.response_ms), (100.0, 50.0, 1.0));

        std::fs::rename(tree.path("sdz"), tree.path("gone")).unwrap();
        std::fs::remove_dir_all(tree.path("gone")).unwrap();
        sampler.sample_at(&root, 1.0, &stats(1, 1));
        assert!(sampler.prev.is_empty());
    }

    #[test]
    fn mounts_are_found_through_device_mapper() {
        let tree = Tree::new();
        add(&tree, "sda", "1000", "0", true);
        tree.write("sda/sda2/partition", "2");
        tree.write("dm-1/slaves/dm-0/x", "");
        tree.write("dm-0/slaves/sda2/x", "");
        let root = tree.path("");
        let topology = Topology::read(&root);
        assert_eq!(
            topology.disk_of("dm-1", &detect(&root)).as_deref(),
            Some("sda")
        );
        assert_eq!(topology.disk_of("nope", &detect(&root)), None);
    }

    #[test]
    fn mount_escapes() {
        assert_eq!(unescape(r"/media/my\040disk\134x"), r"/media/my disk\x");
        assert_eq!(unescape(r"/odd\"), r"/odd\");
    }
}
