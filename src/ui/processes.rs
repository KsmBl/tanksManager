//! The Processes tab: the heart of the application.
//!
//! Layout follows the Windows 7 original - a table filling the window, a
//! 'Show processes from all users' toggle bottom-left and 'End Process'
//! bottom-right - with the things that tool always lacked bolted on: a live
//! filter, a process tree, per-process I/O, signals and affinity.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use gtk::glib::clone;
use gtk::prelude::*;
use gtk::{gdk, gio, glib};

use super::context::{footer, in_background, plural, Ctx};
use super::dialogs;
use super::table::{connect_secondary_click, view_column, Cell, Format};
use crate::backend::actions::{self, Errors};
use crate::backend::machine::Machine;
use crate::backend::model::ProcInfo;
use crate::backend::procs;
use crate::backend::units::{bytes_h, cpu_percent, cpu_time, kib, nice_label, rate, wallclock};
use crate::backend::usage::{total, Procs};
use crate::backend::util::title_case;

/// Model column i holds COLUMNS[i], and one more holds the icon.
pub struct Spec {
    pub id: &'static str,
    pub title: &'static str,
    /// The bool is whether CPU is counted per core.
    cell: fn(&ProcInfo, bool) -> Cell,
    format: Format,
    right: bool,
    default: bool,
    width: i32,
}

const fn spec(
    id: &'static str,
    title: &'static str,
    width: i32,
    default: bool,
    right: bool,
    format: Format,
    cell: fn(&ProcInfo, bool) -> Cell,
) -> Spec {
    Spec {
        id,
        title,
        cell,
        format,
        right,
        default,
        width,
    }
}

const INT: Format = Format::Int(int);
const BYTES: Format = Format::Size(bytes_h);
const RATE: Format = Format::Real(rate);

fn int(v: i32) -> String {
    v.to_string()
}

fn text(value: &str) -> Cell {
    Cell::Text(value.into())
}

fn gpu_text(v: f64) -> String {
    if v < 0.05 {
        String::new()
    } else {
        format!("{v:.1}")
    }
}

fn status_label(raw: &str) -> String {
    match raw {
        "disk-sleep" => "Uninterruptible".into(),
        "stopped" => "Suspended".into(),
        "tracing-stop" => "Traced".into(),
        other => title_case(other),
    }
}

fn command(p: &ProcInfo) -> &str {
    if p.cmdline.is_empty() {
        &p.name
    } else {
        &p.cmdline
    }
}

const NAME: usize = 0;
const PID: usize = 1;
#[rustfmt::skip]
pub static COLUMNS: [Spec; 19] = [
    spec("name",    "Image Name",   240, true,  false, Format::Plain, |p, _| text(&p.name)),
    spec("pid",     "PID",           64, true,  true,  INT,           |p, _| Cell::Int(p.pid)),
    spec("user",    "User Name",    110, true,  false, Format::Plain, |p, _| text(&p.username)),
    spec("cpu",     "CPU",           68, true,  true,  Format::Real(cpu_percent),
         |p, per_core| Cell::Real(if per_core { p.cpu_raw } else { p.cpu })),
    spec("mem",     "Memory",        96, true,  true,  Format::Size(kib), |p, _| Cell::Size(p.rss)),
    spec("status",  "Status",        96, true,  false, Format::Named(status_label), |p, _| text(&p.status)),
    spec("cputime", "CPU Time",      84, false, true,  Format::Real(cpu_time), |p, _| Cell::Real(p.cpu_time)),
    spec("vms",     "Virtual Size",  96, false, true,  BYTES,         |p, _| Cell::Size(p.vms)),
    spec("shared",  "Shared",        90, false, true,  BYTES,         |p, _| Cell::Size(p.shared)),
    spec("threads", "Threads",       70, false, true,  INT,           |p, _| Cell::Int(p.threads)),
    spec("nice",    "Priority",     110, false, false, Format::Int(nice_label), |p, _| Cell::Int(p.nice)),
    spec("read",    "Disk Read",     92, false, true,  RATE,          |p, _| Cell::Real(p.read_bps)),
    spec("write",   "Disk Write",    92, false, true,  RATE,          |p, _| Cell::Real(p.write_bps)),
    spec("start",   "Started",      110, false, false, Format::Real(wallclock), |p, _| Cell::Real(p.create_time)),
    spec("tty",     "Terminal",      90, false, false, Format::Plain, |p, _| text(&p.terminal)),
    spec("ppid",    "Parent PID",    80, false, true,  INT,           |p, _| Cell::Int(p.ppid)),
    spec("gpu",     "GPU",           56, false, true,  Format::Real(gpu_text), |p, _| Cell::Real(p.gpu)),
    spec("unit",    "Unit",         190, false, false, Format::Plain, |p, _| text(&p.unit)),
    spec("cmd",     "Command Line", 400, false, false, Format::Plain, |p, _| text(command(p))),
];
const ICON: usize = COLUMNS.len();

fn default_columns() -> Vec<String> {
    let shown = COLUMNS.iter().filter(|c| c.default);
    shown.map(|c| c.id.to_string()).collect()
}

/// A process and everything above it. The limit is for a list that was read
/// while it changed, which can hold a cycle.
fn ancestry(procs: &Procs, pid: i32) -> impl Iterator<Item = &ProcInfo> {
    std::iter::successors(procs.get(&pid), |p| {
        procs.get(&p.ppid).filter(|parent| parent.pid != p.pid)
    })
    .take(64)
}

/// Anything descended from kthreadd (PID 2) has no user-space address space
/// and only ever added noise to the list.
fn is_kernel_thread(procs: &Procs, pid: i32) -> bool {
    ancestry(procs, pid).any(|p| p.pid == 2 || p.ppid == 2)
}

struct Filter {
    needle: String,
    all_users: bool,
    kernel_threads: bool,
    tree: bool,
}

/// The pids that should be on screen.
fn wanted(procs: &Procs, filter: &Filter) -> HashSet<i32> {
    let needle = &filter.needle;
    let matches = |p: &ProcInfo| {
        needle.is_empty()
            || [&p.name, &p.username, &p.cmdline, &p.unit]
                .iter()
                .any(|field| field.to_lowercase().contains(needle))
            || *needle == p.pid.to_string()
    };
    let mut out: HashSet<i32> = procs
        .values()
        .filter(|p| filter.all_users || p.is_own)
        .filter(|p| matches(p))
        .filter(|p| filter.kernel_threads || !is_kernel_thread(procs, p.pid))
        .map(|p| p.pid)
        .collect();
    if filter.tree && !needle.is_empty() {
        // Keep the ancestors of every match, otherwise the filter would hide
        // the matches along with their parents.
        for pid in out.clone() {
            out.extend(ancestry(procs, pid).map(|p| p.pid));
        }
    }
    out
}

fn csv_line(cells: &[String]) -> String {
    let quoted: Vec<String> = cells
        .iter()
        .map(|cell| {
            if cell.contains([',', '"', '\n', '\r']) {
                format!("\"{}\"", cell.replace('"', "\"\""))
            } else {
                cell.clone()
            }
        })
        .collect();
    quoted.join(",") + "\r\n"
}

/// Reveal a file through org.freedesktop.FileManager1, the desktop-wide "show
/// item in folder" call: whichever file manager the user has is asked to open
/// the folder with the file selected.
fn show_in_file_manager(path: &str) -> Result<(), glib::Error> {
    let uri = glib::filename_to_uri(path, None)?;
    let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE)?;
    bus.call_sync(
        Some("org.freedesktop.FileManager1"),
        "/org/freedesktop/FileManager1",
        "org.freedesktop.FileManager1",
        "ShowItems",
        Some(&(vec![uri.to_string()], "").to_variant()),
        None,
        gio::DBusCallFlags::NONE,
        5000,
        gio::Cancellable::NONE,
    )?;
    Ok(())
}

fn open_location(pid: i32) -> Errors {
    let exe = match procs::exe(pid) {
        Ok(exe) => exe,
        Err(e) => return vec![format!("PID {pid}: {e}")],
    };
    if show_in_file_manager(&exe).is_ok() {
        return Vec::new();
    }
    // Nobody provides that on the bus: open the folder with whatever handles
    // directories.
    let folder = exe.rsplit_once('/').map_or("/", |(dir, _)| dir);
    match actions::spawn_detached("xdg-open", &[folder.to_string()]) {
        Ok(()) => Vec::new(),
        Err(_) => vec!["No file manager found.".into()],
    }
}

struct Shown {
    iter: gtk::TreeIter,
    cells: Vec<Cell>,
    /// The pid it is filed under, None at the top level.
    parent: Option<i32>,
}

#[derive(Default)]
struct State {
    procs: Procs,
    rows: HashMap<i32, Shown>,
    pending_focus: Option<i32>,
}

pub struct ProcessTab {
    pub root: gtk::Box,
    pub search: gtk::SearchEntry,
    pub tree_toggle: gtk::ToggleButton,
    pub all_users: gtk::CheckButton,
    ctx: Rc<Ctx>,
    store: gtk::TreeStore,
    view: gtk::TreeView,
    columns: Vec<gtk::TreeViewColumn>,
    state: RefCell<State>,
    /// Kept apart from the state: expanding a row reports back while that is
    /// still borrowed.
    collapsed: RefCell<HashSet<i32>>,
}

impl ProcessTab {
    pub fn new(ctx: &Rc<Ctx>) -> Rc<Self> {
        let (tree, all, visible, (sort, descending)) = {
            let cfg = ctx.cfg();
            (
                cfg.tree_view,
                cfg.all_users,
                cfg.columns.clone(),
                cfg.sort.clone(),
            )
        };
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        bar.set_border_width(6);
        let search = gtk::SearchEntry::new();
        search.set_placeholder_text(Some("Filter by name, user, PID, unit or command line"));
        search.set_width_chars(28);
        bar.pack_start(&search, true, true, 0);
        let tree_toggle = gtk::ToggleButton::new();
        tree_toggle.set_image(Some(&gtk::Image::from_icon_name(
            Some("view-list-tree-symbolic"),
            gtk::IconSize::Button,
        )));
        tree_toggle.set_tooltip_text(Some("Group processes under their parent"));
        tree_toggle.set_active(tree);
        bar.pack_start(&tree_toggle, false, false, 0);

        let mut kinds: Vec<glib::Type> = COLUMNS.iter().map(|c| c.format.kind()).collect();
        kinds.push(glib::Type::STRING);
        let store = gtk::TreeStore::new(&kinds);
        let view = gtk::TreeView::with_model(&store);
        view.set_enable_search(false);
        view.set_rubber_banding(true);
        view.selection().set_mode(gtk::SelectionMode::Multiple);
        view.set_show_expanders(tree);
        let columns: Vec<gtk::TreeViewColumn> = (0..)
            .zip(&COLUMNS)
            .map(|(i, c)| {
                let icon = (i == NAME as u32).then_some(ICON as u32);
                let column = view_column(c.title, c.format, i, c.width, c.right, icon);
                column.set_reorderable(true);
                view.append_column(&column);
                column
            })
            .collect();
        view.set_fixed_height_mode(true);
        let sorted = COLUMNS.iter().position(|c| c.id == sort).unwrap_or(3);
        store.set_sort_column_id(
            gtk::SortColumn::Index(sorted as u32),
            if descending {
                gtk::SortType::Descending
            } else {
                gtk::SortType::Ascending
            },
        );
        let scroller = gtk::ScrolledWindow::builder()
            .shadow_type(gtk::ShadowType::In)
            .border_width(6)
            .margin_top(0)
            .build();
        scroller.add(&view);

        let bottom = footer();
        let all_users = gtk::CheckButton::with_label("Show processes from all users");
        all_users.set_active(all);
        bottom.pack_start(&all_users, false, false, 0);
        let end = gtk::Button::with_mnemonic("_End Process");
        bottom.pack_end(&end, false, false, 0);
        let details = gtk::Button::with_mnemonic("_Properties");
        bottom.pack_end(&details, false, false, 0);

        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.pack_start(&bar, false, false, 0);
        root.pack_start(&scroller, true, true, 0);
        root.pack_start(&bottom, false, false, 0);
        let tab = Rc::new(ProcessTab {
            root,
            search,
            tree_toggle,
            all_users,
            ctx: ctx.clone(),
            store,
            view,
            columns,
            state: RefCell::default(),
            collapsed: RefCell::default(),
        });
        tab.show_columns(&visible.unwrap_or_else(default_columns));
        end.connect_clicked(clone!(@weak tab => move |_| tab.end_task()));
        details.connect_clicked(clone!(@weak tab => move |_| tab.show_properties()));
        tab.connect();
        tab
    }

    fn connect(self: &Rc<Self>) {
        let tab = self;
        tab.search
            .connect_search_changed(clone!(@weak tab => move |_| tab.refresh()));
        tab.search.connect_stop_search(|entry| entry.set_text(""));
        tab.tree_toggle
            .connect_toggled(clone!(@weak tab => move |button| {
                tab.ctx.cfg_mut().tree_view = button.is_active();
                tab.view.set_show_expanders(button.is_active());
                tab.rebuild();
            }));
        tab.all_users
            .connect_toggled(clone!(@weak tab => move |button| {
                tab.ctx.cfg_mut().all_users = button.is_active();
                tab.refresh();
            }));

        let view = &tab.view;
        view.selection()
            .connect_changed(clone!(@weak tab => move |_| tab.ctx.queue_selection_status()));
        connect_secondary_click(
            view,
            clone!(@weak tab => move |event| tab.popup(Some(event))),
        );
        view.connect_popup_menu(clone!(@weak tab => @default-return false, move |_| {
            tab.popup(None);
            true
        }));
        view.connect_row_activated(clone!(@weak tab => move |_, _, _| tab.show_properties()));
        view.connect_key_press_event(
            clone!(@weak tab => @default-return glib::Propagation::Proceed, move |_, event| {
                if matches!(event.keyval(), gdk::keys::constants::Delete
                                          | gdk::keys::constants::KP_Delete) {
                    tab.end_task();
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            }),
        );
        view.connect_row_expanded(clone!(@weak tab => move |_, iter, _| {
            let pid = tab.pid_at(iter);
            tab.collapsed.borrow_mut().remove(&pid);
        }));
        view.connect_row_collapsed(clone!(@weak tab => move |_, iter, _| {
            let pid = tab.pid_at(iter);
            tab.collapsed.borrow_mut().insert(pid);
        }));
    }

    pub fn save_state(&self) {
        let sort = self.store.sort_column_id();
        let columns = self.visible_columns();
        let mut cfg = self.ctx.cfg_mut();
        cfg.columns = Some(columns);
        if let Some((gtk::SortColumn::Index(i), order)) = sort {
            if let Some(column) = COLUMNS.get(i as usize) {
                cfg.sort = (column.id.into(), order == gtk::SortType::Descending);
            }
        }
    }

    // -- options -------------------------------------------------------------

    pub fn show_columns(&self, visible: &[String]) {
        for (column, spec) in self.columns.iter().zip(&COLUMNS) {
            column.set_visible(spec.id == "name" || visible.iter().any(|v| v == spec.id));
        }
        self.sync_sampler();
    }

    /// Tell the worker whether anybody is looking at the GPU column: it needs
    /// a walk of every /proc/*/fdinfo, which is not worth paying for while it
    /// is hidden.
    pub fn sync_sampler(&self) {
        let on = self.visible_columns().iter().any(|id| id == "gpu");
        if let Some(window) = self.ctx.window() {
            window.feed.set_gpu_per_process(on);
        }
    }

    pub fn visible_columns(&self) -> Vec<String> {
        self.columns
            .iter()
            .zip(&COLUMNS)
            .filter(|(column, _)| column.is_visible())
            .map(|(_, spec)| spec.id.to_string())
            .collect()
    }

    // -- data ----------------------------------------------------------------

    pub fn update(&self, procs: &[ProcInfo]) {
        self.state.borrow_mut().procs = procs.iter().map(|p| (p.pid, p.clone())).collect();
        self.refresh();
    }

    fn rebuild(&self) {
        let selected = self.selected_pids();
        self.state.borrow_mut().rows.clear();
        self.store.clear();
        self.refresh();
        self.select_pids(&selected);
    }

    fn row_cells(&self, p: &ProcInfo, per_core: bool) -> Vec<Cell> {
        let mut cells: Vec<Cell> = COLUMNS.iter().map(|c| (c.cell)(p, per_core)).collect();
        cells.push(Cell::Text(self.ctx.icon_for(&p.name, &p.exe)));
        cells
    }

    /// Bring the table in line with the last snapshot and the options.
    pub fn refresh(&self) {
        let (kernel_threads, per_core) = {
            let cfg = self.ctx.cfg();
            (cfg.kernel_threads, cfg.cpu_per_core_scale)
        };
        let tree = self.tree_toggle.is_active();
        let filter = Filter {
            needle: self.search.text().trim().to_lowercase(),
            all_users: self.all_users.is_active(),
            kernel_threads,
            tree,
        };
        let mut guard = self.state.borrow_mut();
        let State { procs, rows, .. } = &mut *guard;
        let wanted = wanted(procs, &filter);
        // Where a process belongs: under its parent, if that is shown.
        let home = |pid: i32| {
            let ppid = procs.get(&pid)?.ppid;
            (tree && ppid != pid && wanted.contains(&ppid)).then_some(ppid)
        };

        // Rows that went away, or belong elsewhere now.
        let stale: Vec<i32> = rows
            .iter()
            .filter(|(pid, row)| !wanted.contains(pid) || row.parent != home(**pid))
            .map(|(pid, _)| *pid)
            .collect();
        for pid in stale {
            self.remove(rows, pid);
        }

        // The rows that stayed.
        for (pid, row) in rows.iter_mut() {
            let cells = self.row_cells(&procs[pid], per_core);
            for (i, cell) in (0..).zip(&cells) {
                if row.cells[i as usize] != *cell {
                    self.store.set_value(&row.iter, i, &cell.value());
                }
            }
            row.cells = cells;
        }

        // New ones, parents first.
        let mut new: Vec<i32> = wanted
            .iter()
            .copied()
            .filter(|pid| !rows.contains_key(pid))
            .collect();
        if tree {
            new.sort_by_cached_key(|&pid| (ancestry(procs, pid).count(), pid));
        }
        for pid in new {
            let cells = self.row_cells(&procs[&pid], per_core);
            let parent = home(pid);
            let above = parent.and_then(|ppid| rows.get(&ppid)).map(|r| &r.iter);
            let values: Vec<glib::Value> = cells.iter().map(Cell::value).collect();
            let columns: Vec<(u32, &dyn ToValue)> = (0..)
                .zip(values.iter().map(|v| v as &dyn ToValue))
                .collect();
            let iter = self.store.insert_with_values(above, None, &columns);
            if let Some(ppid) = parent {
                let open = !self.collapsed.borrow().contains(&ppid);
                if let Some(path) = self.store.path(&iter).filter(|_| open) {
                    self.view.expand_to_path(&path);
                }
            }
            rows.insert(
                pid,
                Shown {
                    iter,
                    cells,
                    parent,
                },
            );
        }
        let focus = guard.pending_focus.take();
        drop(guard);
        if let Some(pid) = focus {
            self.select_pids(&[pid]);
        }
    }

    /// GtkTreeStore drops the whole subtree with the parent, so the children
    /// have to be forgotten at the same moment: their iterators would be left
    /// dangling. The ones still wanted are inserted again.
    fn remove(&self, rows: &mut HashMap<i32, Shown>, pid: i32) {
        let Some(row) = rows.remove(&pid) else {
            return; // it went with its parent
        };
        let mut stack = vec![row.iter];
        while let Some(parent) = stack.pop() {
            let mut next = self.store.iter_children(Some(&parent));
            while let Some(child) = next {
                rows.remove(&self.pid_at(&child));
                stack.push(child);
                next = self.store.iter_next(&child).then_some(child);
            }
        }
        self.store.remove(&row.iter);
    }

    // -- selection -----------------------------------------------------------

    fn pid_at(&self, iter: &gtk::TreeIter) -> i32 {
        self.store.value(iter, PID as i32).get().unwrap_or(0)
    }

    pub fn selected_pids(&self) -> Vec<i32> {
        let (paths, _) = self.view.selection().selected_rows();
        let iters = paths.iter().filter_map(|path| self.store.iter(path));
        iters.map(|iter| self.pid_at(&iter)).collect()
    }

    fn selected_procs(&self) -> Vec<ProcInfo> {
        let state = self.state.borrow();
        let pids = self.selected_pids();
        pids.iter()
            .filter_map(|pid| state.procs.get(pid).cloned())
            .collect()
    }

    /// (processes selected, CPU, memory) for the status bar.
    pub fn selection_usage(&self) -> (usize, f64, u64) {
        let pids: HashSet<i32> = self.selected_procs().iter().map(|p| p.pid).collect();
        let per_core = self.ctx.cfg().cpu_per_core_scale;
        let (cpu, rss) = total(&self.state.borrow().procs, &pids, per_core);
        (pids.len(), cpu, rss)
    }

    pub fn shown_pids(&self) -> Vec<i32> {
        self.state.borrow().rows.keys().copied().collect()
    }

    pub fn select_pids(&self, pids: &[i32]) {
        if pids.is_empty() {
            return;
        }
        let paths: Vec<gtk::TreePath> = {
            let state = self.state.borrow();
            pids.iter()
                .filter_map(|pid| self.store.path(&state.rows.get(pid)?.iter))
                .collect()
        };
        let selection = self.view.selection();
        selection.unselect_all();
        for (i, path) in paths.iter().enumerate() {
            // Under a collapsed parent it could not be selected.
            if path.depth() > 1 {
                let mut parent = path.clone();
                parent.up();
                self.view.expand_to_path(&parent);
            }
            selection.select_path(path);
            if i == 0 {
                self.view
                    .scroll_to_cell(Some(path), gtk::TreeViewColumn::NONE, false, 0.0, 0.0);
            }
        }
    }

    pub fn focus_pid(&self, pid: i32) {
        self.state.borrow_mut().pending_focus = Some(pid);
        self.select_pids(&[pid]);
    }

    // -- menu ----------------------------------------------------------------

    fn popup(self: &Rc<Self>, event: Option<&gdk::EventButton>) {
        let procs = self.selected_procs();
        let (any, one) = (!procs.is_empty(), procs.len() == 1);
        let remote = self.ctx.machine.is_remote();
        let menu = gtk::Menu::new();
        let add = |label: &str, sensitive: bool, action: fn(&Rc<Self>)| {
            let item = gtk::MenuItem::with_mnemonic(label);
            item.set_sensitive(sensitive);
            item.connect_activate(clone!(@weak self as tab => move |_| action(&tab)));
            menu.append(&item);
        };
        let submenu = |label: &str| {
            let item = gtk::MenuItem::with_mnemonic(label);
            let sub = gtk::Menu::new();
            item.set_submenu(Some(&sub));
            item.set_sensitive(any);
            menu.append(&item);
            sub
        };
        let separator = || menu.append(&gtk::SeparatorMenuItem::new());

        let end = if procs.len() > 1 {
            "_End Processes"
        } else {
            "_End Process"
        };
        add(end, any, |tab| tab.end_task());
        add("End Process _Tree", any, |tab| tab.end_tree());
        separator();

        let priorities = submenu("Set _Priority");
        for &(label, nice) in actions::PRIORITIES {
            let item = gtk::CheckMenuItem::with_label(label);
            item.set_draw_as_radio(true);
            item.set_active(one && procs[0].nice == nice);
            item.connect_activate(clone!(@weak self as tab => move |_| tab.set_priority(nice)));
            priorities.append(&item);
        }
        // Another machine is only asked once the item is chosen: a menu must
        // not wait for a network to open.
        let allowed = any && (remote || actions::get_affinity(procs[0].pid).is_some());
        add("Set _Affinity...", allowed, |tab| tab.set_affinity());
        let signals = submenu("Send _Signal");
        for signal in actions::SIGNALS {
            let item = gtk::MenuItem::with_label(&format!("{}  ({})", signal.label, signal.name));
            item.set_tooltip_text(Some(signal.tip));
            item.connect_activate(clone!(@weak self as tab => move |_| {
                let pids = tab.selected_pids();
                let done = format!("Sent {} to {} process(es).", signal.name, pids.len());
                tab.act(move |m| m.send_signal(&pids, signal.number), done);
            }));
            signals.append(&item);
        }
        separator();

        add("Open _File Location", one && !remote, |tab| {
            if let Some(p) = tab.selected_procs().first() {
                tab.report(&open_location(p.pid), "");
            }
        });
        add("_Copy Command Line", any, |tab| tab.copy_command());
        add("Copy _Rows", any, |tab| {
            let count = tab.copy_rows(true);
            tab.ctx.set_status(&match count {
                0 => "Nothing selected to copy.".into(),
                n => format!("Copied {} to the clipboard.", plural(n, "row")),
            });
        });
        add("P_roperties", one && !remote, |tab| tab.show_properties());

        menu.show_all();
        match event {
            Some(event) => menu.popup_at_pointer(Some(event)),
            None => {
                menu.popup_at_widget(&self.view, gdk::Gravity::Center, gdk::Gravity::Center, None)
            }
        }
    }

    // -- export --------------------------------------------------------------

    /// The list exactly as it is on screen: same columns, same filter, same
    /// order. The first row is the headers.
    pub fn export_rows(&self, selection_only: bool) -> Vec<Vec<String>> {
        let columns: Vec<usize> = (0..COLUMNS.len())
            .filter(|&i| self.columns[i].is_visible())
            .collect();
        let selected: Option<HashSet<i32>> =
            selection_only.then(|| self.selected_pids().into_iter().collect());
        let headers = columns.iter().map(|&i| COLUMNS[i].title.to_string());
        let mut rows = vec![headers.collect()];
        self.store.foreach(|model, _, iter| {
            if selected
                .as_ref()
                .is_none_or(|s| s.contains(&self.pid_at(iter)))
            {
                let show = |&i: &usize| COLUMNS[i].format.show(&model.value(iter, i as i32));
                rows.push(columns.iter().map(show).collect());
            }
            false
        });
        rows
    }

    fn copy(text: &str) {
        gtk::Clipboard::get(&gdk::SELECTION_CLIPBOARD).set_text(text);
    }

    /// Returns how many rows there were to copy.
    pub fn copy_rows(&self, selection_only: bool) -> usize {
        let rows = self.export_rows(selection_only);
        if rows.len() > 1 {
            let lines: Vec<String> = rows.iter().map(|r| r.join("\t")).collect();
            Self::copy(&lines.join("\n"));
        }
        rows.len() - 1
    }

    pub fn export_csv(&self, path: &std::path::Path) -> std::io::Result<usize> {
        let rows = self.export_rows(false);
        let text: String = rows.iter().map(|r| csv_line(r)).collect();
        std::fs::write(path, text)?;
        Ok(rows.len() - 1)
    }

    fn copy_command(&self) {
        let procs = self.selected_procs();
        if !procs.is_empty() {
            let lines: Vec<&str> = procs.iter().map(command).collect();
            Self::copy(&lines.join("\n"));
            self.ctx.set_status("Command line copied to the clipboard.");
        }
    }

    // -- operations ----------------------------------------------------------

    /// Hand the machine's answer to `done`. This machine answers at once;
    /// another one may take seconds, so it is waited for off the main loop
    /// and the window stays alive meanwhile.
    pub fn ask<T: Send + 'static>(
        &self,
        question: impl FnOnce(&Machine) -> T + Send + 'static,
        done: impl FnOnce(T) + 'static,
    ) {
        if self.ctx.machine.is_remote() {
            let machine = self.ctx.machine.clone();
            in_background(move || question(&machine), done);
        } else {
            done(question(&self.ctx.machine));
        }
    }

    fn act(
        self: &Rc<Self>,
        action: impl FnOnce(&Machine) -> Errors + Send + 'static,
        success: String,
    ) {
        self.ask(
            action,
            clone!(@weak self as tab => move |errors: Errors| tab.report(&errors, &success)),
        );
    }

    fn report(&self, errors: &[String], success: &str) {
        match errors {
            [] if success.is_empty() => {}
            [] => self.ctx.set_status(success),
            [error] => self.ctx.set_status(error),
            [first, ..] => self
                .ctx
                .set_status(&format!("{} operations failed: {first}", errors.len())),
        }
    }

    fn confirm(&self, title: &str, body: &str) -> bool {
        if !self.ctx.cfg().confirm_kill {
            return true;
        }
        let (ok, never_again) = dialogs::confirm_end(self.ctx.toplevel().as_ref(), title, body);
        if let (Some(window), true) = (self.ctx.window(), never_again) {
            window.confirm_item.set_active(false); // which is what sets the option
        }
        ok
    }

    fn end_task(self: &Rc<Self>) {
        let procs = self.selected_procs();
        let names: BTreeSet<&str> = procs.iter().map(|p| p.name.as_str()).collect();
        let names: Vec<&str> = names.into_iter().take(4).collect();
        let (title, them) = match procs.len() {
            0 => return,
            1 => ("End the selected process?".to_string(), "it"),
            n => (format!("End {n} processes?"), "them"),
        };
        let body = format!(
            "{} will be asked to quit (SIGTERM). Unsaved data in {them} will be lost.",
            names.join(", ")
        );
        if self.confirm(&title, &body) {
            let pids: Vec<i32> = procs.iter().map(|p| p.pid).collect();
            let done = format!("Terminated {} process(es).", pids.len());
            self.act(move |m| m.end_task(&pids), done);
        }
    }

    fn end_tree(self: &Rc<Self>) {
        let pids = self.selected_pids();
        let body = "The selected processes and every child they started will be asked to quit.";
        if !pids.is_empty() && self.confirm("End the process tree?", body) {
            self.act(
                move |m| m.end_tree(&pids),
                "Process tree terminated.".into(),
            );
        }
    }

    fn set_priority(self: &Rc<Self>, nice: i32) {
        let pids = self.selected_pids();
        if pids.is_empty() {
            return;
        }
        let done = format!("Priority set to {nice:+} for {} process(es).", pids.len());
        self.ask(
            move |m| m.set_nice(&pids, nice),
            clone!(@weak self as tab => move |mut errors: Errors| {
                if let (Some(first), true) = (errors.first_mut(), nice < 0) {
                    first.push_str(" - raising priority normally requires root");
                }
                tab.report(&errors, &done);
            }),
        );
    }

    fn set_affinity(self: &Rc<Self>) {
        let procs = self.selected_procs();
        let Some(first) = procs.first() else { return };
        let (pid, name) = (first.pid, first.name.clone());
        let pids: Vec<i32> = procs.iter().map(|p| p.pid).collect();
        self.ask(
            move |m| m.get_affinity(pid),
            clone!(@weak self as tab => move |allowed: Option<Vec<usize>>| {
                let Some(allowed) = allowed else {
                    tab.report(&[format!("Could not read the affinity of {name}.")], "");
                    return;
                };
                let cpus = tab.ctx.machine.about().nproc;
                let parent = tab.ctx.toplevel();
                let chosen =
                    dialogs::choose_affinity(parent.as_ref(), (&name, pid), &allowed, cpus);
                if let Some(cpus) = chosen {
                    let done = format!("Affinity set to {} CPU(s).", cpus.len());
                    tab.act(move |m| m.set_affinity(&pids, &cpus), done);
                }
            }),
        );
    }

    fn show_properties(&self) {
        // They are read from the /proc of this machine.
        if self.ctx.machine.is_remote() {
            return;
        }
        if let Some(p) = self.selected_procs().first() {
            dialogs::show_properties(self.ctx.toplevel().as_ref(), p.pid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn procs() -> Procs {
        [
            (1, 0, "init", false),
            (2, 0, "kthreadd", false),
            (3, 2, "kworker", false),
            (10, 1, "shell", true),
            (11, 10, "Editor", true),
        ]
        .into_iter()
        .map(|(pid, ppid, name, is_own)| {
            let p = ProcInfo {
                pid,
                ppid,
                name: name.into(),
                is_own,
                ..Default::default()
            };
            (pid, p)
        })
        .collect()
    }

    fn shown(needle: &str, all_users: bool, kernel_threads: bool, tree: bool) -> Vec<i32> {
        let filter = Filter {
            needle: needle.into(),
            all_users,
            kernel_threads,
            tree,
        };
        let mut pids: Vec<i32> = wanted(&procs(), &filter).into_iter().collect();
        pids.sort_unstable();
        pids
    }

    #[test]
    fn what_is_shown() {
        assert_eq!(shown("", true, true, false), [1, 2, 3, 10, 11]);
        assert_eq!(shown("", true, false, false), [1, 10, 11]);
        assert_eq!(shown("", false, false, true), [10, 11]);
        assert_eq!(shown("edit", true, false, false), [11]);
        assert_eq!(shown("edit", true, false, true), [1, 10, 11]);
        assert_eq!(shown("10", true, false, false), [10]);
    }

    #[test]
    fn csv_quotes_what_needs_it() {
        let cells = ["a", "b,c", "d\"e"].map(String::from);
        assert_eq!(csv_line(&cells), "a,\"b,c\",\"d\"\"e\"\r\n");
    }

    #[test]
    fn column_ids_are_unique() {
        let ids: HashSet<&str> = COLUMNS.iter().map(|c| c.id).collect();
        assert_eq!(ids.len(), COLUMNS.len());
        assert_eq!((COLUMNS[NAME].id, COLUMNS[PID].id), ("name", "pid"));
        assert_eq!(COLUMNS[3].id, "cpu");
    }
}
