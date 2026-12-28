//! Main window: menu bar, tabs, status bar - the Windows XP/7 skeleton.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::mpsc::{self, TryRecvError};
use std::sync::PoisonError;
use std::time::{Duration, Instant};

use gtk::glib::clone;
use gtk::prelude::*;
use gtk::{gdk, glib, pango, ResponseType};

use super::applications::ApplicationsTab;
use super::context::Ctx;
use super::dialogs;
use super::performance::PerformanceTab;
use super::processes::{ProcessTab, COLUMNS};
use super::services::ServicesTab;
use super::users::UsersTab;
use crate::backend::actions;
use crate::backend::config::{update_interval, Config};
use crate::backend::machine::{Feed, Machine};
use crate::backend::model::Snapshot;
use crate::backend::units::{bytes_h, local_time, now};
use crate::{APP_ID, APP_NAME};

const CSS: &[u8] = b"
.tm-card-title { font-weight: bold; }
#core-label { font-size: 80%; }
";

// The pages of the notebook.
pub const APPLICATIONS: u32 = 0;
pub const PROCESSES: u32 = 1;
pub const PERFORMANCE: u32 = 2;
pub const USERS: u32 = 3;
pub const SERVICES: u32 = 4;
/// How --tab calls them.
pub const TAB_NAMES: [&str; 5] = [
    "applications",
    "processes",
    "performance",
    "users",
    "services",
];

const STATUS_TIME: Duration = Duration::from_secs(6);

enum Event {
    /// And what tells the sender, by being dropped, that it was dealt with.
    Snapshot(Box<Snapshot>, mpsc::Sender<()>),
    Lost,
}

pub struct MainWindow {
    pub window: gtk::ApplicationWindow,
    pub notebook: gtk::Notebook,
    pub apps: Rc<ApplicationsTab>,
    pub procs: Rc<ProcessTab>,
    pub perf: Rc<PerformanceTab>,
    users: Rc<UsersTab>,
    services: Rc<ServicesTab>,
    pub feed: Feed,
    ctx: Rc<Ctx>,
    pub last: RefCell<Option<Snapshot>>,

    pub new_task_item: gtk::MenuItem,
    pub confirm_item: gtk::CheckMenuItem,
    pub tank_item: gtk::CheckMenuItem,
    status: gtk::Label,
    status_procs: gtk::Label,
    status_cpu: gtk::Label,
    status_mem: gtk::Label,
    pub selection_box: gtk::Box,
    pub selection: gtk::Label,

    /// Until when the status bar shows a message rather than the summary.
    status_until: Cell<Option<Instant>>,
    selection_queued: Cell<bool>,
    fitted: Cell<bool>,
    saved: Cell<bool>,
    wayland: bool,
}

fn separator() -> gtk::Separator {
    gtk::Separator::new(gtk::Orientation::Vertical)
}

fn append_menu(bar: &impl IsA<gtk::MenuShell>, label: &str) -> gtk::Menu {
    let item = gtk::MenuItem::with_mnemonic(label);
    let menu = gtk::Menu::new();
    item.set_submenu(Some(&menu));
    bar.append(&item);
    menu
}

fn append_separator(menu: &gtk::Menu) {
    menu.append(&gtk::SeparatorMenuItem::new());
}

impl MainWindow {
    pub fn new(app: &gtk::Application, cfg: Config, machine: std::sync::Arc<Machine>) -> Rc<Self> {
        let title = match machine.is_remote() {
            true => format!("{APP_NAME} - {}", machine.name()),
            false => APP_NAME.to_string(),
        };
        let window = gtk::ApplicationWindow::builder()
            .application(app)
            .title(title)
            .default_width(cfg.window.0)
            .default_height(cfg.window.1)
            .build();
        if cfg.maximised {
            window.maximize();
        }
        // The installed icon if the theme has it, the stock one otherwise, so
        // running straight from the source tree still gets a sensible icon.
        let installed = gtk::IconTheme::default().is_some_and(|t| t.has_icon(APP_ID));
        window.set_icon_name(Some(if installed {
            APP_ID
        } else {
            "utilities-system-monitor"
        }));
        let provider = gtk::CssProvider::new();
        if let (Some(screen), Ok(())) = (gdk::Screen::default(), provider.load_from_data(CSS)) {
            gtk::StyleContext::add_provider_for_screen(
                &screen,
                &provider,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }

        let page = u32::try_from(cfg.tab).unwrap_or(0).min(SERVICES);
        let speed = cfg.update_speed.clone();
        let ctx = Ctx::new(cfg, machine.clone());
        let (tx, rx) = async_channel::unbounded();
        if let Machine::Remote(remote) = &*machine {
            let tx = tx.clone();
            remote.on_lost(Box::new(move || {
                let _ = tx.send_blocking(Event::Lost);
            }));
        }
        // On a slow computer samples must not pile up in front of a window
        // that is still busy with the last one. The sampler waits for it. The
        // thread that reads from another machine cannot, with answers coming
        // in behind the samples, so there the ones in between are left out.
        let waits = !machine.is_remote();
        let handled = std::sync::Mutex::new(None::<mpsc::Receiver<()>>);
        let deliver = Box::new(move |snapshot| {
            let mut handled = handled.lock().unwrap_or_else(PoisonError::into_inner);
            let busy = |last: &mpsc::Receiver<()>| last.try_recv() == Err(TryRecvError::Empty);
            if handled.as_ref().is_some_and(busy) {
                return;
            }
            let (pending, last) = mpsc::channel();
            let _ = tx.send_blocking(Event::Snapshot(Box::new(snapshot), pending));
            if waits {
                // Nothing is ever sent: this ends when `pending` is dropped.
                let _ = last.recv();
            } else {
                *handled = Some(last);
            }
        });
        let feed = Feed::start(&machine, deliver, update_interval(&speed));
        feed.set_paused(speed == "paused");

        let label = |text: &str| gtk::Label::builder().label(text).xalign(0.0).build();
        let this = Rc::new(MainWindow {
            window,
            notebook: gtk::Notebook::new(),
            apps: ApplicationsTab::new(&ctx),
            procs: ProcessTab::new(&ctx),
            perf: PerformanceTab::new(&ctx),
            users: UsersTab::new(&ctx),
            services: ServicesTab::new(&ctx),
            feed,
            last: RefCell::new(None),
            new_task_item: gtk::MenuItem::with_mnemonic("_New Task (Run...)"),
            confirm_item: gtk::CheckMenuItem::with_mnemonic("_Confirm Before Ending A Process"),
            tank_item: gtk::CheckMenuItem::with_mnemonic("Tan_k Mode"),
            status: label("Starting..."),
            status_procs: label(""),
            status_cpu: label(""),
            status_mem: label(""),
            selection_box: gtk::Box::new(gtk::Orientation::Horizontal, 0),
            selection: label(""),
            status_until: Cell::new(None),
            selection_queued: Cell::new(false),
            fitted: Cell::new(false),
            saved: Cell::new(false),
            wayland: gdk::Display::default().is_some_and(|d| d.backend().is_wayland()),
            ctx: ctx.clone(),
        });
        ctx.set_window(&this);
        this.procs.sync_sampler(); // the tab was built before the window
        this.assemble();
        this.connect(rx);
        this.present_page(page);
        this
    }

    fn assemble(self: &Rc<Self>) {
        self.notebook.set_scrollable(true);
        for (title, page) in [
            ("Applications", &self.apps.root),
            ("Processes", &self.procs.root),
            ("Performance", &self.perf.root),
            ("Users", &self.users.root),
            ("Services", &self.services.root),
        ] {
            self.notebook
                .append_page(page, Some(&gtk::Label::new(Some(title))));
        }
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.pack_start(&self.build_menu(), false, false, 0);
        root.pack_start(&self.notebook, true, true, 0);
        root.pack_start(&self.build_statusbar(), false, false, 0);
        self.window.add(&root);
    }

    fn present_page(self: &Rc<Self>, mut page: u32) {
        if let Some(root) = self.window.child() {
            root.show_all();
        }
        if self.ctx.machine.is_remote() {
            // Windows, users and services of this machine: not the one shown.
            for local in [&self.apps.root, &self.users.root, &self.services.root] {
                local.set_no_show_all(true);
                local.hide();
            }
            if page != PERFORMANCE {
                page = PROCESSES;
            }
        }
        self.fit_content();
        self.window.show_all();
        self.notebook.set_current_page(Some(page));
        self.perf.apply_options();
        self.apply_always_on_top();
    }

    fn connect(self: &Rc<Self>, rx: async_channel::Receiver<Event>) {
        let weak = Rc::downgrade(self);
        let events = async move {
            while let Ok(event) = rx.recv().await {
                let Some(window) = weak.upgrade() else { break };
                match event {
                    Event::Snapshot(snapshot, _pending) => window.on_snapshot(*snapshot),
                    Event::Lost => window.set_status(&format!(
                        "The connection to {} was lost",
                        window.ctx.machine.name()
                    )),
                }
            }
        };
        // Below redraws, so a fast refresh cannot starve them.
        glib::MainContext::default()
            .spawn_local_with_priority(glib::Priority::DEFAULT_IDLE, events);

        self.notebook
            .connect_switch_page(clone!(@weak self as this => move |_, _, index| {
                this.ctx.cfg_mut().tab = i64::from(index);
                this.queue_selection_status();
                glib::idle_add_local_once(clone!(@weak this => move || this.refresh_tab()));
            }));
        self.window.connect_delete_event(
            clone!(@weak self as this => @default-return glib::Propagation::Proceed, move |_, _| {
                this.save_state();
                glib::Propagation::Proceed
            }),
        );
        self.window.connect_window_state_event(
            clone!(@weak self as this => @default-return glib::Propagation::Proceed,
                   move |_, event| {
                let state = event.new_window_state();
                this.ctx.cfg_mut().maximised = state.contains(gdk::WindowState::MAXIMIZED);
                glib::Propagation::Proceed
            }),
        );
        self.window.connect_key_press_event(
            clone!(@weak self as this => @default-return glib::Propagation::Proceed,
                   move |_, event| {
                if this.on_key(event) {
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            }),
        );
    }

    /// Open at least large enough that nothing starts out clipped.
    ///
    /// Every tab scrolls, so the window's own size request says nothing about
    /// how much room the content would like. Asking the scrollers to pass
    /// their content's natural size up for one measurement gets the real
    /// figure. Only the Performance card on show is measured - sizing for the
    /// widest and tallest of all of them opens a window mostly made of empty
    /// space. It only ever grows the window, and never past the monitor.
    ///
    /// The card is measured by hand rather than by propagation: a scroller
    /// passing its natural height up reports the height at the content's
    /// *minimum* width, where every wrapping line wraps - hundreds of pixels
    /// too tall.
    ///
    /// Done once before the window is shown, and once more when the first
    /// sample has filled in the text.
    fn fit_content(&self) {
        if self.ctx.cfg().maximised {
            return;
        }
        let (stack, sidebar) = (&self.perf.stack, &self.perf.sidebar);
        let pane = stack
            .visible_child()
            .and_then(|p| p.downcast::<gtk::ScrolledWindow>().ok());
        stack.set_homogeneous(false);
        sidebar.set_propagate_natural_width(true);
        sidebar.set_propagate_natural_height(true);
        if let Some((pane, content)) = pane.as_ref().and_then(|p| Some((p, p.child()?))) {
            let (_, wide) = content.preferred_width();
            let (_, tall) = content.preferred_height_for_width(wide);
            pane.set_min_content_width(wide);
            pane.set_min_content_height(tall);
        }
        let (_, natural) = self.window.preferred_size();
        if let Some(pane) = &pane {
            pane.set_min_content_width(-1);
            pane.set_min_content_height(-1);
        }
        sidebar.set_propagate_natural_width(false);
        sidebar.set_propagate_natural_height(false);
        stack.set_homogeneous(true);

        let mapped = self.window.is_mapped();
        let (width, height) = if mapped {
            self.window.size()
        } else {
            self.window.default_size()
        };
        let (mut width, mut height) = (width.max(natural.width), height.max(natural.height));
        let monitor =
            gdk::Display::default().and_then(|d| d.primary_monitor().or_else(|| d.monitor(0)));
        if let Some(area) = monitor.map(|m| m.workarea()) {
            width = width.min(area.width());
            height = height.min(area.height());
        }
        if mapped {
            self.window.resize(width, height);
        } else {
            self.window.set_default_size(width, height);
        }
    }

    // -- chrome --------------------------------------------------------------

    /// `item` follows a setting, and `then` is told when it is changed.
    fn bind_check(
        self: &Rc<Self>,
        menu: &gtk::Menu,
        item: &gtk::CheckMenuItem,
        field: fn(&mut Config) -> &mut bool,
        then: fn(&Rc<Self>, bool),
    ) {
        let active = *field(&mut self.ctx.cfg_mut());
        item.set_active(active);
        item.connect_toggled(clone!(@weak self as this => move |item| {
            let active = item.is_active();
            *field(&mut this.ctx.cfg_mut()) = active;
            then(&this, active);
        }));
        menu.append(item);
    }

    fn add_check(
        self: &Rc<Self>,
        menu: &gtk::Menu,
        label: &str,
        field: fn(&mut Config) -> &mut bool,
        then: fn(&Rc<Self>, bool),
    ) -> gtk::CheckMenuItem {
        let item = gtk::CheckMenuItem::with_mnemonic(label);
        self.bind_check(menu, &item, field, then);
        item
    }

    fn add_item(self: &Rc<Self>, menu: &gtk::Menu, item: &gtk::MenuItem, action: fn(&Rc<Self>)) {
        item.connect_activate(clone!(@weak self as this => move |_| action(&this)));
        menu.append(item);
    }

    fn build_menu(self: &Rc<Self>) -> gtk::MenuBar {
        let bar = gtk::MenuBar::new();
        let item = gtk::MenuItem::with_mnemonic;

        let file = append_menu(&bar, "_File");
        self.add_item(&file, &self.new_task_item, |w| w.new_task());
        self.new_task_item
            .set_sensitive(!self.ctx.machine.is_remote());
        append_separator(&file);
        self.add_item(&file, &item("_Export Process List..."), |w| {
            w.export_processes()
        });
        self.add_item(&file, &item("_Copy Process List"), |w| w.copy_processes());
        append_separator(&file);
        self.add_item(&file, &item("E_xit"), |w| w.quit());

        let options = append_menu(&bar, "_Options");
        let on_top = self.add_check(
            &options,
            "_Always On Top",
            |c| &mut c.always_on_top,
            |w, _| w.apply_always_on_top(),
        );
        if self.wayland {
            on_top.set_sensitive(false);
            on_top.set_tooltip_text(Some(
                "Wayland compositors decide stacking themselves. Use your window manager's own \
                 always-on-top binding.",
            ));
        }
        self.add_check(
            &options,
            "_Minimise On Use",
            |c| &mut c.minimise_on_use,
            |_, _| {},
        );
        self.bind_check(
            &options,
            &self.confirm_item,
            |c| &mut c.confirm_kill,
            |_, _| {},
        );
        append_separator(&options);
        self.bind_check(
            &options,
            &self.tank_item,
            |c| &mut c.tank_mode,
            |w, on| w.perf.set_tank_mode(on),
        );
        self.tank_item.set_tooltip_text(Some(
            "Click a graph in the Performance tab to put a round through it.",
        ));
        append_separator(&options);
        self.add_check(
            &options,
            "_Classic Graph Colours (green on black)",
            |c| &mut c.classic_graphs,
            |w, on| w.perf.set_classic(on),
        );

        let view = append_menu(&bar, "_View");
        self.add_item(&view, &item("_Refresh Now"), |w| w.feed.refresh_now());
        self.build_speed_menu(&view);
        append_separator(&view);
        self.add_item(&view, &item("Select _Columns..."), |w| w.select_columns());
        // These two are also on the Processes tab, and follow each other.
        for (label, button) in [
            (
                "Show Processes From _All Users",
                self.procs.all_users.upcast_ref::<gtk::ToggleButton>(),
            ),
            ("_Tree View", &self.procs.tree_toggle),
        ] {
            let check = gtk::CheckMenuItem::with_mnemonic(label);
            button
                .bind_property("active", &check, "active")
                .bidirectional()
                .sync_create()
                .build();
            view.append(&check);
        }
        self.add_check(
            &view,
            "Show _Kernel Threads",
            |c| &mut c.kernel_threads,
            |w, _| w.procs.refresh(),
        );
        append_separator(&view);
        self.build_history_menu(&view);
        self.add_check(
            &view,
            "Show _Kernel Times",
            |c| &mut c.show_kernel_times,
            |w, _| w.perf.apply_options(),
        );
        self.add_check(
            &view,
            "CPU Column Counts _Each Core Separately",
            |c| &mut c.cpu_per_core_scale,
            |w, _| {
                w.procs.refresh();
                w.apps.refresh();
                w.queue_selection_status();
            },
        );

        let help = append_menu(&bar, "_Help");
        self.add_item(&help, &item("_About Tanks Manager"), |w| {
            dialogs::show_about(Some(&w.window))
        });
        bar
    }

    fn build_speed_menu(self: &Rc<Self>, view: &gtk::Menu) {
        let menu = append_menu(view, "_Update Speed");
        let current = self.ctx.cfg().update_speed.clone();
        let mut first: Option<gtk::RadioMenuItem> = None;
        for (key, label, tip) in [
            (
                "ultra",
                "_Ultra",
                "Ten samples a second, five times High. The graphs then cover under a minute.",
            ),
            ("high", "_High", ""),
            ("normal", "_Normal", ""),
            ("low", "_Low", ""),
            (
                "paused",
                "_Paused",
                "Nothing is sampled until you pick another speed or press F5.",
            ),
        ] {
            let item = gtk::RadioMenuItem::with_mnemonic(label);
            item.join_group(first.as_ref());
            item.set_active(key == current);
            item.set_tooltip_text(Some(tip).filter(|t| !t.is_empty()));
            item.connect_toggled(clone!(@weak self as this => move |item| {
                if item.is_active() {
                    this.set_speed(key);
                }
            }));
            menu.append(&item);
            first.get_or_insert(item);
        }
    }

    fn build_history_menu(self: &Rc<Self>, view: &gtk::Menu) {
        let menu = append_menu(view, "CPU _History");
        let current = self.ctx.cfg().one_graph_per_cpu;
        let all = gtk::RadioMenuItem::with_mnemonic("One Graph, _All CPUs");
        let per_cpu = gtk::RadioMenuItem::with_mnemonic("One Graph _Per CPU");
        per_cpu.join_group(Some(&all));
        per_cpu.set_active(current);
        // One of the two is always on, so listening to one is enough.
        per_cpu.connect_toggled(clone!(@weak self as this => move |item| {
            this.ctx.cfg_mut().one_graph_per_cpu = item.is_active();
            this.perf.apply_options();
        }));
        menu.append(&all);
        menu.append(&per_cpu);
    }

    fn build_statusbar(&self) -> gtk::Box {
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        bar.style_context().add_class("statusbar");
        bar.set_border_width(4);
        self.status.set_ellipsize(pango::EllipsizeMode::End);
        bar.pack_start(&self.status, true, true, 4);

        // Only there while more than one row is selected.
        self.selection.set_tooltip_text(Some(
            "Combined usage of the selected rows. Memory that processes share is counted in each \
             of them.",
        ));
        self.selection_box.pack_start(&separator(), false, false, 6);
        self.selection_box
            .pack_start(&self.selection, false, false, 4);
        self.selection_box.show_all();
        self.selection_box.hide();
        self.selection_box.set_no_show_all(true);
        bar.pack_start(&self.selection_box, false, false, 0);
        for label in [&self.status_procs, &self.status_cpu, &self.status_mem] {
            bar.pack_start(&separator(), false, false, 6);
            bar.pack_start(label, false, false, 4);
        }
        bar
    }

    /// Selecting a range, or a refresh that drops rows, emits a burst of
    /// changes; they are answered once, after the last of them.
    pub fn queue_selection_status(self: &Rc<Self>) {
        if !self.selection_queued.replace(true) {
            glib::idle_add_local_once(
                clone!(@weak self as this => move || this.update_selection_status()),
            );
        }
    }

    fn update_selection_status(&self) {
        self.selection_queued.set(false);
        let (noun, (count, cpu, rss)) = match self.notebook.current_page() {
            Some(PROCESSES) => ("processes", self.procs.selection_usage()),
            Some(APPLICATIONS) => ("windows", self.apps.selection_usage()),
            _ => ("", (0, 0.0, 0)),
        };
        if count > 1 {
            self.selection.set_text(&format!(
                "{count} {noun} selected:  CPU {cpu:.1}%  ·  RAM {}",
                bytes_h(rss)
            ));
        }
        self.selection_box.set_visible(count > 1);
    }

    // -- sampling ------------------------------------------------------------

    fn on_snapshot(self: &Rc<Self>, snapshot: Snapshot) {
        let s = &snapshot.system;
        self.status_procs
            .set_text(&format!("Processes: {}", s.nprocs));
        self.status_cpu
            .set_text(&format!("CPU Usage: {:.0}%", s.cpu_total));
        self.status_mem.set_text(&format!(
            "Physical Memory: {:.0}%",
            s.mem.fraction() * 100.0
        ));
        // Fed whichever tab is in front: the graphs must not lose history.
        self.perf.update(s);
        *self.last.borrow_mut() = Some(snapshot);
        if self.status_until.get().is_none_or(|t| Instant::now() > t) {
            self.status_until.set(None);
            self.status.set_text(&self.idle_status());
        }
        self.refresh_tab();
        if !self.fitted.replace(true) {
            // The read-outs are empty until the first sample fills them, and
            // a CPU model string is a good deal wider than nothing.
            glib::idle_add_local_once(clone!(@weak self as this => move || this.fit_content()));
        }
    }

    fn idle_status(&self) -> String {
        if self.ctx.cfg().update_speed == "paused" {
            return "Paused - press F5 to refresh once.".into();
        }
        self.last
            .borrow()
            .as_ref()
            .map_or_else(String::new, |last| {
                let s = &last.system;
                let up = s.uptime as u64;
                format!(
                    "Up {}d {}h   ·   {} of {} in use   ·   load {:.2}",
                    up / 86400,
                    up % 86400 / 3600,
                    bytes_h(s.mem.in_use()),
                    bytes_h(s.mem.total),
                    s.load_avg.0
                )
            })
    }

    fn refresh_tab(self: &Rc<Self>) {
        let last = self.last.borrow();
        let Some(snapshot) = &*last else { return };
        match self.notebook.current_page() {
            Some(APPLICATIONS) => self.apps.update(&snapshot.procs),
            Some(PROCESSES) => self.procs.update(&snapshot.procs),
            Some(USERS) => self.users.update(&snapshot.procs),
            Some(SERVICES) => self.services.update(),
            _ => {}
        }
        self.queue_selection_status();
    }

    fn set_speed(&self, key: &str) {
        self.ctx.cfg_mut().update_speed = key.to_string();
        self.feed.set_interval(update_interval(key));
        self.feed.set_paused(key == "paused");
        self.status.set_text(&self.idle_status());
    }

    fn apply_always_on_top(&self) {
        if !self.wayland {
            let on = self.ctx.cfg().always_on_top;
            self.window.set_keep_above(on);
        }
    }

    // -- actions -------------------------------------------------------------

    fn select_columns(&self) {
        let columns: Vec<(&str, &str)> = COLUMNS.iter().map(|c| (c.id, c.title)).collect();
        let visible = self.procs.visible_columns();
        if let Some(chosen) = dialogs::choose_columns(Some(&self.window), &columns, &visible) {
            self.procs.show_columns(&chosen);
        }
    }

    pub fn new_task(&self) {
        if self.ctx.machine.is_remote() {
            // Ctrl+N gets here past the menu.
            self.set_status("New Task only works for this computer.");
            return;
        }
        if let Some((command, as_shell)) = dialogs::choose_task(Some(&self.window)) {
            let errors = actions::run_new_task(&command, as_shell);
            let done = format!("Started {command}.");
            self.set_status(errors.first().unwrap_or(&done));
        }
    }

    /// Save the process list as CSV - the same rows, columns and order that
    /// are on screen, which is what somebody attaching it to a bug report
    /// actually wants.
    fn export_processes(&self) {
        let chooser = gtk::FileChooserDialog::with_buttons(
            Some("Export Process List"),
            Some(&self.window),
            gtk::FileChooserAction::Save,
            &[
                ("_Cancel", ResponseType::Cancel),
                ("_Save", ResponseType::Accept),
            ],
        );
        chooser.set_do_overwrite_confirmation(true);
        chooser.set_current_name(&local_time(now(), "processes-%Y%m%d-%H%M%S.csv"));
        let filter = gtk::FileFilter::new();
        filter.set_name(Some("Comma separated values"));
        filter.add_pattern("*.csv");
        chooser.add_filter(filter);
        let accepted = chooser.run() == ResponseType::Accept;
        let path = chooser.filename().filter(|_| accepted);
        chooser.close();
        let Some(path) = path else { return };
        match self.procs.export_csv(&path) {
            Ok(count) => self.set_status(&format!(
                "Exported {count} processes to {}.",
                path.display()
            )),
            Err(e) => {
                let title = "Could not write the file.";
                dialogs::show_error(Some(&self.window), title, &e.to_string());
            }
        }
    }

    fn copy_processes(&self) {
        self.set_status(&match self.procs.copy_rows(false) {
            0 => "There is nothing to copy.".into(),
            n => format!("Copied {n} processes to the clipboard."),
        });
    }

    pub fn go_to_process(&self, pid: i32) {
        self.notebook.set_current_page(Some(PROCESSES));
        self.procs.all_users.set_active(true);
        self.procs.search.set_text("");
        self.procs.refresh();
        self.procs.focus_pid(pid);
        self.set_status(&format!("Selected PID {pid}."));
    }

    pub fn filter_processes(&self, text: &str) {
        self.notebook.set_current_page(Some(PROCESSES));
        self.procs.all_users.set_active(true);
        self.procs.search.set_text(text);
    }

    pub fn set_status(&self, message: &str) {
        self.status.set_text(message);
        self.status_until.set(Some(Instant::now() + STATUS_TIME));
    }

    // -- lifecycle -----------------------------------------------------------

    fn quit(&self) {
        if let Some(app) = self.window.application() {
            app.quit();
        }
    }

    fn on_key(&self, event: &gdk::EventKey) -> bool {
        use gdk::keys::constants as key;
        let ctrl = event.state().contains(gdk::ModifierType::CONTROL_MASK);
        match event.keyval() {
            key::F5 => self.feed.refresh_now(),
            key::f | key::F if ctrl => {
                self.notebook.set_current_page(Some(PROCESSES));
                self.procs.search.grab_focus();
            }
            key::n | key::N if ctrl => self.new_task(),
            key::q | key::Q | key::w | key::W if ctrl => self.quit(),
            key::Escape
                if self.notebook.current_page() == Some(PROCESSES)
                    && !self.procs.search.text().is_empty() =>
            {
                self.procs.search.set_text("");
            }
            _ => return false,
        }
        true
    }

    /// Once: by the time the application shuts down a closed window has no
    /// size left to save.
    pub fn save_state(&self) {
        if self.saved.replace(true) {
            return;
        }
        let size = self.window.size();
        self.procs.save_state();
        self.perf.save_state();
        let mut cfg = self.ctx.cfg_mut();
        if !cfg.maximised {
            cfg.window = size;
        }
        cfg.save();
    }
}
