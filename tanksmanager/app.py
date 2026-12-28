"""Application entry point."""

from __future__ import annotations

import sys

import gi
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk, Gio, GLib  # noqa: E402

from . import APP_ID, APP_NAME, __version__
from .backend import machine
from .backend.config import Config
from .backend.remote import Remote, RemoteError
from .ui.window import MainWindow


class TanksManager(Gtk.Application):
    def __init__(self, remote=False):
        flags = Gio.ApplicationFlags.HANDLES_COMMAND_LINE
        if remote:
            # a window of its own for another machine, next to this machine's
            flags |= Gio.ApplicationFlags.NON_UNIQUE
        super().__init__(application_id=APP_ID, flags=flags)
        self.cfg = Config(remote=remote)
        self.window = None
        self.add_main_option("tab", ord("t"), GLib.OptionFlags.NONE,
                             GLib.OptionArg.STRING, "Open a tab by name "
                             "(applications, processes, performance, "
                             "users, services)", "NAME")
        self.add_main_option("tank-mode", 0, GLib.OptionFlags.NONE,
                             GLib.OptionArg.NONE,
                             "Start with Tank Mode armed (this session only)",
                             None)
        self.add_main_option("version", ord("v"), GLib.OptionFlags.NONE,
                             GLib.OptionArg.NONE, "Show the version and exit", None)
        self.add_main_option("remote", 0, GLib.OptionFlags.NONE, GLib.OptionArg.STRING,
                             "Show another machine, through ssh HOST tanksmanager --serve",
                             "HOST")
        self.add_main_option("serve", 0, GLib.OptionFlags.NONE, GLib.OptionArg.NONE,
                             "Sample this machine for a window elsewhere: JSON lines on "
                             "stdout, requests on stdin", None)

    TAB_NAMES = ["applications", "processes", "performance",
                 "users", "services"]

    def do_command_line(self, command_line):
        options = command_line.get_options_dict().end().unpack()
        if options.get("version"):
            command_line.print_literal(f"{APP_NAME} {__version__}\n")
            return 0
        host = options.get("remote")
        if host and not machine.current.remote:
            try:
                machine.use(Remote(host))
            except RemoteError as exc:
                command_line.printerr_literal(f"{exc}\n")
                return 1
        if options.get("tank-mode"):
            # A session setting, so the flag is the only way to ask for it
            # up front; it is still never written back to the config file.
            self.cfg["tank_mode"] = True
            if self.window is not None:
                self.window.set_tank_mode(True)
        tab = options.get("tab")
        if tab:
            tab = tab.lower()
            if tab not in self.TAB_NAMES:
                command_line.printerr_literal(
                    f"Unknown tab {tab!r}; expected one of "
                    f"{', '.join(self.TAB_NAMES)}\n")
                return 1
            self.cfg["tab"] = self.TAB_NAMES.index(tab)
        self.activate()
        return 0

    def do_activate(self):
        if self.window is None:
            self.window = MainWindow(self, self.cfg)
        else:
            self.window.notebook.set_current_page(int(self.cfg["tab"]))
        self.window.present()

    def do_shutdown(self):
        if self.window is not None:
            self.window.sampler.stop()
            self.window.save_state()
        machine.current.close()
        Gtk.Application.do_shutdown(self)


def main(argv=None):
    argv = list(argv if argv is not None else sys.argv)
    if "--serve" in argv[1:]:
        from .backend.remote import serve  # no window, no display: a pipe's other end
        return serve()
    return TanksManager(remote=any(a == "--remote" or a.startswith("--remote=")
                                   for a in argv[1:])).run(argv)


if __name__ == "__main__":
    sys.exit(main())
