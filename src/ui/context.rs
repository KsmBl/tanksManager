//! What every tab shares: the settings, the machine on show, and the way back
//! to the window.

use std::cell::{Ref, RefCell, RefMut};
use std::rc::{Rc, Weak};
use std::sync::Arc;

use gtk::glib;
use gtk::prelude::*;

use super::window::MainWindow;
use crate::backend::config::Config;
use crate::backend::icons::IconIndex;
use crate::backend::machine::Machine;

pub struct Ctx {
    cfg: RefCell<Config>,
    pub machine: Arc<Machine>,
    window: RefCell<Weak<MainWindow>>,
    icons: IconIndex,
    resolved: RefCell<std::collections::HashMap<String, String>>,
}

impl Ctx {
    pub fn new(cfg: Config, machine: Arc<Machine>) -> Rc<Self> {
        Rc::new(Ctx {
            cfg: RefCell::new(cfg),
            machine,
            window: RefCell::new(Weak::new()),
            icons: IconIndex::build(),
            resolved: RefCell::default(),
        })
    }

    /// Never held across a call into GTK: a signal handler may want it too.
    pub fn cfg(&self) -> Ref<'_, Config> {
        self.cfg.borrow()
    }

    pub fn cfg_mut(&self) -> RefMut<'_, Config> {
        self.cfg.borrow_mut()
    }

    pub fn set_window(&self, window: &Rc<MainWindow>) {
        *self.window.borrow_mut() = Rc::downgrade(window);
    }

    /// None while the window is being built, and once it is gone.
    pub fn window(&self) -> Option<Rc<MainWindow>> {
        self.window.borrow().upgrade()
    }

    pub fn toplevel(&self) -> Option<gtk::ApplicationWindow> {
        self.window().map(|w| w.window.clone())
    }

    pub fn set_status(&self, message: &str) {
        if let Some(window) = self.window() {
            window.set_status(message);
        }
    }

    pub fn queue_selection_status(&self) {
        if let Some(window) = self.window() {
            window.queue_selection_status();
        }
    }

    /// An icon name that the current theme can actually render.
    pub fn icon_for(&self, name: &str, exe: &str) -> String {
        if let Some(icon) = self.resolved.borrow().get(name) {
            return icon.clone();
        }
        let theme = gtk::IconTheme::default();
        let icon = self
            .icons
            .candidates(name, exe)
            .into_iter()
            .find(|icon| theme.as_ref().is_some_and(|t| t.has_icon(icon)))
            .unwrap_or_else(|| "application-x-executable".into());
        // Before the index is ready the answer is only a guess.
        if self.icons.ready() {
            self.resolved
                .borrow_mut()
                .insert(name.to_string(), icon.clone());
        }
        icon
    }
}

/// Do something slow off the main loop, and hand the result back on it.
pub fn in_background<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(T) + 'static,
) {
    let (tx, rx) = async_channel::bounded(1);
    std::thread::spawn(move || {
        let _ = tx.send_blocking(work());
    });
    glib::MainContext::default().spawn_local(async move {
        if let Ok(result) = rx.recv().await {
            done(result);
        }
    });
}

/// "1 window", "2 windows"
pub fn plural(count: usize, noun: &str) -> String {
    format!("{count} {noun}{}", if count == 1 { "" } else { "s" })
}

/// A dim, left-aligned label.
pub fn dim_label(text: &str) -> gtk::Label {
    let label = gtk::Label::builder().label(text).xalign(0.0).build();
    label.style_context().add_class("dim-label");
    label
}

/// The row of buttons along the bottom of a tab.
pub fn footer() -> gtk::Box {
    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    footer.set_border_width(6);
    footer.set_margin_top(0);
    footer
}
