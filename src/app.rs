//! Application entry point.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use gtk::prelude::*;
use gtk::{gio, glib};

use crate::backend::config::Config;
use crate::backend::machine::Machine;
use crate::backend::remote::{self, Remote};
use crate::ui::window::{MainWindow, TAB_NAMES};
use crate::{APP_ID, APP_NAME, VERSION};

#[derive(Default)]
struct App {
    window: RefCell<Option<Rc<MainWindow>>>,
    machine: RefCell<Option<Arc<Machine>>>,
}

pub fn main() -> i32 {
    let args: Vec<String> = std::env::args_os()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    if args[1..].iter().any(|a| a == "--serve") {
        return remote::serve(); // no window, no display: a pipe's other end
    }
    let is_remote = |a: &String| a == "--remote" || a.starts_with("--remote=");
    run(args[1..].iter().any(is_remote), &args)
}

fn add_options(app: &gtk::Application) {
    let add = |name: &str, short: char, takes: Option<&str>, help: &str| {
        let kind = match takes {
            Some(_) => glib::OptionArg::String,
            None => glib::OptionArg::None,
        };
        let short = glib::Char::try_from(short).expect("an ASCII letter");
        app.add_main_option(name, short, glib::OptionFlags::NONE, kind, help, takes);
    };
    let tabs = format!("Open a tab by name ({})", TAB_NAMES.join(", "));
    add("tab", 't', Some("NAME"), &tabs);
    let tank = "Start with Tank Mode armed (this session only)";
    add("tank-mode", '\0', None, tank);
    add("version", 'v', None, "Show the version and exit");
    let host = "Show another machine, through ssh HOST tanksmanager --serve";
    add("remote", '\0', Some("HOST"), host);
    let serve = "Sample this machine for a window elsewhere: JSON lines on stdout, requests on \
                 stdin";
    add("serve", '\0', None, serve);
}

fn run(is_remote: bool, args: &[String]) -> i32 {
    let mut flags = gio::ApplicationFlags::HANDLES_COMMAND_LINE;
    if is_remote {
        // A window of its own for another machine, next to this machine's.
        flags |= gio::ApplicationFlags::NON_UNIQUE;
    }
    let app = gtk::Application::new(Some(APP_ID), flags);
    add_options(&app);
    let state = Rc::new(App::default());

    // What can be answered, or turned down, without a window is dealt with
    // here: in the terminal it was typed into, and without a display.
    let this = state.clone();
    app.connect_handle_local_options(move |_, options| {
        if options.contains("version") {
            println!("{APP_NAME} {VERSION}");
            return 0;
        }
        if let Ok(Some(tab)) = options.lookup::<String>("tab") {
            if !TAB_NAMES.contains(&tab.to_lowercase().as_str()) {
                let known = TAB_NAMES.join(", ");
                eprintln!("Unknown tab '{tab}'; expected one of {known}");
                return 1;
            }
        }
        if let Ok(Some(host)) = options.lookup::<String>("remote") {
            match Remote::ssh(&host) {
                Ok(remote) => {
                    *this.machine.borrow_mut() = Some(Arc::new(Machine::Remote(remote)));
                }
                Err(e) => {
                    eprintln!("{e}");
                    return 1;
                }
            }
        }
        -1
    });

    let this = state.clone();
    app.connect_command_line(move |app, command_line| {
        let options = command_line.options_dict();
        let tank = options.contains("tank-mode");
        let tab = options.lookup::<String>("tab").ok().flatten();
        let tab = tab.and_then(|t| TAB_NAMES.iter().position(|n| *n == t.to_lowercase()));
        this.open(app, tab, tank);
        0
    });

    let this = state;
    app.connect_shutdown(move |_| {
        if let Some(window) = this.window.take() {
            window.feed.stop();
            window.save_state();
        }
        if let Some(machine) = this.machine.take() {
            machine.close();
        }
    });
    app.run_with_args(args).into()
}

impl App {
    /// Open the window, or bring up the one that is already there.
    fn open(&self, app: &gtk::Application, tab: Option<usize>, tank: bool) {
        let known = self.window.borrow().clone();
        let window = known.unwrap_or_else(|| {
            let machine = self
                .machine
                .borrow_mut()
                .get_or_insert_with(|| Arc::new(Machine::local()))
                .clone();
            let mut cfg = Config::open(machine.is_remote());
            if let Some(tab) = tab {
                cfg.tab = tab as i64;
            }
            // A session setting, so the flag is the only way to ask for it up
            // front; it is still never written back to the config file.
            cfg.tank_mode = tank;
            let window = MainWindow::new(app, cfg, machine);
            *self.window.borrow_mut() = Some(window.clone());
            window
        });
        if tank {
            window.tank_item.set_active(true);
        }
        if let Some(tab) = tab {
            window.notebook.set_current_page(Some(tab as u32));
        }
        window.window.present();
    }
}
