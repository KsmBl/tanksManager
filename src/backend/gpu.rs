//! GPU telemetry.
//!
//! Linux has no single source for this, so three are tried in order:
//!
//!   1. `device/gpu_busy_percent` - amdgpu exposes it directly
//!   2. DRM `fdinfo` accounting   - i915/xe/amdgpu/panfrost and friends publish
//!      per-engine busy nanoseconds per open client
//!   3. `nvidia-smi`              - the proprietary stack
//!
//! The fdinfo route only sees processes this user is allowed to inspect,
//! which on a desktop is the interesting ones.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use super::model::GpuInfo;
use super::util::{
    self, exists, list_dir, read_int, read_or_empty, real_basename, title_case, which, ProcReader,
};

/// Windows names the engines 3D / Copy / Video Decode / Video Encode; the
/// kernel uses the driver's own vocabulary. Matched exactly first, then by
/// prefix in this order.
const ENGINE_LABELS: &[(&str, &str)] = &[
    ("render", "3D"),
    ("rcs", "3D"),
    ("gfx", "3D"),
    ("compute", "Compute"),
    ("ccs", "Compute"),
    ("copy", "Copy"),
    ("bcs", "Copy"),
    ("blitter", "Copy"),
    ("dma", "Copy"),
    ("video-enhance", "Video Enhance"),
    ("vecs", "Video Enhance"),
    ("vpe", "Video Enhance"),
    ("video", "Video Encode/Decode"),
    ("vcs", "Video Encode/Decode"),
    ("dec", "Video Decode"),
    ("enc", "Video Encode"),
    ("jpeg", "JPEG"),
    ("ofa", "Optical Flow"),
];
/// The order the engine graphs are laid out in; anything else follows.
const ENGINE_ORDER: &[&str] = &[
    "3D",
    "3D / Compute",
    "Compute",
    "Copy",
    "Video Decode",
    "Video Encode",
    "Video Encode/Decode",
    "Video Enhance",
    "JPEG",
    "Optical Flow",
];

/// How often to look for programs that have started using a GPU. Those known
/// are read every time.
const WALK_INTERVAL: Duration = Duration::from_secs(3);

const NVIDIA_FIELDS: &str = "pci.bus_id,utilization.gpu,memory.used,memory.total,clocks.sm,\
                             temperature.gpu,utilization.encoder,utilization.decoder,\
                             utilization.jpeg,utilization.ofa";
/// Which engine each column of the answer reads into. utilization.gpu is any
/// kernel running at all - graphics or CUDA.
const NVIDIA_ENGINES: &[(usize, &str)] = &[
    (1, "3D / Compute"),
    (6, "Video Encode"),
    (7, "Video Decode"),
    (8, "JPEG"),
    (9, "Optical Flow"),
];

pub fn engine_sort_key(label: &str) -> (usize, String) {
    let place = ENGINE_ORDER.iter().position(|e| *e == label);
    (place.unwrap_or(ENGINE_ORDER.len()), label.to_string())
}

fn engine_label(raw: &str) -> String {
    let key = raw.to_lowercase();
    let exact = ENGINE_LABELS.iter().find(|(k, _)| *k == key);
    exact
        .or_else(|| ENGINE_LABELS.iter().find(|(k, _)| key.starts_with(k)))
        .map_or_else(
            || title_case(&raw.replace('-', " ")),
            |(_, l)| l.to_string(),
        )
}

fn vendor_name(id: &str) -> &'static str {
    match id {
        "0x8086" => "Intel",
        "0x1002" | "0x1022" => "AMD",
        "0x10de" => "NVIDIA",
        "0x15ad" => "VMware",
        "0x1af4" => "Red Hat",
        "0x1414" => "Microsoft",
        "0x13b5" => "ARM",
        "0x5143" => "Qualcomm",
        _ => "Unknown",
    }
}

/// Where distributions keep the PCI ID database lspci itself reads.
const PCI_IDS: &[&str] = &[
    "/usr/share/hwdata/pci.ids",
    "/usr/share/misc/pci.ids",
    "/usr/share/pci.ids",
];

/// Human readable name for a PCI vendor/device pair.
///
/// lspci would answer this too, but it reads every device's config space,
/// which wakes a discrete GPU out of runtime suspend. The IDs are in sysfs
/// and the names in a file, so this never touches the hardware.
fn pci_name(vendor: &str, device: &str, paths: &[&str]) -> Option<String> {
    let strip = |id: &str| id.to_lowercase().trim_start_matches("0x").to_string();
    let vendor = strip(vendor) + "  ";
    let device = format!("\t{}  ", strip(device));
    for path in paths {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        let mut lines = text.lines();
        let Some(name) = lines.find_map(|l| l.strip_prefix(vendor.as_str())) else {
            continue;
        };
        let name = name.replace(" Corporation", "").replace(" Inc.", "");
        return lines
            .filter(|l| !l.starts_with('#')) // comments sit inside vendor blocks
            .take_while(|l| l.starts_with('\t'))
            .find_map(|l| l.strip_prefix(device.as_str()))
            .map(|d| format!("{} {}", name.trim(), d.trim()));
    }
    None
}

#[derive(Clone, Debug, Default, PartialEq)]
struct NvidiaCard {
    busy: f64,
    mem_used: u64,
    mem_total: u64,
    freq: f64,
    temp: f64,
    engines: Vec<(String, f64)>,
}

/// nvidia-smi CSV, one line per card. Cards answer [N/A] for the engines they
/// do not have or cannot meter; those are left out rather than read as zero.
fn parse_nvidia_smi(out: &str) -> HashMap<String, NvidiaCard> {
    let mut stats = HashMap::new();
    for line in out.lines() {
        let parts: Vec<&str> = line.split(',').map(str::trim).collect();
        let number = |i: usize| parts.get(i).and_then(|v| v.parse::<f64>().ok());
        let (true, Some(busy)) = (parts.len() >= 6, number(1)) else {
            continue;
        };
        // nvidia-smi writes the PCI domain with eight digits
        // (00000000:01:00.0) where sysfs uses four (0000:01:00.0).
        let address = parts[0].to_lowercase();
        let short = address.len().saturating_sub(12);
        let mib = |i| (number(i).unwrap_or(0.0) as u64) << 20;
        stats.insert(
            address.get(short..).unwrap_or(&address).to_string(),
            NvidiaCard {
                busy,
                mem_used: mib(2),
                mem_total: mib(3),
                freq: number(4).unwrap_or(0.0),
                temp: number(5).unwrap_or(0.0),
                engines: NVIDIA_ENGINES
                    .iter()
                    .filter_map(|&(i, label)| Some((label.to_string(), number(i)?)))
                    .collect(),
            },
        );
    }
    stats
}

/// '13752 KiB' -> bytes.
fn fdinfo_bytes(value: &str) -> u64 {
    let (number, unit) = value.split_once(' ').unwrap_or((value, ""));
    let shift = match unit.trim() {
        "KiB" => 10,
        "MiB" => 20,
        "GiB" => 30,
        _ => 0,
    };
    number.parse::<u64>().unwrap_or(0) << shift
}

type Engines = BTreeMap<String, u64>;

#[derive(Clone, Debug, Default, PartialEq)]
struct Device {
    engines: Engines,
    /// How many engines of a class there are: busy time is summed over all
    /// of them, so it has to be divided by this to stay a percentage.
    capacity: HashMap<String, u64>,
    mem: u64,
    clients: u32,
}

type Scan = (HashMap<String, Device>, HashMap<i32, Engines>);

/// /dev/dri/card0, /dev/dri/renderD128. By name only: seen from outside a
/// container the directory may be another.
fn is_drm_node(path: &Path) -> bool {
    let name = path.file_name().map(|n| n.as_encoded_bytes());
    name.is_some_and(|n| n.starts_with(b"renderD") || n.starts_with(b"card"))
}

/// Every open descriptor of a graphics device, as (pid, descriptor).
///
/// This asks about every descriptor of every process, and few of them are a
/// GPU. Where one leads is a single question to the kernel; opening and
/// reading its fdinfo to find out would be half a dozen.
fn find_nodes(proc_root: &str) -> Vec<(i32, String)> {
    let mut nodes = Vec::new();
    for name in list_dir(proc_root) {
        let Ok(pid) = name.parse::<i32>() else {
            continue;
        };
        let Ok(entries) = std::fs::read_dir(format!("{proc_root}/{pid}/fd")) else {
            continue; // gone, or not ours to look at
        };
        for entry in entries.flatten() {
            if std::fs::read_link(entry.path()).is_ok_and(|to| is_drm_node(&to)) {
                nodes.push((pid, entry.file_name().to_string_lossy().into_owned()));
            }
        }
    }
    nodes
}

/// Read the fdinfo of these descriptors and total the DRM engine counters, per device and
/// per process.
///
/// Several descriptors can share one drm-client-id and each reports the same
/// running totals, so clients are de-duplicated before summing. A client
/// inherited across a fork goes to whichever process is reached first, which
/// is the only attribution the kernel makes available.
fn scan_fdinfo(proc_root: &str, nodes: &[(i32, String)]) -> Scan {
    let (mut per_dev, mut per_pid) = Scan::default();
    let mut seen = HashSet::new();
    let mut reader = ProcReader::default();
    for (pid, fd) in nodes {
        let path = format!("{proc_root}/{pid}/fdinfo/{fd}");
        let Ok(blob) = reader.read(&path) else {
            continue;
        };
        if !blob.windows(10).any(|w| w == b"drm-engine") {
            continue;
        }
        let text = String::from_utf8_lossy(blob);
        let (mut pdev, mut client) = ("", "");
        let mut engines = Engines::new();
        let mut capacity = Vec::new();
        let (mut total, mut resident) = (0, 0);
        for (key, value) in text.lines().filter_map(|l| l.split_once(':')) {
            let value = value.trim();
            if key == "drm-pdev" {
                pdev = value;
            } else if key == "drm-client-id" {
                client = value;
            } else if let Some(engine) = key.strip_prefix("drm-engine-capacity-") {
                capacity.extend(value.parse::<u64>().map(|n| (engine.to_string(), n)));
            } else if let Some(engine) = key.strip_prefix("drm-engine-") {
                let ns = value.split_whitespace().next().unwrap_or("");
                engines.extend(ns.parse::<u64>().map(|n| (engine.to_string(), n)));
            } else if key.starts_with("drm-total-") {
                total += fdinfo_bytes(value);
            } else if key.starts_with("drm-resident-") || key.starts_with("drm-memory-") {
                resident += fdinfo_bytes(value);
            }
        }
        if pdev.is_empty() || engines.is_empty() {
            continue;
        }
        let ident = if client.is_empty() {
            path.clone()
        } else {
            client.to_string()
        };
        if !seen.insert((pdev.to_string(), ident)) {
            continue;
        }
        let device: &mut Device = per_dev.entry(pdev.to_string()).or_default();
        device.clients += 1;
        device.mem += if total > 0 { total } else { resident };
        for (engine, n) in capacity {
            let known = device.capacity.entry(engine).or_insert(1);
            *known = n.max(*known);
        }
        let mine: &mut Engines = per_pid.entry(*pid).or_default();
        for (engine, ns) in engines {
            *device.engines.entry(engine.clone()).or_default() += ns;
            *mine.entry(engine).or_default() += ns;
        }
    }
    (per_dev, per_pid)
}

/// Busy nanoseconds since last time as a percentage. No baseline reads as
/// zero, and so does a counter that went backwards because a client exited.
fn percent(name: &str, ns: u64, prev: Option<&Engines>, available: f64) -> f64 {
    let before = prev.and_then(|p| p.get(name)).copied().unwrap_or(ns);
    (ns.saturating_sub(before) as f64 / available * 100.0).min(100.0)
}

/// Per process, the busiest engine rather than the sum: one that keeps two
/// engines busy would read over 100 %, and the column has to stay comparable
/// with the card's own figure.
fn proc_percent(
    now: &HashMap<i32, Engines>,
    prev: &HashMap<i32, Engines>,
    elapsed: f64,
) -> HashMap<i32, f64> {
    now.iter()
        .filter_map(|(pid, engines)| {
            // A process not seen before has no baseline at all.
            let worst = engines
                .iter()
                .map(|(name, &ns)| percent(name, ns, prev.get(pid), elapsed * 1e9))
                .fold(0.0, f64::max);
            (worst > 0.0).then_some((*pid, worst))
        })
        .collect()
}

struct Card {
    entry: String,
    base: String,
    pdev: String,
    driver: String,
    name: String,
    asleep: bool,
}

pub struct GpuSampler {
    prev: HashMap<String, Engines>,
    prev_proc: HashMap<i32, Engines>,
    prev_at: Instant,
    /// The descriptors that are a GPU, and when they were last looked for.
    nodes: Vec<(i32, String)>,
    nodes_at: Option<Instant>,
    nvidia: Option<String>,
    names: HashMap<(String, String), String>,
    /// VRAM size per device, kept while it sleeps.
    mem_total: HashMap<String, u64>,
    /// Engines each device is known to have. Kept once seen, so an engine
    /// nothing is using reads 0 % rather than vanishing from the pane.
    engines: HashMap<String, BTreeSet<String>>,
    /// pid -> 0..100 from the last per-process pass.
    pub proc_busy: HashMap<i32, f64>,
}

impl Default for GpuSampler {
    fn default() -> Self {
        Self::new()
    }
}

impl GpuSampler {
    pub fn new() -> Self {
        GpuSampler {
            prev: HashMap::new(),
            prev_proc: HashMap::new(),
            prev_at: Instant::now(),
            nodes: Vec::new(),
            nodes_at: None,
            nvidia: which("nvidia-smi").map(|p| p.to_string_lossy().into_owned()),
            names: HashMap::new(),
            mem_total: HashMap::new(),
            engines: HashMap::new(),
            proc_busy: HashMap::new(),
        }
    }

    fn detect(&mut self) -> Vec<Card> {
        let mut cards = Vec::new();
        for entry in list_dir("/sys/class/drm") {
            // Connectors are named card1-HDMI-A-1 and are not devices.
            if !entry.starts_with("card") || entry.contains('-') {
                continue;
            }
            let base = format!("/sys/class/drm/{entry}");
            let Some(pdev) = real_basename(&format!("{base}/device")) else {
                continue;
            };
            let vendor = read_or_empty(&format!("{base}/device/vendor"));
            let device = read_or_empty(&format!("{base}/device/device"));
            let name = self
                .names
                .entry((vendor, device))
                .or_insert_with_key(|(vendor, device)| {
                    pci_name(vendor, device, PCI_IDS)
                        .unwrap_or_else(|| format!("{} GPU", vendor_name(vendor)))
                })
                .clone();
            let status = read_or_empty(&format!("{base}/device/power/runtime_status"));
            cards.push(Card {
                driver: real_basename(&format!("{base}/device/driver")).unwrap_or_default(),
                asleep: status == "suspended",
                entry,
                base,
                pdev,
                name,
            });
        }
        cards
    }

    fn nvidia_stats(&self) -> HashMap<String, NvidiaCard> {
        let Some(tool) = &self.nvidia else {
            return HashMap::new();
        };
        let args = [
            format!("--query-gpu={NVIDIA_FIELDS}"),
            "--format=csv,noheader,nounits".into(),
        ];
        util::run(tool, &args, Duration::from_secs(5))
            .map(|out| parse_nvidia_smi(&out.stdout))
            .unwrap_or_default()
    }

    /// `per_process` additionally fills `proc_busy`, which needs the fdinfo
    /// walk even where the device totals come from elsewhere.
    pub fn sample(&mut self, per_process: bool) -> Vec<GpuInfo> {
        // Detected afresh every time, so an eGPU is picked up the way a
        // hotplugged drive is.
        let cards = self.detect();
        self.prev
            .retain(|pdev, _| cards.iter().any(|c| c.pdev == *pdev));
        if cards.is_empty() {
            return Vec::new();
        }
        let now = Instant::now();
        let elapsed = now.duration_since(self.prev_at).as_secs_f64().max(1e-6);
        self.prev_at = now;

        let awake = |nvidia: bool| {
            cards
                .iter()
                .any(|c| !c.asleep && (c.driver == "nvidia") == nvidia)
        };
        let (fdinfo, per_pid) = if awake(false) || per_process {
            if self.nodes_at.is_none_or(|at| now - at >= WALK_INTERVAL) {
                self.nodes_at = Some(now);
                self.nodes = find_nodes("/proc");
            }
            scan_fdinfo("/proc", &self.nodes)
        } else {
            Scan::default()
        };
        if per_process {
            self.proc_busy = proc_percent(&per_pid, &self.prev_proc, elapsed);
            self.prev_proc = per_pid;
        } else {
            self.proc_busy.clear();
            self.prev_proc.clear();
        }
        let nvidia = if awake(true) {
            self.nvidia_stats()
        } else {
            HashMap::new()
        };
        cards
            .into_iter()
            .map(|card| self.read_card(card, &fdinfo, &nvidia, elapsed))
            .collect()
    }

    fn read_card(
        &mut self,
        card: Card,
        fdinfo: &HashMap<String, Device>,
        nvidia: &HashMap<String, NvidiaCard>,
        elapsed: f64,
    ) -> GpuInfo {
        let Card { base, pdev, .. } = card;
        let known = self.engines.entry(pdev.clone()).or_insert_with(|| {
            // i915 lists its engines in sysfs and NVIDIA's are fixed; the
            // rest are learnt as clients use them.
            let mut set: BTreeSet<String> = list_dir(&format!("{base}/engine"))
                .iter()
                .map(|e| engine_label(e))
                .collect();
            if card.driver == "nvidia" {
                set.extend(NVIDIA_ENGINES.iter().map(|(_, l)| l.to_string()));
            }
            set
        });
        let mut info = GpuInfo {
            key: if pdev.is_empty() {
                card.entry
            } else {
                pdev.clone()
            },
            name: card.name,
            driver: if card.driver.is_empty() {
                "unknown".into()
            } else {
                card.driver
            },
            pdev: pdev.clone(),
            ..Default::default()
        };
        if card.asleep {
            // A GPU in runtime suspend is idle by definition, and asking it
            // anything powers it back up: polling it would mean it never got
            // to sleep while this program was open.
            info.mem_total = self.mem_total.get(&pdev).copied().unwrap_or(0);
            info.engines = known.iter().map(|l| (l.clone(), 0.0)).collect();
            info.source = "power state (asleep)".into();
            info.note = "The GPU is powered down, so it is not doing anything.".into();
            self.prev.remove(&pdev);
            return info;
        }
        let number = |path: &str| read_int(&format!("{base}/{path}")).unwrap_or(0).max(0);
        info.freq = number("gt_act_freq_mhz") as f64;
        info.freq_max = number("gt_max_freq_mhz") as f64;
        let hwmon = format!("{base}/device/hwmon");
        info.temp = list_dir(&hwmon)
            .iter()
            .filter_map(|e| read_int(&format!("{hwmon}/{e}/temp1_input")))
            .find(|&t| t != 0)
            .map_or(0.0, |t| t as f64 / 1000.0);

        let mut engines: BTreeMap<String, f64> = BTreeMap::new();
        if let Some(device) = fdinfo.get(&pdev) {
            let prev = self.prev.get(&pdev);
            for (name, &ns) in &device.engines {
                let capacity = device.capacity.get(name).copied().unwrap_or(1).max(1);
                let pct = percent(name, ns, prev, elapsed * 1e9 * capacity as f64);
                let slot = engines.entry(engine_label(name)).or_default();
                *slot = slot.max(pct);
            }
            info.mem_used = device.mem;
            info.clients = device.clients;
            self.prev.insert(pdev.clone(), device.engines.clone());
        } else {
            self.prev.remove(&pdev);
        }

        if exists(&format!("{base}/device/gpu_busy_percent")) {
            info.busy = number("device/gpu_busy_percent") as f64;
            info.source = "gpu_busy_percent".into();
            info.mem_used = number("device/mem_info_vram_used") as u64;
            info.mem_total = number("device/mem_info_vram_total") as u64;
            if info.freq == 0.0 {
                (info.freq, info.freq_max) =
                    parse_sclk(&read_or_empty(&format!("{base}/device/pp_dpm_sclk")));
            }
        } else if let Some(nv) = nvidia.get(&pdev.to_lowercase()) {
            info.busy = nv.busy;
            engines.extend(nv.engines.iter().cloned());
            (info.mem_used, info.mem_total) = (nv.mem_used, nv.mem_total);
            if info.freq == 0.0 {
                info.freq = nv.freq;
            }
            if info.temp == 0.0 {
                info.temp = nv.temp;
            }
            info.source = "nvidia-smi".into();
            self.mem_total.insert(pdev, info.mem_total);
        } else {
            info.source = "drm fdinfo".into();
            info.note = "Engine time and memory are summed from the processes this user may \
                         inspect."
                .into();
            info.busy = engines.values().copied().fold(0.0, f64::max);
        }
        known.extend(engines.keys().cloned());
        info.engines = known
            .iter()
            .map(|l| (l.clone(), engines.get(l).copied().unwrap_or(0.0)))
            .collect();
        info
    }
}

/// amdgpu lists its clock levels as "1: 1100Mhz *", the active one starred.
/// Returns (current, highest) in MHz.
fn parse_sclk(text: &str) -> (f64, f64) {
    let (mut current, mut highest) = (0.0, 0.0f64);
    for line in text.lines() {
        let Some((_, value)) = line.split_once(':') else {
            continue;
        };
        let digits: String = value
            .trim()
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        let mhz = digits.parse().unwrap_or(0.0);
        highest = highest.max(mhz);
        if value.contains('*') {
            current = mhz;
        }
    }
    (current, highest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::testing::Tree;

    fn client(tree: &Tree, pid: i32, fd: i32, id: i32, gfx: u64, compute: u64) {
        tree.link(&format!("{pid}/fd/{fd}"), "/dev/dri/renderD128");
        tree.write(
            &format!("{pid}/fdinfo/{fd}"),
            &format!(
                "pos:\t0\ndrm-driver:\tamdgpu\ndrm-pdev:\t0000:03:00.0\ndrm-client-id:\t{id}\n\
                 drm-engine-gfx:\t{gfx} ns\ndrm-engine-compute:\t{compute} ns\n\
                 drm-resident-vram:\t4 KiB\n"
            ),
        );
    }

    fn engines(pairs: &[(&str, u64)]) -> Engines {
        pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect()
    }

    #[test]
    fn counters_are_summed_and_clients_counted_once() {
        let tree = Tree::new();
        client(&tree, 100, 3, 7, 5, 1);
        client(&tree, 100, 4, 7, 5, 1); // the same client through another fd
        client(&tree, 200, 3, 8, 7, 0);
        tree.link("300/fd/3", "/dev/dri/card0");
        tree.write("300/fdinfo/3", "pos:\t0\nflags:\t02\n");
        // Never looked into: it leads somewhere else.
        client(&tree, 500, 3, 10, 50, 50);
        std::fs::remove_file(tree.path("500/fd/3")).unwrap();
        tree.link("500/fd/3", "/tmp/notes");
        client(&tree, 400, 3, 9, 1, 1);
        std::fs::rename(tree.path("400"), tree.path("self")).unwrap();

        let (dev, pid) = scan_fdinfo(&tree.path(""), &find_nodes(&tree.path("")));
        let card = &dev["0000:03:00.0"];
        assert_eq!(card.engines, engines(&[("gfx", 12), ("compute", 1)]));
        assert_eq!((card.clients, card.mem), (2, 8192));
        assert_eq!(pid[&100], engines(&[("gfx", 5), ("compute", 1)]));
        assert_eq!(pid.len(), 2);
    }

    #[test]
    fn capacity_is_not_an_engine_and_memory_has_units() {
        let tree = Tree::new();
        tree.link("100/fd/3", "/dev/dri/card1");
        tree.write(
            "100/fdinfo/3",
            "drm-pdev:\t0000:00:02.0\ndrm-client-id:\t1\ndrm-total-system0:\t13752 KiB\n\
             drm-resident-system0:\t0\ndrm-engine-render:\t100 ns\ndrm-engine-video:\t0 ns\n\
             drm-engine-capacity-video:\t2\n",
        );
        let (dev, _) = scan_fdinfo(&tree.path(""), &find_nodes(&tree.path("")));
        let card = &dev["0000:00:02.0"];
        assert_eq!(card.engines, engines(&[("render", 100), ("video", 0)]));
        assert_eq!(card.capacity["video"], 2);
        assert_eq!(card.mem, 13752 * 1024);
    }

    #[test]
    fn a_process_reads_as_its_busiest_engine() {
        let now = |pairs: &[(&str, u64)]| HashMap::from([(42, engines(pairs))]);
        let zero = now(&[("gfx", 0), ("compute", 0)]);
        let busy = now(&[("gfx", 800_000_000), ("compute", 900_000_000)]);
        assert_eq!(proc_percent(&busy, &zero, 1.0)[&42], 90.0);
        // Counters that went backwards, stood still, or are new, read as idle.
        let less = now(&[("gfx", 1000)]);
        assert!(proc_percent(&less, &busy, 1.0).is_empty());
        assert!(proc_percent(&less, &less, 1.0).is_empty());
        assert!(proc_percent(&busy, &HashMap::new(), 1.0).is_empty());
        let huge = now(&[("gfx", 5_000_000_000)]);
        assert_eq!(proc_percent(&huge, &zero, 1.0)[&42], 100.0);
    }

    #[test]
    fn names_come_from_the_id_database() {
        let tree = Tree::new();
        let ids = tree.write(
            "pci.ids",
            "# comment\n10de  NVIDIA Corporation\n\t1234  Some Other Card\n\
             # a comment inside the block\n\t27bb  AD104GLM [RTX 3500]\n\t\t1028 0c4a  Sub\n\
             10df  Emulex Corporation\n\t27bb  Not the NVIDIA one\n\t9999  Theirs\n",
        );
        let paths = ["/definitely/not/here", ids.as_str()];
        assert_eq!(
            pci_name("0x10de", "0x27bb", &paths).unwrap(),
            "NVIDIA AD104GLM [RTX 3500]"
        );
        assert_eq!(pci_name("0x10de", "0x9999", &paths), None);
        assert_eq!(pci_name("0xabcd", "0x27bb", &paths), None);
    }

    #[test]
    fn nvidia_rows_are_keyed_by_the_sysfs_address() {
        let stats =
            parse_nvidia_smi("00000000:01:00.0, 37, 11595, 12282, 2100, 51, 4, 12, [N/A], 0\n");
        let card = &stats["0000:01:00.0"];
        assert_eq!((card.busy, card.mem_used), (37.0, 11595 << 20));
        let names: Vec<_> = card.engines.iter().map(|(n, v)| (n.as_str(), *v)).collect();
        assert_eq!(
            names,
            [
                ("3D / Compute", 37.0),
                ("Video Encode", 4.0),
                ("Video Decode", 12.0),
                ("Optical Flow", 0.0)
            ]
        );
    }

    #[test]
    fn labels_and_their_order() {
        assert_eq!(engine_label("rcs0"), "3D");
        assert_eq!(engine_label("video-enhance"), "Video Enhance");
        assert_eq!(engine_label("tile-thing"), "Tile Thing");
        let mut names = [
            "Video Enhance",
            "Copy",
            "Zebra",
            "3D",
            "Video Encode/Decode",
        ];
        names.sort_by_key(|n| engine_sort_key(n));
        assert_eq!(
            names,
            [
                "3D",
                "Copy",
                "Video Encode/Decode",
                "Video Enhance",
                "Zebra"
            ]
        );
    }

    #[test]
    fn the_starred_clock_is_the_current_one() {
        assert_eq!(
            parse_sclk("0: 500Mhz\n1: 1100Mhz *\n2: 2400Mhz"),
            (1100.0, 2400.0)
        );
        assert_eq!(parse_sclk(""), (0.0, 0.0));
    }
}
