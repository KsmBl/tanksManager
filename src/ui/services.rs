//! The Services tab, backed by systemd. Covers both the system manager and
//! the user session, which the Windows original never had to think about.

use std::cell::{Cell as Flag, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk::glib;
use gtk::glib::clone;
use gtk::prelude::*;

use super::context::{dim_label, footer, in_background, Ctx};
use super::dialogs;
use super::table::{connect_secondary_click, Cell, Column, Format, KeyedTable, Row};
use crate::backend::services::{self, ServiceInfo};
use crate::backend::util::title_case;

/// systemctl is a subprocess, not a /proc read.
const REFRESH_EVERY: Duration = Duration::from_secs(5);

pub struct ServicesTab {
    pub root: gtk::Box,
    ctx: Rc<Ctx>,
    table: Rc<KeyedTable>,
    search: gtk::SearchEntry,
    scope: gtk::ComboBoxText,
    running_only: gtk::CheckButton,
    count: gtk::Label,
    available: bool,
    units: RefCell<Vec<ServiceInfo>>,
    pids: RefCell<HashMap<String, i32>>,
    busy: Flag<bool>,
    asked: Flag<Option<Instant>>,
}

/// systemctl's verb and how it is reported.
const ACTIONS: [(&str, &str, &str); 6] = [
    ("Start", "start", "Started"),
    ("Stop", "stop", "Stopped"),
    ("Restart", "restart", "Restarted"),
    ("Reload", "reload", "Reloaded"),
    ("Enable at boot", "enable", "Enabled"),
    ("Disable at boot", "disable", "Disabled"),
];

impl ServicesTab {
    pub fn new(ctx: &Rc<Ctx>) -> Rc<Self> {
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        bar.set_border_width(6);
        let search = gtk::SearchEntry::new();
        search.set_placeholder_text(Some("Filter services"));
        bar.pack_start(&search, true, true, 0);
        let scope = gtk::ComboBoxText::new();
        scope.append(Some("system"), "System services");
        scope.append(Some("user"), "User services");
        scope.set_active_id(Some("system"));
        bar.pack_start(&scope, false, false, 0);
        let running_only = gtk::CheckButton::with_label("Running only");
        bar.pack_start(&running_only, false, false, 0);

        let pid = |v: i32| if v == 0 { String::new() } else { v.to_string() };
        let table = KeyedTable::new(
            &[
                Column::text("Name", 230),
                Column::text("Description", 320).expand(),
                Column::text("Status", 100),
                Column::text("Sub-state", 110),
                Column::text("Load", 100),
                Column::number("PID", 70, Format::Int(pid)),
            ],
            (0, false),
            true,
        );
        table.root.set_margin_top(0);
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.pack_start(&bar, false, false, 0);
        root.pack_start(&table.root, true, true, 0);
        let available = services::available();
        let bottom = footer();
        let count = dim_label(if available {
            ""
        } else {
            "systemctl was not found - this tab needs systemd."
        });
        bottom.pack_start(&count, true, true, 0);
        root.pack_start(&bottom, false, false, 0);

        let tab = Rc::new(ServicesTab {
            root,
            ctx: ctx.clone(),
            table,
            search,
            scope,
            running_only,
            count,
            available,
            units: RefCell::default(),
            pids: RefCell::default(),
            busy: Flag::new(false),
            asked: Flag::new(None),
        });
        for (label, action) in [("_Start", 0), ("Sto_p", 1), ("_Restart", 2)] {
            let button = gtk::Button::with_mnemonic(label);
            button.connect_clicked(clone!(@weak tab => move |_| tab.control(action)));
            button.set_sensitive(available);
            bottom.pack_end(&button, false, false, 0);
        }
        let goto = gtk::Button::with_mnemonic("_Go To Process");
        goto.connect_clicked(clone!(@weak tab => move |_| tab.go_to_process()));
        bottom.pack_end(&goto, false, false, 0);

        tab.search
            .connect_search_changed(clone!(@weak tab => move |_| tab.show()));
        tab.scope
            .connect_changed(clone!(@weak tab => move |_| tab.reload()));
        tab.running_only
            .connect_toggled(clone!(@weak tab => move |_| tab.show()));
        connect_secondary_click(
            &tab.table.view,
            clone!(@weak tab => move |event| tab.popup(event)),
        );
        tab
    }

    fn user(&self) -> bool {
        self.scope.active_id().as_deref() == Some("user")
    }

    // -- data ----------------------------------------------------------------

    /// Called with every sample; only asks systemd every few seconds.
    pub fn update(self: &Rc<Self>) {
        let due = self
            .asked
            .get()
            .is_none_or(|at| at.elapsed() >= REFRESH_EVERY);
        if due && !self.busy.get() {
            self.reload();
        }
    }

    fn reload(self: &Rc<Self>) {
        if !self.available {
            return;
        }
        self.busy.set(true);
        self.asked.set(Some(Instant::now()));
        let user = self.user();
        in_background(
            move || {
                let units = services::list_units(user);
                let running: Vec<&str> = units
                    .iter()
                    .filter(|u| u.sub == "running")
                    .map(|u| u.unit.as_str())
                    .collect();
                let pids = services::main_pids(user, &running);
                (units, pids)
            },
            clone!(@weak self as tab => move |(units, pids): (Vec<ServiceInfo>, HashMap<String, i32>)| {
                tab.busy.set(false);
                if tab.user() == user {
                    *tab.units.borrow_mut() = units;
                    *tab.pids.borrow_mut() = pids;
                    tab.show();
                }
            }),
        );
    }

    fn show(&self) {
        let needle = self.search.text().trim().to_lowercase();
        let running_only = self.running_only.is_active();
        let (units, pids) = (self.units.borrow(), self.pids.borrow());
        let rows: Vec<Row> = units
            .iter()
            .filter(|u| !running_only || u.sub == "running")
            .filter(|u| {
                u.unit.to_lowercase().contains(&needle)
                    || u.description.to_lowercase().contains(&needle)
            })
            .map(|u| Row {
                key: u.unit.clone(),
                icon: String::new(),
                cells: vec![
                    u.name().into(),
                    Cell::Text(u.description.clone()),
                    Cell::Text(title_case(&u.active)),
                    Cell::Text(u.sub.clone()),
                    Cell::Text(u.load.clone()),
                    Cell::Int(pids.get(&u.unit).copied().unwrap_or(0)),
                ],
            })
            .collect();
        let active = units.iter().filter(|u| u.active == "active").count();
        self.count.set_text(&format!(
            "{} units, {active} active   ·   showing {}",
            units.len(),
            rows.len()
        ));
        self.table.sync(rows);
    }

    // -- actions -------------------------------------------------------------

    fn popup(self: &Rc<Self>, event: &gtk::gdk::EventButton) {
        if self.table.selected_keys().is_empty() {
            return;
        }
        let menu = gtk::Menu::new();
        for (index, (label, ..)) in ACTIONS.iter().enumerate() {
            if index == 4 {
                menu.append(&gtk::SeparatorMenuItem::new());
            }
            let item = gtk::MenuItem::with_label(label);
            item.connect_activate(clone!(@weak self as tab => move |_| tab.control(index)));
            menu.append(&item);
        }
        menu.append(&gtk::SeparatorMenuItem::new());
        let status = gtk::MenuItem::with_label("View Status Output...");
        status.connect_activate(clone!(@weak self as tab => move |_| tab.show_status()));
        menu.append(&status);
        let goto = gtk::MenuItem::with_label("Go To Process");
        goto.connect_activate(clone!(@weak self as tab => move |_| tab.go_to_process()));
        menu.append(&goto);
        menu.show_all();
        menu.popup_at_pointer(Some(event));
    }

    /// Off the main loop: polkit may ask for a password first.
    fn control(self: &Rc<Self>, action: usize) {
        let units = self.table.selected_keys();
        if units.is_empty() {
            return;
        }
        let (_, verb, past) = ACTIONS[action];
        let user = self.user();
        let done = format!("{past} {} unit(s).", units.len());
        in_background(
            move || -> Vec<String> {
                let each = units.iter().flat_map(|u| services::control(user, verb, u));
                each.collect()
            },
            clone!(@weak self as tab => move |errors: Vec<String>| {
                let line = errors.first().and_then(|e| e.lines().next());
                tab.ctx.set_status(line.unwrap_or(&done));
                glib::timeout_add_local_once(
                    Duration::from_millis(400),
                    clone!(@weak tab => move || tab.reload()),
                );
            }),
        );
    }

    fn show_status(&self) {
        let Some(unit) = self.table.selected_keys().into_iter().next() else {
            return;
        };
        let user = self.user();
        let title = format!("systemctl status {unit}");
        in_background(
            move || services::unit_status(user, &unit),
            clone!(@strong self.ctx as ctx => move |text: String| {
                dialogs::show_output(ctx.toplevel().as_ref(), &title, &text);
            }),
        );
    }

    fn go_to_process(&self) {
        let Some(unit) = self.table.selected_keys().into_iter().next() else {
            return;
        };
        let pid = self.pids.borrow().get(&unit).copied().unwrap_or(0);
        match self.ctx.window() {
            Some(window) if pid != 0 => window.go_to_process(pid),
            _ => self
                .ctx
                .set_status(&format!("{unit} has no main process running.")),
        }
    }
}
