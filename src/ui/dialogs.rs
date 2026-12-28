//! Secondary windows: process properties, affinity, Run..., column chooser.
//!
//! The modal ones run a main loop of their own until they are answered, so
//! nothing may be borrowed across a call to them.

use std::collections::BTreeSet;
use std::path::Path;

use gtk::prelude::*;
use gtk::{gdk, glib, pango, ResponseType};

use super::context::dim_label;
use crate::backend::properties;
use crate::backend::util::is_executable;
use crate::{APP_NAME, VERSION};

type Parent<'a> = Option<&'a gtk::ApplicationWindow>;

fn destroy(widget: &impl IsA<gtk::Widget>) {
    // SAFETY: every caller is done with the widget, and holds no pointer
    // into it that outlives this call.
    unsafe { widget.destroy() }
}

/// Text that is lined up in columns.
fn mono_page(text: &str) -> gtk::ScrolledWindow {
    let view = gtk::TextView::builder()
        .editable(false)
        .monospace(true)
        .left_margin(8)
        .right_margin(8)
        .top_margin(6)
        .build();
    if let Some(buffer) = view.buffer() {
        // What /proc holds may contain NULs, which GTK takes as the end.
        buffer.set_text(&text.replace('\0', " "));
    }
    let scroller = gtk::ScrolledWindow::builder().build();
    scroller.add(&view);
    scroller
}

fn grid_page(rows: &[(&str, String)]) -> gtk::ScrolledWindow {
    let grid = gtk::Grid::builder()
        .row_spacing(6)
        .column_spacing(14)
        .border_width(12)
        .build();
    for (i, (label, value)) in (0..).zip(rows) {
        let key = dim_label(label);
        key.set_xalign(1.0);
        let value = gtk::Label::builder()
            .label(value.replace('\0', " "))
            .xalign(0.0)
            .selectable(true)
            .wrap(true)
            .wrap_mode(pango::WrapMode::WordChar)
            .max_width_chars(64)
            .build();
        grid.attach(&key, 0, i, 1, 1);
        grid.attach(&value, 1, i, 1, 1);
    }
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .build();
    scroller.add(&grid);
    scroller
}

fn sub_window(parent: Parent, title: &str, width: i32, height: i32) -> gtk::Window {
    let window = gtk::Window::builder()
        .title(title)
        .default_width(width)
        .default_height(height)
        .type_hint(gdk::WindowTypeHint::Dialog)
        .build();
    window.set_transient_for(parent);
    window
}

/// Everything /proc knows about one process, in one place.
pub fn show_properties(parent: Parent, pid: i32) {
    let window = sub_window(parent, &format!("Properties - PID {pid}"), 620, 520);
    let notebook = gtk::Notebook::new();
    notebook.set_border_width(6);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.pack_start(&notebook, true, true, 0);
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    buttons.set_border_width(8);
    let refresh = gtk::Button::with_mnemonic("_Refresh");
    let pages = notebook.clone();
    refresh.connect_clicked(move |_| fill_properties(&pages, pid));
    buttons.pack_start(&refresh, false, false, 0);
    let close = gtk::Button::with_mnemonic("_Close");
    close.connect_clicked(glib::clone!(@weak window => move |_| window.close()));
    buttons.pack_end(&close, false, false, 0);
    content.pack_start(&buttons, false, false, 0);
    window.add(&content);
    fill_properties(&notebook, pid);
    window.show_all();
}

fn fill_properties(notebook: &gtk::Notebook, pid: i32) {
    let current = notebook.current_page();
    for child in notebook.children() {
        notebook.remove(&child);
    }
    let add = |page: gtk::ScrolledWindow, title: &str| {
        notebook.append_page(&page, Some(&gtk::Label::new(Some(title))));
    };
    match properties::read(pid) {
        Some(p) => {
            add(grid_page(&p.general), "General");
            if !p.memory.is_empty() {
                add(grid_page(&p.memory), "Memory");
            }
            for (title, text) in &p.pages {
                add(mono_page(text), title);
            }
        }
        None => add(
            grid_page(&[("", format!("Process {pid} has exited."))]),
            "General",
        ),
    }
    notebook.show_all();
    notebook.set_current_page(current.filter(|&page| page < notebook.n_pages()));
}

pub fn show_output(parent: Parent, title: &str, text: &str) {
    let window = sub_window(parent, title, 760, 460);
    window.add(&mono_page(text));
    window.show_all();
}

/// A modal dialog with Cancel and OK, and its content area.
fn ok_cancel(parent: Parent, title: &str) -> (gtk::Dialog, gtk::Box) {
    let dialog = gtk::Dialog::with_buttons(
        Some(title),
        parent,
        gtk::DialogFlags::MODAL,
        &[("_Cancel", ResponseType::Cancel), ("_OK", ResponseType::Ok)],
    );
    dialog.set_default_response(ResponseType::Ok);
    let area = dialog.content_area();
    area.set_border_width(12);
    area.set_spacing(8);
    (dialog, area)
}

fn ask(dialog: &gtk::Dialog) -> bool {
    dialog.show_all();
    dialog.run() == ResponseType::Ok
}

/// Which logical CPUs a process may run on. None when nothing is to change.
pub fn choose_affinity(
    parent: Parent,
    (name, pid): (&str, i32),
    allowed: &[usize],
    cpus: usize,
) -> Option<Vec<usize>> {
    let (dialog, area) = ok_cancel(parent, &format!("Processor affinity - {name}"));
    let label = gtk::Label::builder().xalign(0.0).build();
    label.set_markup(&format!(
        "Allow <b>{}</b> (PID {pid}) to run on:",
        glib::markup_escape_text(name)
    ));
    area.pack_start(&label, false, false, 0);

    let grid = gtk::Grid::builder()
        .row_spacing(2)
        .column_spacing(16)
        .build();
    let rows = if cpus > 8 {
        cpus.div_ceil(4)
    } else {
        cpus.max(1)
    };
    let checks: Vec<gtk::CheckButton> = (0..cpus)
        .map(|i| {
            let check = gtk::CheckButton::with_label(&format!("CPU {i}"));
            check.set_active(allowed.contains(&i));
            grid.attach(&check, (i / rows) as i32, (i % rows) as i32, 1, 1);
            check
        })
        .collect();
    area.pack_start(&grid, true, true, 0);

    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    for (label, value) in [("All", true), ("None", false)] {
        let button = gtk::Button::with_label(label);
        let checks = checks.clone();
        button.connect_clicked(move |_| checks.iter().for_each(|c| c.set_active(value)));
        buttons.pack_start(&button, false, false, 0);
    }
    area.pack_start(&buttons, false, false, 0);

    let ok = ask(&dialog);
    let chosen: Vec<usize> = (0..cpus).filter(|&i| checks[i].is_active()).collect();
    destroy(&dialog);
    (ok && !chosen.is_empty()).then_some(chosen)
}

fn path_binaries() -> BTreeSet<String> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .filter_map(|dir| std::fs::read_dir(dir).ok())
        .flat_map(|dir| dir.flatten())
        .filter(|entry| is_executable(Path::new(&entry.path())))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect()
}

/// File > New Task (Run...) - the XP 'Create New Task' box. Returns the
/// command, and whether it goes through the shell.
pub fn choose_task(parent: Parent) -> Option<(String, bool)> {
    let (dialog, area) = ok_cancel(parent, "Create New Task");
    let label = gtk::Label::builder()
        .label("Type the name of a program, and Tanks Manager will start it for you.")
        .xalign(0.0)
        .wrap(true)
        .build();
    area.pack_start(&label, false, false, 0);

    let store = gtk::ListStore::new(&[glib::Type::STRING]);
    for name in path_binaries().iter().take(4000) {
        store.insert_with_values(None, &[(0, name)]);
    }
    let completion = gtk::EntryCompletion::new();
    completion.set_model(Some(&store));
    completion.set_text_column(0);
    completion.set_inline_completion(true);
    let entry = gtk::Entry::builder()
        .activates_default(true)
        .width_chars(40)
        .completion(&completion)
        .build();
    area.pack_start(&entry, false, false, 0);
    let shell = gtk::CheckButton::with_label("Run through the shell (allows pipes and $VARS)");
    area.pack_start(&shell, false, false, 0);

    let ok = ask(&dialog);
    let answer = (entry.text().to_string(), shell.is_active());
    destroy(&dialog);
    ok.then_some(answer)
}

/// View > Select Columns..., straight out of Windows. `columns` are
/// (id, title); the name is always there.
pub fn choose_columns(
    parent: Parent,
    columns: &[(&str, &str)],
    visible: &[String],
) -> Option<Vec<String>> {
    let (dialog, area) = ok_cancel(parent, "Select Columns");
    dialog.set_default_size(320, 420);
    let label = gtk::Label::builder()
        .label("Select the columns that will appear on the Processes tab.")
        .xalign(0.0)
        .wrap(true)
        .build();
    area.pack_start(&label, false, false, 0);

    let list = gtk::Box::new(gtk::Orientation::Vertical, 2);
    let checks: Vec<(&str, gtk::CheckButton)> = columns
        .iter()
        .map(|&(id, title)| {
            let check = gtk::CheckButton::with_label(title);
            check.set_active(id == "name" || visible.iter().any(|v| v == id));
            check.set_sensitive(id != "name");
            list.pack_start(&check, false, false, 0);
            (id, check)
        })
        .collect();
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .shadow_type(gtk::ShadowType::In)
        .build();
    scroller.add(&list);
    area.pack_start(&scroller, true, true, 0);

    let ok = ask(&dialog);
    let chosen = checks
        .iter()
        .filter(|(_, check)| check.is_active())
        .map(|(id, _)| id.to_string())
        .collect();
    destroy(&dialog);
    ok.then_some(chosen)
}

fn message(
    parent: Parent,
    kind: gtk::MessageType,
    buttons: gtk::ButtonsType,
    title: &str,
    body: &str,
) -> gtk::MessageDialog {
    let dialog = gtk::MessageDialog::new(parent, gtk::DialogFlags::MODAL, kind, buttons, title);
    dialog.set_secondary_text(Some(body).filter(|b| !b.is_empty()));
    dialog
}

/// Whether to go ahead with something that cannot be undone.
pub fn warn(parent: Parent, title: &str, body: &str) -> bool {
    let (kind, buttons) = (gtk::MessageType::Warning, gtk::ButtonsType::OkCancel);
    let dialog = message(parent, kind, buttons, title, body);
    let ok = dialog.run() == ResponseType::Ok;
    destroy(&dialog);
    ok
}

/// (go ahead, never ask again)
pub fn confirm_end(parent: Parent, title: &str, body: &str) -> (bool, bool) {
    let (kind, buttons) = (gtk::MessageType::Warning, gtk::ButtonsType::None);
    let dialog = message(parent, kind, buttons, title, body);
    dialog.add_button("_Cancel", ResponseType::Cancel);
    let end = dialog.add_button("_End Process", ResponseType::Ok);
    end.style_context().add_class("destructive-action");
    dialog.set_default_response(ResponseType::Cancel);
    let check = gtk::CheckButton::with_label("Do not ask me again");
    check.set_margin_top(8);
    dialog.content_area().pack_start(&check, false, false, 0);
    check.show();
    let answer = (dialog.run() == ResponseType::Ok, check.is_active());
    destroy(&dialog);
    answer
}

pub fn show_error(parent: Parent, title: &str, body: &str) {
    let (kind, buttons) = (gtk::MessageType::Error, gtk::ButtonsType::Close);
    let dialog = message(parent, kind, buttons, title, body);
    dialog.run();
    destroy(&dialog);
}

pub fn show_about(parent: Parent) {
    let dialog = gtk::AboutDialog::builder()
        .program_name(APP_NAME)
        .version(VERSION)
        .comments(
            "A system monitor in the shape of the Windows XP / 7 Task Manager,\n\
             built with GTK 3 so it looks and themes like the rest of your desktop.",
        )
        .logo_icon_name("utilities-system-monitor")
        .license_type(gtk::License::Gpl30)
        .website(env!("CARGO_PKG_REPOSITORY"))
        .modal(true)
        .build();
    dialog.set_transient_for(parent);
    dialog.run();
    destroy(&dialog);
}
