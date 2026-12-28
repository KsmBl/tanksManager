//! The snapshots the worker hands to the window.
//!
//! They also travel as JSON to a window on another machine. Each record
//! carries its name under "@" and a map is {"@": "dict", "items": [...]}:
//! the format version 1 of this program spoke, so either end may be old.
//! What arrives can only ever become one of the types below.

use serde::{Deserialize, Serialize};

/// Maps are kept as pairs: they are tiny, and their order matters on screen.
pub type Pairs<V> = Vec<(String, V)>;

mod dict {
    use super::Pairs;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize)]
    struct Out<'a, V> {
        #[serde(rename = "@")]
        kind: &'static str,
        items: &'a Pairs<V>,
    }

    #[derive(Deserialize)]
    struct In<V> {
        items: Pairs<V>,
    }

    pub fn serialize<S: Serializer, V: Serialize>(v: &Pairs<V>, s: S) -> Result<S::Ok, S::Error> {
        Out {
            kind: "dict",
            items: v,
        }
        .serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>, V: Deserialize<'de>>(
        d: D,
    ) -> Result<Pairs<V>, D::Error> {
        Ok(In::deserialize(d)?.items)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "@")]
pub struct ProcInfo {
    pub pid: i32,
    pub ppid: i32,
    pub name: String,
    pub username: String,
    pub status: String,
    /// 0..100 over the whole machine, as Windows counts.
    pub cpu: f64,
    /// 0..100 per core, as htop counts.
    pub cpu_raw: f64,
    pub rss: u64,
    pub vms: u64,
    pub shared: u64,
    pub threads: i32,
    pub nice: i32,
    pub create_time: f64,
    pub cpu_time: f64,
    pub read_bps: f64,
    pub write_bps: f64,
    pub cmdline: String,
    pub exe: String,
    pub terminal: String,
    /// systemd unit or scope, "" when there is none.
    pub unit: String,
    /// 0..100 of the busiest engine, 0 unless measured.
    pub gpu: f64,
    pub is_own: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "@")]
pub struct NicInfo {
    pub name: String,
    /// Mbit/s, 0 when unknown.
    pub speed: u64,
    pub is_up: bool,
    pub duplex: String,
    pub addr: String,
    pub sent: u64,
    pub recv: u64,
    pub sent_bps: f64,
    pub recv_bps: f64,
    /// 0..100 of the link speed.
    pub utilisation: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "@")]
pub struct SwapDev {
    pub path: String,
    /// "partition" or "file".
    pub kind: String,
    pub size: u64,
    pub used: u64,
    pub priority: i64,
    pub is_zram: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "@")]
pub struct ZramDev {
    pub name: String,
    /// Capacity as the kernel sees it, uncompressed.
    pub disksize: u64,
    /// Uncompressed bytes currently stored.
    pub orig: u64,
    pub compressed: u64,
    /// RAM actually occupied, metadata included.
    pub mem_used: u64,
    pub algorithm: String,
    /// "swap", a mount point, or "unused".
    pub used_as: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "@")]
pub struct DriveInfo {
    pub name: String,
    pub model: String,
    /// "NVMe SSD", "SSD", "Hard disk", "SD card", "Removable drive".
    pub kind: String,
    pub size: u64,
    pub read_bps: f64,
    pub write_bps: f64,
    pub read_iops: f64,
    pub write_iops: f64,
    /// Percent of the interval the queue was busy.
    pub active: f64,
    pub response_ms: f64,
    /// (mount point, filesystem, total, used, percent)
    pub mounts: Vec<(String, String, u64, u64, f64)>,
}

impl DriveInfo {
    pub fn total_bps(&self) -> f64 {
        self.read_bps + self.write_bps
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "@")]
pub struct GpuInfo {
    pub key: String,
    pub name: String,
    pub driver: String,
    pub pdev: String,
    /// Headline utilisation, 0..100.
    pub busy: f64,
    #[serde(with = "dict")]
    pub engines: Pairs<f64>,
    pub mem_used: u64,
    pub mem_total: u64,
    pub freq: f64,
    pub freq_max: f64,
    pub temp: f64,
    pub clients: u32,
    /// How `busy` was measured.
    pub source: String,
    pub note: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "@", rename = "record", default)]
pub struct MemInfo {
    pub total: u64,
    pub available: u64,
    pub percent: f64,
    pub used: u64,
    pub free: u64,
    pub active: u64,
    pub inactive: u64,
    pub buffers: u64,
    pub cached: u64,
    pub shared: u64,
    pub slab: u64,
}

impl MemInfo {
    /// What the window calls "in use": everything that is not available.
    pub fn in_use(&self) -> u64 {
        self.total.saturating_sub(self.available)
    }

    pub fn fraction(&self) -> f64 {
        ratio(self.in_use(), self.total)
    }
}

pub fn ratio(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 / whole as f64
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "@", rename = "record", default)]
pub struct SwapInfo {
    pub total: u64,
    pub used: u64,
    pub free: u64,
    pub percent: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "@")]
pub struct SystemSnapshot {
    pub ts: f64,
    pub interval: f64,
    pub cpu_total: f64,
    pub cpu_cores: Vec<f64>,
    pub cpu_kernel: f64,
    pub cpu_kernel_cores: Vec<f64>,
    pub cpu_freq: f64,
    pub cpu_model: String,
    pub load_avg: (f64, f64, f64),
    pub mem: MemInfo,
    pub swap: SwapInfo,
    pub kernel_slab_recl: u64,
    pub kernel_slab_unrecl: u64,
    pub page_tables: u64,
    pub committed: u64,
    pub commit_limit: u64,
    pub handles: u64,
    pub nthreads: u64,
    pub nprocs: u64,
    pub uptime: f64,
    #[serde(with = "dict")]
    pub temps: Pairs<Vec<(String, f64)>>,
    pub nics: Vec<NicInfo>,
    pub disk_read_bps: f64,
    pub disk_write_bps: f64,
    pub swaps: Vec<SwapDev>,
    pub zrams: Vec<ZramDev>,
    /// RAM the zswap pool occupies, compressed.
    pub zswap_pool: u64,
    /// Original size of what it holds.
    pub zswapped: u64,
    pub zswap_on: bool,
    pub zswap_compressor: String,
    pub drives: Vec<DriveInfo>,
    pub gpus: Vec<GpuInfo>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "@")]
pub struct Snapshot {
    pub system: SystemSnapshot,
    pub procs: Vec<ProcInfo>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "@")]
pub struct Module {
    pub locator: String,
    pub size: u64,
    /// DDR4, DDR5, LPDDR5 ...
    #[serde(rename = "type")]
    pub kind: String,
    /// DIMM, SODIMM ...
    pub form: String,
    /// Rated, MT/s.
    pub speed: u64,
    /// What it actually runs at, MT/s.
    pub configured: u64,
    pub part: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "@")]
pub struct MemoryHardware {
    pub modules: Vec<Module>,
    pub slots: u64,
}
