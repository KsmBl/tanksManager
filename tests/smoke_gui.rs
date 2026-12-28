//! Build the whole window once, let it settle, and shut it down.
//!
//! With --remote, the window shows another machine: this one again, reached
//! through `tanksmanager --serve` on a pipe, as `--remote HOST` reaches it by
//! ssh.
//!
//! This needs a display and a GTK main loop, so it is a program of its own
//! rather than a set of test functions. It exists because the bugs that
//! actually got shipped here were construction-order bugs - a GtkStack child
//! selected before it was shown, an option applied before the cards existed -
//! and none of them is reachable from a parser test. A panic in a signal
//! handler aborts, and so does a GTK critical, so exiting with zero means
//! neither happened.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gtk::glib;
use gtk::prelude::*;
use tanksmanager::backend::config::Config;
use tanksmanager::backend::machine::Machine;
use tanksmanager::backend::remote::Remote;
use tanksmanager::backend::windows::{Backend, WindowInfo};
use tanksmanager::ui::window::{MainWindow, APPLICATIONS, PERFORMANCE, PROCESSES};

fn pump() {
    while gtk::events_pending() {
        gtk::main_iteration();
    }
}

/// Run the main loop until `done`, or fail.
fn pump_until(what: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(10), "never: {what}");
        pump();
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn pump_for(seconds: f64) {
    let start = Instant::now();
    while start.elapsed().as_secs_f64() < seconds {
        pump();
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn check_remote(window: &MainWindow, name: &str) {
    // This machine's windows, users and services are not shown.
    let shown: Vec<String> = (0..window.notebook.n_pages())
        .filter_map(|i| window.notebook.nth_page(Some(i)))
        .filter(|page| page.get_visible())
        .filter_map(|page| window.notebook.tab_label_text(&page))
        .map(String::from)
        .collect();
    assert_eq!(shown, ["Processes", "Performance"]);
    assert!(window.window.title().unwrap().contains(name));
    assert!(!window.last.borrow().as_ref().unwrap().procs.is_empty());
    assert!(!window.new_task_item.is_sensitive());

    // A slow answer must not hold up the window.
    let answer = Rc::new(RefCell::new(None));
    let slot = answer.clone();
    let asked = Instant::now();
    window.procs.ask(
        |machine| {
            std::thread::sleep(Duration::from_millis(500));
            machine.get_affinity(std::process::id() as i32)
        },
        move |cpus| *slot.borrow_mut() = Some(cpus),
    );
    assert!(asked.elapsed().as_secs_f64() < 0.3, "the window waited");
    pump_until("an answer", || answer.borrow().is_some());
    assert!(!answer.take().flatten().unwrap().is_empty());
}

fn check_processes(window: &MainWindow) {
    let procs = &window.procs;
    window.notebook.set_current_page(Some(PROCESSES));
    pump_until("processes", || procs.shown_pids().len() > 2);
    window.feed.refresh_now();
    let mut columns = procs.visible_columns();
    columns.extend(["gpu", "unit", "cmd", "read", "write"].map(String::from));
    procs.show_columns(&columns);
    let rows = procs.export_rows(false);
    assert_eq!(rows.len(), procs.shown_pids().len() + 1);
    assert!(rows
        .iter()
        .all(|r| r.len() == procs.visible_columns().len()));

    // The tree holds the same processes as the list, and back.
    let flat = procs.shown_pids().len();
    procs.tree_toggle.set_active(true);
    pump();
    let tree = procs.export_rows(false).len() - 1;
    assert_eq!(tree, procs.shown_pids().len());
    assert!(tree.abs_diff(flat) < flat / 2);
    let me = std::process::id();
    procs.search.set_text(&me.to_string());
    pump_until("the filter", || procs.shown_pids().len() < tree);
    assert!(procs.shown_pids().contains(&(me as i32)));
    procs.search.set_text("");
    pump_until("everything again", || procs.shown_pids().len() > flat / 2);
    procs.tree_toggle.set_active(false);
    pump();

    // Selecting several rows totals them in the status bar.
    let pids: Vec<i32> = procs.shown_pids().into_iter().take(2).collect();
    procs.select_pids(&pids);
    pump();
    assert!(window.selection_box.get_visible(), "no selection total");
    let text = window.selection.text();
    assert!(text.starts_with("2 processes selected:"), "{text}");
    procs.select_pids(&pids[..1]);
    pump();
    assert!(!window.selection_box.get_visible());
}

fn find<T: IsA<gtk::Widget>>(
    root: &impl IsA<gtk::Widget>,
    wanted: &dyn Fn(&T) -> bool,
) -> Option<T> {
    let root = root.upcast_ref::<gtk::Widget>();
    if let Some(found) = root.downcast_ref::<T>().filter(|w| wanted(w)) {
        return Some(found.clone());
    }
    let children = root.downcast_ref::<gtk::Container>()?.children();
    children.iter().find_map(|child| find(child, wanted))
}

fn toplevel<T: IsA<gtk::Widget>>(wanted: &dyn Fn(&T) -> bool) -> Option<T> {
    let mut all = gtk::Window::list_toplevels().into_iter();
    all.find_map(|w| find(&w, wanted))
}

/// Answer the next modal dialog, which holds up whoever opened it.
fn answer_next(response: gtk::ResponseType, look: impl Fn(&gtk::Dialog) + 'static) {
    glib::timeout_add_local(Duration::from_millis(50), move || {
        let Some(dialog) = toplevel::<gtk::Dialog>(&|d| d.is_visible()) else {
            return glib::ControlFlow::Continue;
        };
        look(&dialog);
        dialog.response(response);
        glib::ControlFlow::Break
    });
}

fn nice_of(pid: u32) -> i32 {
    tanksmanager::backend::procs::read_stat(pid as i32).map_or(99, |s| s.nice)
}

/// The dialogs and the context menu, with a process nobody will miss.
fn check_actions(window: &MainWindow, remote: bool) {
    let mut child = std::process::Command::new("sleep")
        .arg("300")
        .spawn()
        .unwrap();
    let pid = child.id();
    let procs = &window.procs;
    window.notebook.set_current_page(Some(PROCESSES));
    window.feed.refresh_now();
    pump_until("the child", || procs.shown_pids().contains(&(pid as i32)));
    procs.select_pids(&[pid as i32]);
    pump();
    assert_eq!(procs.selected_pids(), [pid as i32]);
    assert_eq!(procs.export_rows(true).len(), 2);

    let view = find::<gtk::TreeView>(&procs.root, &|_| true).unwrap();
    // Open the context menu, choose an item by its path, and close it again.
    let choose = |path: &[&str]| {
        assert!(view.emit_by_name::<bool>("popup-menu", &[]));
        pump();
        let named = |label: &str| {
            let label = label.to_string();
            move |i: &gtk::MenuItem| i.label().as_deref() == Some(label.as_str())
        };
        let mut item = toplevel(&named(path[0])).expect(path[0]);
        for label in &path[1..] {
            item = find(&item.submenu().unwrap(), &named(label)).expect(label);
        }
        item.activate();
        for window in gtk::Window::list_toplevels() {
            if let Some(menu) = find::<gtk::Menu>(&window, &|_| true) {
                menu.popdown();
            }
        }
    };
    choose(&["Set _Priority", "Below normal"]);
    pump_until("the new priority", || nice_of(pid) == 5);

    answer_next(gtk::ResponseType::Ok, |dialog| {
        let cpu = |i: &str| {
            let label = format!("CPU {i}");
            find::<gtk::CheckButton>(dialog, &|c| c.label().as_deref() == Some(&label)).unwrap()
        };
        let none = find::<gtk::Button>(dialog, &|b| b.label().as_deref() == Some("None"));
        none.unwrap().clicked();
        cpu("0").set_active(true);
    });
    choose(&["Set _Affinity..."]);
    pump_until("the new affinity", || {
        tanksmanager::backend::actions::get_affinity(pid as i32) == Some(vec![0])
    });

    if !remote {
        choose(&["P_roperties"]);
        let title = format!("Properties - PID {pid}");
        let properties = toplevel::<gtk::Window>(&|w| w.title().as_deref() == Some(&title));
        let properties = properties.expect("no properties window");
        let pages = find::<gtk::Notebook>(&properties, &|_| true).unwrap();
        assert_eq!(pages.n_pages(), 7);
        pump();
        properties.close();
        pump();
    }

    // Turned down, and then agreed to for good.
    let end = |b: &gtk::Button| b.label().as_deref() == Some("_End Process");
    let end = find::<gtk::Button>(&procs.root, &end).unwrap();
    answer_next(gtk::ResponseType::Cancel, |_| {});
    end.clicked();
    pump_for(0.2);
    assert!(child.try_wait().unwrap().is_none(), "ended all the same");
    answer_next(gtk::ResponseType::Ok, |dialog| {
        find::<gtk::CheckButton>(dialog, &|_| true)
            .unwrap()
            .set_active(true);
    });
    end.clicked();
    let ended = RefCell::new(child);
    pump_until("the end of the child", || {
        ended.borrow_mut().try_wait().unwrap().is_some()
    });
    assert!(!window.confirm_item.is_active());
}

/// The Applications tab, with windows this machine need not have.
fn check_applications(window: &MainWindow) {
    let of_this = |i: i32| WindowInfo {
        handle: i.to_string(),
        title: format!("Window {i}"),
        pid: std::process::id() as i32,
        app_id: "fake".into(),
        workspace: "1".into(),
        ..Default::default()
    };
    window
        .apps
        .set_backend(Backend::Fixed(vec![of_this(0), of_this(1)]));
    window.notebook.set_current_page(Some(APPLICATIONS));
    pump();
    window.apps.refresh();
    window.apps.table.view.selection().select_all();
    pump();
    let (count, _, rss) = window.apps.selection_usage();
    assert_eq!(count, 2);
    // Both windows are of one process, which must not be counted twice.
    let last = window.last.borrow();
    let me = last.as_ref().unwrap().procs.iter();
    let own = me.filter(|p| p.pid == std::process::id() as i32);
    let own = own.map(|p| p.rss).sum::<u64>();
    assert!(rss >= own && rss < own * 2, "{rss} for a process of {own}");
    assert!(window.selection.text().starts_with("2 windows selected:"));
}

/// Tank Mode: arm every graph, fire a round through one, and stand down.
fn check_tank_mode(window: &MainWindow) {
    // A graph that is not on screen is never drawn, and only drawing lands a
    // round.
    window.notebook.set_current_page(Some(PERFORMANCE));
    pump();
    window.tank_item.set_active(true);
    let graphs = window.perf.graphs();
    assert!(!graphs.is_empty() && graphs.iter().all(|g| g.tank_mode()));
    let target = graphs.iter().find(|g| g.widget().is_mapped());
    let target = target.expect("no graph on the visible card is mapped");
    let area = target.widget();
    let (w, h) = (area.allocated_width(), area.allocated_height());
    target.fire_at(f64::from(w) * 0.6, f64::from(h) * 0.4);
    pump_until("a crater", || !target.holes().is_empty());
    let before = target.holes()[0];
    target.push(&[0.5], None);
    target.push(&[0.5], None);
    // The damage travels with the readings it was done to.
    assert_eq!(target.holes()[0], (before.0 - 2.0, before.1));
    pump_for(0.5);
    // And the popup, on a plate that is on fire.
    target.set_hover(Some(f64::from(w) * 0.9));
    pump_for(0.1);
    target.set_hover(None);
    window.tank_item.set_active(false);
    assert!(graphs.iter().all(|g| !g.tank_mode()));
}

fn main() {
    // This drives the real window, and saving its state over whatever the
    // person running it had configured would be a rude way to run a test.
    let scratch = std::env::temp_dir().join(format!("tanksmanager-smoke-{}", std::process::id()));
    std::env::set_var("XDG_CONFIG_HOME", &scratch);
    std::env::set_var("G_DEBUG", "fatal-criticals");

    let remote = std::env::args().any(|a| a == "--remote");
    let machine = if remote {
        let serve = [env!("CARGO_BIN_EXE_tanksmanager"), "--serve"].map(String::from);
        Machine::Remote(Remote::start("smoke", &serve).unwrap())
    } else {
        Machine::local()
    };
    let machine = Arc::new(machine);
    let app = gtk::Application::new(
        Some("de.synthelicz.TanksManagerSmoke"),
        gtk::gio::ApplicationFlags::NON_UNIQUE,
    );
    let shown = machine.clone();
    app.connect_activate(move |app| {
        let window = MainWindow::new(app, Config::open(remote), shown.clone());
        let (app, name) = (app.clone(), shown.name().to_string());
        glib::idle_add_local_once(move || {
            pump_until("a snapshot", || window.last.borrow().is_some());
            // Several tabs only fill themselves the first time they are shown.
            for page in 0..window.notebook.n_pages() {
                window.notebook.set_current_page(Some(page));
                pump_for(0.2);
            }
            if remote {
                check_remote(&window, &name);
            }
            check_processes(&window);
            check_actions(&window, remote);
            if !remote {
                check_applications(&window);
            }
            check_tank_mode(&window);
            window.feed.stop();
            window.save_state();
            app.quit();
        });
    });
    app.run_with_args::<&str>(&[]);
    machine.close();
    let settings =
        scratch
            .join("tanksmanager")
            .join(if remote { "remote.json" } else { "config.json" });
    let saved = settings.exists();
    let _ = std::fs::remove_dir_all(&scratch);
    assert!(saved, "the settings were not saved");
    println!("GUI smoke test passed.");
}
