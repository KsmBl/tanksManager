//! The process list, from /proc.

use std::collections::HashMap;
use std::ffi::CStr;
use std::time::Instant;

use super::model::ProcInfo;
use super::util::{basename, list_dir, ProcReader};

/// The fields of /proc/PID/stat this program uses.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Stat {
    pub comm: String,
    pub state: char,
    pub ppid: i32,
    pub tty: u64,
    pub utime: u64,
    pub stime: u64,
    pub nice: i32,
    pub threads: i32,
    /// Clock ticks after boot. With the pid it identifies a process.
    pub start: u64,
    /// Bytes of address space, and pages of it in memory.
    pub vsize: u64,
    pub rss: u64,
}

pub fn parse_stat(text: &str) -> Option<Stat> {
    // The name is in brackets and may itself contain brackets and spaces.
    let (open, close) = (text.find('(')?, text.rfind(')')?);
    let mut rest = [""; 22];
    let fields = text.get(close + 1..)?.split_ascii_whitespace();
    for (slot, field) in rest.iter_mut().zip(fields) {
        *slot = field;
    }
    let num = |i: usize| rest[i].parse::<i64>().ok();
    Some(Stat {
        comm: text.get(open + 1..close)?.to_string(),
        state: rest[0].chars().next()?,
        ppid: num(1)? as i32,
        tty: num(4)? as u64,
        utime: num(11)? as u64,
        stime: num(12)? as u64,
        nice: num(16)? as i32,
        threads: num(17)? as i32,
        start: num(19)? as u64,
        vsize: rest[20].parse().unwrap_or(0),
        rss: rest[21].parse().unwrap_or(0),
    })
}

pub fn read_stat(pid: i32) -> Option<Stat> {
    let bytes = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    parse_stat(&String::from_utf8_lossy(&bytes))
}

pub fn status_name(state: char) -> &'static str {
    match state {
        'R' => "running",
        'S' => "sleeping",
        'D' => "disk-sleep",
        'T' => "stopped",
        't' => "tracing-stop",
        'Z' => "zombie",
        'X' | 'x' => "dead",
        'I' => "idle",
        'W' | 'K' => "waking",
        'P' => "parked",
        _ => "unknown",
    }
}

fn sysconf(name: libc::c_int, fallback: u64) -> u64 {
    // SAFETY: sysconf only reads a constant.
    let value = unsafe { libc::sysconf(name) };
    if value > 0 {
        value as u64
    } else {
        fallback
    }
}

pub fn clock_ticks() -> f64 {
    sysconf(libc::_SC_CLK_TCK, 100) as f64
}

pub fn page_size() -> u64 {
    sysconf(libc::_SC_PAGESIZE, 4096)
}

pub fn cpu_count() -> usize {
    sysconf(libc::_SC_NPROCESSORS_ONLN, 1) as usize
}

pub fn boot_time() -> f64 {
    std::fs::read_to_string("/proc/stat")
        .ok()
        .and_then(|t| {
            t.lines()
                .find_map(|l| l.strip_prefix("btime ")?.trim().parse().ok())
        })
        .unwrap_or(0.0)
}

pub fn pids() -> Vec<i32> {
    std::fs::read_dir("/proc")
        .map(|dir| {
            dir.flatten()
                .filter_map(|e| e.file_name().to_str()?.parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// The arguments, NUL separated in /proc. A process that overwrote its title
/// leaves one string with spaces in it instead.
pub fn cmdline(pid: i32) -> std::io::Result<Vec<String>> {
    let mut reader = ProcReader::default();
    let text = String::from_utf8_lossy(reader.read(&format!("/proc/{pid}/cmdline"))?);
    let sep = if text.ends_with('\0') { '\0' } else { ' ' };
    let text = text.strip_suffix(sep).unwrap_or(&text);
    if text.is_empty() {
        return Ok(Vec::new());
    }
    Ok(text.split(sep).map(String::from).collect())
}

pub fn exe(pid: i32) -> std::io::Result<String> {
    let path = std::fs::read_link(format!("/proc/{pid}/exe"))?;
    let path = path.to_string_lossy().into_owned();
    Ok(path
        .strip_suffix(" (deleted)")
        .map_or(path.clone(), String::from))
}

/// The kernel cuts names at 15 bytes; the command line has the rest.
pub fn full_name(comm: &str, args: &[String]) -> String {
    if comm.len() >= 15 {
        if let Some(name) = args.first().map(|a| basename(a)) {
            if name.starts_with(comm) {
                return name.to_string();
            }
        }
    }
    comm.to_string()
}

/// The real user id.
pub fn uid(pid: i32) -> Option<u32> {
    let mut reader = ProcReader::default();
    let bytes = reader.read(&format!("/proc/{pid}/status")).ok()?;
    String::from_utf8_lossy(bytes).lines().find_map(|l| {
        l.strip_prefix("Uid:")?
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    })
}

pub fn username(uid: u32) -> String {
    let mut buf = vec![0 as libc::c_char; 16384];
    // SAFETY: getpwuid_r fills `pwd` with pointers into `buf`, which outlives
    // the use of the name below; `found` is null when there is no such user.
    unsafe {
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut found = std::ptr::null_mut();
        libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr(), buf.len(), &mut found);
        if found.is_null() || pwd.pw_name.is_null() {
            uid.to_string()
        } else {
            CStr::from_ptr(pwd.pw_name).to_string_lossy().into_owned()
        }
    }
}

pub fn own_uid() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

/// Terminal device number -> path.
#[derive(Default)]
pub struct Terminals(HashMap<u64, String>);

impl Terminals {
    pub fn name(&mut self, device: u64) -> String {
        if device == 0 {
            return String::new();
        }
        if let Some(name) = self.0.get(&device) {
            return name.clone();
        }
        use std::os::unix::fs::MetadataExt;
        for dir in ["/dev", "/dev/pts"] {
            for entry in list_dir(dir) {
                if dir == "/dev" && !entry.starts_with("tty") {
                    continue;
                }
                let path = format!("{dir}/{entry}");
                if let Ok(meta) = std::fs::metadata(&path) {
                    self.0.insert(meta.rdev(), path);
                }
            }
        }
        // Remember a miss too, so it is not looked for on every process.
        self.0.entry(device).or_default().clone()
    }
}

/// The systemd unit a process belongs to, from /proc/PID/cgroup.
///
/// On a systemd machine this answers "what is this thing part of" far better
/// than the parent PID does. The v2 line wins; the v1 name=systemd controller
/// is the fallback.
pub fn cgroup_unit(pid: i32, proc_root: &str) -> String {
    let mut reader = ProcReader::default();
    let text = reader.read(&format!("{proc_root}/{pid}/cgroup"));
    let text = String::from_utf8_lossy(text.unwrap_or_default());
    let mut path = "";
    for line in text.lines() {
        let mut parts = line.splitn(3, ':');
        let (Some(id), Some(controller), Some(value)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if id == "0" && controller.is_empty() {
            path = value;
            break;
        }
        if controller == "name=systemd" {
            path = value;
        }
    }
    let leaf = basename(path.trim_end_matches('/'));
    let known = [".service", ".scope", ".slice", ".mount", ".socket"];
    if known.iter().any(|suffix| leaf.ends_with(suffix)) {
        leaf.to_string()
    } else {
        String::new()
    }
}

/// What does not change while a process lives, so it is read once: doing it
/// every second for 500 processes would be the most expensive thing here.
struct Known {
    start: u64,
    comm: String,
    name: String,
    exe: String,
    cmdline: String,
    username: String,
    terminal: String,
    unit: String,
    is_own: bool,
    /// `vsize` and `rss` of the stat that went with `memory`.
    size: Option<(u64, u64)>,
    /// Virtual, resident and shared bytes.
    memory: (u64, u64, u64),
    /// CPU ticks and when they were read, for the next delta.
    ticks: u64,
    at: Instant,
    io: Option<(u64, u64)>,
    /// Another user's: the kernel said no once and would every time.
    io_denied: bool,
}

pub struct ProcessSampler {
    reader: ProcReader,
    known: HashMap<i32, Known>,
    users: HashMap<u32, String>,
    terminals: Terminals,
    own: u32,
    ticks: f64,
    page: u64,
    boot: f64,
    ncpu: f64,
}

impl Default for ProcessSampler {
    fn default() -> Self {
        Self::new()
    }
}

fn parse_io(text: &str) -> Option<(u64, u64)> {
    let field = |name: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(name)?.trim().parse::<u64>().ok())
    };
    Some((field("read_bytes:")?, field("write_bytes:")?))
}

impl ProcessSampler {
    pub fn new() -> Self {
        ProcessSampler {
            reader: ProcReader::default(),
            known: HashMap::new(),
            users: HashMap::new(),
            terminals: Terminals::default(),
            own: own_uid(),
            ticks: clock_ticks(),
            page: page_size(),
            boot: boot_time(),
            ncpu: cpu_count() as f64,
        }
    }

    fn learn(&mut self, pid: i32, stat: &Stat, now: Instant) -> Option<Known> {
        let args = cmdline(pid).unwrap_or_default();
        let uid = uid(pid)?;
        let username = self
            .users
            .entry(uid)
            .or_insert_with(|| username(uid))
            .clone();
        Some(Known {
            start: stat.start,
            comm: stat.comm.clone(),
            name: full_name(&stat.comm, &args),
            exe: exe(pid).unwrap_or_default(),
            cmdline: args.join(" "),
            username,
            terminal: self.terminals.name(stat.tty),
            unit: cgroup_unit(pid, "/proc"),
            is_own: uid == self.own,
            ticks: stat.utime + stat.stime,
            at: now,
            size: None,
            memory: (0, 0, 0),
            io: None,
            io_denied: false,
        })
    }

    fn one(&mut self, pid: i32, interval: f64) -> Option<ProcInfo> {
        let stat = self.reader.read(&format!("/proc/{pid}/stat")).ok()?;
        let stat = parse_stat(&String::from_utf8_lossy(stat))?;
        let now = Instant::now();
        // A different start time is a reused pid; a different name is an
        // exec, after which nothing that was known still holds.
        let current = |k: &Known| k.start == stat.start && k.comm == stat.comm;
        if !self.known.get(&pid).is_some_and(current) {
            let mut fresh = self.learn(pid, &stat, now)?;
            if let Some(old) = self.known.get(&pid).filter(|k| k.start == stat.start) {
                (fresh.ticks, fresh.at, fresh.io) = (old.ticks, old.at, old.io);
            }
            self.known.insert(pid, fresh);
        }
        let known = self.known.get_mut(&pid)?;
        // Most processes sit still from one sample to the next, and what is
        // shared does not move while the total stands.
        if known.size != Some((stat.vsize, stat.rss)) {
            let statm = self.reader.read(&format!("/proc/{pid}/statm")).ok()?;
            let mut pages = std::str::from_utf8(statm)
                .ok()?
                .split_ascii_whitespace()
                .map(|v| v.parse::<u64>().unwrap_or(0) * self.page);
            known.memory = (pages.next()?, pages.next()?, pages.next()?);
            known.size = Some((stat.vsize, stat.rss));
        }
        let (vms, rss, shared) = known.memory;
        let mut io = None;
        if !known.io_denied {
            match self.reader.read(&format!("/proc/{pid}/io")) {
                Ok(text) => io = std::str::from_utf8(text).ok().and_then(parse_io),
                Err(e) => known.io_denied = e.kind() == std::io::ErrorKind::PermissionDenied,
            }
        }
        let ticks = stat.utime + stat.stime;
        let elapsed = now.duration_since(known.at).as_secs_f64();
        let cpu_raw = if elapsed > 0.0 {
            ticks.saturating_sub(known.ticks) as f64 / self.ticks / elapsed * 100.0
        } else {
            0.0
        };
        (known.ticks, known.at) = (ticks, now);
        let (mut read_bps, mut write_bps) = (0.0, 0.0);
        if let (Some(prev), Some(cur)) = (known.io, io) {
            if interval > 0.0 {
                read_bps = cur.0.saturating_sub(prev.0) as f64 / interval;
                write_bps = cur.1.saturating_sub(prev.1) as f64 / interval;
            }
        }
        known.io = io;
        Some(ProcInfo {
            pid,
            ppid: stat.ppid,
            name: known.name.clone(),
            username: known.username.clone(),
            status: status_name(stat.state).into(),
            cpu: cpu_raw / self.ncpu,
            cpu_raw,
            rss,
            vms,
            shared,
            threads: stat.threads,
            nice: stat.nice,
            create_time: self.boot + stat.start as f64 / self.ticks,
            cpu_time: ticks as f64 / self.ticks,
            read_bps,
            write_bps,
            cmdline: known.cmdline.clone(),
            exe: known.exe.clone(),
            terminal: known.terminal.clone(),
            unit: known.unit.clone(),
            gpu: 0.0,
            is_own: known.is_own,
        })
    }

    pub fn sample(&mut self, interval: f64) -> Vec<ProcInfo> {
        let mut pids = pids();
        pids.sort_unstable();
        // Whatever vanished mid-read simply is not in the answer.
        let out = pids
            .iter()
            .filter_map(|&pid| self.one(pid, interval))
            .collect();
        self.known.retain(|pid, _| pids.binary_search(pid).is_ok());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::testing::Tree;

    #[test]
    fn a_name_with_brackets_and_spaces_is_parsed() {
        let stat = parse_stat(
            "42 (tmux: (server) x) S 1 42 42 34817 -1 4194368 1 2 3 4 150 \
                               50 0 0 20 -5 3 0 9000 1 2 3",
        )
        .unwrap();
        assert_eq!(stat.comm, "tmux: (server) x");
        assert_eq!((stat.state, stat.ppid, stat.tty), ('S', 1, 34817));
        assert_eq!((stat.utime, stat.stime), (150, 50));
        assert_eq!((stat.nice, stat.threads, stat.start), (-5, 3, 9000));
        assert_eq!(parse_stat("42 (short) S 1"), None);
    }

    #[test]
    fn truncated_names_are_completed() {
        let args = ["/usr/lib/gnome-terminal-server".to_string()];
        assert_eq!(full_name("gnome-terminal-", &args), "gnome-terminal-server");
        assert_eq!(full_name("python3", &args), "python3");
    }

    #[test]
    fn units_from_both_cgroup_layouts() {
        let tree = Tree::new();
        for (text, expected) in [
            (
                "0::/system.slice/NetworkManager.service\n",
                "NetworkManager.service",
            ),
            (
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-thunar-1.scope\n",
                "app-thunar-1.scope",
            ),
            (
                "12:pids:/system.slice/a.service\n1:name=systemd:/system.slice/sshd.service\n",
                "sshd.service",
            ),
            ("0::/\n", ""),
            ("0::/some/container/path\n", ""),
            ("garbage\n0::/system.slice/cron.service\n", "cron.service"),
        ] {
            tree.write("900/cgroup", text);
            assert_eq!(cgroup_unit(900, &tree.path("")), expected);
        }
        assert_eq!(cgroup_unit(901, &tree.path("")), "");
    }

    #[test]
    fn this_process_is_in_the_list() {
        let mut sampler = ProcessSampler::new();
        sampler.sample(0.0);
        let mut x = 0u64;
        let start = Instant::now();
        while start.elapsed().as_millis() < 120 {
            x = x.wrapping_mul(31).wrapping_add(1);
        }
        std::hint::black_box(x);
        let procs = sampler.sample(0.12);
        let me = procs
            .iter()
            .find(|p| p.pid == std::process::id() as i32)
            .unwrap();
        assert!(me.is_own && me.rss > 0 && me.threads > 0);
        assert!(me.cpu_raw > 20.0, "busy, yet reads {}", me.cpu_raw);
        assert!((units_now() - me.create_time).abs() < 600.0);
    }

    fn units_now() -> f64 {
        crate::backend::units::now()
    }
}
