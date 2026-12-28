//! The Applications tab: open windows rather than processes, with the three
//! buttons Windows always had along the bottom.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gtk::glib::{self, clone};
use gtk::prelude::*;

use super::context::{dim_label, footer, plural, Ctx};
use super::table::{Cell, Column, Format, KeyedTable, Row};
use crate::backend::model::ProcInfo;
use crate::backend::units::{cpu_percent, kib};
use crate::backend::usage::{app_pids, total, Procs};
use crate::backend::windows::{Backend, WindowInfo};

#[derive(Default)]
struct State {
    windows: Vec<WindowInfo>,
    procs: Procs,
    /// Window pid -> the pids of that application.
    members: HashMap<i32, HashSet<i32>>,
}

pub struct ApplicationsTab {
    pub root: gtk::Box,
    pub table: Rc<KeyedTable>,
    ctx: Rc<Ctx>,
    backend: RefCell<Backend>,
    state: RefCell<State>,
    count: gtk::Label,
}

type Action = fn(&ApplicationsTab);

impl ApplicationsTab {
    pub fn new(ctx: &Rc<Ctx>) -> Rc<Self> {
        let backend = Backend::detect();
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        if let Some(reason) = backend.unavailable() {
            let info = gtk::InfoBar::new();
            info.set_message_type(gtk::MessageType::Info);
            info.set_show_close_button(true);
            info.connect_response(|bar, _| bar.hide());
            let label = gtk::Label::builder()
                .label(reason)
                .wrap(true)
                .xalign(0.0)
                .build();
            info.content_area().add(&label);
            root.pack_start(&info, false, false, 0);
        }
        // No such process is -1 and 0, and shown blank rather than as 0%.
        let cpu = |v: f64| {
            if v < 0.0 {
                String::new()
            } else {
                cpu_percent(v)
            }
        };
        let memory = |v: u64| if v == 0 { String::new() } else { kib(v) };
        let table = KeyedTable::new(
            &[
                Column::text("Task", 340).expand().with_icon(),
                Column::text("Status", 110),
                Column::number("CPU", 68, Format::Real(cpu)),
                Column::number("Memory", 116, Format::Size(memory)),
                Column::text("Workspace", 110),
                Column::text("Application", 150),
                Column::number("PID", 70, Format::Int(|v| v.to_string())),
            ],
            (0, false),
            true,
        );
        root.pack_start(&table.root, true, true, 0);
        let bar = footer();
        let count = dim_label("");
        bar.pack_start(&count, true, true, 0);
        root.pack_start(&bar, false, false, 0);

        let available = backend.unavailable().is_none();
        let tab = Rc::new(ApplicationsTab {
            root,
            table,
            ctx: ctx.clone(),
            backend: RefCell::new(backend),
            state: RefCell::default(),
            count,
        });
        let buttons: [(&str, Action, bool); 4] = [
            ("_End Task", Self::end_task, available),
            ("_Switch To", Self::switch_to, available),
            ("_New Task...", Self::new_task, true),
            ("_Go To Process", Self::go_to_process, available),
        ];
        for (label, action, sensitive) in buttons {
            let button = gtk::Button::with_mnemonic(label);
            button.connect_clicked(clone!(@weak tab => move |_| action(&tab)));
            button.set_sensitive(sensitive);
            bar.pack_end(&button, false, false, 0);
        }
        tab.table
            .view
            .connect_row_activated(clone!(@weak tab => move |_, _, _| tab.switch_to()));
        tab.table
            .view
            .selection()
            .connect_changed(clone!(@weak ctx => move |_| ctx.queue_selection_status()));
        tab
    }

    pub fn set_backend(&self, backend: Backend) {
        *self.backend.borrow_mut() = backend;
    }

    // -- data ----------------------------------------------------------------

    pub fn update(&self, procs: &[ProcInfo]) {
        self.state.borrow_mut().procs = procs.iter().map(|p| (p.pid, p.clone())).collect();
        self.refresh();
    }

    pub fn refresh(&self) {
        let backend = self.backend.borrow();
        if backend.unavailable().is_some() {
            self.count
                .set_text("Window list unavailable in this session.");
            return;
        }
        let per_core = self.ctx.cfg().cpu_per_core_scale;
        let mut guard = self.state.borrow_mut();
        let state = &mut *guard;
        state.windows = backend.list_windows();
        state.members = app_pids(&state.procs, state.windows.iter().map(|w| w.pid));
        let or_dash = |text: &str| Cell::from(if text.is_empty() { "-" } else { text });
        let rows: Vec<Row> = state
            .windows
            .iter()
            .map(|w| {
                let status = if w.urgent {
                    "Needs attention"
                } else if w.minimised {
                    "Minimised"
                } else if w.focused {
                    "Active"
                } else {
                    "Running"
                };
                let (cpu, rss) = state
                    .members
                    .get(&w.pid)
                    .map_or((-1.0, 0), |pids| total(&state.procs, pids, per_core));
                Row {
                    key: w.handle.clone(),
                    icon: self.ctx.icon_for(&w.app_id, ""),
                    cells: vec![
                        Cell::Text(w.title.clone()),
                        status.into(),
                        Cell::Real(cpu),
                        Cell::Size(rss),
                        or_dash(&w.workspace),
                        or_dash(&w.app_id),
                        Cell::Int(w.pid),
                    ],
                }
            })
            .collect();
        let count = plural(rows.len(), "window");
        drop(guard);
        self.table.sync(rows);
        self.count
            .set_text(&format!("{count} open   ({})", backend.name()));
    }

    fn selected(&self) -> Vec<WindowInfo> {
        let state = self.state.borrow();
        self.table
            .selected_keys()
            .iter()
            .filter_map(|key| state.windows.iter().find(|w| w.handle == *key).cloned())
            .collect()
    }

    /// (windows selected, CPU, memory). Two windows of one application share
    /// its processes, which are only counted once.
    pub fn selection_usage(&self) -> (usize, f64, u64) {
        let selected = self.selected();
        let state = self.state.borrow();
        let pids: HashSet<i32> = selected
            .iter()
            .filter_map(|w| state.members.get(&w.pid))
            .flatten()
            .copied()
            .collect();
        let per_core = self.ctx.cfg().cpu_per_core_scale;
        let (cpu, rss) = total(&state.procs, &pids, per_core);
        (selected.len(), cpu, rss)
    }

    // -- actions -------------------------------------------------------------

    fn end_task(&self) {
        let selected = self.selected();
        if selected.is_empty() {
            return;
        }
        let backend = self.backend.borrow();
        let errors: Vec<String> = selected
            .iter()
            .flat_map(|w| backend.close(&w.handle))
            .collect();
        self.ctx
            .set_status(errors.first().map_or("Close request sent.", String::as_str));
    }

    fn switch_to(&self) {
        let Some(window) = self.selected().into_iter().next() else {
            return;
        };
        let errors = self.backend.borrow().activate(&window.handle);
        if let Some(error) = errors.first() {
            self.ctx.set_status(error);
        } else if self.ctx.cfg().minimise_on_use {
            if let Some(toplevel) = self.ctx.toplevel() {
                toplevel.iconify();
            }
        }
    }

    fn new_task(&self) {
        if let Some(window) = self.ctx.window() {
            window.new_task();
        }
    }

    fn go_to_process(&self) {
        let pid = self.selected().first().map_or(0, |w| w.pid);
        if let (Some(window), true) = (self.ctx.window(), pid != 0) {
            window.go_to_process(pid);
        }
    }
}
