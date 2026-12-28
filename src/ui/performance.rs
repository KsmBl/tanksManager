//! The Performance tab.
//!
//! Navigation follows Windows 10: a strip of live cards down the left - CPU,
//! Memory, one per drive, one per network adapter, one per GPU - and a detail
//! pane on the right that changes with the selection. The graphs inside keep
//! the Windows XP palette.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk::glib::{self, clone};
use gtk::prelude::*;

use super::context::Ctx;
use super::graph::{HistoryGraph, XP_GREEN};
use super::perfcards::ResourceCard;
use super::perfpanes::{
    AutoScale, CpuPane, DiskPane, GpuPane, MemoryPane, NetPane, Pane, FLOW_COLOURS, SWAP_COLOURS,
};
use crate::backend::model::{ratio, SystemSnapshot};
use crate::backend::units::{bits_rate, bytes_h, bytes_n, bytes_pair, rate_or_zero};

/// A card and the pane it brings up. The key is "cpu", "memory", or one of
/// "disk:", "net:" and "gpu:" followed by a name.
struct Resource {
    key: String,
    card: ResourceCard,
    pane: Rc<dyn Pane>,
    scale: AutoScale,
}

pub struct PerformanceTab {
    pub root: gtk::Box,
    pub stack: gtk::Stack,
    pub sidebar: gtk::ScrolledWindow,
    ctx: Rc<Ctx>,
    list: gtk::ListBox,
    paned: gtk::Paned,
    cpu: Rc<CpuPane>,
    /// In the order they are on screen.
    resources: RefCell<Vec<Rc<Resource>>>,
    /// A card asked for whose hardware has not been discovered yet.
    pending: RefCell<Option<String>>,
    /// True while the code is driving the selection, so a genuine click can
    /// be told apart from a programmatic one.
    selecting: Cell<bool>,
}

impl PerformanceTab {
    pub fn new(ctx: &Rc<Ctx>) -> Rc<Self> {
        let (wanted, position, classic) = {
            let cfg = ctx.cfg();
            (cfg.perf_card.clone(), cfg.perf_sidebar, cfg.classic_graphs)
        };
        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::Browse);
        let sidebar = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .shadow_type(gtk::ShadowType::In)
            .width_request(190)
            .build();
        sidebar.add(&list);
        let stack = gtk::Stack::new();
        stack.set_transition_type(gtk::StackTransitionType::Crossfade);
        stack.set_transition_duration(120);
        let paned = gtk::Paned::new(gtk::Orientation::Horizontal);
        paned.set_border_width(6);
        paned.pack1(&sidebar, false, false);
        paned.pack2(&stack, true, false);
        paned.set_position(position);
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.pack_start(&paned, true, true, 0);

        let tab = Rc::new(PerformanceTab {
            root,
            stack,
            sidebar,
            ctx: ctx.clone(),
            list,
            paned,
            cpu: Rc::new(CpuPane::new(ctx, classic)),
            resources: RefCell::default(),
            pending: RefCell::new(Some(wanted)),
            selecting: Cell::new(false),
        });
        tab.list
            .connect_row_selected(clone!(@weak tab => move |_, row| {
                if let Some(row) = row {
                    tab.on_selected(&row.widget_name());
                }
            }));
        // These two always exist; everything else follows the hardware.
        tab.arrange(&[
            ("cpu".into(), "CPU".into()),
            ("memory".into(), "Memory".into()),
        ]);
        tab
    }

    // -- options -------------------------------------------------------------

    /// Not before the window is on screen: a GtkStack refuses to switch to a
    /// child that has not been shown yet.
    pub fn apply_options(&self) {
        self.cpu.apply_options();
        self.set_tank_mode(self.ctx.cfg().tank_mode);
        let wanted = self.pending.borrow().clone();
        if let Some(key) = wanted {
            self.select(&key);
        }
    }

    pub fn graphs(&self) -> Vec<HistoryGraph> {
        let resources = self.resources.borrow();
        resources
            .iter()
            .flat_map(|r| r.pane.base().graphs())
            .collect()
    }

    /// Arm, or stand down, every graph in the tab.
    pub fn set_tank_mode(&self, enabled: bool) {
        self.graphs().iter().for_each(|g| g.set_tank_mode(enabled));
    }

    pub fn set_classic(&self, classic: bool) {
        for r in self.resources.borrow().iter() {
            r.pane.base().set_classic(classic);
            r.card.graph.set_classic(classic);
        }
    }

    pub fn save_state(&self) {
        self.ctx.cfg_mut().perf_sidebar = self.paned.position();
    }

    // -- cards ---------------------------------------------------------------

    fn make(&self, key: &str) -> Rc<Resource> {
        let (classic, armed) = {
            let cfg = self.ctx.cfg();
            (cfg.classic_graphs, cfg.tank_mode)
        };
        let (kind, name) = key.split_once(':').unwrap_or((key, ""));
        let (pane, colours, floor): (Rc<dyn Pane>, _, _) = match kind {
            "cpu" => (self.cpu.clone(), &[XP_GREEN][..], 1),
            "memory" => (
                Rc::new(MemoryPane::new(&self.ctx, classic)),
                SWAP_COLOURS,
                1,
            ),
            "net" => (Rc::new(NetPane::new(name, classic)), FLOW_COLOURS, 64 << 10),
            "disk" => (Rc::new(DiskPane::new(name, classic)), FLOW_COLOURS, 1 << 20),
            _ => (
                Rc::new(GpuPane::new(&self.ctx, name, classic)),
                &[XP_GREEN][..],
                1,
            ),
        };
        let root = &pane.base().root;
        self.stack.add_named(root, key);
        root.show_all();
        // A drive or GPU plugged in while Tank Mode is on arrives armed.
        for graph in pane.base().graphs() {
            graph.set_tank_mode(armed);
        }
        Rc::new(Resource {
            key: key.into(),
            card: ResourceCard::new(key, classic, colours, kind == "memory"),
            pane,
            scale: AutoScale::new(floor),
        })
    }

    /// Make the card strip match the hardware that is actually there, given
    /// as (key, title).
    fn arrange(&self, specs: &[(String, String)]) {
        let old = self.resources.borrow().clone();
        if !old
            .iter()
            .map(|r| &r.key)
            .eq(specs.iter().map(|(key, _)| key))
        {
            // A card restored from the config may name hardware that has not
            // been discovered yet, so the request outlives the first syncs.
            let selected = self.pending.borrow().clone().or_else(|| {
                let row = self.list.selected_row()?;
                Some(row.widget_name().to_string())
            });
            let new: Vec<Rc<Resource>> = specs
                .iter()
                .map(|(key, _)| {
                    let known = old.iter().find(|r| r.key == *key);
                    known.cloned().unwrap_or_else(|| self.make(key))
                })
                .collect();
            self.selecting.set(true);
            for r in &old {
                self.list.remove(&r.card.row);
                if !new.iter().any(|n| Rc::ptr_eq(n, r)) {
                    self.stack.remove(&r.pane.base().root);
                }
            }
            for r in &new {
                self.list.insert(&r.card.row, -1);
            }
            self.selecting.set(false);
            self.list.show_all();
            *self.resources.borrow_mut() = new;
            self.select(selected.as_deref().unwrap_or("cpu"));
        }
        for (r, (_, title)) in self.resources.borrow().iter().zip(specs) {
            r.card.set_title(title);
        }
    }

    fn select(&self, key: &str) {
        let row = |key: &str| {
            let resources = self.resources.borrow();
            let found = resources.iter().find(|r| r.key == key);
            found.map(|r| r.card.row.clone())
        };
        let wanted = row(key);
        // What it names may turn up later, so keep asking until it does - or
        // until the user picks something else themselves.
        *self.pending.borrow_mut() = wanted.is_none().then(|| key.to_string());
        let fallback = || self.list.selected_row().or_else(|| row("cpu"));
        self.selecting.set(true);
        self.list.select_row(wanted.or_else(fallback).as_ref());
        self.selecting.set(false);
    }

    fn on_selected(&self, key: &str) {
        if !self.selecting.get() {
            // An explicit choice retires any outstanding request, otherwise
            // replugging a drive would drag the user back to it from wherever
            // they had moved on to.
            self.pending.borrow_mut().take();
        }
        self.ctx.cfg_mut().perf_card = key.to_string();
        self.stack.set_visible_child_name(key);
    }

    // -- data ----------------------------------------------------------------

    pub fn update(&self, s: &SystemSnapshot) {
        let mut specs = vec![
            ("cpu".to_string(), "CPU".to_string()),
            ("memory".into(), "Memory".into()),
        ];
        for d in &s.drives {
            specs.push((
                format!("disk:{}", d.name),
                format!("{} ({})", d.kind, d.name),
            ));
        }
        for n in s.nics.iter().filter(|n| n.name != "lo") {
            specs.push((format!("net:{}", n.name), n.name.clone()));
        }
        for (i, g) in s.gpus.iter().enumerate() {
            let title = if s.gpus.len() == 1 {
                "GPU".into()
            } else {
                format!("GPU {i}")
            };
            specs.push((format!("gpu:{}", g.key), title));
        }
        self.arrange(&specs);
        // Every pane is fed, not just the visible one, so switching cards
        // does not reveal a graph that has been sitting empty.
        for r in self.resources.borrow().iter() {
            r.show_card(s);
            r.pane.update(s);
        }
    }
}

impl Resource {
    fn show_card(&self, s: &SystemSnapshot) {
        let (kind, name) = self.key.split_once(':').unwrap_or((&self.key, ""));
        let card = &self.card;
        match kind {
            "cpu" => {
                let mut text = format!("{:.0} %", s.cpu_total);
                if s.cpu_freq > 0.0 {
                    text += &format!("  ·  {:.2} GHz", s.cpu_freq / 1000.0);
                }
                card.show(&[s.cpu_total / 100.0], &text, "");
            }
            "memory" => {
                let (used, frac) = (s.mem.in_use(), s.mem.fraction());
                let swap_total: u64 = s.swaps.iter().map(|d| d.size).sum();
                let swap_used: u64 = s.swaps.iter().map(|d| d.used).sum();
                let mut text = format!("{} ({:.0} %)", bytes_pair(used, s.mem.total), frac * 100.0);
                let mut tip = format!("{} of {} in use", bytes_h(used), bytes_h(s.mem.total));
                if swap_total > 0 {
                    text += &format!("  ·  swap {}", bytes_n(swap_used as f64, 0));
                    tip += &format!(", swap {} of {}", bytes_h(swap_used), bytes_h(swap_total));
                }
                card.show(&[frac, ratio(swap_used, swap_total)], &text, &tip);
            }
            "disk" => {
                if let Some(d) = s.drives.iter().find(|d| d.name == name) {
                    let scale = self.scale.fit(d.total_bps(), 0.0);
                    card.show(
                        &[d.read_bps / scale, d.write_bps / scale],
                        &format!("{:.0} %  ·  {}", d.active, rate_or_zero(d.total_bps())),
                        &format!("{} — {}", d.model, bytes_h(d.size)),
                    );
                }
            }
            "net" => {
                if let Some(n) = s.nics.iter().find(|n| n.name == name) {
                    let cap = n.speed as f64 * 125000.0;
                    let scale = self.scale.fit(n.recv_bps + n.sent_bps, cap);
                    let state = if n.is_up { "connected" } else { "down" };
                    let mut tip = format!("{} — {state}", n.name);
                    if !n.addr.is_empty() {
                        tip += &format!(", {}", n.addr);
                    }
                    card.show(
                        &[n.recv_bps / scale, n.sent_bps / scale],
                        &format!(
                            "R {}  ·  S {}",
                            bits_rate(n.recv_bps),
                            bits_rate(n.sent_bps)
                        ),
                        &tip,
                    );
                }
            }
            _ => {
                if let Some(g) = s.gpus.iter().find(|g| g.key == name) {
                    let mut text = format!("{:.0} %", g.busy);
                    if g.freq > 0.0 {
                        text += &format!("  ·  {:.0} MHz", g.freq);
                    }
                    let tip = format!("{} ({})", g.name, g.driver);
                    card.show(&[g.busy / 100.0], &text, &tip);
                }
            }
        }
    }
}
