//! Human formatting. Kept unit-consistent with the XP/7 original: memory in
//! the tables is KiB/MiB, network rates are per second.

pub fn bytes_n(n: f64, digits: usize) -> String {
    let mut n = n;
    for unit in ["B", "KiB", "MiB", "GiB"] {
        if n.abs() < 1024.0 {
            return if unit == "B" {
                format!("{} B", n as i64)
            } else {
                format!("{n:.digits$} {unit}")
            };
        }
        n /= 1024.0;
    }
    format!("{n:.digits$} TiB")
}

pub fn bytes_h(n: u64) -> String {
    bytes_n(n as f64, 1)
}

/// 1234567 -> "1,234,567"
pub fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Windows Task Manager showed memory as '123,456 K'.
pub fn kib(n: u64) -> String {
    format!("{} K", grouped(n / 1024))
}

/// '1.9/15.4 GiB' - the unit is only printed once when both values share it,
/// which is what makes the reading fit on a card.
pub fn bytes_pair(used: u64, total: u64) -> String {
    let (left, right) = (bytes_h(used), bytes_h(total));
    match (left.rsplit_once(' '), right.rsplit_once(' ')) {
        (Some((l, lu)), Some((r, ru))) if lu == ru => format!("{l}/{r} {ru}"),
        _ => format!("{left} / {right}"),
    }
}

/// Blank when idle: a table full of "0 B/s" is noise.
pub fn rate(n: f64) -> String {
    if n == 0.0 {
        String::new()
    } else {
        format!("{}/s", bytes_n(n, 1))
    }
}

pub fn rate_or_zero(n: f64) -> String {
    if n == 0.0 {
        "0 B/s".into()
    } else {
        rate(n)
    }
}

pub fn bits_rate(n: f64) -> String {
    let mut n = n * 8.0;
    for unit in ["bit/s", "Kbit/s", "Mbit/s"] {
        if n.abs() < 1000.0 {
            return format!("{n:.1} {unit}");
        }
        n /= 1000.0;
    }
    format!("{n:.1} Gbit/s")
}

/// A CPU column entry. 100% is every core busy, as on Windows.
pub fn cpu_percent(v: f64) -> String {
    if v < 0.05 {
        "0%".into()
    } else {
        format!("{v:.1}%")
    }
}

pub fn duration(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    let (d, h, m, s) = (s / 86400, s % 86400 / 3600, s % 3600 / 60, s % 60);
    if d > 0 {
        format!("{d}:{h:02}:{m:02}:{s:02}")
    } else {
        format!("{h:02}:{m:02}:{s:02}")
    }
}

pub fn cpu_time(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    format!("{}:{:02}:{:02}", s / 3600, s % 3600 / 60, s % 60)
}

pub fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// strftime in the local timezone; `format` must be NUL-free.
pub fn local_time(epoch: f64, format: &str) -> String {
    let fmt = std::ffi::CString::new(format).unwrap_or_default();
    let time = epoch as libc::time_t;
    let mut buf = [0u8; 64];
    // SAFETY: tm is plain data that localtime_r fills in, and strftime is
    // told the size of the buffer it writes to.
    let len = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&time, &mut tm).is_null() {
            return String::new();
        }
        libc::strftime(buf.as_mut_ptr().cast(), buf.len(), fmt.as_ptr(), &tm)
    };
    String::from_utf8_lossy(&buf[..len]).into_owned()
}

/// The time of day for something recent, the date as well otherwise.
pub fn wallclock(epoch: f64) -> String {
    if epoch == 0.0 {
        String::new()
    } else if now() - epoch < 20.0 * 3600.0 {
        local_time(epoch, "%H:%M:%S")
    } else {
        local_time(epoch, "%Y-%m-%d %H:%M")
    }
}

/// Map a Unix nice value onto the XP/7 priority vocabulary.
pub fn nice_label(nice: i32) -> String {
    let base = match nice {
        i32::MIN..=-15 => "Realtime",
        -14..=-5 => "High",
        -4..=-1 => "Above normal",
        0 => return "Normal".into(),
        1..=9 => "Below normal",
        _ => "Low",
    };
    format!("{base} ({nice:+})")
}

/// How long before now a reading was taken, for the hover popup.
pub fn ago(seconds: f64) -> String {
    if seconds < 1.0 {
        return "now".into();
    }
    let s = seconds.round() as u64;
    if s < 60 {
        return format!("{s} s ago");
    }
    let (m, s) = (s / 60, s % 60);
    if m < 60 {
        return if s > 0 {
            format!("{m} min {s} s ago")
        } else {
            format!("{m} min ago")
        };
    }
    let (h, m) = (m / 60, m % 60);
    if m > 0 {
        format!("{h} h {m} min ago")
    } else {
        format!("{h} h ago")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: f64 = 1073741824.0;

    #[test]
    fn bytes_are_binary_not_decimal() {
        for (value, expected) in [
            (0.0, "0 B"),
            (512.0, "512 B"),
            (1024.0, "1.0 KiB"),
            (1536.0, "1.5 KiB"),
            (1048576.0, "1.0 MiB"),
            (GIB * 15.4, "15.4 GiB"),
            (GIB * 1024.0, "1.0 TiB"),
        ] {
            assert_eq!(bytes_n(value, 1), expected);
        }
    }

    #[test]
    fn kib_follows_the_task_manager_column() {
        assert_eq!(kib(123456 * 1024), "123,456 K");
        assert_eq!(kib(0), "0 K");
        assert_eq!(grouped(1234567), "1,234,567");
    }

    #[test]
    fn a_pair_prints_a_shared_unit_once() {
        assert_eq!(
            bytes_pair((GIB * 1.9) as u64, (GIB * 15.4) as u64),
            "1.9/15.4 GiB"
        );
        assert_eq!(bytes_pair(900, GIB as u64), "900 B / 1.0 GiB");
    }

    #[test]
    fn an_idle_rate_prints_nothing() {
        assert_eq!(rate(0.0), "");
        assert_eq!(rate(2048.0), "2.0 KiB/s");
        assert_eq!(bits_rate(125000.0), "1.0 Mbit/s");
    }

    #[test]
    fn cpu_percentages() {
        assert_eq!(cpu_percent(0.04), "0%");
        assert_eq!(cpu_percent(12.34), "12.3%");
        assert_eq!(cpu_percent(100.0), "100.0%");
    }

    #[test]
    fn nice_values_map_onto_the_xp_vocabulary() {
        for (nice, expected) in [
            (-20, "Realtime (-20)"),
            (-10, "High (-10)"),
            (-1, "Above normal (-1)"),
            (0, "Normal"),
            (5, "Below normal (+5)"),
            (19, "Low (+19)"),
        ] {
            assert_eq!(nice_label(nice), expected);
        }
    }

    #[test]
    fn durations() {
        assert_eq!(duration(3661.0), "01:01:01");
        assert_eq!(duration(90061.0), "1:01:01:01");
        assert_eq!(cpu_time(3661.9), "1:01:01");
        assert_eq!(ago(0.4), "now");
        assert_eq!(ago(37.0), "37 s ago");
        assert_eq!(ago(181.0), "3 min 1 s ago");
        assert_eq!(ago(3600.0), "1 h ago");
    }
}
