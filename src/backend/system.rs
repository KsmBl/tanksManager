//! Machine-wide readings: CPU, memory, swap, network, temperatures.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::CStr;
use std::time::Instant;

use super::drives::{parse_diskstats, Counter, DriveSampler};
use super::gpu::GpuSampler;
use super::model::*;
use super::procs::cpu_count;
use super::util::{exists, list_dir, read, read_int, read_or_empty, title_case};

/// How often the expensive, slow-moving readings are actually taken, whatever
/// the refresh speed is. Nothing on a desktop changes temperature in a tenth
/// of a second.
const TEMP_INTERVAL: f64 = 2.0;
const GPU_INTERVAL: f64 = 0.5;

/// Parse a kernel CPU list such as "0-3,8,10-11".
pub fn cpu_list(text: &str) -> BTreeSet<usize> {
    let mut cpus = BTreeSet::new();
    for part in text.trim().split(',') {
        let (first, last) = part.split_once('-').unwrap_or((part, part));
        if let (Ok(first), Ok(last)) = (first.parse::<usize>(), last.parse::<usize>()) {
            cpus.extend(first..=last.min(first + 4096));
        }
    }
    cpus
}

/// The E-cores of a hybrid Intel CPU, which the kernel lists under their own
/// PMU. Empty on everything else.
pub fn efficiency_cores() -> BTreeSet<usize> {
    cpu_list(&read_or_empty("/sys/devices/cpu_atom/cpus"))
}

pub fn physical_cores() -> usize {
    let root = "/sys/devices/system/cpu";
    let cores: HashSet<String> = list_dir(root)
        .iter()
        .filter(|n| n.starts_with("cpu") && n[3..].parse::<u32>().is_ok())
        .filter_map(|n| {
            read(&format!("{root}/{n}/topology/core_cpus_list"))
                .or_else(|| read(&format!("{root}/{n}/topology/thread_siblings_list")))
        })
        .collect();
    if cores.is_empty() {
        cpu_count()
    } else {
        cores.len()
    }
}

fn read_meminfo() -> HashMap<String, u64> {
    let text = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    text.lines()
        .filter_map(|line| {
            let (key, rest) = line.split_once(':')?;
            let kib: u64 = rest.split_whitespace().next()?.parse().ok()?;
            Some((key.to_string(), kib * 1024))
        })
        .collect()
}

/// /proc/swaps. Sizes there are in 1024-byte units, not bytes.
fn read_swaps(path: &str) -> Vec<SwapDev> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .skip(1)
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            Some(SwapDev {
                path: f.first()?.to_string(),
                kind: f.get(1)?.to_string(),
                size: f.get(2)?.parse::<u64>().ok()? * 1024,
                used: f.get(3)?.parse::<u64>().ok()? * 1024,
                priority: f.get(4)?.parse().ok()?,
                is_zram: f[0].starts_with("/dev/zram"),
            })
        })
        .collect()
}

/// zram devices from sysfs. mm_stat is the modern one-line form; the
/// individual attribute files are the fallback for kernels that predate it.
fn read_zram(swaps: &[SwapDev], sys_block: &str, mounts_path: &str) -> Vec<ZramDev> {
    let mounts = std::fs::read_to_string(mounts_path).unwrap_or_default();
    let mut out = Vec::new();
    for name in list_dir(sys_block) {
        if !name.starts_with("zram") {
            continue;
        }
        let base = format!("{sys_block}/{name}");
        let number = |file: &str| read_int(&format!("{base}/{file}")).unwrap_or(0).max(0) as u64;
        let disksize = number("disksize");
        if disksize == 0 {
            continue; // the device exists but is not set up
        }
        let stat: Vec<u64> = read_or_empty(&format!("{base}/mm_stat"))
            .split_whitespace()
            .map_while(|v| v.parse().ok())
            .collect();
        let (orig, compressed, mem_used) = match stat[..] {
            [orig, compressed, used, ..] => (orig, compressed, used),
            _ => (
                number("orig_data_size"),
                number("compr_data_size"),
                number("mem_used_total"),
            ),
        };
        // The active algorithm is the bracketed one.
        let algorithm = read_or_empty(&format!("{base}/comp_algorithm"))
            .split_whitespace()
            .find(|t| t.starts_with('['))
            .map(|t| t.trim_matches(['[', ']']).to_string())
            .unwrap_or_default();
        let device = format!("/dev/{name}");
        let used_as = if swaps.iter().any(|s| s.path == device) {
            "swap".to_string()
        } else {
            mounts
                .lines()
                .filter_map(|l| l.strip_prefix(device.as_str())?.strip_prefix(' '))
                .filter_map(|l| l.split(' ').next())
                .next_back()
                .unwrap_or("unused")
                .to_string()
        };
        out.push(ZramDev {
            name,
            disksize,
            orig,
            compressed,
            mem_used,
            algorithm,
            used_as,
        });
    }
    out
}

/// zswap sits in front of the swap devices: pages land in its RAM pool and
/// only reach the device below on overflow. That is why /proc/swaps can show
/// slots in use while a zram device reports almost nothing stored.
fn zswap_params(base: &str) -> (bool, String) {
    let Some(enabled) = read(&format!("{base}/enabled")) else {
        return (false, String::new());
    };
    (
        matches!(enabled.as_str(), "Y" | "y" | "1"),
        read_or_empty(&format!("{base}/compressor")),
    )
}

/// Open file handles, system wide.
fn read_handles() -> u64 {
    let text = read_or_empty("/proc/sys/fs/file-nr");
    let mut f = text
        .split_whitespace()
        .map(|v| v.parse::<u64>().unwrap_or(0));
    let (allocated, free) = (f.next().unwrap_or(0), f.next().unwrap_or(0));
    allocated.saturating_sub(free)
}

/// Clock ticks of one CPU: all, busy, and the kernel's share of busy.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct CpuTimes {
    total: u64,
    busy: u64,
    kernel: u64,
}

fn parse_cpu_times(stat: &str) -> Vec<CpuTimes> {
    stat.lines()
        .filter(|l| l.starts_with("cpu") && !l.starts_with("cpu "))
        .map(|line| {
            let mut f = [0u64; 8];
            for (slot, value) in f.iter_mut().zip(line.split_whitespace().skip(1)) {
                *slot = value.parse().unwrap_or(0);
            }
            // Guest time follows, but it is already part of user and nice.
            let [user, nice, system, idle, iowait, irq, softirq, steal] = f;
            let kernel = system + irq + softirq + steal;
            let busy = user + nice + kernel;
            CpuTimes {
                total: busy + idle + iowait,
                busy,
                kernel,
            }
        })
        .collect()
}

/// (busy, kernel) percent of each core between two readings.
fn cpu_usage(prev: &[CpuTimes], now: &[CpuTimes]) -> (Vec<f64>, Vec<f64>) {
    now.iter()
        .enumerate()
        .map(|(i, n)| {
            // A core that just came online has no baseline.
            let p = prev.get(i).copied().unwrap_or(*n);
            let share = |a: u64, b: u64| {
                (ratio(a.saturating_sub(b), n.total.saturating_sub(p.total)) * 100.0).min(100.0)
            };
            let busy = share(n.busy, p.busy);
            (busy, share(n.kernel, p.kernel).min(busy))
        })
        .unzip()
}

fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        0.0
    } else {
        values.iter().sum::<f64>() / values.len() as f64
    }
}

/// Current clock in MHz, averaged over the CPUs.
fn cpu_freq() -> f64 {
    let text = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let mhz: Vec<f64> = text
        .lines()
        .filter(|l| l.starts_with("cpu MHz"))
        .filter_map(|l| l.split_once(':')?.1.trim().parse().ok())
        .collect();
    if !mhz.is_empty() {
        return mean(&mhz);
    }
    let root = "/sys/devices/system/cpu/cpufreq";
    let khz: Vec<f64> = list_dir(root)
        .iter()
        .filter_map(|p| read_int(&format!("{root}/{p}/scaling_cur_freq")))
        .map(|v| v as f64 / 1000.0)
        .collect();
    mean(&khz)
}

fn cpu_model() -> String {
    let bytes = std::fs::read("/proc/cpuinfo").unwrap_or_default();
    String::from_utf8_lossy(&bytes)
        .lines()
        .find(|l| l.starts_with("model name"))
        .and_then(|l| Some(l.split_once(':')?.1.trim().to_string()))
        .unwrap_or_else(|| "CPU".into())
}

/// The chips that know the CPU's temperature, best first.
pub const CPU_SENSORS: [&str; 5] = ["coretemp", "k10temp", "zenpower", "cpu_thermal", "acpitz"];

/// Temperatures by chip: those of the CPU, or everything there is where no
/// known chip has them, from the thermal zones if there is no hwmon.
///
/// Only the CPU's are shown, and others can be dear: some laptops answer for
/// every sensor by running firmware, milliseconds at a time.
fn read_temps(root: &str) -> Pairs<Vec<(String, f64)>> {
    let chips: Vec<(String, String)> = list_dir(root)
        .iter()
        .map(|entry| format!("{root}/{entry}"))
        .map(|base| (read_or_empty(&format!("{base}/name")), base))
        .collect();
    CPU_SENSORS
        .iter()
        .map(|wanted| read_chips(chips.iter().filter(|(chip, _)| chip == wanted)))
        .chain(std::iter::once_with(|| read_chips(chips.iter())))
        .find(|found| !found.is_empty())
        .unwrap_or_else(read_zones)
}

fn read_chips<'a>(chips: impl Iterator<Item = &'a (String, String)>) -> Pairs<Vec<(String, f64)>> {
    let mut out: Pairs<Vec<(String, f64)>> = Vec::new();
    let mut add = |chip: String, label: String, value: f64| {
        let label = if label.is_empty() {
            chip.clone()
        } else {
            label
        };
        match out.iter_mut().find(|(name, _)| *name == chip) {
            Some((_, list)) => list.push((label, value)),
            None => out.push((chip, vec![(label, value)])),
        }
    };
    for (chip, base) in chips {
        for file in list_dir(base) {
            let Some(sensor) = file
                .strip_suffix("_input")
                .filter(|s| s.starts_with("temp"))
            else {
                continue;
            };
            if let Some(value) = read_int(&format!("{base}/{file}")) {
                let label = read_or_empty(&format!("{base}/{sensor}_label"));
                add(chip.clone(), label, value as f64 / 1000.0);
            }
        }
    }
    out
}

fn read_zones() -> Pairs<Vec<(String, f64)>> {
    let root = "/sys/class/thermal";
    list_dir(root)
        .iter()
        .filter_map(|zone| {
            let value = read_int(&format!("{root}/{zone}/temp"))? as f64 / 1000.0;
            let chip = read_or_empty(&format!("{root}/{zone}/type"));
            Some((chip.clone(), vec![(chip, value)]))
        })
        .collect()
}

/// Interface -> (received, sent) bytes.
fn parse_net_dev(text: &str) -> HashMap<String, (u64, u64)> {
    text.lines()
        .skip(2)
        .filter_map(|line| {
            let (name, rest) = line.rsplit_once(':')?;
            let f: Vec<u64> = rest
                .split_whitespace()
                .map(|v| v.parse().unwrap_or(0))
                .collect();
            Some((name.trim().to_string(), (*f.first()?, *f.get(8)?)))
        })
        .collect()
}

/// Interface -> (up and running, first IPv4 address).
fn interfaces() -> HashMap<String, (bool, String)> {
    let mut out: HashMap<String, (bool, String)> = HashMap::new();
    // SAFETY: getifaddrs hands back a linked list that stays valid until
    // freeifaddrs; every pointer in it is checked before use, and an address
    // is only read as sockaddr_in when its family says it is one.
    unsafe {
        let mut list = std::ptr::null_mut();
        if libc::getifaddrs(&mut list) != 0 {
            return out;
        }
        let mut cur = list;
        while let Some(ifa) = cur.as_ref() {
            cur = ifa.ifa_next;
            if ifa.ifa_name.is_null() {
                continue;
            }
            let name = CStr::from_ptr(ifa.ifa_name).to_string_lossy().into_owned();
            let slot = out.entry(name).or_default();
            let running = (libc::IFF_UP | libc::IFF_RUNNING) as u32;
            slot.0 |= ifa.ifa_flags & running == running;
            if slot.1.is_empty()
                && !ifa.ifa_addr.is_null()
                && i32::from((*ifa.ifa_addr).sa_family) == libc::AF_INET
            {
                let addr = ifa.ifa_addr.cast::<libc::sockaddr_in>().read_unaligned();
                slot.1 = std::net::Ipv4Addr::from(u32::from_be(addr.sin_addr.s_addr)).to_string();
            }
        }
        libc::freeifaddrs(list);
    }
    out
}

pub struct SystemSampler {
    started: Instant,
    cpu: Vec<CpuTimes>,
    net: HashMap<String, (u64, u64)>,
    disk: HashMap<String, Counter>,
    drives: DriveSampler,
    gpus: GpuSampler,
    model: String,
    zswap: (bool, String),
    // Two of the readings cost far more than the rest put together and move
    // far more slowly: every hwmon sensor, and the /proc/*/fdinfo walk for
    // the GPU. They keep their own pace and the last answer stands between.
    temps: Pairs<Vec<(String, f64)>>,
    temps_at: f64,
    gpu_cache: Vec<GpuInfo>,
    gpu_at: f64,
}

impl Default for SystemSampler {
    fn default() -> Self {
        Self::new()
    }
}

fn disk_counters() -> HashMap<String, Counter> {
    parse_diskstats(&std::fs::read_to_string("/proc/diskstats").unwrap_or_default())
}

fn net_counters() -> HashMap<String, (u64, u64)> {
    parse_net_dev(&std::fs::read_to_string("/proc/net/dev").unwrap_or_default())
}

fn cpu_times() -> Vec<CpuTimes> {
    parse_cpu_times(&std::fs::read_to_string("/proc/stat").unwrap_or_default())
}

impl SystemSampler {
    pub fn new() -> Self {
        SystemSampler {
            started: Instant::now(),
            cpu: cpu_times(),
            net: net_counters(),
            disk: disk_counters(),
            drives: DriveSampler::default(),
            gpus: GpuSampler::new(),
            model: cpu_model(),
            zswap: zswap_params("/sys/module/zswap/parameters"),
            temps: Vec::new(),
            temps_at: f64::NEG_INFINITY,
            gpu_cache: Vec::new(),
            gpu_at: f64::NEG_INFINITY,
        }
    }

    /// pid -> GPU percent from the last sample, empty unless asked for.
    pub fn gpu_proc_busy(&self) -> &HashMap<i32, f64> {
        &self.gpus.proc_busy
    }

    pub fn sample(
        &mut self,
        interval: f64,
        nprocs: u64,
        nthreads: u64,
        gpu_per_process: bool,
    ) -> SystemSnapshot {
        let ts = self.started.elapsed().as_secs_f64();
        // At most one of the two expensive refreshes per tick: both at once
        // is the only thing that comes near the 100 ms an Ultra tick has. The
        // temperatures are the less urgent, so they give way.
        let gpu_due = ts - self.gpu_at >= GPU_INTERVAL || gpu_per_process;
        // With the GPU column on the GPU is due every time, and they may not
        // starve for it.
        let age = ts - self.temps_at;
        let temps_due = age >= TEMP_INTERVAL && (!gpu_due || age >= 1.5 * TEMP_INTERVAL);

        let cpu = cpu_times();
        let (cpu_cores, cpu_kernel_cores) = cpu_usage(&self.cpu, &cpu);
        self.cpu = cpu;

        let mi = read_meminfo();
        let kb = |key: &str| mi.get(key).copied().unwrap_or(0);
        let (total, free) = (kb("MemTotal"), kb("MemFree"));
        let cached = kb("Cached") + kb("SReclaimable");
        let available = mi
            .get("MemAvailable")
            .copied()
            .unwrap_or(free + kb("Buffers") + cached)
            .min(total);
        let (swap_total, swap_free) = (kb("SwapTotal"), kb("SwapFree"));
        let swap_used = swap_total.saturating_sub(swap_free);
        let swaps = read_swaps("/proc/swaps");
        let load: Vec<f64> = read_or_empty("/proc/loadavg")
            .split_whitespace()
            .map_while(|v| v.parse().ok())
            .collect();

        if temps_due {
            self.temps_at = ts;
            self.temps = read_temps("/sys/class/hwmon");
        }
        let disk = disk_counters();
        let (mut disk_read, mut disk_write) = (0, 0);
        for (name, now) in &disk {
            // Whole devices only, or a partition's traffic counts twice.
            if let Some(prev) = self.disk.get(name) {
                if exists(&format!("/sys/block/{name}")) {
                    disk_read += now.read_bytes.saturating_sub(prev.read_bytes);
                    disk_write += now.write_bytes.saturating_sub(prev.write_bytes);
                }
            }
        }
        let drives = self.drives.sample(interval, &disk);
        self.disk = disk;
        // The GPU sampler works out its own elapsed time, so leaving it alone
        // for a tick costs nothing but freshness.
        if gpu_due {
            self.gpu_at = ts;
            self.gpu_cache = self.gpus.sample(gpu_per_process);
        }
        let per_s = |bytes: u64| {
            if interval > 0.0 {
                bytes as f64 / interval
            } else {
                0.0
            }
        };

        SystemSnapshot {
            ts,
            interval,
            cpu_total: mean(&cpu_cores),
            cpu_cores,
            cpu_kernel: mean(&cpu_kernel_cores),
            cpu_kernel_cores,
            cpu_freq: cpu_freq(),
            cpu_model: self.model.clone(),
            load_avg: match load[..] {
                [a, b, c, ..] => (a, b, c),
                _ => (0.0, 0.0, 0.0),
            },
            mem: MemInfo {
                total,
                available,
                percent: ratio(total - available, total) * 100.0,
                used: total - available,
                free,
                active: kb("Active"),
                inactive: kb("Inactive"),
                buffers: kb("Buffers"),
                cached,
                shared: kb("Shmem"),
                slab: kb("Slab"),
            },
            swap: SwapInfo {
                total: swap_total,
                used: swap_used,
                free: swap_free,
                percent: ratio(swap_used, swap_total) * 100.0,
            },
            kernel_slab_recl: kb("SReclaimable"),
            kernel_slab_unrecl: kb("SUnreclaim"),
            page_tables: kb("PageTables"),
            committed: kb("Committed_AS"),
            commit_limit: kb("CommitLimit"),
            handles: read_handles(),
            nthreads,
            nprocs,
            uptime: read_or_empty("/proc/uptime")
                .split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0.0),
            temps: self.temps.clone(),
            nics: self.nics(interval),
            disk_read_bps: per_s(disk_read),
            disk_write_bps: per_s(disk_write),
            zrams: read_zram(&swaps, "/sys/block", "/proc/mounts"),
            swaps,
            zswap_pool: kb("Zswap"),
            zswapped: kb("Zswapped"),
            zswap_on: self.zswap.0,
            zswap_compressor: self.zswap.1.clone(),
            drives,
            gpus: self.gpu_cache.clone(),
        }
    }

    fn nics(&mut self, interval: f64) -> Vec<NicInfo> {
        let counters = net_counters();
        let states = interfaces();
        let mut nics: Vec<NicInfo> = counters
            .iter()
            .map(|(name, &(recv, sent))| {
                let (mut recv_bps, mut sent_bps) = (0.0, 0.0);
                if let Some(prev) = self.net.get(name).filter(|_| interval > 0.0) {
                    recv_bps = recv.saturating_sub(prev.0) as f64 / interval;
                    sent_bps = sent.saturating_sub(prev.1) as f64 / interval;
                }
                let base = format!("/sys/class/net/{name}");
                // An adapter that is down answers with an error, or -1.
                let speed = read_int(&format!("{base}/speed")).unwrap_or(0).max(0) as u64;
                let duplex = read(&format!("{base}/duplex")).unwrap_or_else(|| "unknown".into());
                let (is_up, addr) = states.get(name).cloned().unwrap_or_default();
                let cap = speed as f64 * 125000.0;
                NicInfo {
                    name: name.clone(),
                    speed,
                    is_up,
                    duplex: title_case(&duplex),
                    addr,
                    sent,
                    recv,
                    sent_bps,
                    recv_bps,
                    utilisation: if cap > 0.0 {
                        ((sent_bps + recv_bps) / cap * 100.0).min(100.0)
                    } else {
                        0.0
                    },
                }
            })
            .collect();
        nics.sort_by(|a, b| (a.name == "lo", &a.name).cmp(&(b.name == "lo", &b.name)));
        self.net = counters;
        nics
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::testing::Tree;

    #[test]
    fn cpu_lists() {
        assert_eq!(cpu_list("16-27\n"), (16..28).collect());
        assert_eq!(
            cpu_list("0-3,8,10-11"),
            BTreeSet::from([0, 1, 2, 3, 8, 10, 11])
        );
        assert_eq!(cpu_list("5"), BTreeSet::from([5]));
        assert_eq!(cpu_list("\n"), BTreeSet::new());
    }

    const SWAPS: &str = "Filename\t\t\t\tType\t\tSize\t\tUsed\t\tPriority
/dev/nvme0n1p3                          partition\t8388604\t\t262144\t\t-2
/swapfile                               file\t\t2097148\t\t0\t\t-3
/dev/zram0                              partition\t8388608\t\t4\t\t100
";

    #[test]
    fn swaps_are_in_kib_and_zram_is_told_apart() {
        let tree = Tree::new();
        let devs = read_swaps(&tree.write("swaps", SWAPS));
        assert_eq!(devs.len(), 3);
        assert_eq!(devs[0].size, 8388604 * 1024);
        assert_eq!(devs[0].used, 262144 * 1024);
        assert_eq!((devs[0].kind.as_str(), devs[0].priority), ("partition", -2));
        assert_eq!(devs[1].kind, "file");
        assert_eq!(
            devs.iter().map(|d| d.is_zram).collect::<Vec<_>>(),
            [false, false, true]
        );
    }

    #[test]
    fn malformed_swap_lines_are_skipped() {
        let tree = Tree::new();
        let text =
            "header\n/dev/zram0 partition\n/dev/zram1 partition ? ? 100\n/s file 100 10 -3\n";
        let devs = read_swaps(&tree.write("swaps", text));
        assert_eq!(devs.len(), 1);
        assert_eq!(devs[0].path, "/s");
        assert!(read_swaps("/definitely/not/here").is_empty());
    }

    fn zram(tree: &Tree, disksize: &str) {
        tree.write("block/zram0/disksize", disksize);
        tree.write("block/zram0/comp_algorithm", "lzo lz4 [zstd] lz4hc\n");
    }

    #[test]
    fn zram_from_mm_stat() {
        let tree = Tree::new();
        zram(&tree, "8589934592\n");
        tree.write("block/zram0/mm_stat", "4096 512 65536 0 65536 0 0 0 0\n");
        let swaps = read_swaps(&tree.write("swaps", SWAPS));
        let devs = read_zram(&swaps, &tree.path("block"), &tree.path("none"));
        assert_eq!(devs.len(), 1);
        assert_eq!(devs[0].disksize, 8589934592);
        assert_eq!(
            (devs[0].orig, devs[0].compressed, devs[0].mem_used),
            (4096, 512, 65536)
        );
        assert_eq!(
            (devs[0].algorithm.as_str(), devs[0].used_as.as_str()),
            ("zstd", "swap")
        );
    }

    #[test]
    fn zram_from_the_old_attributes_and_mounted() {
        let tree = Tree::new();
        zram(&tree, "8589934592\n");
        tree.write("block/zram0/orig_data_size", "2048\n");
        tree.write("block/zram0/compr_data_size", "700\n");
        tree.write("block/zram0/mem_used_total", "4096\n");
        let mounts = tree.write("mounts", "/dev/zram0 /var/log ext4 rw 0 0\n");
        let devs = read_zram(&[], &tree.path("block"), &mounts);
        assert_eq!(
            (devs[0].orig, devs[0].compressed, devs[0].mem_used),
            (2048, 700, 4096)
        );
        assert_eq!(devs[0].used_as, "/var/log");
    }

    #[test]
    fn an_unconfigured_zram_device_is_ignored() {
        let tree = Tree::new();
        zram(&tree, "0\n");
        assert!(read_zram(&[], &tree.path("block"), "").is_empty());
    }

    #[test]
    fn zswap() {
        let tree = Tree::new();
        tree.write("on/enabled", "Y\n");
        tree.write("on/compressor", "zstd\n");
        tree.write("off/enabled", "N\n");
        tree.write("off/compressor", "lzo\n");
        assert_eq!(zswap_params(&tree.path("on")), (true, "zstd".into()));
        assert_eq!(zswap_params(&tree.path("off")), (false, "lzo".into()));
        assert_eq!(zswap_params(&tree.path("no")), (false, String::new()));
    }

    #[test]
    fn cpu_usage_between_two_readings() {
        let before = parse_cpu_times("cpu  9 9 9 9\ncpu0 100 0 100 800 0 0 0 0 0 0\nintr 1\n");
        let after = parse_cpu_times("cpu0 130 0 120 850 0 0 0 0 0 0\ncpu1 5 0 5 5 0 0 0 0\n");
        let (busy, kernel) = cpu_usage(&before, &after);
        assert_eq!(busy, [50.0, 0.0]);
        assert_eq!(kernel, [20.0, 0.0]);
    }

    #[test]
    fn only_the_sensors_of_the_cpu_are_read_where_it_has_any() {
        let tree = Tree::new();
        tree.write("hwmon0/name", "nvme\n");
        tree.write("hwmon0/temp1_input", "40000\n");
        let chips = |tree: &Tree| -> Vec<String> {
            let temps = read_temps(&tree.path(""));
            temps.into_iter().map(|(chip, _)| chip).collect()
        };
        assert_eq!(chips(&tree), ["nvme"]);
        tree.write("hwmon1/name", "k10temp\n"); // there, but says nothing
        assert_eq!(chips(&tree), ["nvme"]);
        tree.write("hwmon1/temp1_input", "61500\n");
        tree.write("hwmon1/temp1_label", "Tctl\n");
        let temps = read_temps(&tree.path(""));
        assert_eq!(temps, [("k10temp".into(), vec![("Tctl".into(), 61.5)])]);
    }

    #[test]
    fn network_counters() {
        let text = "Inter-|   Receive\n face |bytes\n    lo: 10 1 0 0 0 0 0 0 20 1 0 0 0 0 0 0\n\
                    wlan0:300 1 0 0 0 0 0 0 400 1 0 0 0 0 0 0\n";
        let net = parse_net_dev(text);
        assert_eq!(net["lo"], (10, 20));
        assert_eq!(net["wlan0"], (300, 400));
    }

    #[test]
    fn a_real_sample_makes_sense() {
        let mut sampler = SystemSampler::new();
        let s = sampler.sample(1.0, 3, 7, false);
        assert!(s.mem.total > 0 && s.mem.available <= s.mem.total);
        assert_eq!(s.cpu_cores.len(), s.cpu_kernel_cores.len());
        assert!(!s.cpu_cores.is_empty() && s.uptime > 0.0);
        assert_eq!((s.nprocs, s.nthreads), (3, 7));
    }
}
