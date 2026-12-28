"""Main window: menu bar, tabs, status bar - the Windows XP/7 skeleton."""

from __future__ import annotations

import time

import gi
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk, Gdk, GLib, Pango  # noqa: E402

from .. import APP_ID, APP_NAME
from ..backend import machine
from ..backend.config import update_interval
from ..backend.units import bytes_h
from . import dialogs
from .applications import ApplicationsTab
from .performance import PerformanceTab
from .processes import ProcessTab, COLUMNS
from .services import ServicesTab
from .users import UsersTab

CSS = b"""
.tm-big { font-size: 160%; font-weight: bold; }
.tm-card-title { font-weight: bold; }
#core-label { font-size: 80%; }
statusbar label { padding: 0 2px; }
"""


class MainWindow(Gtk.ApplicationWindow):
    def __init__(self, application, cfg):
        title = (f"{APP_NAME} - {machine.current.name}" if machine.current.remote else APP_NAME)
        super().__init__(application=application, title=title)
        self.cfg = cfg
        self._last = None
        self._status_reset = 0
        self._fitted = False
        self._selection_queued = False
        self._wayland = Gdk.Display.get_default().__class__.__name__.startswith("Wayland")

        self.set_default_size(*(cfg["window"] or [760, 560]))
        if cfg["maximised"]:
            self.maximize()
        # The installed icon if the theme has it, the stock one otherwise, so
        # running straight from the source tree still gets a sensible icon.
        if Gtk.IconTheme.get_default().has_icon(APP_ID):
            self.set_icon_name(APP_ID)
        else:
            self.set_icon_name("utilities-system-monitor")

        provider = Gtk.CssProvider()
        provider.load_from_data(CSS)
        Gtk.StyleContext.add_provider_for_screen(
            Gdk.Screen.get_default(), provider,
            Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION)

        root = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=0)
        self.add(root)

        self.notebook = Gtk.Notebook()
        self.notebook.set_border_width(0)
        self.notebook.set_scrollable(True)

        self.tabs = {}
        self.apps_tab = ApplicationsTab(self)
        self.proc_tab = ProcessTab(self)
        self.perf_tab = PerformanceTab(self)
        self.users_tab = UsersTab(self)
        self.services_tab = ServicesTab(self)
        pages = [
            ("Applications", self.apps_tab),
            ("Processes", self.proc_tab),
            ("Performance", self.perf_tab),
            ("Users", self.users_tab),
            ("Services", self.services_tab),
        ]
        for title, widget in pages:
            self.notebook.append_page(widget, Gtk.Label(label=title))
        self.notebook.connect("switch-page", self._on_switch_page)

        root.pack_start(self._build_menu(), False, False, 0)
        root.pack_start(self.notebook, True, True, 0)
        root.pack_start(self._build_statusbar(), False, False, 0)

        self.proc_tab.connect("status-message", lambda _t, msg: self.set_status(msg))

        self.sampler = machine.current.sampler(self._deliver,
                                               update_interval(cfg["update_speed"]))
        self.proc_tab.sync_sampler()        # the tab was built before the worker
        self.sampler.start()

        self.connect("delete-event", self._on_delete)
        self.connect("key-press-event", self._on_key_press)
        self.connect("window-state-event", self._on_state)

        index = min(max(0, int(cfg["tab"])), len(pages) - 1)
        root.show_all()
        if machine.current.remote:
            # windows, users and services of this machine: not the one shown
            for local in (self.apps_tab, self.users_tab, self.services_tab):
                local.set_no_show_all(True)
                local.hide()
            if index not in (1, 2):
                index = 1
            machine.current.on_lost = lambda: GLib.idle_add(
                self.set_status, f"The connection to {machine.current.name} was lost")
        self._fit_content()
        self.show_all()
        self.notebook.set_current_page(index)
        self.perf_tab.apply_options()
        self._apply_always_on_top()

    def _fit_content(self):
        """Open at least large enough that nothing starts out clipped.

        Every tab scrolls, so the window's own size request says nothing
        about how much room the content would like - the Performance panes
        would happily open cut off at the right and the bottom. Asking the
        scrollers to pass their content's natural size up for one
        measurement gets the real figure. Only the Performance card on show
        is measured - sizing for the widest and tallest of all of them
        opens a window mostly made of empty space. It only ever grows the
        window, and never past the monitor's work area.

        The card is measured by hand rather than by propagation: a scroller
        passing its natural height up reports the height at the content's
        *minimum* width, where every wrapping line wraps and the read-outs
        stack one above the other - hundreds of pixels too tall.

        Done once before the window is shown, and once more when the first
        sample has filled in the text.
        """
        if self.cfg["maximised"]:
            return False
        stack = self.perf_tab.stack
        sidebar = self.perf_tab.sidebar
        pane = stack.get_visible_child()
        stack.set_homogeneous(False)
        sidebar.set_propagate_natural_width(True)
        sidebar.set_propagate_natural_height(True)
        if pane is not None:
            content = pane.get_child()
            _min, wide = content.get_preferred_width()
            _min, tall = content.get_preferred_height_for_width(wide)
            pane.set_min_content_width(wide)
            pane.set_min_content_height(tall)
        _minimum, natural = self.get_preferred_size()
        if pane is not None:
            pane.set_min_content_width(-1)
            pane.set_min_content_height(-1)
        sidebar.set_propagate_natural_width(False)
        sidebar.set_propagate_natural_height(False)
        stack.set_homogeneous(True)

        mapped = self.get_mapped()
        width, height = self.get_size() if mapped else self.get_default_size()
        width, height = max(width, natural.width), max(height, natural.height)
        display = Gdk.Display.get_default()
        monitor = display.get_primary_monitor() or display.get_monitor(0)
        if monitor is not None:
            area = monitor.get_workarea()
            width, height = min(width, area.width), min(height, area.height)
        if mapped:
            self.resize(width, height)
        else:
            self.set_default_size(width, height)
        return False

    # -- chrome -------------------------------------------------------------
    def _build_menu(self):
        bar = Gtk.MenuBar()

        def menu(label):
            item = Gtk.MenuItem(label=label, use_underline=True)
            sub = Gtk.Menu()
            item.set_submenu(sub)
            bar.append(item)
            return sub

        def add(parent, label, callback, accel=None):
            item = Gtk.MenuItem(label=label, use_underline=True)
            item.connect("activate", lambda *_: callback())
            parent.append(item)
            return item

        def add_check(parent, label, key, callback=None):
            item = Gtk.CheckMenuItem(label=label, use_underline=True)
            item.set_active(bool(self.cfg[key]))

            def toggled(widget):
                self.cfg[key] = widget.get_active()
                if callback:
                    callback(widget.get_active())
            item.connect("toggled", toggled)
            parent.append(item)
            return item

        file_menu = menu("_File")
        self.new_task_item = add(file_menu, "_New Task (Run...)", self.new_task)
        self.new_task_item.set_sensitive(not machine.current.remote)
        file_menu.append(Gtk.SeparatorMenuItem())
        add(file_menu, "_Export Process List...", self.export_processes)
        add(file_menu, "_Copy Process List", self.copy_processes)
        file_menu.append(Gtk.SeparatorMenuItem())
        add(file_menu, "E_xit", lambda: self.get_application().quit())

        options = menu("_Options")
        self.on_top_item = add_check(options, "_Always On Top", "always_on_top",
                                     lambda _v: self._apply_always_on_top())
        if self._wayland:
            self.on_top_item.set_sensitive(False)
            self.on_top_item.set_tooltip_text(
                "Wayland compositors decide stacking themselves. Use your "
                "window manager's own always-on-top binding.")
        add_check(options, "_Minimise On Use", "minimise_on_use")
        add_check(options, "_Confirm Before Ending A Process", "confirm_kill")
        options.append(Gtk.SeparatorMenuItem())
        self.tank_item = add_check(options, "Tan_k Mode", "tank_mode",
                                   lambda v: self.perf_tab.set_tank_mode(v))
        tank = self.tank_item
        tank.set_tooltip_text(
            "Click a graph in the Performance tab to put a round through it.")
        options.append(Gtk.SeparatorMenuItem())
        add_check(options, "_Classic Graph Colours (green on black)",
                  "classic_graphs", self._apply_classic)

        view = menu("_View")
        add(view, "_Refresh Now", self.refresh_now)

        speed_item = Gtk.MenuItem(label="_Update Speed", use_underline=True)
        speed_menu = Gtk.Menu()
        group = []
        speed_tips = {
            "ultra": "Ten samples a second, five times High. Reading every "
                     "process that often costs about half of one core, and "
                     "the graphs then cover under a minute.",
            "paused": "Nothing is sampled until you pick another speed or "
                      "press F5.",
        }
        for key, label in (("ultra", "_Ultra"), ("high", "_High"),
                           ("normal", "_Normal"), ("low", "_Low"),
                           ("paused", "_Paused")):
            item = Gtk.RadioMenuItem(label=label, use_underline=True,
                                     group=group[0] if group else None)
            group.append(item)
            if self.cfg["update_speed"] == key:
                item.set_active(True)
            if key in speed_tips:
                item.set_tooltip_text(speed_tips[key])
            item.connect("toggled", self._on_speed, key)
            speed_menu.append(item)
        speed_item.set_submenu(speed_menu)
        view.append(speed_item)

        view.append(Gtk.SeparatorMenuItem())
        add(view, "Select _Columns...", self.select_columns)
        add_check(view, "Show Processes From _All Users", "all_users",
                  lambda v: self.proc_tab.set_all_users(v))
        add_check(view, "_Tree View", "tree_view",
                  lambda v: self.proc_tab.tree_toggle.set_active(v))
        add_check(view, "Show _Kernel Threads", "kernel_threads",
                  lambda _v: self.proc_tab.refilter())
        view.append(Gtk.SeparatorMenuItem())

        history_item = Gtk.MenuItem(label="CPU _History", use_underline=True)
        history_menu = Gtk.Menu()
        history_group = []
        for per_cpu, label in ((False, "One Graph, _All CPUs"),
                               (True, "One Graph _Per CPU")):
            item = Gtk.RadioMenuItem(label=label, use_underline=True,
                                     group=history_group[0] if history_group else None)
            history_group.append(item)
            if bool(self.cfg["one_graph_per_cpu"]) == per_cpu:
                item.set_active(True)
            item.connect("toggled", self._on_cpu_history, per_cpu)
            history_menu.append(item)
        history_item.set_submenu(history_menu)
        view.append(history_item)

        add_check(view, "Show _Kernel Times", "show_kernel_times",
                  lambda v: self.perf_tab.set_kernel_times(v))
        add_check(view, "CPU Column Counts _Each Core Separately",
                  "cpu_per_core_scale", lambda _v: self._on_cpu_scale())

        help_menu = menu("_Help")
        add(help_menu, "_About Tanks Manager", lambda: dialogs.show_about(self))
        return bar

    def _on_cpu_scale(self):
        self.proc_tab.refilter()
        self.apps_tab.update()
        self.queue_selection_status()

    def _build_statusbar(self):
        bar = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=0)
        bar.get_style_context().add_class("statusbar")
        bar.set_border_width(4)
        self.status_left = Gtk.Label(label="Starting...", xalign=0.0)
        self.status_left.set_ellipsize(Pango.EllipsizeMode.END)
        self.status_procs = Gtk.Label(label="", xalign=0.0)
        self.status_cpu = Gtk.Label(label="", xalign=0.0)
        self.status_mem = Gtk.Label(label="", xalign=0.0)
        bar.pack_start(self.status_left, True, True, 4)

        # Only there while more than one row is selected.
        self.status_selection = Gtk.Label(label="", xalign=0.0)
        self.status_selection.set_tooltip_text(
            "Combined usage of the selected rows. Memory that processes "
            "share is counted in each of them.")
        self.selection_box = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL)
        self.selection_box.pack_start(
            Gtk.Separator(orientation=Gtk.Orientation.VERTICAL), False, False, 6)
        self.selection_box.pack_start(self.status_selection, False, False, 4)
        self.selection_box.show_all()
        self.selection_box.hide()
        self.selection_box.set_no_show_all(True)
        bar.pack_start(self.selection_box, False, False, 0)
        for widget in (self.status_procs, self.status_cpu, self.status_mem):
            bar.pack_start(Gtk.Separator(orientation=Gtk.Orientation.VERTICAL),
                           False, False, 6)
            bar.pack_start(widget, False, False, 4)
        return bar

    def queue_selection_status(self):
        """Selecting a range, or a refresh that drops rows, emits a burst of
        changes; they are answered once, after the last of them."""
        if not self._selection_queued:
            self._selection_queued = True
            GLib.idle_add(self._update_selection_status)

    def _update_selection_status(self):
        self._selection_queued = False
        page = self.notebook.get_nth_page(self.notebook.get_current_page())
        count = 0
        if page is self.proc_tab or page is self.apps_tab:
            count, cpu, rss = page.selection_usage()
        if count > 1:
            noun = "processes" if page is self.proc_tab else "windows"
            self.status_selection.set_text(
                f"{count} {noun} selected:  CPU {cpu:.1f}%  ·  RAM {bytes_h(rss)}")
        self.selection_box.set_visible(count > 1)
        return False

    # -- sampling -----------------------------------------------------------
    def _deliver(self, snapshot):
        GLib.idle_add(self._on_snapshot, snapshot, priority=GLib.PRIORITY_DEFAULT_IDLE)

    def _on_snapshot(self, snapshot):
        self._last = snapshot
        s = snapshot.system
        self.status_procs.set_text(f"Processes: {s.nprocs}")
        self.status_cpu.set_text(f"CPU Usage: {s.cpu_total:.0f}%")
        used = (s.mem.total - s.mem.available) / s.mem.total * 100 if s.mem.total else 0
        self.status_mem.set_text(f"Physical Memory: {used:.0f}%")
        if self._status_reset and GLib.get_monotonic_time() > self._status_reset:
            self._status_reset = 0
            self.status_left.set_text(self._idle_status())
        elif not self._status_reset:
            self.status_left.set_text(self._idle_status())
        self._refresh_current_tab()
        if not self._fitted:
            # The readouts are empty until the first sample fills them, and
            # a CPU model string is a good deal wider than nothing.
            self._fitted = True
            GLib.idle_add(self._fit_content)
        return False

    def _idle_status(self):
        if self.cfg["update_speed"] == "paused":
            return "Paused - press F5 to refresh once."
        s = self._last.system if self._last else None
        if s is None:
            return ""
        return (f"Up {int(s.uptime // 86400)}d "
                f"{int(s.uptime % 86400 // 3600)}h   ·   "
                f"{bytes_h(s.mem.total - s.mem.available)} of "
                f"{bytes_h(s.mem.total)} in use   ·   "
                f"load {s.load_avg[0]:.2f}")

    def _refresh_current_tab(self):
        if self._last is None:
            return
        page = self.notebook.get_nth_page(self.notebook.get_current_page())
        if page is self.proc_tab:
            self.proc_tab.update(self._last.procs)
        elif page is self.perf_tab:
            self.perf_tab.update(self._last.system)
        elif page is self.users_tab:
            self.users_tab.update(self._last)
        elif page is self.services_tab:
            self.services_tab.update(self._last)
        elif page is self.apps_tab:
            self.apps_tab.update(self._last)
        # The performance graphs must not lose history while another tab is
        # in front, so they are always fed.
        if page is not self.perf_tab:
            self.perf_tab.update(self._last.system)
        self.queue_selection_status()

    def _on_switch_page(self, _notebook, _page, index):
        self.cfg["tab"] = index
        self.queue_selection_status()
        GLib.idle_add(self._refresh_current_tab)

    def _on_speed(self, item, key):
        if not item.get_active():
            return
        self.cfg["update_speed"] = key
        self.sampler.set_interval(update_interval(key))
        self.sampler.set_paused(key == "paused")
        self.status_left.set_text(self._idle_status())

    def _on_cpu_history(self, item, per_cpu):
        if not item.get_active():
            return
        self.cfg["one_graph_per_cpu"] = per_cpu
        self.perf_tab.set_one_graph_per_cpu(per_cpu)

    def refresh_now(self):
        self.sampler.refresh_now()

    # -- options ------------------------------------------------------------
    def _apply_classic(self, classic):
        self.perf_tab.set_classic(classic)

    def _apply_always_on_top(self):
        if not self._wayland:
            self.set_keep_above(bool(self.cfg["always_on_top"]))

    def select_columns(self):
        dialog = dialogs.ColumnsDialog(
            self, [(c[0], c[1]) for c in COLUMNS], self.proc_tab.visible_columns())
        chosen = dialog.run_and_get()
        if chosen is not None:
            self.proc_tab.apply_visible_columns(chosen)
            self.cfg["columns"] = chosen

    # -- cross-tab actions --------------------------------------------------
    def new_task(self):
        if machine.current.remote:          # Ctrl+N gets here past the menu
            self.set_status("New Task only works for this computer.")
            return
        dialog = dialogs.RunDialog(self)
        result = dialog.run_and_get()
        if result is None:
            return
        command, as_shell = result
        errors = machine.current.actions.run_new_task(command, as_shell)
        self.set_status(errors[0] if errors else f"Started {command}.")

    def set_tank_mode(self, enabled):
        """Used by --tank-mode, including on an already-running instance."""
        self.tank_item.set_active(bool(enabled))

    def export_processes(self):
        """Save the process list as CSV - the same rows, columns and order
        that are on screen, which is what somebody attaching it to a bug
        report actually wants."""
        chooser = Gtk.FileChooserDialog(
            title="Export Process List", transient_for=self,
            action=Gtk.FileChooserAction.SAVE)
        chooser.add_buttons("_Cancel", Gtk.ResponseType.CANCEL,
                            "_Save", Gtk.ResponseType.ACCEPT)
        chooser.set_do_overwrite_confirmation(True)
        chooser.set_current_name(
            time.strftime("processes-%Y%m%d-%H%M%S.csv"))
        csv_filter = Gtk.FileFilter()
        csv_filter.set_name("Comma separated values")
        csv_filter.add_pattern("*.csv")
        chooser.add_filter(csv_filter)
        try:
            if chooser.run() != Gtk.ResponseType.ACCEPT:
                return
            path = chooser.get_filename()
        finally:
            chooser.destroy()
        if not path:
            return
        try:
            count = self.proc_tab.export_csv(path)
        except OSError as exc:
            dialogs.show_error(self, "Could not write the file.", str(exc))
            return
        self.set_status(f"Exported {count} processes to {path}.")

    def copy_processes(self):
        count = self.proc_tab.copy_rows(selection_only=False)
        self.set_status(f"Copied {count} processes to the clipboard."
                        if count else "There is nothing to copy.")

    def go_to_process(self, pid):
        self.notebook.set_current_page(1)
        self.proc_tab.set_all_users(True)
        self.proc_tab.search.set_text("")
        self.proc_tab.refilter()
        self.proc_tab.focus_pid(pid)
        self.set_status(f"Selected PID {pid}.")

    def filter_processes(self, text):
        self.notebook.set_current_page(1)
        self.proc_tab.set_all_users(True)
        self.proc_tab.search.set_text(text)

    def set_status(self, message):
        self.status_left.set_text(message)
        self._status_reset = GLib.get_monotonic_time() + 6_000_000

    # -- lifecycle ----------------------------------------------------------
    def _on_key_press(self, _widget, event):
        ctrl = event.state & Gdk.ModifierType.CONTROL_MASK
        if event.keyval == Gdk.KEY_F5:
            self.refresh_now()
            return True
        if ctrl and event.keyval in (Gdk.KEY_f, Gdk.KEY_F):
            self.notebook.set_current_page(1)
            self.proc_tab.focus_search()
            return True
        if ctrl and event.keyval in (Gdk.KEY_n, Gdk.KEY_N):
            self.new_task()
            return True
        if ctrl and event.keyval in (Gdk.KEY_q, Gdk.KEY_Q, Gdk.KEY_w, Gdk.KEY_W):
            self.get_application().quit()
            return True
        if event.keyval == Gdk.KEY_Escape:
            page = self.notebook.get_nth_page(self.notebook.get_current_page())
            if page is self.proc_tab and self.proc_tab.search.get_text():
                self.proc_tab.search.set_text("")
                return True
        return False

    def _on_state(self, _widget, event):
        self.cfg["maximised"] = bool(
            event.new_window_state & Gdk.WindowState.MAXIMIZED)
        return False

    def _on_delete(self, *_args):
        self.save_state()
        return False

    def save_state(self):
        if not self.cfg["maximised"]:
            self.cfg["window"] = list(self.get_size())
        self.proc_tab.save_state()
        self.perf_tab.save_state()
        self.cfg.save()
