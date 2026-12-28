//! The Users tab: who is logged in, and what they are costing the machine.

use std::cell::{Cell as Flag, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

use gtk::glib::{self, clone};
use gtk::prelude::*;

use super::context::{dim_label, footer, in_background, Ctx};
use super::dialogs;
use super::table::{Cell, Column, Format, KeyedTable, Row};
use crate::backend::model::ProcInfo;
use crate::backend::units::{bytes_h, cpu_percent, wallclock};
use crate::backend::users::{list_users, logoff, Totals, UserInfo};

pub struct UsersTab {
    pub root: gtk::Box,
    ctx: Rc<Ctx>,
    table: Rc<KeyedTable>,
    users: RefCell<Vec<UserInfo>>,
    busy: Flag<bool>,
}

fn key(user: &UserInfo) -> String {
    format!("{}@{}", user.name, user.terminal)
}

impl UsersTab {
    pub fn new(ctx: &Rc<Ctx>) -> Rc<Self> {
        let table = KeyedTable::new(
            &[
                Column::text("User", 140),
                Column::text("Session", 90),
                Column::text("Terminal", 110),
                Column::text("From", 140),
                Column::text("Type", 90),
                Column::number("Logged on", 130, Format::Real(wallclock)).left(),
                Column::number("Processes", 90, Format::Int(|v| v.to_string())),
                Column::number("CPU", 70, Format::Real(cpu_percent)),
                Column::number("Memory", 100, Format::Size(bytes_h)),
            ],
            (8, true),
            false,
        );
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.pack_start(&table.root, true, true, 0);
        let bar = footer();
        let hint = dim_label("Ending a session closes every program that user is running.");
        bar.pack_start(&hint, true, true, 0);
        root.pack_start(&bar, false, false, 0);

        let tab = Rc::new(UsersTab {
            root,
            ctx: ctx.clone(),
            table,
            users: RefCell::default(),
            busy: Flag::new(false),
        });
        let log_off = gtk::Button::with_mnemonic("_Log Off");
        log_off.connect_clicked(clone!(@weak tab => move |_| tab.log_off()));
        bar.pack_end(&log_off, false, false, 0);
        let show = gtk::Button::with_mnemonic("_Show Processes");
        show.connect_clicked(clone!(@weak tab => move |_| tab.show_processes()));
        bar.pack_end(&show, false, false, 0);
        tab
    }

    pub fn update(self: &Rc<Self>, procs: &[ProcInfo]) {
        if self.busy.replace(true) {
            return; // loginctl has not answered the last time yet
        }
        let mut by_user: BTreeMap<String, Totals> = BTreeMap::new();
        for p in procs {
            let sum = by_user.entry(p.username.clone()).or_default();
            sum.procs += 1;
            sum.cpu += p.cpu;
            sum.rss += p.rss;
        }
        in_background(
            move || list_users(by_user),
            clone!(@weak self as tab => move |users| tab.show(users)),
        );
    }

    fn show(&self, users: Vec<UserInfo>) {
        self.busy.set(false);
        let or = |text: &str, other: &str| Cell::from(if text.is_empty() { other } else { text });
        let rows = users
            .iter()
            .map(|u| Row {
                key: key(u),
                icon: String::new(),
                cells: vec![
                    Cell::Text(u.name.clone()),
                    or(&u.session_id, "-"),
                    or(&u.terminal, "-"),
                    or(&u.host, "local"),
                    u.kind.into(),
                    Cell::Real(u.started),
                    Cell::Int(u.totals.procs),
                    Cell::Real(u.totals.cpu),
                    Cell::Size(u.totals.rss),
                ],
            })
            .collect();
        self.table.sync(rows);
        *self.users.borrow_mut() = users;
    }

    fn selected(&self) -> Option<UserInfo> {
        let wanted = self.table.selected_keys().into_iter().next()?;
        let users = self.users.borrow();
        users.iter().find(|u| key(u) == wanted).cloned()
    }

    fn log_off(&self) {
        let Some(user) = self.selected() else { return };
        let title = format!("Log {} off?", user.name);
        let body = "Every program in that session will be closed and unsaved work will be lost.";
        if !dialogs::warn(self.ctx.toplevel().as_ref(), &title, body) {
            return;
        }
        let id = user.session_id;
        let done = format!("Session {id} ended.");
        in_background(
            move || logoff(&id),
            clone!(@strong self.ctx as ctx => move |errors: Vec<String>| {
                ctx.set_status(errors.first().unwrap_or(&done));
            }),
        );
    }

    fn show_processes(&self) {
        if let (Some(user), Some(window)) = (self.selected(), self.ctx.window()) {
            window.filter_processes(&user.name);
        }
    }
}
