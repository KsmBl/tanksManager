"""Persisted settings (~/.config/tanksmanager/config.json)."""

from __future__ import annotations

import json
import os

CONFIG_DIR = os.path.join(
    os.environ.get("XDG_CONFIG_HOME") or os.path.expanduser("~/.config"),
    "tanksmanager",
)
CONFIG_FILE = os.path.join(CONFIG_DIR, "config.json")

DEFAULTS = {
    "update_speed": "normal",          # ultra | high | normal | low | paused
    "tab": 1,                          # tab index restored on start
    "always_on_top": False,
    "minimise_on_use": False,
    "classic_graphs": True,            # XP green-on-black; off = follow the theme
    "single_click": False,             # follow Thunar's single-click activation
    "tree_view": False,
    "all_users": True,
    "kernel_threads": False,           # kworker/ksoftirqd and friends
    "cpu_per_core_scale": False,       # show CPU as sum over cores (htop style)
    "one_graph_per_cpu": True,     # View > CPU History > One Graph Per CPU
    "show_kernel_times": True,     # red kernel time under green user time
    "confirm_kill": True,
    "tank_mode": False,            # Options > Tank Mode; see SESSION_ONLY
    "window": [760, 560],
    "maximised": False,
    "columns": None,                   # list of visible process column ids
    "sort": ["cpu", "desc"],
    "perf_card": "cpu",            # which Performance card is selected
    "perf_sidebar": 250,           # width of the Performance card strip
}

# Settings that live for the session and no longer. They are ordinary keys
# while the app is running, so the menu toggles and the widgets read them the
# usual way, but they are neither written to disk nor read back from it.
#
# Tank Mode is one: it is a gimmick you turn on when you want it, not a
# preference, and finding the charts already on fire a week later is not what
# anybody meant by it.
SESSION_ONLY = {"tank_mode"}


def _acceptable(default, value) -> bool:
    """Does a value read back from disk have the shape the app expects?

    A hand-edited or truncated config used to reach the widgets unchecked, so
    a `"window": "wide"` turned into a crash somewhere in window construction
    rather than into a shrug.  Anything that does not match the default's type
    is dropped and the default stands.
    """
    if default is None:
        return True                     # "columns": null means "use the defaults"
    if isinstance(default, bool):
        return isinstance(value, bool)
    if isinstance(default, (int, float)):
        return isinstance(value, (int, float)) and not isinstance(value, bool)
    if isinstance(default, str):
        return isinstance(value, str)
    if isinstance(default, list):
        return isinstance(value, list)
    return isinstance(value, type(default))


class Config(dict):
    def __init__(self, remote=False):
        """A window showing another machine keeps its settings in a file of
        its own, so closing it leaves this machine's window as it was. Until
        that file exists it starts out looking like this machine's."""
        super().__init__(DEFAULTS)
        self.path = CONFIG_FILE
        self.load()
        if remote:
            self.path = os.path.join(CONFIG_DIR, "remote.json")
            self.load()

    def load(self):
        try:
            with open(self.path, "r", encoding="utf-8") as fh:
                data = json.load(fh)
        except (OSError, ValueError):
            return
        if not isinstance(data, dict):
            return
        for key, value in data.items():
            if key in SESSION_ONLY:
                continue                    # always starts at its default
            if key in DEFAULTS and _acceptable(DEFAULTS[key], value):
                self[key] = value

    def save(self):
        try:
            os.makedirs(CONFIG_DIR, exist_ok=True)
            tmp = self.path + ".tmp"
            keep = {k: v for k, v in self.items() if k not in SESSION_ONLY}
            with open(tmp, "w", encoding="utf-8") as fh:
                json.dump(keep, fh, indent=2, sort_keys=True)
            os.replace(tmp, self.path)
        except OSError:
            pass


UPDATE_SPEEDS = {
    "ultra": 0.1,                  # five times High
    "high": 0.5,
    "normal": 1.0,
    "low": 4.0,
    "paused": 3600.0,
}


def update_interval(key) -> float:
    """Seconds between samples, tolerating a name that is not one of ours."""
    return UPDATE_SPEEDS.get(key, UPDATE_SPEEDS["normal"])
