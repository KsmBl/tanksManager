//! systemd units for the Services tab, system scope and the user session.

use std::collections::HashMap;
use std::time::Duration;

use serde::Deserialize;

use super::actions::Errors;
use super::util::{run, which, Output};

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct ServiceInfo {
    pub unit: String,
    pub description: String,
    pub load: String,
    pub active: String,
    pub sub: String,
}

impl ServiceInfo {
    pub fn name(&self) -> &str {
        self.unit.strip_suffix(".service").unwrap_or(&self.unit)
    }
}

pub fn available() -> bool {
    which("systemctl").is_some()
}

/// `user` picks the session's own manager rather than the system's.
fn systemctl(user: bool, args: &[&str], seconds: u64) -> Result<Output, String> {
    let mut argv = Vec::with_capacity(args.len() + 1);
    if user {
        argv.push("--user");
    }
    argv.extend(args);
    run("systemctl", &argv, Duration::from_secs(seconds))
}

pub fn list_units(user: bool) -> Vec<ServiceInfo> {
    // Exits non-zero when some unit has failed; the JSON is good regardless.
    let args = [
        "list-units",
        "--type=service",
        "--all",
        "--no-pager",
        "--no-legend",
        "--output=json",
    ];
    systemctl(user, &args, 10)
        .ok()
        .and_then(|out| serde_json::from_str(&out.stdout).ok())
        .unwrap_or_default()
}

fn parse_main_pids(text: &str) -> HashMap<String, i32> {
    let mut out = HashMap::new();
    for block in text.split("\n\n") {
        let field = |name: &str| block.lines().find_map(|l| l.strip_prefix(name));
        if let (Some(id), Some(pid)) = (field("Id="), field("MainPID=")) {
            out.insert(id.to_string(), pid.parse().unwrap_or(0));
        }
    }
    out
}

/// One call for the main PID of every unit given.
pub fn main_pids(user: bool, units: &[&str]) -> HashMap<String, i32> {
    if units.is_empty() {
        return HashMap::new();
    }
    let mut args = vec!["show", "--property=Id", "--property=MainPID", "--"];
    args.extend(units);
    systemctl(user, &args, 10)
        .map(|out| parse_main_pids(&out.stdout))
        .unwrap_or_default()
}

/// start, stop, restart, reload, enable or disable. Authentication goes
/// through polkit; without an agent in the session systemd says so, and that
/// is passed straight on.
pub fn control(user: bool, action: &str, unit: &str) -> Errors {
    match systemctl(user, &[action, "--", unit], 30) {
        Ok(out) if out.ok => Vec::new(),
        Ok(out) => {
            let text = [out.stderr.trim(), out.stdout.trim()]
                .into_iter()
                .find(|t| !t.is_empty())
                .map_or_else(|| format!("systemctl {action} failed."), String::from);
            vec![text]
        }
        Err(e) => vec![e],
    }
}

pub fn unit_status(user: bool, unit: &str) -> String {
    match systemctl(
        user,
        &["status", "--no-pager", "--lines=40", "--", unit],
        10,
    ) {
        Ok(out) if !out.stdout.is_empty() => out.stdout,
        Ok(out) => out.stderr,
        Err(e) => e,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn main_pids_are_read_per_block() {
        let pids = parse_main_pids("Id=a.service\nMainPID=12\n\nMainPID=0\nId=b.service\n");
        assert_eq!(pids["a.service"], 12);
        assert_eq!(pids["b.service"], 0);
    }
}
