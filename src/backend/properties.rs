//! Everything /proc knows about one process, for the Properties window.

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use super::actions::get_affinity;
use super::procs::{self, Terminals};
use super::units::{bytes_h, bytes_n, cpu_time, nice_label, wallclock};
use super::util::{list_dir, title_case};

const DENIED: &str = "(not permitted)";

pub type Rows = Vec<(&'static str, String)>;

pub struct Properties {
    pub general: Rows,
    pub memory: Rows,
    /// Tab title and text.
    pub pages: Vec<(&'static str, String)>,
}

fn or_denied(value: io::Result<String>) -> String {
    value.unwrap_or_else(|_| DENIED.into())
}

fn or_none(text: String) -> String {
    if text.is_empty() {
        "(none)".into()
    } else {
        text
    }
}

/// Where each open descriptor points.
fn descriptors(pid: i32) -> io::Result<Vec<String>> {
    Ok(std::fs::read_dir(format!("/proc/{pid}/fd"))?
        .flatten()
        .filter_map(|e| std::fs::read_link(e.path()).ok())
        .map(|p| p.to_string_lossy().into_owned())
        .collect())
}

/// The kernel prints addresses as host-order words in hex: 0100007F:0016.
fn parse_address(text: &str) -> Option<String> {
    let (addr, port) = text.split_once(':')?;
    let port = u16::from_str_radix(port, 16).ok()?;
    let mut bytes = Vec::new();
    for i in (0..addr.len()).step_by(8) {
        let word = u32::from_str_radix(addr.get(i..i + 8)?, 16).ok()?;
        bytes.extend(word.to_ne_bytes());
    }
    let ip = match bytes.len() {
        4 => IpAddr::from(Ipv4Addr::from(<[u8; 4]>::try_from(bytes).ok()?)),
        16 => IpAddr::from(Ipv6Addr::from(<[u8; 16]>::try_from(bytes).ok()?)),
        _ => return None,
    };
    Some(if port == 0 {
        "-".into()
    } else {
        format!("{ip}:{port}")
    })
}

fn tcp_state(code: &str) -> &'static str {
    match code {
        "01" => "ESTABLISHED",
        "02" => "SYN_SENT",
        "03" => "SYN_RECV",
        "04" => "FIN_WAIT1",
        "05" => "FIN_WAIT2",
        "06" => "TIME_WAIT",
        "07" => "CLOSE",
        "08" => "CLOSE_WAIT",
        "09" => "LAST_ACK",
        "0A" => "LISTEN",
        "0B" => "CLOSING",
        _ => "NONE",
    }
}

fn connections(pid: i32, descriptors: &[String]) -> String {
    let inodes: Vec<&str> = descriptors
        .iter()
        .filter_map(|d| d.strip_prefix("socket:[")?.strip_suffix(']'))
        .collect();
    let mut lines = Vec::new();
    for (file, kind) in [
        ("tcp", "SOCK_STREAM"),
        ("tcp6", "SOCK_STREAM"),
        ("udp", "SOCK_DGRAM"),
        ("udp6", "SOCK_DGRAM"),
    ] {
        let text = std::fs::read_to_string(format!("/proc/{pid}/net/{file}")).unwrap_or_default();
        for line in text.lines().skip(1) {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() < 10 || !inodes.contains(&f[9]) {
                continue;
            }
            let address = |i: usize| parse_address(f[i]).unwrap_or_else(|| "-".into());
            let state = if kind == "SOCK_STREAM" {
                tcp_state(f[3])
            } else {
                "NONE"
            };
            lines.push(format!(
                "{kind:<11} {:<24} {:<24} {state}",
                address(1),
                address(2)
            ));
        }
    }
    lines.join("\n")
}

/// Path -> (resident, size) summed over its mappings, from smaps.
fn parse_smaps(text: &str) -> BTreeMap<String, (u64, u64)> {
    let mut out: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut path = String::new();
    for line in text.lines() {
        let first = line.split_whitespace().next().unwrap_or("");
        if first.ends_with(':') {
            let kib = || {
                line.split_whitespace()
                    .nth(1)
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0)
                    * 1024
            };
            let slot = out.entry(path.clone()).or_default();
            match first {
                "Rss:" => slot.0 += kib(),
                "Size:" => slot.1 += kib(),
                _ => {}
            }
        } else {
            // address perms offset dev inode [path, which may have spaces]
            let mut rest = line;
            for _ in 0..5 {
                rest = rest.trim_start();
                rest = &rest[rest.find(' ').unwrap_or(rest.len())..];
            }
            path = rest.trim().to_string();
            if path.is_empty() {
                path = "[anon]".into();
            }
        }
    }
    out
}

fn maps(pid: i32) -> io::Result<String> {
    let bytes = std::fs::read(format!("/proc/{pid}/smaps"))?;
    let mut maps: Vec<_> = parse_smaps(&String::from_utf8_lossy(&bytes))
        .into_iter()
        .collect();
    if maps.is_empty() {
        return Ok(String::new());
    }
    maps.sort_by_key(|(_, (rss, _))| std::cmp::Reverse(*rss));
    let mut lines = vec![format!("{:>10}  {:>10}  Path", "RSS", "Size")];
    lines.extend(maps.iter().map(|(path, (rss, size))| {
        format!("{:>10}  {:>10}  {path}", bytes_h(*rss), bytes_h(*size))
    }));
    Ok(lines.join("\n"))
}

fn threads(pid: i32, ticks: f64) -> String {
    let mut lines = vec![format!("{:>8}  {:>10}  {:>10}", "TID", "User", "System")];
    let mut tids: Vec<i32> = list_dir(&format!("/proc/{pid}/task"))
        .iter()
        .filter_map(|t| t.parse().ok())
        .collect();
    tids.sort_unstable();
    for tid in tids {
        let text = std::fs::read(format!("/proc/{pid}/task/{tid}/stat")).unwrap_or_default();
        if let Some(stat) = procs::parse_stat(&String::from_utf8_lossy(&text)) {
            lines.push(format!(
                "{tid:>8}  {:>10.2}  {:>10.2}",
                stat.utime as f64 / ticks,
                stat.stime as f64 / ticks
            ));
        }
    }
    lines.join("\n")
}

fn environment(pid: i32) -> io::Result<String> {
    let bytes = std::fs::read(format!("/proc/{pid}/environ"))?;
    let text = String::from_utf8_lossy(&bytes);
    let mut vars: Vec<&str> = text.split('\0').filter(|v| v.contains('=')).collect();
    vars.sort_unstable();
    Ok(vars.join("\n"))
}

fn memory(pid: i32) -> Rows {
    let page = procs::page_size();
    let statm = std::fs::read_to_string(format!("/proc/{pid}/statm")).unwrap_or_default();
    let f: Vec<u64> = statm
        .split_whitespace()
        .map(|v| v.parse::<u64>().unwrap_or(0) * page)
        .collect();
    let [vms, rss, shared, text, _, data, ..] = f[..] else {
        return Vec::new();
    };
    let total = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|t| t.split_whitespace().nth(1)?.parse::<u64>().ok())
        .unwrap_or(0)
        * 1024;
    let mut rows = vec![
        ("Resident (RSS)", bytes_h(rss)),
        ("Virtual (VMS)", bytes_h(vms)),
        ("Shared", bytes_h(shared)),
        ("Text", bytes_h(text)),
        ("Data", bytes_h(data)),
        (
            "Percent of RAM",
            format!("{:.2} %", super::model::ratio(rss, total) * 100.0),
        ),
    ];
    if let Ok(rollup) = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")) {
        let mut sums: HashMap<&str, u64> = HashMap::new();
        for line in rollup.lines() {
            let mut f = line.split_whitespace();
            if let (Some(key), Some(Ok(kib))) = (f.next(), f.next().map(str::parse::<u64>)) {
                *sums.entry(key).or_default() += kib * 1024;
            }
        }
        let get = |key: &str| sums.get(key).copied().unwrap_or(0);
        let unique = get("Private_Clean:") + get("Private_Dirty:") + get("Private_Hugetlb:");
        rows.push(("Unique (USS)", bytes_h(unique)));
        rows.push(("Proportional (PSS)", bytes_h(get("Pss:"))));
        rows.push(("Swapped", bytes_n(get("Swap:") as f64, 1)));
    }
    rows
}

/// None when the process has exited.
pub fn read(pid: i32) -> Option<Properties> {
    let stat = procs::read_stat(pid)?;
    let args = procs::cmdline(pid);
    let ticks = procs::clock_ticks();
    let link = |name: &str| {
        std::fs::read_link(format!("/proc/{pid}/{name}")).map(|p| p.to_string_lossy().into_owned())
    };
    let terminal = Terminals::default().name(stat.tty);
    let descriptors = descriptors(pid);
    let files: Vec<&str> = descriptors
        .iter()
        .flatten()
        .filter(|d| d.starts_with('/'))
        .filter(|d| std::fs::metadata(d).is_ok_and(|m| m.is_file()))
        .map(String::as_str)
        .collect();
    let affinity: Vec<String> = get_affinity(pid)
        .unwrap_or_default()
        .iter()
        .map(usize::to_string)
        .collect();
    let started = procs::boot_time() + stat.start as f64 / ticks;
    let general = vec![
        (
            "Image name",
            procs::full_name(&stat.comm, args.as_deref().unwrap_or_default()),
        ),
        ("PID", pid.to_string()),
        ("Parent PID", stat.ppid.to_string()),
        (
            "User",
            procs::uid(pid).map_or_else(|| "?".into(), procs::username),
        ),
        ("Status", title_case(procs::status_name(stat.state))),
        ("Started", wallclock(started)),
        (
            "CPU time",
            cpu_time((stat.utime + stat.stime) as f64 / ticks),
        ),
        ("Threads", stat.threads.to_string()),
        ("Priority", nice_label(stat.nice)),
        ("Executable", or_denied(procs::exe(pid))),
        ("Working directory", or_denied(link("cwd"))),
        ("Command line", or_denied(args.map(|a| a.join(" ")))),
        (
            "Terminal",
            if terminal.is_empty() {
                "-".into()
            } else {
                terminal
            },
        ),
        (
            "Open files",
            or_denied(match &descriptors {
                Ok(_) => Ok(files.len().to_string()),
                Err(e) => Err(e.kind().into()),
            }),
        ),
        (
            "File descriptors",
            match &descriptors {
                Ok(d) => d.len().to_string(),
                Err(_) => DENIED.into(),
            },
        ),
        ("CPU affinity", affinity.join(", ")),
    ];
    let (file_text, conn_text) = match &descriptors {
        Ok(d) => (or_none(files.join("\n")), or_none(connections(pid, d))),
        Err(_) => (DENIED.into(), DENIED.into()),
    };
    Some(Properties {
        general,
        memory: memory(pid),
        pages: vec![
            ("Files", file_text),
            ("Connections", conn_text),
            ("Threads", threads(pid, ticks)),
            ("Maps", or_none(or_denied(maps(pid)))),
            ("Environment", or_none(or_denied(environment(pid)))),
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        assert_eq!(parse_address("0100007F:0016").unwrap(), "127.0.0.1:22");
        assert_eq!(
            parse_address("00000000000000000000000001000000:1F90").unwrap(),
            "::1:8080"
        );
        assert_eq!(parse_address("00000000:0000").unwrap(), "-");
        assert_eq!(parse_address("junk"), None);
    }

    #[test]
    fn mappings_are_summed_per_path() {
        let maps = parse_smaps(
            "5581-5582 r--p 00000000 fe:01 123    /usr/lib/my lib.so\nSize: 8 kB\nRss: 4 kB\n\
             5583-5584 rw-p 00000000 00:00 0 \nSize: 16 kB\nRss: 12 kB\nVmFlags: rd wr\n\
             5585-5586 r-xp 00001000 fe:01 123    /usr/lib/my lib.so\nSize: 8 kB\nRss: 8 kB\n",
        );
        assert_eq!(maps["/usr/lib/my lib.so"], (12 << 10, 16 << 10));
        assert_eq!(maps["[anon]"], (12 << 10, 16 << 10));
    }

    #[test]
    fn this_process_can_be_read() {
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = socket.local_addr().unwrap().port();
        let me = read(std::process::id() as i32).unwrap();
        assert_eq!(me.general[1].1, std::process::id().to_string());
        assert!(me.memory.iter().any(|(k, _)| *k == "Unique (USS)"));
        assert!(me.pages[1].1.contains(&format!("127.0.0.1:{port}")));
        assert!(me.pages[1].1.contains("LISTEN"));
        assert!(me.pages[3].1.contains("[heap]"));
        assert!(me.pages[4].1.contains("PATH="));
        assert!(read(i32::MAX).is_none());
    }
}
