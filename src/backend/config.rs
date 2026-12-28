//! Persisted settings (~/.config/tanksmanager/config.json).

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    path: PathBuf,
    /// ultra | high | normal | low | paused
    pub update_speed: String,
    pub tab: i64,
    pub always_on_top: bool,
    pub minimise_on_use: bool,
    /// XP green-on-black; off follows the theme.
    pub classic_graphs: bool,
    pub tree_view: bool,
    pub all_users: bool,
    pub kernel_threads: bool,
    /// Show CPU as a sum over cores, htop style.
    pub cpu_per_core_scale: bool,
    pub one_graph_per_cpu: bool,
    pub show_kernel_times: bool,
    pub confirm_kill: bool,
    /// Lives for the session: neither written to disk nor read back. It is a
    /// gimmick you turn on when you want it, and finding the charts already
    /// on fire a week later is not what anybody meant by it.
    pub tank_mode: bool,
    pub window: (i32, i32),
    pub maximised: bool,
    /// Visible process columns; None is the default set.
    pub columns: Option<Vec<String>>,
    /// Column id, and whether it is descending.
    pub sort: (String, bool),
    pub perf_card: String,
    pub perf_sidebar: i32,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            path: PathBuf::new(),
            update_speed: "normal".into(),
            tab: 1,
            always_on_top: false,
            minimise_on_use: false,
            classic_graphs: true,
            tree_view: false,
            all_users: true,
            kernel_threads: false,
            cpu_per_core_scale: false,
            one_graph_per_cpu: true,
            show_kernel_times: true,
            confirm_kill: true,
            tank_mode: false,
            window: (760, 560),
            maximised: false,
            columns: None,
            sort: ("cpu".into(), true),
            perf_card: "cpu".into(),
            perf_sidebar: 250,
        }
    }
}

fn config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map_or_else(|| super::util::home().join(".config"), PathBuf::from)
        .join("tanksmanager")
}

impl Config {
    /// A window showing another machine keeps its settings in a file of its
    /// own, so closing it leaves this machine's window as it was. Until that
    /// file exists it starts out looking like this machine's.
    pub fn open(remote: bool) -> Self {
        Self::open_in(&config_dir(), remote)
    }

    pub fn open_in(dir: &Path, remote: bool) -> Self {
        let mut cfg = Config {
            path: dir.join("config.json"),
            ..Default::default()
        };
        cfg.load();
        if remote {
            cfg.path = dir.join("remote.json");
            cfg.load();
        }
        cfg
    }

    /// The file can be hand-edited, truncated or left over from another
    /// version: anything that does not have the expected shape is dropped
    /// and the value it would have replaced stands.
    fn load(&mut self) {
        let Ok(text) = std::fs::read_to_string(&self.path) else {
            return;
        };
        let Ok(Value::Object(data)) = serde_json::from_str(&text) else {
            return;
        };
        let get = |key: &str| data.get(key);
        let flag = |key: &str, into: &mut bool| {
            if let Some(v) = get(key).and_then(Value::as_bool) {
                *into = v;
            }
        };
        let text = |key: &str, into: &mut String| {
            if let Some(v) = get(key).and_then(Value::as_str) {
                *into = v.into();
            }
        };
        text("update_speed", &mut self.update_speed);
        text("perf_card", &mut self.perf_card);
        flag("always_on_top", &mut self.always_on_top);
        flag("minimise_on_use", &mut self.minimise_on_use);
        flag("classic_graphs", &mut self.classic_graphs);
        flag("tree_view", &mut self.tree_view);
        flag("all_users", &mut self.all_users);
        flag("kernel_threads", &mut self.kernel_threads);
        flag("cpu_per_core_scale", &mut self.cpu_per_core_scale);
        flag("one_graph_per_cpu", &mut self.one_graph_per_cpu);
        flag("show_kernel_times", &mut self.show_kernel_times);
        flag("confirm_kill", &mut self.confirm_kill);
        flag("maximised", &mut self.maximised);
        if let Some(v) = get("tab").and_then(Value::as_i64) {
            self.tab = v;
        }
        if let Some(v) = get("perf_sidebar").and_then(Value::as_f64) {
            self.perf_sidebar = v as i32;
        }
        if let Some([w, h]) = get("window").and_then(Value::as_array).map(Vec::as_slice) {
            if let (Some(w), Some(h)) = (w.as_i64(), h.as_i64()) {
                if (1..=65535).contains(&w) && (1..=65535).contains(&h) {
                    self.window = (w as i32, h as i32);
                }
            }
        }
        match get("columns") {
            Some(Value::Null) => self.columns = None,
            Some(Value::Array(list)) => {
                self.columns = Some(
                    list.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect(),
                )
            }
            _ => {}
        }
        if let Some([id, order]) = get("sort").and_then(Value::as_array).map(Vec::as_slice) {
            if let (Some(id), Some(order)) = (id.as_str(), order.as_str()) {
                self.sort = (id.into(), order == "desc");
            }
        }
    }

    fn to_json(&self) -> Value {
        let mut out = Map::new();
        let mut put = |key: &str, value: Value| out.insert(key.into(), value);
        put("update_speed", json!(self.update_speed));
        put("tab", json!(self.tab));
        put("always_on_top", json!(self.always_on_top));
        put("minimise_on_use", json!(self.minimise_on_use));
        put("classic_graphs", json!(self.classic_graphs));
        put("tree_view", json!(self.tree_view));
        put("all_users", json!(self.all_users));
        put("kernel_threads", json!(self.kernel_threads));
        put("cpu_per_core_scale", json!(self.cpu_per_core_scale));
        put("one_graph_per_cpu", json!(self.one_graph_per_cpu));
        put("show_kernel_times", json!(self.show_kernel_times));
        put("confirm_kill", json!(self.confirm_kill));
        put("window", json!(self.window));
        put("maximised", json!(self.maximised));
        put("columns", json!(self.columns));
        put(
            "sort",
            json!([self.sort.0, if self.sort.1 { "desc" } else { "asc" }]),
        );
        put("perf_card", json!(self.perf_card));
        put("perf_sidebar", json!(self.perf_sidebar));
        Value::Object(out)
    }

    /// Written to a temporary file and renamed into place, so a crash cannot
    /// leave half a config behind.
    pub fn save(&self) {
        let Some(dir) = self.path.parent() else {
            return;
        };
        let tmp = self.path.with_extension("json.tmp");
        let text = serde_json::to_string_pretty(&self.to_json()).unwrap_or_default();
        let _ = std::fs::create_dir_all(dir)
            .and_then(|()| std::fs::write(&tmp, text))
            .and_then(|()| std::fs::rename(&tmp, &self.path));
    }
}

/// Seconds between samples, tolerating a name that is not one of ours.
pub fn update_interval(speed: &str) -> f64 {
    match speed {
        "ultra" => 0.1,
        "high" => 0.5,
        "low" => 4.0,
        "paused" => 3600.0,
        _ => 1.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::testing::Tree;

    fn open(tree: &Tree, remote: bool) -> Config {
        Config::open_in(Path::new(&tree.path("")), remote)
    }

    fn defaults(tree: &Tree) -> Config {
        Config {
            path: PathBuf::from(tree.path("config.json")),
            ..Default::default()
        }
    }

    fn on_disk(tree: &Tree) -> Value {
        serde_json::from_str(&std::fs::read_to_string(tree.path("config.json")).unwrap()).unwrap()
    }

    #[test]
    fn saved_values_come_back() {
        let tree = Tree::new();
        let mut cfg = open(&tree, false);
        assert_eq!(cfg, defaults(&tree));
        cfg.update_speed = "high".into();
        cfg.window = (1200, 800);
        cfg.columns = Some(vec!["name".into(), "pid".into()]);
        cfg.sort = ("mem".into(), false);
        cfg.save();
        assert_eq!(open(&tree, false), cfg);
        assert!(!Path::new(&tree.path("config.json.tmp")).exists());
    }

    #[test]
    fn values_of_the_wrong_type_fall_back_to_the_default() {
        let tree = Tree::new();
        tree.write(
            "config.json",
            r#"{"window": "wide", "update_speed": 5,
            "confirm_kill": "yes", "perf_sidebar": "narrow", "tab": true, "columns": null,
            "sort": [1], "hide_when_minimised": true}"#,
        );
        assert_eq!(open(&tree, false), defaults(&tree));
    }

    #[test]
    fn broken_files_leave_every_default_standing() {
        for text in ["{not json at all", "[1, 2, 3]", ""] {
            let tree = Tree::new();
            tree.write("config.json", text);
            assert_eq!(open(&tree, false), defaults(&tree));
        }
    }

    #[test]
    fn tank_mode_is_neither_read_nor_written() {
        let tree = Tree::new();
        tree.write("config.json", r#"{"tank_mode": true, "all_users": false}"#);
        let mut cfg = open(&tree, false);
        assert!(!cfg.tank_mode);
        assert!(!cfg.all_users);
        cfg.tank_mode = true;
        cfg.save();
        assert!(on_disk(&tree).get("tank_mode").is_none());
    }

    #[test]
    fn a_remote_window_does_not_touch_this_machines_settings() {
        let tree = Tree::new();
        let mut cfg = open(&tree, false);
        cfg.window = (1200, 800);
        cfg.save();
        let before = on_disk(&tree);

        let mut other = open(&tree, true);
        assert_eq!(other.window, (1200, 800)); // starts out alike
        other.window = (640, 480);
        other.save();

        assert_eq!(on_disk(&tree), before);
        assert_eq!(open(&tree, true).window, (640, 480));
    }

    #[test]
    fn unknown_speeds_are_normal() {
        assert_eq!(update_interval("turbo"), 1.0);
        assert_eq!(update_interval("ultra"), update_interval("high") / 5.0);
    }
}
