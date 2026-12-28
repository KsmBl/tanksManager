//! The Applications tab's data source: open windows, not processes.
//!
//! Wayland has no generic protocol an ordinary client may use to enumerate
//! other applications' windows, so every backend but the last talks to one
//! particular compositor: sway and i3 over their IPC socket, Hyprland and
//! niri through the control tool each of them ships. wmctrl covers any EWMH
//! window manager on X11. Anything else reports why there is no list.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use serde_json::Value;

use super::actions::Errors;
use super::util::{exists, run, which};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct WindowInfo {
    /// Backend-specific identifier used to activate and close.
    pub handle: String,
    pub title: String,
    pub pid: i32,
    pub app_id: String,
    pub workspace: String,
    pub focused: bool,
    pub urgent: bool,
    pub minimised: bool,
}

pub enum Backend {
    /// The IPC socket's path.
    Sway(String),
    Hyprland,
    Niri,
    Wmctrl,
    None(&'static str),
    /// A fixed list, for the smoke test.
    Fixed(Vec<WindowInfo>),
}

const TIMEOUT: Duration = Duration::from_secs(3);

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn title(text: Option<&str>) -> String {
    text.filter(|t| !t.is_empty())
        .unwrap_or("(untitled)")
        .to_string()
}

fn json_from(tool: &str, args: &[&str]) -> Value {
    run(tool, args, TIMEOUT)
        .ok()
        .filter(|out| out.ok)
        .and_then(|out| serde_json::from_str(&out.stdout).ok())
        .unwrap_or(Value::Null)
}

fn errors_from(tool: &str, args: &[&str]) -> Errors {
    match run(tool, args, TIMEOUT) {
        Ok(out) if out.ok => Vec::new(),
        Ok(out) if out.stderr.trim().is_empty() => vec![format!("{tool} failed")],
        Ok(out) => vec![out.stderr.trim().into()],
        Err(e) => vec![e],
    }
}

const RUN_COMMAND: u32 = 0;
const GET_TREE: u32 = 4;

fn sway_request(path: &str, kind: u32, payload: &str) -> io::Result<Value> {
    let mut sock = UnixStream::connect(path)?;
    sock.set_read_timeout(Some(Duration::from_secs(2)))?;
    sock.set_write_timeout(Some(Duration::from_secs(2)))?;
    let mut message = b"i3-ipc".to_vec();
    message.extend((payload.len() as u32).to_ne_bytes());
    message.extend(kind.to_ne_bytes());
    message.extend(payload.as_bytes());
    sock.write_all(&message)?;
    let mut header = [0u8; 14];
    sock.read_exact(&mut header)?;
    let length = u32::from_ne_bytes(header[6..10].try_into().unwrap());
    let mut body = Vec::new();
    sock.take(u64::from(length)).read_to_end(&mut body)?;
    Ok(serde_json::from_slice(&body)?)
}

fn sway_walk(node: &Value, workspace: &str, out: &mut Vec<WindowInfo>) {
    let text = |v: &Value| v.as_str().unwrap_or("").to_string();
    let kind = node["type"].as_str().unwrap_or("");
    let workspace = match node["name"].as_str() {
        Some(name) if kind == "workspace" => name,
        _ => workspace,
    };
    let is_window = !node["app_id"].is_null()
        || !node["window_properties"].is_null()
        || !node["window"].is_null();
    if let (Some(pid), true, "con" | "floating_con") = (node["pid"].as_i64(), is_window, kind) {
        let app_id = text(&node["app_id"]);
        out.push(WindowInfo {
            handle: node["id"].to_string(),
            title: title(node["name"].as_str()),
            pid: pid as i32,
            app_id: if app_id.is_empty() {
                text(&node["window_properties"]["class"])
            } else {
                app_id
            },
            workspace: workspace.into(),
            focused: node["focused"] == true,
            urgent: node["urgent"] == true,
            minimised: node["scratchpad_state"].as_str().unwrap_or("none") != "none",
        });
    }
    for key in ["nodes", "floating_nodes"] {
        for child in node[key].as_array().into_iter().flatten() {
            sway_walk(child, workspace, out);
        }
    }
}

fn sway_command(path: &str, command: &str) -> Errors {
    match sway_request(path, RUN_COMMAND, command) {
        Ok(reply) => reply
            .as_array()
            .into_iter()
            .flatten()
            .filter(|item| item["success"] == false)
            .map(|item| item["error"].as_str().unwrap_or("command failed").into())
            .collect(),
        Err(e) => vec![e.to_string()],
    }
}

fn parse_hyprland(clients: &Value) -> Vec<WindowInfo> {
    let list = clients.as_array().into_iter().flatten();
    list.filter_map(|c| {
        let class = ["class", "initialClass"]
            .iter()
            .filter_map(|k| c[*k].as_str())
            .find(|v| !v.is_empty());
        Some(WindowInfo {
            handle: c["address"].as_str()?.into(),
            title: title(c["title"].as_str()),
            pid: c["pid"].as_i64().unwrap_or(0) as i32,
            app_id: class.unwrap_or("").into(),
            workspace: c["workspace"]["name"].as_str().unwrap_or("").into(),
            focused: c["focusHistoryID"] == 0,
            urgent: c["urgent"] == true,
            // An unmapped client is one the compositor is not showing.
            minimised: c["hidden"] == true || c["mapped"] == false,
        })
    })
    .collect()
}

fn parse_niri(windows: &Value) -> Vec<WindowInfo> {
    let list = windows.as_array().into_iter().flatten();
    list.filter_map(|w| {
        Some(WindowInfo {
            handle: w["id"].as_u64()?.to_string(),
            title: title(w["title"].as_str()),
            pid: w["pid"].as_i64().unwrap_or(0) as i32,
            app_id: w["app_id"].as_str().unwrap_or("").into(),
            workspace: w["workspace_id"]
                .as_u64()
                .map(|n| n.to_string())
                .unwrap_or_default(),
            focused: w["is_focused"] == true,
            urgent: w["is_urgent"] == true,
            minimised: false, // niri has no such state
        })
    })
    .collect()
}

fn parse_wmctrl(text: &str) -> Vec<WindowInfo> {
    text.lines()
        .filter_map(|line| {
            let mut rest = line;
            let mut field = || {
                rest = rest.trim_start();
                let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
                let (word, tail) = rest.split_at(end);
                rest = tail;
                (!word.is_empty()).then_some(word)
            };
            let (id, desktop, pid, class, _host) =
                (field()?, field()?, field()?, field()?, field()?);
            Some(WindowInfo {
                handle: id.into(),
                title: title(Some(rest.trim())),
                pid: pid.parse().unwrap_or(0),
                app_id: class.rsplit('.').next().unwrap_or("").into(),
                workspace: desktop.into(),
                minimised: desktop == "-1",
                ..Default::default()
            })
        })
        .collect()
}

impl Backend {
    pub fn detect() -> Self {
        let socket = env("SWAYSOCK").or_else(|| env("I3SOCK")).or_else(|| {
            which("i3")?;
            let out = run("i3", &["--get-socketpath"], TIMEOUT).ok()?;
            Some(out.stdout.trim().to_string())
        });
        if let Some(path) = socket.filter(|p| exists(p)) {
            return Backend::Sway(path);
        }
        if env("HYPRLAND_INSTANCE_SIGNATURE").is_some() && which("hyprctl").is_some() {
            return Backend::Hyprland;
        }
        if env("NIRI_SOCKET").is_some() && which("niri").is_some() {
            return Backend::Niri;
        }
        if env("DISPLAY").is_some() && which("wmctrl").is_some() {
            return Backend::Wmctrl;
        }
        Backend::None(if env("XDG_SESSION_TYPE").as_deref() == Some("wayland") {
            "Wayland has no protocol that lets an application enumerate other windows, so this \
             list has to come from the compositor itself. Tanks Manager can read sway and i3 \
             over their IPC socket, Hyprland through hyprctl and niri through niri msg. On X11, \
             install wmctrl. Everything else in this window works regardless."
        } else {
            "No supported window manager was detected."
        })
    }

    pub fn name(&self) -> &'static str {
        match self {
            Backend::Sway(_) => "sway/i3",
            Backend::Hyprland => "Hyprland",
            Backend::Niri => "niri",
            Backend::Wmctrl => "wmctrl",
            Backend::None(_) => "none",
            Backend::Fixed(_) => "fixed",
        }
    }

    /// Why there is no window list, when there is none.
    pub fn unavailable(&self) -> Option<&'static str> {
        match self {
            Backend::None(reason) => Some(reason),
            _ => None,
        }
    }

    pub fn list_windows(&self) -> Vec<WindowInfo> {
        match self {
            Backend::Sway(path) => {
                let mut out = Vec::new();
                if let Ok(tree) = sway_request(path, GET_TREE, "") {
                    sway_walk(&tree, "", &mut out);
                }
                out
            }
            Backend::Hyprland => parse_hyprland(&json_from("hyprctl", &["-j", "clients"])),
            Backend::Niri => parse_niri(&json_from("niri", &["msg", "--json", "windows"])),
            Backend::Wmctrl => run("wmctrl", &["-lpx"], TIMEOUT)
                .map(|out| parse_wmctrl(&out.stdout))
                .unwrap_or_default(),
            Backend::None(_) => Vec::new(),
            Backend::Fixed(list) => list.clone(),
        }
    }

    pub fn activate(&self, handle: &str) -> Errors {
        match self {
            Backend::Sway(path) => sway_command(path, &format!("[con_id={handle}] focus")),
            Backend::Hyprland => errors_from(
                "hyprctl",
                &["dispatch", "focuswindow", &format!("address:{handle}")],
            ),
            Backend::Niri => {
                errors_from("niri", &["msg", "action", "focus-window", "--id", handle])
            }
            Backend::Wmctrl => errors_from("wmctrl", &["-i", "-a", handle]),
            _ => vec!["Not supported.".into()],
        }
    }

    pub fn close(&self, handle: &str) -> Errors {
        match self {
            Backend::Sway(path) => sway_command(path, &format!("[con_id={handle}] kill")),
            Backend::Hyprland => errors_from(
                "hyprctl",
                &["dispatch", "closewindow", &format!("address:{handle}")],
            ),
            Backend::Niri => {
                errors_from("niri", &["msg", "action", "close-window", "--id", handle])
            }
            Backend::Wmctrl => errors_from("wmctrl", &["-i", "-c", handle]),
            _ => vec!["Not supported.".into()],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_sway_tree_is_flattened() {
        let tree = json!({"type": "root", "nodes": [{"type": "workspace", "name": "2", "nodes": [
            {"type": "con", "id": 7, "pid": 100, "app_id": "foot", "name": "shell",
             "focused": true, "nodes": []},
            {"type": "con", "id": 8, "name": "a split", "nodes": []}],
          "floating_nodes": [{"type": "floating_con", "id": 9, "pid": 101, "app_id": null,
            "window": 5, "window_properties": {"class": "Gimp"}, "name": null,
            "scratchpad_state": "fresh"}]}]});
        let mut out = Vec::new();
        sway_walk(&tree, "", &mut out);
        assert_eq!(out.len(), 2);
        assert_eq!((out[0].handle.as_str(), out[0].pid), ("7", 100));
        assert_eq!((out[0].workspace.as_str(), out[0].focused), ("2", true));
        assert_eq!(
            (out[1].app_id.as_str(), out[1].title.as_str()),
            ("Gimp", "(untitled)")
        );
        assert!(out[1].minimised);
    }

    #[test]
    fn the_other_tools() {
        let h = parse_hyprland(
            &json!([{"address": "0x1", "title": "t", "pid": 3, "class": "",
            "initialClass": "kitty", "workspace": {"name": "1"}, "focusHistoryID": 0,
            "mapped": true}, {"title": "no address"}]),
        );
        assert_eq!(h.len(), 1);
        assert!(h[0].app_id == "kitty" && h[0].focused && !h[0].minimised);
        let n = parse_niri(&json!([{"id": 4, "title": null, "app_id": "x", "workspace_id": 2}]));
        assert_eq!((n[0].handle.as_str(), n[0].workspace.as_str()), ("4", "2"));
        let w = parse_wmctrl("0x01 -1 42 nav.Firefox  host A  long title\nbroken\n");
        assert_eq!(w.len(), 1);
        assert_eq!((w[0].pid, w[0].app_id.as_str()), (42, "Firefox"));
        assert!(w[0].minimised && w[0].title == "A  long title");
        assert!(parse_hyprland(&Value::Null).is_empty());
    }
}
