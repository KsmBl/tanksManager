//! Detail panes for the Performance tab - one per card.
//!
//! The layout follows Windows 10 (a big graph up top, read-outs underneath)
//! while the graphs themselves keep the XP palette.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::rc::Rc;

use gtk::prelude::*;
use gtk::{glib, pango};

use super::context::{dim_label, Ctx};
use super::graph::{
    captioned, CoreGrid, GraphOptions, HistoryGraph, Meter, MeterGrid, Rgb, XP_GREEN, XP_RED,
    XP_YELLOW,
};
use crate::backend::cpufeatures;
use crate::backend::gpu::engine_sort_key;
use crate::backend::model::{ratio, GpuInfo, MemoryHardware, SwapDev, SystemSnapshot};
use crate::backend::units::{bits_rate, bytes_h, bytes_n, duration, grouped, rate_or_zero as rate};

/// Swap on a drive, swap in zram.
pub const SWAP_COLOURS: &[Rgb] = &[XP_YELLOW, XP_GREEN];
/// Receive and send, or read and write.
pub const FLOW_COLOURS: &[Rgb] = &[XP_GREEN, XP_YELLOW];
/// What zram stores, and what that costs in RAM.
const ZRAM_COLOURS: &[Rgb] = &[XP_YELLOW, XP_GREEN];

/// Setting the same text again would still cost a relayout.
pub fn set_text(label: &gtk::Label, text: &str) {
    if label.text() != text {
        label.set_text(text);
    }
}

fn frame(title: &str, child: &impl IsA<gtk::Widget>) -> gtk::Frame {
    let holder = gtk::Box::new(gtk::Orientation::Vertical, 0);
    holder.set_border_width(8);
    holder.pack_start(child, true, true, 0);
    let frame = gtk::Frame::new(Some(&format!(" {title} ")));
    frame.add(&holder);
    frame
}

/// A colour swatch (two figure spaces) followed by a label, for the legends.
fn swatch(graph: &HistoryGraph, series: usize, text: &str) -> String {
    let colour = graph.series_hex(series);
    format!(
        "<span background=\"{colour}\" foreground=\"{colour}\">\u{2007}\u{2007}</span> {}",
        glib::markup_escape_text(text)
    )
}

/// Rows that depend on hardware are built up front and revealed on demand.
/// show_all() skips a widget flagged no-show-all, so the flag has to come off
/// before the row can appear.
fn set_row_visible(row: &impl IsA<gtk::Widget>, visible: bool) {
    if visible && !row.get_visible() {
        row.set_no_show_all(false);
        row.show_all();
    } else if !visible && row.get_visible() {
        row.hide();
    }
}

/// A slowly decaying peak with a floor, so a nearly idle device still gets a
/// sensible axis instead of sitting flat on zero.
pub struct AutoScale {
    floor: f64,
    peak: Cell<f64>,
}

impl AutoScale {
    pub fn new(floor: u64) -> Self {
        AutoScale {
            floor: floor as f64,
            peak: Cell::new(0.0),
        }
    }

    /// `cap` is the most there can be, 0 when that is not known.
    pub fn fit(&self, value: f64, cap: f64) -> f64 {
        let cap = if cap > 0.0 { cap } else { f64::INFINITY };
        let peak = (self.peak.get() * 0.995)
            .max(value)
            .max(self.floor)
            .min(cap);
        self.peak.set(peak);
        (peak * 1.25).min(cap)
    }
}

/// One of the little bordered read-outs.
struct InfoFrame {
    frame: gtk::Frame,
    values: Vec<(&'static str, gtk::Label)>,
}

impl InfoFrame {
    fn new(title: &str, keys: &[&'static str]) -> Self {
        let grid = gtk::Grid::builder()
            .row_spacing(2)
            .column_spacing(12)
            .border_width(8)
            .build();
        let values = (0..)
            .zip(keys)
            .map(|(row, &name)| {
                let value = gtk::Label::builder()
                    .label("-")
                    .xalign(1.0)
                    .hexpand(true)
                    .selectable(true)
                    .ellipsize(pango::EllipsizeMode::End)
                    .build();
                grid.attach(&dim_label(name), 0, row, 1, 1);
                grid.attach(&value, 1, row, 1, 1);
                (name, value)
            })
            .collect();
        let frame = gtk::Frame::new(Some(&format!(" {title} ")));
        frame.add(&grid);
        InfoFrame { frame, values }
    }

    fn label(&self, name: &str) -> &gtk::Label {
        let found = self.values.iter().find(|(key, _)| *key == name);
        &found.expect("a read-out that was never made").1
    }

    fn set(&self, name: &str, text: &str) {
        set_text(self.label(name), text);
    }

    /// For text that is likely to be cut off.
    fn set_with_tip(&self, name: &str, text: &str, tip: &str) {
        self.set(name, text);
        self.label(name).set_tooltip_text(Some(tip));
    }
}

/// Common scaffolding: a scrolling column of frames.
pub struct Base {
    pub root: gtk::ScrolledWindow,
    body: gtk::Box,
    classic: Cell<bool>,
    graphs: RefCell<Vec<HistoryGraph>>,
    meters: RefCell<Vec<Meter>>,
}

impl Base {
    fn new(classic: bool) -> Self {
        let body = gtk::Box::new(gtk::Orientation::Vertical, 10);
        body.set_border_width(10);
        let root = gtk::ScrolledWindow::builder().build();
        root.add(&body);
        Base {
            root,
            body,
            classic: Cell::new(classic),
            graphs: RefCell::default(),
            meters: RefCell::default(),
        }
    }

    fn add(&self, child: &impl IsA<gtk::Widget>) {
        self.body.pack_start(child, false, false, 0);
    }

    fn graph(&self, height: i32, colours: &[Rgb], stacked: bool) -> HistoryGraph {
        let graph = HistoryGraph::new(GraphOptions {
            capacity: 520,
            height,
            series: colours.len(),
            stacked,
            classic: self.classic.get(),
            colours: colours.to_vec(),
            ..Default::default()
        });
        self.graphs.borrow_mut().push(graph.clone());
        graph
    }

    fn meter(&self, height: i32) -> Meter {
        let meter = Meter::new(self.classic.get(), 54, height, XP_GREEN);
        self.meters.borrow_mut().push(meter.clone());
        meter
    }

    /// A framed graph with a legend under it.
    fn framed(&self, title: &str, graph: &HistoryGraph) -> (gtk::Frame, gtk::Label) {
        let legend = dim_label("");
        legend.set_ellipsize(pango::EllipsizeMode::End);
        let stack = gtk::Box::new(gtk::Orientation::Vertical, 3);
        stack.pack_start(graph.widget(), true, true, 0);
        stack.pack_start(&legend, false, false, 0);
        (frame(title, &stack), legend)
    }

    /// A meter beside its framed graph.
    fn row(
        &self,
        title: &str,
        history: &str,
        height: i32,
        colours: &[Rgb],
        stacked: bool,
    ) -> MeterRow {
        let meter = self.meter(height);
        let graph = self.graph(height, colours, stacked);
        let (framed, legend) = self.framed(history, &graph);
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        row.pack_start(&frame(title, &meter.area), false, false, 0);
        row.pack_start(&framed, true, true, 0);
        self.add(&row);
        MeterRow {
            row,
            meter,
            graph,
            legend,
        }
    }

    fn readouts(&self, frames: &[&InfoFrame]) {
        let flow = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .homogeneous(true)
            .min_children_per_line(1)
            .max_children_per_line(2)
            .column_spacing(10)
            .row_spacing(10)
            .build();
        for info in frames {
            flow.add(&info.frame);
        }
        self.add(&flow);
    }

    pub fn graphs(&self) -> Vec<HistoryGraph> {
        self.graphs.borrow().clone()
    }

    pub fn set_classic(&self, classic: bool) {
        self.classic.set(classic);
        self.graphs
            .borrow()
            .iter()
            .for_each(|g| g.set_classic(classic));
        self.meters
            .borrow()
            .iter()
            .for_each(|m| m.set_classic(classic));
    }
}

struct MeterRow {
    row: gtk::Box,
    meter: Meter,
    graph: HistoryGraph,
    legend: gtk::Label,
}

pub trait Pane {
    fn base(&self) -> &Base;
    fn update(&self, s: &SystemSnapshot);
}

// -- CPU ---------------------------------------------------------------------

pub struct CpuPane {
    base: Base,
    ctx: Rc<Ctx>,
    meters: MeterGrid,
    total: gtk::Label,
    history: HistoryGraph,
    cores: CoreGrid,
    view: gtk::Stack,
    system: InfoFrame,
    processor: InfoFrame,
    kernel_times: Cell<Option<bool>>,
}

impl CpuPane {
    pub fn new(ctx: &Rc<Ctx>, classic: bool) -> Self {
        let base = Base::new(classic);
        let about = ctx.machine.about();
        let meters = MeterGrid::new(about.nproc, classic, &about.ecores);
        base.meters.borrow_mut().extend(meters.meters.clone());
        let total = dim_label("Total 0 %");
        total.set_xalign(0.5);
        let meter_box = gtk::Box::new(gtk::Orientation::Vertical, 5);
        meter_box.pack_start(&meters.grid, false, false, 0);
        meter_box.pack_start(&total, false, false, 0);

        let history = base.graph(150, &[XP_GREEN], false);
        let cores = CoreGrid::new(about.nproc, classic, &about.ecores);
        base.graphs.borrow_mut().extend(cores.graphs.clone());
        let view = gtk::Stack::new();
        view.set_transition_type(gtk::StackTransitionType::Crossfade);
        view.add_named(history.widget(), "single");
        view.add_named(&cores.grid, "cores");

        let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        row.pack_start(&frame("CPU Usage", &meter_box), false, false, 0);
        row.pack_start(&frame("CPU Usage History", &view), true, true, 0);
        base.add(&row);

        let system = InfoFrame::new(
            "System",
            &[
                "Handles",
                "Threads",
                "Processes",
                "Up time",
                "Commit charge",
            ],
        );
        let processor = InfoFrame::new(
            "Processor",
            &["Model", "Cores", "Frequency", "Load average", "Temperature"],
        );
        base.readouts(&[&processor, &system]);
        base.add(&features(&about.flags));
        CpuPane {
            base,
            ctx: ctx.clone(),
            meters,
            total,
            history,
            cores,
            view,
            system,
            processor,
            kernel_times: Cell::new(None),
        }
    }

    /// Follow the options. The stack refuses to switch to a child that has
    /// not been shown yet, so not before the pane has been.
    pub fn apply_options(&self) {
        let (per_cpu, kernel) = {
            let cfg = self.ctx.cfg();
            (cfg.one_graph_per_cpu, cfg.show_kernel_times)
        };
        self.view
            .set_visible_child_name(if per_cpu { "cores" } else { "single" });
        if self.kernel_times.replace(Some(kernel)) != Some(kernel) {
            let colours: &[Rgb] = if kernel {
                &[XP_RED, XP_GREEN]
            } else {
                &[XP_GREEN]
            };
            self.history
                .set_series(colours.len(), colours.to_vec(), kernel);
            self.cores.set_series(colours.len(), colours, kernel);
        }
    }
}

/// What the CPU supports. It never changes, so it is not in every snapshot.
fn features(flags: &[String]) -> gtk::Frame {
    let grid = gtk::Grid::builder()
        .row_spacing(4)
        .column_spacing(12)
        .build();
    let wrapping = |text: &str| {
        gtk::Label::builder()
            .label(text)
            .xalign(0.0)
            .wrap(true)
            .max_width_chars(60)
            .selectable(true)
            .hexpand(true)
            .build()
    };
    let rows = cpufeatures::describe(flags);
    for (row, (caption, text)) in (0..).zip(&rows) {
        let name = dim_label(caption);
        name.set_yalign(0.0);
        grid.attach(&name, 0, row, 1, 1);
        grid.attach(&wrapping(text), 1, row, 1, 1);
    }
    if !flags.is_empty() {
        // Everything the kernel reports, for whoever is looking for the one
        // flag the summary does not mention.
        let every = wrapping(&flags.join(" "));
        every.style_context().add_class("dim-label");
        let expander = gtk::Expander::new(Some(&format!("All {} flags", flags.len())));
        expander.add(&every);
        grid.attach(&expander, 0, rows.len() as i32, 2, 1);
    }
    frame("Features", &grid)
}

fn temperature(s: &SystemSnapshot) -> String {
    let preferred = ["coretemp", "k10temp", "zenpower", "cpu_thermal", "acpitz"];
    preferred
        .iter()
        .filter_map(|name| s.temps.iter().find(|(chip, _)| chip == name))
        .chain(&s.temps)
        .find(|(_, readings)| !readings.is_empty())
        .map_or_else(
            || "-".into(),
            |(chip, readings)| {
                let hottest = readings.iter().map(|r| r.1).fold(f64::MIN, f64::max);
                format!("{hottest:.0} °C  ({chip})")
            },
        )
}

impl Pane for CpuPane {
    fn base(&self) -> &Base {
        &self.base
    }

    fn update(&self, s: &SystemSnapshot) {
        let split = self.kernel_times.get() == Some(true);
        let kernels = split.then_some(&s.cpu_kernel_cores[..]);
        self.meters.update(&s.cpu_cores, kernels);
        set_text(&self.total, &format!("Total {:.0} %", s.cpu_total));
        if split {
            let user = (s.cpu_total - s.cpu_kernel).max(0.0);
            self.history.push(
                &[s.cpu_kernel / 100.0, user / 100.0],
                Some(format!(
                    "{:.0} %\nkernel {:.0} %",
                    s.cpu_total, s.cpu_kernel
                )),
            );
        } else {
            self.history.push(&[s.cpu_total / 100.0], None);
        }
        self.cores.push(&s.cpu_cores, kernels);

        self.system.set("Handles", &grouped(s.handles));
        self.system.set("Threads", &grouped(s.nthreads));
        self.system.set("Processes", &grouped(s.nprocs));
        self.system.set("Up time", &duration(s.uptime));
        let mut commit = bytes_h(s.committed);
        if s.commit_limit > 0 {
            commit += &format!(" / {}", bytes_h(s.commit_limit));
        }
        self.system.set("Commit charge", &commit);

        let about = self.ctx.machine.about();
        self.processor
            .set_with_tip("Model", &s.cpu_model, &s.cpu_model);
        self.processor.set(
            "Cores",
            &format!("{} physical / {} logical", about.nproc_phys, about.nproc),
        );
        self.processor.set("Frequency", &mhz(s.cpu_freq));
        let (a, b, c) = s.load_avg;
        self.processor
            .set("Load average", &format!("{a:.2}  {b:.2}  {c:.2}"));
        self.processor.set("Temperature", &temperature(s));
    }
}

fn mhz(value: f64) -> String {
    if value > 0.0 {
        format!("{value:.0} MHz")
    } else {
        "-".into()
    }
}

// -- Memory ------------------------------------------------------------------

pub struct MemoryPane {
    base: Base,
    mem: MeterRow,
    swap: MeterRow,
    zram: MeterRow,
    swap_scale: AutoScale,
    zram_scale: AutoScale,
    physical: InfoFrame,
    kernel: InfoFrame,
    compressed: InfoFrame,
}

/// The installed modules never change while the machine is up.
fn fill_modules(info: &InfoFrame, hw: &MemoryHardware) {
    let or_dash = |text: String| if text.is_empty() { "-".into() } else { text };
    info.set("Type", &or_dash(hw.kind()));
    info.set("Form factor", &or_dash(hw.form()));
    let (speed, rated) = (hw.speed(), hw.rated());
    if speed > 0 {
        let mut text = format!("{} MT/s", grouped(speed));
        if rated > 0 && rated != speed {
            // Common, and worth seeing: an XMP/EXPO profile not enabled, or a
            // CPU that cannot run the module at its rating.
            text += &format!("  (rated {})", grouped(rated));
        }
        info.set("Speed", &text);
    }
    info.set(
        "Slots used",
        &format!("{} of {}", hw.modules.len(), hw.slots),
    );
    let parts: Vec<String> = hw
        .modules
        .iter()
        .map(|m| {
            let mut text = bytes_n(m.size as f64, 0);
            if !m.part.is_empty() {
                text += &format!(" {}", m.part);
            }
            if !m.locator.is_empty() {
                text += &format!(" ({})", m.locator);
            }
            text
        })
        .collect();
    info.set_with_tip("Modules", &parts.join("; "), &parts.join("\n"));
}

impl MemoryPane {
    pub fn new(ctx: &Rc<Ctx>, classic: bool) -> Self {
        let base = Base::new(classic);
        let mem = base.row(
            "Memory",
            "Physical Memory Usage History",
            88,
            &[XP_GREEN],
            false,
        );
        let swap = base.row("Swap Usage", "Swap Usage History", 76, SWAP_COLOURS, true);
        let zram = base.row("zram Usage", "zram Usage History", 76, ZRAM_COLOURS, false);
        swap.row.set_no_show_all(true);
        zram.row.set_no_show_all(true);

        let physical = InfoFrame::new(
            "Physical Memory",
            &["Total", "In use", "Cached", "Available", "Free"],
        );
        let modules = InfoFrame::new(
            "Memory Modules",
            &["Type", "Speed", "Slots used", "Form factor", "Modules"],
        );
        let kernel = InfoFrame::new(
            "Kernel Memory",
            &[
                "Slab (reclaimable)",
                "Slab (unreclaimable)",
                "Page tables",
                "Swap used",
                "Swap total",
            ],
        );
        let compressed = InfoFrame::new(
            "Compressed Memory",
            &[
                "zram stored",
                "zram in RAM",
                "zram saving",
                "zswap holds",
                "zswap pool",
            ],
        );
        if let Some(hw) = &ctx.machine.about().memory {
            fill_modules(&modules, hw); // without it the frame keeps its dashes
        }
        base.readouts(&[&physical, &modules, &kernel, &compressed]);
        if let Some(cell) = compressed.frame.parent() {
            cell.set_no_show_all(true);
        }
        MemoryPane {
            base,
            mem,
            swap,
            zram,
            swap_scale: AutoScale::new(64 << 20),
            zram_scale: AutoScale::new(64 << 20),
            physical,
            kernel,
            compressed,
        }
    }

    fn update_swap(&self, s: &SystemSnapshot) {
        let swaps = &s.swaps;
        let row = &self.swap;
        set_row_visible(&row.row, !swaps.is_empty());
        if swaps.is_empty() {
            return;
        }
        // (used, size) of the devices of one kind, None when there are none.
        let sums = |zram: bool| {
            swaps
                .iter()
                .filter(|d| d.is_zram == zram)
                .fold(None, |sum: Option<(u64, u64)>, d| {
                    let (used, size) = sum.unwrap_or_default();
                    Some((used + d.used, size + d.size))
                })
        };
        let (drive, zram) = (sums(false), sums(true));
        let (d, z) = (drive.unwrap_or_default(), zram.unwrap_or_default());
        let (used, total) = (d.0 + z.0, d.1 + z.1);

        row.meter
            .set_value(ratio(used, total), 0.0, Some(bytes_n(used as f64, 0)));
        let scale = self.swap_scale.fit(used as f64, total as f64);
        let mut label = String::new();
        for (name, part) in [("On drive", drive), ("In zram", zram)] {
            if let Some((used, _)) = part {
                label += &format!("{name} {}\n", bytes_h(used));
            }
        }
        label += &format!("Total {}", bytes_h(used));
        row.graph
            .push(&[d.0 as f64 / scale, z.0 as f64 / scale], Some(label));

        let text = |name: &str, part: Option<(u64, u64)>| match part {
            Some((used, size)) => format!("{name} {} of {}", bytes_h(used), bytes_h(size)),
            None => format!("{name}: none"),
        };
        let (drive_text, zram_text) = (text("On drive", drive), text("In zram", zram));
        let device = |d: &SwapDev| {
            let kind = if d.is_zram { "zram" } else { &d.kind };
            format!("{} ({kind}, priority {})", d.path, d.priority)
        };
        let devices = swaps.iter().map(device).collect::<Vec<_>>().join(", ");
        let tail = format!("   ·   graph scale {}   ·   {devices}", bytes_n(scale, 1));
        row.legend.set_markup(&format!(
            "{}   {}{}",
            swatch(&row.graph, 0, &drive_text),
            swatch(&row.graph, 1, &zram_text),
            glib::markup_escape_text(&tail)
        ));
        row.legend.set_tooltip_text(Some(&format!(
            "{drive_text}. {zram_text}. Devices: {devices}."
        )));
    }

    fn update_zram(&self, s: &SystemSnapshot) {
        let zrams = &s.zrams;
        let row = &self.zram;
        set_row_visible(&row.row, !zrams.is_empty());
        if zrams.is_empty() {
            return;
        }
        let capacity: u64 = zrams.iter().map(|z| z.disksize).sum();
        let stored: u64 = zrams.iter().map(|z| z.orig).sum();
        let in_ram: u64 = zrams.iter().map(|z| z.mem_used).sum();
        row.meter.set_value(
            ratio(stored, capacity),
            0.0,
            Some(bytes_n(stored as f64, 0)),
        );
        let scale = self
            .zram_scale
            .fit(stored.max(in_ram) as f64, capacity as f64);
        row.graph.push(
            &[stored as f64 / scale, in_ram as f64 / scale],
            Some(format!(
                "Stored {}\nIn RAM {}",
                bytes_h(stored),
                bytes_h(in_ram)
            )),
        );

        let algorithms: BTreeSet<&str> = zrams
            .iter()
            .map(|z| z.algorithm.as_str())
            .filter(|a| !a.is_empty())
            .collect();
        let algorithms = algorithms.into_iter().collect::<Vec<_>>().join(", ");
        let names: Vec<String> = zrams
            .iter()
            .map(|z| format!("/dev/{} ({})", z.name, z.used_as))
            .collect();
        let names = names.join(", ");
        let stored_text = if stored > 0 {
            format!("{} stored", bytes_h(stored))
        } else {
            "empty".into()
        };
        let ram_text = format!("{} of RAM used", bytes_h(in_ram));
        let mut tail = format!("   ·   of {}", bytes_h(capacity));
        if !algorithms.is_empty() {
            tail += &format!("   ·   {algorithms}");
        }
        tail += &format!("   ·   {names}");
        let mut tip = format!(
            "{stored_text}, {ram_text}, of {} capacity ({}) on {names}.",
            bytes_h(capacity),
            if algorithms.is_empty() {
                "unknown algorithm"
            } else {
                &algorithms
            }
        );
        if s.zswap_on {
            // Without this the two rows look like they contradict each other.
            let held = bytes_h(s.zswapped);
            tail += &format!("   ·   zswap holds {held} in front");
            tip += &format!(
                "\n\nzswap sits in front of this device: it is holding {held} of swapped pages \
                 in a {} pool in RAM, so those pages count as used swap without ever being \
                 written to zram.",
                bytes_h(s.zswap_pool)
            );
        }
        row.legend.set_markup(&format!(
            "{}   {}{}",
            swatch(&row.graph, 0, &stored_text),
            swatch(&row.graph, 1, &ram_text),
            glib::markup_escape_text(&tail)
        ));
        row.legend.set_tooltip_text(Some(&tip));
    }

    fn update_compressed(&self, s: &SystemSnapshot) {
        let any = !s.zrams.is_empty() || s.zswap_on;
        if let Some(cell) = self.compressed.frame.parent() {
            set_row_visible(&cell, any);
        }
        if !any {
            return;
        }
        let stored: u64 = s.zrams.iter().map(|z| z.orig).sum();
        let in_ram: u64 = s.zrams.iter().map(|z| z.mem_used).sum();
        let zram = |n: u64| {
            if s.zrams.is_empty() {
                "-".into()
            } else {
                bytes_h(n)
            }
        };
        self.compressed.set("zram stored", &zram(stored));
        self.compressed.set("zram in RAM", &zram(in_ram));
        let saving = if in_ram > 0 && stored > 1 << 20 {
            format!("{:.1}×", stored as f64 / in_ram as f64)
        } else {
            "-".into()
        };
        self.compressed.set("zram saving", &saving);
        let (mut holds, mut pool) = ("off".to_string(), "-".to_string());
        if s.zswap_on {
            (holds, pool) = (bytes_h(s.zswapped), bytes_h(s.zswap_pool));
            if !s.zswap_compressor.is_empty() {
                pool += &format!(" ({})", s.zswap_compressor);
            }
        }
        self.compressed.set("zswap holds", &holds);
        self.compressed.set("zswap pool", &pool);
    }
}

impl Pane for MemoryPane {
    fn base(&self) -> &Base {
        &self.base
    }

    fn update(&self, s: &SystemSnapshot) {
        let mem = &s.mem;
        let (used, frac) = (mem.in_use(), mem.fraction());
        self.mem
            .meter
            .set_value(frac, 0.0, Some(bytes_n(used as f64, 0)));
        self.mem.graph.push(
            &[frac],
            Some(format!("{} ({:.0} %)", bytes_h(used), frac * 100.0)),
        );
        let legend = format!(
            "In use {} of {}   ·   cached {}   ·   available {}",
            bytes_h(used),
            bytes_h(mem.total),
            bytes_h(mem.cached),
            bytes_h(mem.available)
        );
        set_text(&self.mem.legend, &legend);
        self.update_swap(s);
        self.update_zram(s);

        for (name, value) in [
            ("Total", mem.total),
            ("In use", used),
            ("Cached", mem.cached),
            ("Available", mem.available),
            ("Free", mem.free),
        ] {
            self.physical.set(name, &bytes_h(value));
        }
        for (name, value) in [
            ("Slab (reclaimable)", s.kernel_slab_recl),
            ("Slab (unreclaimable)", s.kernel_slab_unrecl),
            ("Page tables", s.page_tables),
            ("Swap used", s.swap.used),
            ("Swap total", s.swap.total),
        ] {
            self.kernel.set(name, &bytes_h(value));
        }
        self.update_compressed(s);
    }
}

// -- Network -----------------------------------------------------------------

pub struct NetPane {
    base: Base,
    name: String,
    scale: AutoScale,
    history: HistoryGraph,
    legend: gtk::Label,
    link: InfoFrame,
    traffic: InfoFrame,
}

impl NetPane {
    pub fn new(name: &str, classic: bool) -> Self {
        let base = Base::new(classic);
        let history = base.graph(170, FLOW_COLOURS, false);
        let (framed, legend) = base.framed(&format!("{name} Throughput"), &history);
        base.add(&framed);
        let link = InfoFrame::new(
            "Adapter",
            &["State", "Link speed", "Duplex", "IPv4 address", "Interface"],
        );
        let traffic = InfoFrame::new(
            "Traffic",
            &[
                "Receive",
                "Send",
                "Total received",
                "Total sent",
                "Graph scale",
            ],
        );
        base.readouts(&[&link, &traffic]);
        NetPane {
            base,
            name: name.into(),
            scale: AutoScale::new(64 << 10),
            history,
            legend,
            link,
            traffic,
        }
    }
}

impl Pane for NetPane {
    fn base(&self) -> &Base {
        &self.base
    }

    fn update(&self, s: &SystemSnapshot) {
        let Some(nic) = s.nics.iter().find(|n| n.name == self.name) else {
            return;
        };
        let cap = nic.speed as f64 * 125000.0;
        let scale = self.scale.fit(nic.recv_bps + nic.sent_bps, cap);
        let (recv, sent) = (bits_rate(nic.recv_bps), bits_rate(nic.sent_bps));
        let (recv_text, sent_text) = (format!("Receive {recv}"), format!("Send {sent}"));
        self.history.push(
            &[nic.recv_bps / scale, nic.sent_bps / scale],
            Some(format!("{recv_text}\n{sent_text}")),
        );
        self.legend.set_markup(&format!(
            "{}   {}   ·   scale {}",
            swatch(&self.history, 0, &recv_text),
            swatch(&self.history, 1, &sent_text),
            bits_rate(scale)
        ));

        self.link
            .set("State", if nic.is_up { "Connected" } else { "Down" });
        let speed = if nic.speed > 0 {
            format!("{} Mbit/s", nic.speed)
        } else {
            "not reported".into()
        };
        self.link.set("Link speed", &speed);
        let or_dash = |text: &str| {
            if text.is_empty() {
                "-".into()
            } else {
                text.to_string()
            }
        };
        self.link.set("Duplex", &or_dash(&nic.duplex));
        self.link.set("IPv4 address", &or_dash(&nic.addr));
        self.link.set("Interface", &nic.name);

        self.traffic.set("Receive", &recv);
        self.traffic.set("Send", &sent);
        self.traffic.set("Total received", &bytes_h(nic.recv));
        self.traffic.set("Total sent", &bytes_h(nic.sent));
        self.traffic.set("Graph scale", &bits_rate(scale));
    }
}

// -- Disk --------------------------------------------------------------------

type Mounts = Vec<(String, String, u64, u64, f64)>;

pub struct DiskPane {
    base: Base,
    name: String,
    scale: AutoScale,
    active: HistoryGraph,
    active_legend: gtk::Label,
    transfer: HistoryGraph,
    transfer_legend: gtk::Label,
    hardware: InfoFrame,
    activity: InfoFrame,
    volumes: gtk::Grid,
    volumes_frame: gtk::Frame,
    mounts: RefCell<Mounts>,
}

impl DiskPane {
    pub fn new(name: &str, classic: bool) -> Self {
        let base = Base::new(classic);
        let active = base.graph(110, &[XP_GREEN], false);
        let transfer = base.graph(110, FLOW_COLOURS, false);
        let (framed, active_legend) = base.framed("Active Time (100%)", &active);
        base.add(&framed);
        let (framed, transfer_legend) = base.framed("Disk Transfer Rate", &transfer);
        base.add(&framed);
        let hardware = InfoFrame::new(
            "Drive",
            &[
                "Model",
                "Type",
                "Capacity",
                "Device",
                "Average response time",
            ],
        );
        let activity = InfoFrame::new(
            "Activity",
            &[
                "Active time",
                "Read speed",
                "Write speed",
                "Read IOPS",
                "Write IOPS",
            ],
        );
        base.readouts(&[&hardware, &activity]);
        let volumes = gtk::Grid::builder()
            .row_spacing(4)
            .column_spacing(14)
            .build();
        let volumes_frame = frame("Volumes", &volumes);
        volumes_frame.set_no_show_all(true);
        base.add(&volumes_frame);
        DiskPane {
            base,
            name: name.into(),
            scale: AutoScale::new(1 << 20),
            active,
            active_legend,
            transfer,
            transfer_legend,
            hardware,
            activity,
            volumes,
            volumes_frame,
            mounts: RefCell::default(),
        }
    }

    fn rebuild_volumes(&self, mounts: &Mounts) {
        for child in self.volumes.children() {
            self.volumes.remove(&child);
        }
        let align = |column: i32| if column < 2 { 0.0 } else { 1.0 };
        let headers = ["Mounted on", "Type", "Size", "Used", "Free", "Full"];
        for (column, text) in (0..).zip(headers) {
            let label = dim_label(text);
            label.set_xalign(align(column));
            self.volumes.attach(&label, column, 0, 1, 1);
        }
        for (row, (mount, kind, total, used, percent)) in (1..).zip(mounts) {
            let cells = [
                mount.clone(),
                kind.clone(),
                bytes_h(*total),
                bytes_h(*used),
                bytes_h(total.saturating_sub(*used)),
                format!("{percent:.1} %"),
            ];
            for (column, text) in (0..).zip(cells) {
                let label = gtk::Label::builder()
                    .label(text)
                    .xalign(align(column))
                    .selectable(true)
                    .ellipsize(pango::EllipsizeMode::End)
                    .build();
                self.volumes.attach(&label, column, row, 1, 1);
            }
        }
        if mounts.is_empty() {
            self.volumes_frame.hide();
        } else {
            self.volumes_frame.set_no_show_all(false);
            self.volumes_frame.show_all();
        }
    }
}

impl Pane for DiskPane {
    fn base(&self) -> &Base {
        &self.base
    }

    fn update(&self, s: &SystemSnapshot) {
        let Some(drive) = s.drives.iter().find(|d| d.name == self.name) else {
            return;
        };
        self.active.push(&[drive.active / 100.0], None);
        let scale = self.scale.fit(drive.total_bps(), 0.0);
        let (read, write) = (rate(drive.read_bps), rate(drive.write_bps));
        let (read_text, write_text) = (format!("Read {read}"), format!("Write {write}"));
        self.transfer.push(
            &[drive.read_bps / scale, drive.write_bps / scale],
            Some(format!("{read_text}\n{write_text}")),
        );
        let active = format!("{:.0} %", drive.active);
        set_text(
            &self.active_legend,
            &format!("{active} of the last second had at least one request in flight"),
        );
        self.transfer_legend.set_markup(&format!(
            "{}   {}   ·   scale {}/s",
            swatch(&self.transfer, 0, &read_text),
            swatch(&self.transfer, 1, &write_text),
            bytes_n(scale, 1)
        ));

        self.hardware
            .set_with_tip("Model", &drive.model, &drive.model);
        self.hardware.set("Type", &drive.kind);
        self.hardware.set("Capacity", &bytes_h(drive.size));
        self.hardware.set("Device", &format!("/dev/{}", drive.name));
        let response = if drive.response_ms > 0.0 {
            format!("{:.2} ms", drive.response_ms)
        } else {
            "-".into()
        };
        self.hardware.set("Average response time", &response);

        self.activity.set("Active time", &active);
        self.activity.set("Read speed", &read);
        self.activity.set("Write speed", &write);
        self.activity
            .set("Read IOPS", &format!("{:.0}", drive.read_iops));
        self.activity
            .set("Write IOPS", &format!("{:.0}", drive.write_iops));

        if drive.mounts != *self.mounts.borrow() {
            self.rebuild_volumes(&drive.mounts);
            *self.mounts.borrow_mut() = drive.mounts.clone();
        }
    }
}

// -- GPU ---------------------------------------------------------------------

struct Engine {
    name: String,
    graph: HistoryGraph,
    label: gtk::Label,
}

pub struct GpuPane {
    base: Base,
    ctx: Rc<Ctx>,
    key: String,
    history: HistoryGraph,
    legend: gtk::Label,
    engines: RefCell<Vec<Engine>>,
    engine_grid: gtk::Grid,
    engine_frame: gtk::Frame,
    mem_scale: AutoScale,
    mem_history: HistoryGraph,
    mem_legend: gtk::Label,
    mem_frame: gtk::Frame,
    hardware: InfoFrame,
    usage: InfoFrame,
    note: gtk::Label,
}

impl GpuPane {
    pub fn new(ctx: &Rc<Ctx>, key: &str, classic: bool) -> Self {
        let base = Base::new(classic);
        let history = base.graph(150, &[XP_GREEN], false);
        let (framed, legend) = base.framed("GPU Utilisation", &history);
        base.add(&framed);

        let engine_grid = gtk::Grid::builder()
            .column_spacing(6)
            .row_spacing(6)
            .column_homogeneous(true)
            .build();
        let engine_frame = frame("Engines", &engine_grid);
        engine_frame.set_no_show_all(true);
        base.add(&engine_frame);

        // Its own chart, as Windows does: how full the card's memory is says
        // something quite different from how busy its engines are.
        let mem_history = base.graph(90, &[XP_YELLOW], false);
        let (mem_frame, mem_legend) = base.framed("GPU Memory", &mem_history);
        base.add(&mem_frame);

        let hardware = InfoFrame::new(
            "Adapter",
            &["Name", "Driver", "PCI address", "Clock", "Temperature"],
        );
        let usage = InfoFrame::new(
            "Utilisation",
            &[
                "Busy",
                "Memory in use",
                "Memory total",
                "Open clients",
                "Measured by",
            ],
        );
        base.readouts(&[&hardware, &usage]);
        let note = dim_label("");
        note.set_line_wrap(true);
        base.add(&note);
        GpuPane {
            base,
            ctx: ctx.clone(),
            key: key.into(),
            history,
            legend,
            engines: RefCell::default(),
            engine_grid,
            engine_frame,
            mem_scale: AutoScale::new(256 << 20),
            mem_history,
            mem_legend,
            mem_frame,
            hardware,
            usage,
            note,
        }
    }

    fn update_engines(&self, gpu: &GpuInfo) {
        let mut names: Vec<&String> = gpu.engines.iter().map(|(name, _)| name).collect();
        names.sort_by_key(|name| engine_sort_key(name));
        if !names
            .iter()
            .copied()
            .eq(self.engines.borrow().iter().map(|e| &e.name))
        {
            self.rebuild_engines(&names);
        }
        for engine in self.engines.borrow().iter() {
            let value = gpu
                .engines
                .iter()
                .find(|(name, _)| *name == engine.name)
                .map_or(0.0, |(_, v)| *v);
            engine.graph.push(&[value / 100.0], None);
            set_text(&engine.label, &format!("{}  {value:.0} %", engine.name));
        }
    }

    fn rebuild_engines(&self, names: &[&String]) {
        for child in self.engine_grid.children() {
            self.engine_grid.remove(&child);
        }
        let mut graphs = self.base.graphs.borrow_mut();
        let old = self.engines.take();
        graphs.retain(|g| !old.iter().any(|e| e.graph.widget() == g.widget()));
        if names.is_empty() {
            self.engine_frame.hide();
            return;
        }
        // Rows of up to four, balanced so five engines read 3 + 2, not 4 + 1.
        let columns = names.len().div_ceil(names.len().div_ceil(4));
        let armed = self.ctx.cfg().tank_mode;
        for (index, name) in names.iter().enumerate() {
            let graph = HistoryGraph::new(GraphOptions {
                capacity: 310,
                height: 56,
                classic: self.base.classic.get(),
                grid: (6, 4),
                colours: vec![XP_GREEN],
                ..Default::default()
            });
            // Engines can turn up after the pane did, Tank Mode or not.
            graph.set_tank_mode(armed);
            let (cell, label) = captioned(&graph, name);
            let place = |n: usize| n as i32;
            self.engine_grid
                .attach(&cell, place(index % columns), place(index / columns), 1, 1);
            graphs.push(graph.clone());
            self.engines.borrow_mut().push(Engine {
                name: name.to_string(),
                graph,
                label,
            });
        }
        self.engine_frame.set_no_show_all(false);
        self.engine_frame.show_all();
    }

    fn update_memory(&self, gpu: &GpuInfo) {
        let used = bytes_h(gpu.mem_used);
        let (title, scale, text) = if gpu.mem_total > 0 {
            let text = format!(
                "In use {used} of {}   ·   {:.0} %",
                bytes_h(gpu.mem_total),
                ratio(gpu.mem_used, gpu.mem_total) * 100.0
            );
            (" Dedicated GPU Memory ", gpu.mem_total as f64, text)
        } else {
            // An integrated GPU borrows system RAM and has no size of its own
            // to draw against, so this one scales like the network graph.
            let scale = self.mem_scale.fit(gpu.mem_used as f64, 0.0);
            let text = format!("In use {used}   ·   scale {}", bytes_n(scale, 1));
            (" Shared GPU Memory ", scale, text)
        };
        self.mem_history
            .push(&[gpu.mem_used as f64 / scale], Some(used));
        if self.mem_frame.label().as_deref() != Some(title) {
            self.mem_frame.set_label(Some(title));
        }
        self.mem_legend
            .set_markup(&swatch(&self.mem_history, 0, &text));
    }
}

impl Pane for GpuPane {
    fn base(&self) -> &Base {
        &self.base
    }

    fn update(&self, s: &SystemSnapshot) {
        let Some(gpu) = s.gpus.iter().find(|g| g.key == self.key) else {
            return;
        };
        let busy = format!("{:.0} %", gpu.busy);
        self.history.push(&[gpu.busy / 100.0], None);
        self.legend
            .set_markup(&swatch(&self.history, 0, &format!("Busy {busy}")));
        self.update_engines(gpu);
        self.update_memory(gpu);

        let or = |known: bool, text: String, other: &str| if known { text } else { other.into() };
        self.hardware.set_with_tip("Name", &gpu.name, &gpu.name);
        self.hardware.set("Driver", &gpu.driver);
        self.hardware.set(
            "PCI address",
            &or(!gpu.pdev.is_empty(), gpu.pdev.clone(), "-"),
        );
        let mut clock = mhz(gpu.freq);
        if gpu.freq > 0.0 && gpu.freq_max > 0.0 {
            clock += &format!("  (max {:.0})", gpu.freq_max);
        }
        self.hardware.set("Clock", &clock);
        self.hardware.set(
            "Temperature",
            &or(gpu.temp != 0.0, format!("{:.0} °C", gpu.temp), "-"),
        );

        self.usage.set("Busy", &busy);
        self.usage.set(
            "Memory in use",
            &or(gpu.mem_used > 0, bytes_h(gpu.mem_used), "-"),
        );
        self.usage.set(
            "Memory total",
            &or(gpu.mem_total > 0, bytes_h(gpu.mem_total), "shared with RAM"),
        );
        self.usage.set(
            "Open clients",
            &or(gpu.clients > 0, gpu.clients.to_string(), "-"),
        );
        self.usage.set("Measured by", &gpu.source);
        set_text(&self.note, &gpu.note);
        self.note.set_visible(!gpu.note.is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_scale_has_a_floor_a_cap_and_decays() {
        let scale = AutoScale::new(100);
        assert_eq!(scale.fit(0.0, 0.0), 125.0);
        assert_eq!(scale.fit(1000.0, 0.0), 1250.0);
        assert_eq!(scale.fit(0.0, 0.0), 995.0 * 1.25);
        assert_eq!(scale.fit(5000.0, 2000.0), 2000.0);
    }
}
