//! The Windows 10 style card strip down the left of the Performance tab.
//!
//! Each card is a live sparkline plus a name and a one-line reading;
//! selecting one swaps the detail pane on the right.

use gtk::pango;
use gtk::prelude::*;

use super::graph::{GraphOptions, HistoryGraph, Rgb};
use super::perfpanes::set_text;

pub struct ResourceCard {
    /// Carries the card's key as its widget name.
    pub row: gtk::ListBoxRow,
    pub graph: HistoryGraph,
    title: gtk::Label,
    subtitle: gtk::Label,
}

fn line() -> gtk::Label {
    gtk::Label::builder()
        .xalign(0.0)
        .ellipsize(pango::EllipsizeMode::End)
        .build()
}

impl ResourceCard {
    pub fn new(key: &str, classic: bool, colours: &[Rgb], stacked: bool) -> Self {
        let graph = HistoryGraph::new(GraphOptions {
            capacity: 70,
            height: 44,
            series: colours.len(),
            squash: false,
            hover: false,
            classic,
            grid: (6, 4),
            stacked,
            colours: colours.to_vec(),
        });
        graph.widget().set_size_request(78, 44);
        let (title, subtitle) = (line(), line());
        title.style_context().add_class("tm-card-title");
        subtitle.style_context().add_class("dim-label");

        let text = gtk::Box::new(gtk::Orientation::Vertical, 1);
        text.set_valign(gtk::Align::Center);
        text.pack_start(&title, false, false, 0);
        text.pack_start(&subtitle, false, false, 0);
        let content = gtk::Box::new(gtk::Orientation::Horizontal, 9);
        content.set_border_width(7);
        content.pack_start(graph.widget(), false, false, 0);
        content.pack_start(&text, true, true, 0);
        let row = gtk::ListBoxRow::new();
        row.set_widget_name(key);
        row.add(&content);
        ResourceCard {
            row,
            graph,
            title,
            subtitle,
        }
    }

    pub fn set_title(&self, text: &str) {
        set_text(&self.title, text);
    }

    pub fn show(&self, values: &[f64], subtitle: &str, tooltip: &str) {
        self.graph.push(values, None);
        set_text(&self.subtitle, subtitle);
        self.row
            .set_tooltip_text(Some(tooltip).filter(|t| !t.is_empty()));
    }
}
