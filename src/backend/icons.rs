//! Map running processes onto icon names, from the installed .desktop files.
//! Which of them the current theme can draw is for the window to say.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use super::util::{basename, home};

/// Program name, window class or desktop file name -> icon name.
pub type IconMap = HashMap<String, String>;

fn data_dirs() -> Vec<PathBuf> {
    let own = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty());
    let mut dirs = vec![own.map_or_else(|| home().join(".local/share"), PathBuf::from)];
    let rest = std::env::var("XDG_DATA_DIRS").unwrap_or_default();
    let rest = if rest.is_empty() {
        "/usr/local/share:/usr/share"
    } else {
        &rest
    };
    dirs.extend(rest.split(':').filter(|d| !d.is_empty()).map(PathBuf::from));
    dirs
}

/// The icon a desktop file names, and what its program may be called.
fn parse_entry(text: &str, file_stem: &str) -> Option<(String, BTreeSet<String>)> {
    let mut section = "";
    let mut fields = HashMap::new();
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            section = line;
        } else if section == "[Desktop Entry]" {
            if let Some((key, value)) = line.split_once('=') {
                fields.insert(key.trim(), value.trim());
            }
        }
    }
    let icon = fields.get("Icon").filter(|i| !i.is_empty())?.to_string();
    let mut keys = BTreeSet::from([file_stem.to_lowercase()]);
    if let Some(class) = fields.get("StartupWMClass").filter(|c| !c.is_empty()) {
        keys.insert(class.to_lowercase());
    }
    let program = fields
        .get("Exec")
        .unwrap_or(&"")
        .split_whitespace()
        .filter(|t| !t.starts_with('%') && !t.contains('='))
        .map(|t| basename(t.trim_matches('"')))
        .find(|t| !matches!(*t, "" | "env" | "sh" | "bash" | "flatpak" | "gio"));
    keys.extend(program.map(str::to_lowercase));
    Some((icon, keys))
}

fn scan(dir: &Path, depth: u8, map: &mut IconMap) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for path in entries.flatten().map(|e| e.path()) {
        if path.is_dir() {
            if depth > 0 {
                scan(&path, depth - 1, map);
            }
        } else if path.extension().is_some_and(|e| e == "desktop") {
            let stem = path.file_stem().unwrap_or_default().to_string_lossy();
            let parsed = std::fs::read_to_string(&path)
                .ok()
                .and_then(|text| parse_entry(&text, &stem));
            if let Some((icon, keys)) = parsed {
                for key in keys {
                    map.entry(key).or_insert_with(|| icon.clone());
                }
            }
        }
    }
}

/// Built in the background; empty until it is ready.
#[derive(Clone, Default)]
pub struct IconIndex(Arc<OnceLock<IconMap>>);

impl IconIndex {
    pub fn build() -> Self {
        let index = IconIndex::default();
        let slot = index.0.clone();
        std::thread::spawn(move || {
            let mut map = IconMap::new();
            for dir in data_dirs() {
                scan(&dir.join("applications"), 4, &mut map);
            }
            let _ = slot.set(map);
        });
        index
    }

    pub fn ready(&self) -> bool {
        self.0.get().is_some()
    }

    /// Icon names worth trying for a process, best first.
    pub fn candidates(&self, name: &str, exe: &str) -> Vec<String> {
        let low = name.to_lowercase();
        let find = |key: &str| self.0.get()?.get(key).cloned();
        [find(&low), find(&basename(exe).to_lowercase()), Some(low)]
            .into_iter()
            .flatten()
            // Absolute paths are not worth a pixbuf load per row.
            .filter(|icon| !icon.is_empty() && !icon.starts_with('/'))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_desktop_file_is_known_by_program_class_and_name() {
        let text = "[Desktop Entry]\nIcon=fire\nExec=env A=1 /usr/lib/firefox/firefox %u\n\
                    StartupWMClass=Firefox-ESR\n[Desktop Action x]\nIcon=other\nExec=other\n";
        let (icon, keys) = parse_entry(text, "org.mozilla.Firefox").unwrap();
        assert_eq!(icon, "fire");
        let expected = ["firefox", "firefox-esr", "org.mozilla.firefox"];
        assert_eq!(keys, expected.map(String::from).into());
        assert!(parse_entry("[Desktop Entry]\nExec=x\n", "x").is_none());
    }
}
