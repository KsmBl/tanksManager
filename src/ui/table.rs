//! What the list views have in common, and the keyed table behind the
//! Applications, Users and Services tabs.
//!
//! Rows are matched on a stable key and updated in place, so selection and
//! scroll position survive the once-a-second refresh.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gtk::prelude::*;
use gtk::{gdk, glib, pango};

/// One value of a row.
#[derive(Clone, Debug, PartialEq)]
pub enum Cell {
    Text(String),
    Int(i32),
    Size(u64),
    Real(f64),
}

impl From<&str> for Cell {
    fn from(text: &str) -> Self {
        Cell::Text(text.into())
    }
}

impl Cell {
    pub fn value(&self) -> glib::Value {
        match self {
            Cell::Text(v) => v.to_value(),
            Cell::Int(v) => v.to_value(),
            Cell::Size(v) => v.to_value(),
            Cell::Real(v) => v.to_value(),
        }
    }
}

/// What a column holds, and how that is shown.
#[derive(Clone, Copy)]
pub enum Format {
    Plain,
    Named(fn(&str) -> String),
    Int(fn(i32) -> String),
    Size(fn(u64) -> String),
    Real(fn(f64) -> String),
}

impl Format {
    pub fn kind(self) -> glib::Type {
        match self {
            Format::Plain | Format::Named(_) => glib::Type::STRING,
            Format::Int(_) => glib::Type::I32,
            Format::Size(_) => glib::Type::U64,
            Format::Real(_) => glib::Type::F64,
        }
    }

    pub fn show(self, value: &glib::Value) -> String {
        match self {
            Format::Plain => value.get().unwrap_or_default(),
            Format::Named(f) => f(value.get().unwrap_or_default()),
            Format::Int(f) => f(value.get().unwrap_or_default()),
            Format::Size(f) => f(value.get().unwrap_or_default()),
            Format::Real(f) => f(value.get().unwrap_or_default()),
        }
    }
}

/// A column showing model column `index`, sortable by it, with the icon named
/// in model column `icon` before the text.
pub fn view_column(
    title: &str,
    format: Format,
    index: u32,
    width: i32,
    right: bool,
    icon: Option<u32>,
) -> gtk::TreeViewColumn {
    let column = gtk::TreeViewColumn::new();
    column.set_title(title);
    column.set_resizable(true);
    column.set_sizing(gtk::TreeViewColumnSizing::Fixed);
    column.set_fixed_width(width);
    column.set_min_width(40);
    if let Some(icon) = icon {
        let pix = gtk::CellRendererPixbuf::new();
        pix.set_stock_size(gtk::IconSize::Menu);
        TreeViewColumnExt::pack_start(&column, &pix, false);
        TreeViewColumnExt::add_attribute(&column, &pix, "icon-name", icon as i32);
    }
    let cell = gtk::CellRendererText::new();
    cell.set_ellipsize(pango::EllipsizeMode::End);
    if right {
        cell.set_xalign(1.0);
    }
    TreeViewColumnExt::pack_start(&column, &cell, true);
    if let Format::Plain = format {
        TreeViewColumnExt::add_attribute(&column, &cell, "text", index as i32);
    } else {
        TreeViewColumnExt::set_cell_data_func(
            &column,
            &cell,
            Some(Box::new(move |_, cell, model, iter| {
                let text = format.show(&model.value(iter, index as i32));
                cell.set_property("text", text);
            })),
        );
    }
    column.set_sort_column_id(index as i32);
    column
}

/// A right click selects the row under it, unless it is already part of the
/// selection, and then `popup` is called.
pub fn connect_secondary_click(view: &gtk::TreeView, popup: impl Fn(&gdk::EventButton) + 'static) {
    view.connect_button_press_event(move |view, event| {
        if event.button() != gdk::BUTTON_SECONDARY {
            return glib::Propagation::Proceed;
        }
        let (x, y) = event.position();
        let selection = view.selection();
        if let Some((Some(path), ..)) = view.path_at_pos(x as i32, y as i32) {
            if !selection.path_is_selected(&path) {
                selection.unselect_all();
                selection.select_path(&path);
            }
        }
        popup(event);
        glib::Propagation::Stop
    });
}

pub struct Column {
    title: &'static str,
    format: Format,
    width: i32,
    right: bool,
    expand: bool,
    icon: bool,
}

impl Column {
    pub fn text(title: &'static str, width: i32) -> Self {
        Column {
            title,
            format: Format::Plain,
            width,
            right: false,
            expand: false,
            icon: false,
        }
    }

    pub fn number(title: &'static str, width: i32, format: Format) -> Self {
        Column {
            format,
            right: true,
            ..Column::text(title, width)
        }
    }

    pub fn left(self) -> Self {
        Column {
            right: false,
            ..self
        }
    }

    pub fn expand(self) -> Self {
        Column {
            expand: true,
            ..self
        }
    }

    /// Show the row's icon in this column.
    pub fn with_icon(self) -> Self {
        Column { icon: true, ..self }
    }
}

pub struct Row {
    pub key: String,
    /// An icon name, "" where the table has none.
    pub icon: String,
    pub cells: Vec<Cell>,
}

type Known = HashMap<String, (gtk::TreeIter, String, Vec<Cell>)>;

// Model columns 0 and 1 are the key and the icon.
const FIRST: u32 = 2;

pub struct KeyedTable {
    pub root: gtk::ScrolledWindow,
    pub view: gtk::TreeView,
    store: gtk::ListStore,
    rows: RefCell<Known>,
}

impl KeyedTable {
    /// `sort` is a column and whether it is descending.
    pub fn new(columns: &[Column], sort: (u32, bool), multiple: bool) -> Rc<Self> {
        let mut kinds = vec![glib::Type::STRING; FIRST as usize];
        kinds.extend(columns.iter().map(|c| c.format.kind()));
        let store = gtk::ListStore::new(&kinds);
        let view = gtk::TreeView::with_model(&store);
        view.set_enable_search(false);
        view.selection().set_mode(if multiple {
            gtk::SelectionMode::Multiple
        } else {
            gtk::SelectionMode::Browse
        });
        for (index, c) in (FIRST..).zip(columns) {
            let icon = c.icon.then_some(1);
            let column = view_column(c.title, c.format, index, c.width, c.right, icon);
            column.set_expand(c.expand);
            view.append_column(&column);
        }
        store.set_sort_column_id(
            gtk::SortColumn::Index(sort.0 + FIRST),
            if sort.1 {
                gtk::SortType::Descending
            } else {
                gtk::SortType::Ascending
            },
        );
        let root = gtk::ScrolledWindow::builder()
            .shadow_type(gtk::ShadowType::In)
            .border_width(6)
            .build();
        root.add(&view);
        Rc::new(KeyedTable {
            root,
            view,
            store,
            rows: RefCell::default(),
        })
    }

    pub fn sync(&self, rows: Vec<Row>) {
        let mut known = self.rows.borrow_mut();
        let mut seen = HashSet::new();
        for row in rows {
            seen.insert(row.key.clone());
            let (iter, icon, cells) = known.entry(row.key).or_insert_with_key(|key| {
                let iter = self.store.append();
                self.store.set_value(&iter, 0, &key.to_value());
                (iter, String::new(), Vec::new())
            });
            if *icon != row.icon {
                self.store.set_value(iter, 1, &row.icon.to_value());
                *icon = row.icon;
            }
            for (i, cell) in row.cells.iter().enumerate() {
                if cells.get(i) != Some(cell) {
                    self.store.set_value(iter, i as u32 + FIRST, &cell.value());
                }
            }
            *cells = row.cells;
        }
        known.retain(|key, (iter, ..)| {
            let keep = seen.contains(key);
            if !keep {
                self.store.remove(iter);
            }
            keep
        });
    }

    pub fn selected_keys(&self) -> Vec<String> {
        let (paths, model) = self.view.selection().selected_rows();
        paths
            .iter()
            .filter_map(|path| model.value(&model.iter(path)?, 0).get().ok())
            .collect()
    }
}
