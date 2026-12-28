//! Cairo widgets for the Performance tab.
//!
//! Colours come from the GTK style context on every draw, so the graphs
//! follow the desktop theme. 'Classic' mode is the deliberate exception: it
//! reproduces the Windows XP Task Manager palette, sampled from a screenshot
//! of the real thing, with the meters drawn as 2px segments separated by a
//! 1px gap, every segment painted, and the reading printed in green under the
//! bar. E-cores are the one thing XP never had to think about: their user
//! time is blue, so a hybrid CPU's two kinds of core can be told apart.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, VecDeque};
use std::f64::consts::TAU;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use gtk::cairo::{Context, Error, LineJoin};
use gtk::prelude::*;
use gtk::{gdk, glib, pango};

use super::tankmode::{Battlefield, Geometry, FRAME_MS};
use crate::backend::units::ago;

pub type Rgb = (f64, f64, f64);

pub const XP_PLATE: Rgb = (0.0, 0.0, 0.0);
pub const XP_DARK: Rgb = (0.0, 0.25, 0.0);
pub const XP_GREEN: Rgb = (0.0, 1.0, 0.0);
pub const XP_RED: Rgb = (1.0, 0.0, 0.0);
pub const XP_YELLOW: Rgb = (1.0, 1.0, 0.0);
/// E-core user time.
pub const XP_BLUE: Rgb = (0.2, 0.6, 1.0);
/// Burnt ends of a trace cut by Tank Mode.
const CHAR: Rgb = (0.34, 0.11, 0.03);

const SEGMENT: i32 = 2;
const SEGMENT_GAP: i32 = 1;

/// How many times more samples a plate holds than its linear half alone.
const SQUASH_RATIO: f64 = 7.0;
/// Closest two vertical rules may sit.
const GRID_MIN_GAP: f64 = 3.0;

fn mix(a: Rgb, b: Rgb, t: f64) -> Rgb {
    let m = |a: f64, b: f64| a * (1.0 - t) + b * t;
    (m(a.0, b.0), m(a.1, b.1), m(a.2, b.2))
}

/// The same colour with its hue turned, and saturated enough to tell apart.
fn rotate((r, g, b): Rgb, turns: f64) -> Rgb {
    let (max, min) = (r.max(g).max(b), r.min(g).min(b));
    let (l, d) = ((max + min) / 2.0, max - min);
    let (mut h, mut s) = (0.0, 0.0);
    if d > 0.0 {
        s = d / if l <= 0.5 { max + min } else { 2.0 - max - min };
        h = if max == r {
            (g - b) / d
        } else if max == g {
            2.0 + (b - r) / d
        } else {
            4.0 + (r - g) / d
        } / 6.0;
    }
    let (h, s) = ((h + turns).rem_euclid(1.0), s.max(0.45));
    let high = if l <= 0.5 {
        l * (1.0 + s)
    } else {
        l + s - l * s
    };
    let low = 2.0 * l - high;
    let channel = |h: f64| {
        let h = h.rem_euclid(1.0);
        if h < 1.0 / 6.0 {
            low + (high - low) * h * 6.0
        } else if h < 0.5 {
            high
        } else if h < 2.0 / 3.0 {
            low + (high - low) * (2.0 / 3.0 - h) * 6.0
        } else {
            low
        }
    };
    (channel(h + 1.0 / 3.0), channel(h), channel(h - 1.0 / 3.0))
}

/// Resolved once per draw and shared by every element of a widget.
struct Palette {
    classic: bool,
    bg: Rgb,
    grid: Rgb,
    unlit: Rgb,
    frame: Rgb,
    text: Rgb,
    series: [Rgb; 4],
    fill_alpha: f64,
    line_width: f64,
}

impl Palette {
    fn new(widget: &gtk::DrawingArea, classic: bool) -> Self {
        if classic {
            return Palette {
                classic,
                bg: XP_PLATE,
                grid: XP_DARK,
                unlit: XP_DARK,
                frame: XP_DARK,
                text: XP_GREEN,
                series: [XP_GREEN, XP_YELLOW, XP_RED, (0.0, 0.85, 0.55)],
                fill_alpha: 1.0,
                line_width: 1.0,
            };
        }
        let context = widget.style_context();
        let named = |name: &str, fallback: Rgb| {
            context
                .lookup_color(name)
                .map_or(fallback, |c| (c.red(), c.green(), c.blue()))
        };
        let base = named("theme_base_color", (1.0, 1.0, 1.0));
        let fg = named("theme_fg_color", (0.0, 0.0, 0.0));
        let accent = named("theme_selected_bg_color", (0.2, 0.5, 0.9));
        let bg = mix(base, fg, 0.06);
        Palette {
            classic,
            bg,
            grid: mix(bg, fg, 0.16),
            unlit: mix(bg, fg, 0.13),
            frame: mix(bg, fg, 0.32),
            text: mix(bg, fg, 0.75),
            series: [
                accent,
                rotate(accent, 0.45),
                rotate(accent, 0.18),
                rotate(accent, 0.72),
            ],
            fill_alpha: 0.22,
            line_width: 1.4,
        }
    }

    /// `own` is a graph's colours for its series in classic mode.
    fn colour(&self, own: &[Rgb], index: usize) -> Rgb {
        if self.classic && !own.is_empty() {
            own[index % own.len()]
        } else {
            self.series[index % self.series.len()]
        }
    }
}

fn source(cr: &Context, (r, g, b): Rgb) {
    cr.set_source_rgb(r, g, b);
}

fn text_layout(cr: &Context, text: &str, size: f64) -> pango::Layout {
    let layout = pangocairo::functions::create_layout(cr);
    let mut font = pango::FontDescription::from_string("Sans");
    font.set_size((size * f64::from(pango::SCALE)) as i32);
    layout.set_font_description(Some(&font));
    layout.set_text(text);
    layout
}

/// The time axis of a graph.
///
/// It does not give every second the same width. The newest samples fill the
/// right half at full resolution; older ones are folded into the left half by
/// an exponential that starts at exactly the same scale and tightens from
/// there, so the join is invisible and a graph holds seven times the history
/// in the same box. Index 0 is the oldest sample, capacity - 1 the newest.
#[derive(Clone, Copy, Debug)]
pub struct Axis {
    pub capacity: usize,
    pub squash: bool,
}

impl Axis {
    fn last(&self) -> f64 {
        self.capacity as f64 - 1.0
    }

    fn linear(&self) -> bool {
        !self.squash || self.capacity < 8
    }

    /// How many of the newest samples get the right half to themselves.
    pub fn linear_samples(&self) -> f64 {
        (self.capacity as f64 / SQUASH_RATIO).max(2.0)
    }

    pub fn sample_x(&self, index: f64, w: f64) -> f64 {
        let age = self.last() - index;
        if self.linear() {
            return w - age * (w / self.last().max(1.0));
        }
        let (half, lin) = (w * 0.5, self.linear_samples());
        if age <= lin {
            w - age * (half / lin)
        } else {
            half * (1.0 - age / lin).exp()
        }
    }

    /// The inverse: which sample sits under a pixel.
    pub fn x_sample(&self, x: f64, w: f64) -> f64 {
        if self.linear() {
            return self.last() - (w - x) / (w / self.last().max(1.0)).max(1e-6);
        }
        let (half, lin) = (w * 0.5, self.linear_samples());
        let age = if x >= half {
            (w - x) * lin / half
        } else {
            lin * (1.0 - (x.max(1e-6) / half).ln())
        };
        self.last() - age
    }
}

/// One flag per sample: was this reading blown off the plate?
fn damage_mask(n: usize, holes: &[(f64, f64)]) -> Vec<bool> {
    let mut gone = vec![false; n];
    for &(centre, half) in holes {
        let low = (centre - half).floor().max(0.0) as usize;
        let high = (centre + half).ceil();
        if high >= 0.0 {
            let high = (high as usize).min(n - 1);
            (low..=high).for_each(|i| gone[i] = true);
        }
    }
    gone
}

/// One drawn point: x, a value per series, and whether it was blown away.
struct Column {
    x: f64,
    values: Vec<f64>,
    gone: bool,
}

/// Collapse the samples that land on one pixel into a single point. Deep in
/// the compressed half that can be dozens; drawing them all would be a smear
/// that flickers as it scrolls, so a column carries their mean.
fn columns(xs: &[f64], outlines: &[Vec<f64>], gone: &[bool]) -> Vec<Column> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < xs.len() {
        let same = |x: &&f64| x.floor() == xs[i].floor();
        let j = i + xs[i..].iter().take_while(same).count();
        let span = (j - i) as f64;
        out.push(Column {
            x: (xs[i] + xs[j - 1]) * 0.5,
            values: outlines
                .iter()
                .map(|o| o[i..j].iter().sum::<f64>() / span)
                .collect(),
            gone: gone[i..j].iter().filter(|g| **g).count() * 2 >= j - i,
        });
        i = j;
    }
    out
}

pub struct GraphOptions {
    pub capacity: usize,
    pub series: usize,
    pub height: i32,
    pub classic: bool,
    /// Cells across and down.
    pub grid: (u32, u32),
    /// Draw the series on top of one another, the way Task Manager shows
    /// kernel time beneath user time.
    pub stacked: bool,
    pub colours: Vec<Rgb>,
    /// Off for the card sparklines, which are too small for the compressed
    /// history or a popup to be worth anything.
    pub squash: bool,
    pub hover: bool,
}

impl Default for GraphOptions {
    fn default() -> Self {
        GraphOptions {
            capacity: 120,
            series: 1,
            height: 90,
            classic: false,
            grid: (12, 6),
            stacked: false,
            colours: Vec::new(),
            squash: true,
            hover: true,
        }
    }
}

struct State {
    axis: Axis,
    classic: bool,
    stacked: bool,
    grid: (u32, u32),
    colours: Vec<Rgb>,
    data: Vec<VecDeque<f64>>,
    /// When each sample was taken, and what it was in real units. The plotted
    /// values are scaled by an axis that has often moved since.
    notes: VecDeque<Option<(Instant, Option<String>)>>,
    phase: usize,
    /// The highest line, for Tank Mode to set its fires on.
    outline: Vec<f64>,
    hover: Option<f64>,
    field: Option<Battlefield>,
}

struct Inner {
    area: gtk::DrawingArea,
    state: RefCell<State>,
    animating: Cell<bool>,
    hover_tick: Cell<bool>,
}

/// A scrolling history plot - the 'CPU Usage History' box.
#[derive(Clone)]
pub struct HistoryGraph(Rc<Inner>);

fn blank<T: Clone>(value: T, n: usize) -> VecDeque<T> {
    std::iter::repeat_n(value, n).collect()
}

impl HistoryGraph {
    pub fn new(options: GraphOptions) -> Self {
        let n = options.capacity;
        let area = gtk::DrawingArea::new();
        area.set_size_request(-1, options.height);
        let graph = HistoryGraph(Rc::new(Inner {
            area,
            state: RefCell::new(State {
                axis: Axis {
                    capacity: n,
                    squash: options.squash,
                },
                classic: options.classic,
                stacked: options.stacked,
                grid: options.grid,
                colours: options.colours,
                data: vec![blank(0.0, n); options.series],
                notes: blank(None, n),
                phase: 0,
                outline: Vec::new(),
                hover: None,
                field: None,
            }),
            animating: Cell::new(false),
            hover_tick: Cell::new(false),
        }));
        let weak = Rc::downgrade(&graph.0);
        graph.0.area.connect_draw(move |area, cr| {
            if let Some(inner) = weak.upgrade() {
                let (w, h) = (area.allocated_width(), area.allocated_height());
                let mut state = inner.state.borrow_mut();
                let _ = state.draw(area, cr, f64::from(w), f64::from(h));
            }
            glib::Propagation::Proceed
        });
        graph.connect_pointer(options.hover);
        graph
    }

    pub fn widget(&self) -> &gtk::DrawingArea {
        &self.0.area
    }

    fn connect_pointer(&self, hover: bool) {
        let area = &self.0.area;
        area.add_events(gdk::EventMask::BUTTON_PRESS_MASK);
        let weak = Rc::downgrade(&self.0);
        area.connect_button_press_event(move |_, event| {
            let Some(graph) = weak.upgrade().map(HistoryGraph) else {
                return glib::Propagation::Proceed;
            };
            if event.button() != 1 || !graph.tank_mode() {
                return glib::Propagation::Proceed;
            }
            let (x, y) = event.position();
            graph.fire_at(x, y);
            glib::Propagation::Stop
        });
        if !hover {
            return;
        }
        area.add_events(gdk::EventMask::POINTER_MOTION_MASK | gdk::EventMask::LEAVE_NOTIFY_MASK);
        let weak = Rc::downgrade(&self.0);
        area.connect_motion_notify_event(move |_, event| {
            if let Some(inner) = weak.upgrade() {
                HistoryGraph(inner).set_hover(Some(event.position().0));
            }
            glib::Propagation::Proceed
        });
        let weak = Rc::downgrade(&self.0);
        area.connect_leave_notify_event(move |_, _| {
            if let Some(inner) = weak.upgrade() {
                HistoryGraph(inner).set_hover(None);
            }
            glib::Propagation::Proceed
        });
        let weak = Rc::downgrade(&self.0);
        area.connect_unmap(move |_| {
            if let Some(inner) = weak.upgrade() {
                HistoryGraph(inner).set_hover(None);
            }
        });
    }

    /// Where the pointer is, for the vertical line and its popup.
    pub fn set_hover(&self, x: Option<f64>) {
        self.0.state.borrow_mut().hover = x;
        self.0.area.queue_draw();
        if x.is_some() && !self.0.hover_tick.replace(true) {
            // Keeps the "n s ago" honest while updates are paused.
            every(&self.0, Duration::from_secs(1), |inner| {
                let on = inner.state.borrow().hover.is_some();
                inner.hover_tick.set(on);
                on
            });
        }
    }

    // -- tank mode -----------------------------------------------------------

    pub fn set_tank_mode(&self, enabled: bool) {
        if enabled == self.tank_mode() {
            return;
        }
        self.0.state.borrow_mut().field = enabled.then(Battlefield::default);
        self.0
            .area
            .set_tooltip_text(enabled.then_some("Tank Mode: click to fire."));
        self.0.area.queue_draw();
    }

    pub fn tank_mode(&self) -> bool {
        self.0.state.borrow().field.is_some()
    }

    pub fn fire_at(&self, x: f64, y: f64) {
        let area = &self.0.area;
        {
            let mut state = self.0.state.borrow_mut();
            let State {
                axis,
                outline,
                field: Some(field),
                ..
            } = &mut *state
            else {
                return;
            };
            field.fire_at(
                x,
                y,
                &Geometry {
                    axis: *axis,
                    w: f64::from(area.allocated_width().max(1)),
                    h: f64::from(area.allocated_height().max(1)),
                    outline,
                },
            );
        }
        if !self.0.animating.replace(true) {
            every(&self.0, Duration::from_millis(FRAME_MS), |inner| {
                let mut state = inner.state.borrow_mut();
                let on = state.field.as_mut().is_some_and(Battlefield::tick);
                inner.animating.set(on);
                on
            });
        }
    }

    pub fn holes(&self) -> Vec<(f64, f64)> {
        let state = self.0.state.borrow();
        state
            .field
            .as_ref()
            .map(Battlefield::holes)
            .unwrap_or_default()
    }

    // -- data ----------------------------------------------------------------

    pub fn axis(&self) -> Axis {
        self.0.state.borrow().axis
    }

    /// Add one reading per series, scaled 0-1. `label` is what the hover
    /// popup says it was, in real units; without one it shows percentages.
    pub fn push(&self, values: &[f64], label: Option<String>) {
        let mut state = self.0.state.borrow_mut();
        for (series, value) in state.data.iter_mut().zip(values) {
            series.pop_front();
            series.push_back(if value.is_finite() {
                value.clamp(0.0, 1.0)
            } else {
                0.0
            });
        }
        state.notes.pop_front();
        state.notes.push_back(Some((Instant::now(), label)));
        state.phase = (state.phase + 1) % state.axis.capacity;
        if let Some(field) = &mut state.field {
            field.scroll();
        }
        self.0.area.queue_draw();
    }

    /// Change what is plotted, which empties the graph.
    pub fn set_series(&self, count: usize, colours: Vec<Rgb>, stacked: bool) {
        let mut state = self.0.state.borrow_mut();
        let n = state.axis.capacity;
        state.stacked = stacked;
        state.colours = colours;
        state.data = vec![blank(0.0, n); count];
        state.notes = blank(None, n);
        self.0.area.queue_draw();
    }

    pub fn set_classic(&self, classic: bool) {
        self.0.state.borrow_mut().classic = classic;
        self.0.area.queue_draw();
    }

    /// The colour a series is drawn in right now, for legend swatches.
    pub fn series_hex(&self, index: usize) -> String {
        let state = self.0.state.borrow();
        let (r, g, b) = Palette::new(&self.0.area, state.classic).colour(&state.colours, index);
        let byte = |v: f64| (v * 255.0) as u8;
        format!("#{:02X}{:02X}{:02X}", byte(r), byte(g), byte(b))
    }
}

/// Redraw on a timer for as long as `step` says so.
fn every(inner: &Rc<Inner>, period: Duration, step: impl Fn(&Inner) -> bool + 'static) {
    let weak: Weak<Inner> = Rc::downgrade(inner);
    glib::timeout_add_local(period, move || {
        let Some(inner) = weak.upgrade() else {
            return glib::ControlFlow::Break;
        };
        inner.area.queue_draw();
        if step(&inner) {
            glib::ControlFlow::Continue
        } else {
            glib::ControlFlow::Break
        }
    });
}

impl State {
    /// What each series is drawn up to: itself, or the running total.
    fn outlines(&self) -> Vec<Vec<f64>> {
        let mut out: Vec<Vec<f64>> = Vec::with_capacity(self.data.len());
        for series in &self.data {
            let line = match out.last().filter(|_| self.stacked) {
                Some(below) => below
                    .iter()
                    .zip(series)
                    .map(|(a, b)| (a + b).min(1.0))
                    .collect(),
                None => series.iter().copied().collect(),
            };
            out.push(line);
        }
        out
    }

    fn draw_grid(&self, cr: &Context, pal: &Palette, w: f64, h: f64) -> Result<(), Error> {
        cr.set_line_width(1.0);
        source(cr, pal.grid);
        // Vertical lines are spaced by samples and drawn through the same
        // axis as the data, so they compress towards the left exactly as the
        // readings do, and drift left with the history as the original's did.
        // They stop once they would be too close together, which is a clean
        // edge rather than a gap.
        let step = self.axis.linear_samples() * 2.0 / f64::from(self.grid.0.max(1));
        let step = step.round().max(1.0) as usize;
        let mut age = self.phase % step;
        let mut previous = w + 99.0;
        while age < self.axis.capacity {
            let x = self.axis.sample_x((self.axis.capacity - 1 - age) as f64, w);
            if x < 0.5 || previous - x < GRID_MIN_GAP {
                break;
            }
            cr.move_to(x.round() + 0.5, 0.0);
            cr.line_to(x.round() + 0.5, h);
            previous = x;
            age += step;
        }
        for i in 1..self.grid.1 {
            let y = (h * f64::from(i) / f64::from(self.grid.1)).round() + 0.5;
            cr.move_to(0.0, y);
            cr.line_to(w, y);
        }
        cr.stroke()
    }

    fn draw(&mut self, area: &gtk::DrawingArea, cr: &Context, w: f64, h: f64) -> Result<(), Error> {
        let pal = Palette::new(area, self.classic);
        source(cr, pal.bg);
        cr.rectangle(0.0, 0.0, w, h);
        cr.fill()?;
        self.draw_grid(cr, &pal, w, h)?;

        let n = self.axis.capacity;
        let outlines = self.outlines();
        let holes = self
            .field
            .as_ref()
            .map(Battlefield::holes)
            .unwrap_or_default();
        let xs: Vec<f64> = (0..n).map(|i| self.axis.sample_x(i as f64, w)).collect();
        let points = columns(&xs, &outlines, &damage_mask(n, &holes));
        // One run of adjacent columns per surviving stretch of trace.
        let runs: Vec<&[Column]> = points
            .split(|c| c.gone)
            .filter(|run| run.len() > 1)
            .collect();
        let y = |v: f64| h - v * (h - 1.0);

        // Paint from the tallest down so nothing is buried by a line above.
        let mut order: Vec<usize> = (0..outlines.len()).rev().collect();
        if pal.classic && !self.stacked {
            order.sort_by(|&a, &b| outlines[b][n - 1].total_cmp(&outlines[a][n - 1]));
        }
        for index in order {
            let colour = pal.colour(&self.colours, index);
            // The XP graph was a line on a plate, not a block of colour. Theme
            // mode keeps a soft wash, which is what makes it read as the
            // modern alternative rather than the same drawing recoloured.
            if !pal.classic {
                for run in &runs {
                    cr.move_to(run[0].x, h);
                    for c in *run {
                        cr.line_to(c.x, y(c.values[index]));
                    }
                    cr.line_to(run[run.len() - 1].x, h);
                    cr.close_path();
                    cr.set_source_rgba(colour.0, colour.1, colour.2, pal.fill_alpha);
                    cr.fill()?;
                }
            }
            source(cr, colour);
            cr.set_line_width(pal.line_width);
            cr.set_line_join(LineJoin::Round);
            for run in &runs {
                cr.new_path();
                for c in *run {
                    cr.line_to(c.x, y(c.values[index]));
                }
                cr.stroke()?;
            }
            if holes.is_empty() {
                continue;
            }
            // Torn ends where the line was cut, so a break reads as damage
            // rather than as missing data.
            source(cr, CHAR);
            for run in &runs {
                for (c, direction) in [(&run[0], -1.0), (&run[run.len() - 1], 1.0)] {
                    if c.x > 1.0 && c.x < w - 1.0 {
                        cr.move_to(c.x, y(c.values[index]));
                        cr.line_to(c.x + direction * 3.0, y(c.values[index]) + 3.5);
                        cr.stroke()?;
                    }
                }
            }
        }

        self.outline = (0..n)
            .map(|i| outlines.iter().map(|o| o[i]).fold(0.0, f64::max))
            .collect();
        if let Some(field) = &mut self.field {
            field.draw(
                cr,
                &Geometry {
                    axis: self.axis,
                    w,
                    h,
                    outline: &self.outline,
                },
            )?;
        }
        if let Some(x) = self.hover {
            self.draw_hover(cr, &pal, x, w, h, &outlines)?;
        }
        source(cr, pal.frame);
        cr.set_line_width(1.0);
        cr.rectangle(0.5, 0.5, w - 1.0, h - 1.0);
        cr.stroke()
    }

    fn default_label(&self, index: usize) -> String {
        let values = self.data.iter().map(|d| d[index] * 100.0);
        if self.stacked {
            return format!("{:.0} %", values.sum::<f64>().min(100.0));
        }
        values
            .map(|v| format!("{v:.0} %"))
            .collect::<Vec<_>>()
            .join("  ·  ")
    }

    fn draw_hover(
        &self,
        cr: &Context,
        pal: &Palette,
        pointer: f64,
        w: f64,
        h: f64,
        outlines: &[Vec<f64>],
    ) -> Result<(), Error> {
        let index = self.axis.x_sample(pointer, w).round();
        let index = index.clamp(0.0, self.axis.last()) as usize;
        let Some((taken, label)) = &self.notes[index] else {
            return Ok(()); // before the first reading
        };
        let x = self.axis.sample_x(index as f64, w).round() + 0.5;
        let (r, g, b) = pal.text;
        cr.set_source_rgba(r, g, b, 0.8);
        cr.set_line_width(1.0);
        cr.move_to(x, 0.0);
        cr.line_to(x, h);
        cr.stroke()?;
        for (i, outline) in outlines.iter().enumerate() {
            source(cr, pal.colour(&self.colours, i));
            cr.arc(x, h - outline[index] * (h - 1.0), 2.5, 0.0, TAU);
            cr.fill()?;
        }

        let label = label.clone().unwrap_or_else(|| self.default_label(index));
        let text = format!("{label}\n{}", ago(taken.elapsed().as_secs_f64()));
        let layout = text_layout(cr, &text, 8.5);
        let pad = 4.0;
        if f64::from(layout.pixel_size().1) + 2.0 * pad > h - 6.0 {
            // The per-core plates are too short for a stack of lines.
            layout.set_text(&text.replace('\n', "  ·  "));
        }
        let (tw, th) = layout.pixel_size();
        let (bw, bh) = (f64::from(tw) + 2.0 * pad, f64::from(th) + 2.0 * pad);
        // Beside the line, on whichever side has room.
        let right = x + 6.0;
        let left = if right + bw <= w - 2.0 {
            right
        } else {
            x - 6.0 - bw
        };
        let (bx, by) = (left.min(w - 2.0 - bw).max(2.0), 3.0);
        let (r, g, b) = pal.bg;
        cr.set_source_rgba(r, g, b, 0.92);
        cr.rectangle(bx, by, bw, bh);
        cr.fill()?;
        source(cr, pal.frame);
        cr.rectangle(bx + 0.5, by + 0.5, bw - 1.0, bh - 1.0);
        cr.stroke()?;
        source(cr, pal.text);
        cr.move_to(bx + pad, by + pad);
        pangocairo::functions::show_layout(cr, &layout);
        Ok(())
    }
}

struct MeterState {
    classic: bool,
    user: Rgb,
    value: f64,
    kernel: f64,
    caption: String,
}

/// The segmented 'CPU Usage' bar.
///
/// Every segment is painted: dark green when unlit, bright green for user
/// time, red for the kernel share at the bottom. The reading is printed
/// inside the plate below the bar, exactly as XP did it.
#[derive(Clone)]
pub struct Meter {
    pub area: gtk::DrawingArea,
    state: Rc<RefCell<MeterState>>,
}

impl Meter {
    pub fn new(classic: bool, width: i32, height: i32, user: Rgb) -> Self {
        let area = gtk::DrawingArea::new();
        area.set_size_request(width, height);
        let state = Rc::new(RefCell::new(MeterState {
            classic,
            user,
            value: 0.0,
            kernel: 0.0,
            caption: String::new(),
        }));
        let drawn = state.clone();
        area.connect_draw(move |area, cr| {
            let _ = draw_meter(area, cr, &drawn.borrow());
            glib::Propagation::Proceed
        });
        Meter { area, state }
    }

    /// Without a caption it reads as a percentage.
    pub fn set_value(&self, value: f64, kernel: f64, caption: Option<String>) {
        let value = value.clamp(0.0, 1.0);
        let kernel = kernel.clamp(0.0, value);
        let caption = caption.unwrap_or_else(|| format!("{:.0}%", value * 100.0));
        let mut state = self.state.borrow_mut();
        if (value - state.value).abs() > 0.0005
            || (kernel - state.kernel).abs() > 0.0005
            || caption != state.caption
        {
            (state.value, state.kernel, state.caption) = (value, kernel, caption);
            self.area.queue_draw();
        }
    }

    pub fn set_classic(&self, classic: bool) {
        self.state.borrow_mut().classic = classic;
        self.area.queue_draw();
    }
}

fn draw_meter(area: &gtk::DrawingArea, cr: &Context, state: &MeterState) -> Result<(), Error> {
    let (w, h) = (area.allocated_width(), area.allocated_height());
    let pal = Palette::new(area, state.classic);
    source(cr, pal.bg);
    cr.rectangle(0.0, 0.0, f64::from(w), f64::from(h));
    cr.fill()?;

    let (top, bottom) = (3, h - 15 - 3);
    let step = SEGMENT + SEGMENT_GAP;
    let count = ((bottom - top).max(1) / step).max(1);
    let share = |v: f64| (f64::from(count) * v).round() as i32;
    let (lit, red) = (share(state.value), share(state.kernel));
    let (user, kernel) = if pal.classic {
        (state.user, XP_RED)
    } else {
        (pal.series[0], pal.series[2])
    };
    for i in 0..count {
        source(
            cr,
            if i < red {
                kernel
            } else if i < lit {
                user
            } else {
                pal.unlit
            },
        );
        let y = bottom - (i + 1) * step + SEGMENT_GAP;
        cr.rectangle(
            3.0,
            f64::from(y),
            f64::from((w - 6).max(1)),
            f64::from(SEGMENT),
        );
        cr.fill()?;
    }
    if !state.caption.is_empty() {
        let layout = text_layout(cr, &state.caption, 9.0);
        let (tw, th) = layout.pixel_size();
        source(cr, if pal.classic { state.user } else { pal.text });
        cr.move_to(f64::from(w - tw) / 2.0, f64::from(h - 2 - th));
        pangocairo::functions::show_layout(cr, &layout);
    }
    source(cr, pal.frame);
    cr.set_line_width(1.0);
    cr.rectangle(0.5, 0.5, f64::from(w) - 1.0, f64::from(h) - 1.0);
    cr.stroke()
}

/// Lay n cells out wider than tall, the way Task Manager did; how many go in
/// a row.
fn grid_columns(n: usize) -> usize {
    let rows = (n as f64 / 2.0).sqrt().ceil().max(1.0) as usize;
    n.div_ceil(rows).max(1)
}

fn percent_of(values: &[f64], i: usize) -> f64 {
    values.get(i).copied().unwrap_or(0.0) / 100.0
}

/// One segmented meter per logical CPU, the way a multiprocessor XP box
/// showed a separate bar for every processor.
pub struct MeterGrid {
    pub grid: gtk::Grid,
    pub meters: Vec<Meter>,
}

impl MeterGrid {
    pub fn new(count: usize, classic: bool, efficient: &BTreeSet<usize>) -> Self {
        let grid = gtk::Grid::builder()
            .column_spacing(4)
            .row_spacing(4)
            .build();
        let columns = grid_columns(count);
        let meters: Vec<Meter> = (0..count)
            .map(|i| {
                let user = if efficient.contains(&i) {
                    XP_BLUE
                } else {
                    XP_GREEN
                };
                let meter = Meter::new(classic, 44, 68, user);
                grid.attach(
                    &meter.area,
                    (i % columns) as i32,
                    (i / columns) as i32,
                    1,
                    1,
                );
                meter
            })
            .collect();
        MeterGrid { grid, meters }
    }

    pub fn update(&self, values: &[f64], kernels: Option<&[f64]>) {
        for (i, meter) in self.meters.iter().enumerate() {
            let kernel = kernels.map_or(0.0, |k| percent_of(k, i));
            meter.set_value(percent_of(values, i), kernel, None);
        }
    }
}

/// One history graph per logical CPU - View > CPU History > One Graph Per CPU
/// in the original.
pub struct CoreGrid {
    pub grid: gtk::Grid,
    pub graphs: Vec<HistoryGraph>,
    efficient: BTreeSet<usize>,
}

impl CoreGrid {
    pub fn new(count: usize, classic: bool, efficient: &BTreeSet<usize>) -> Self {
        let grid = gtk::Grid::builder()
            .column_spacing(4)
            .row_spacing(4)
            .column_homogeneous(true)
            .row_homogeneous(true)
            .build();
        let columns = grid_columns(count);
        let graphs = (0..count)
            .map(|i| {
                let graph = HistoryGraph::new(GraphOptions {
                    capacity: 310,
                    height: 52,
                    classic,
                    grid: (6, 4),
                    ..Default::default()
                });
                let cell = captioned(&graph, &format!("CPU {i}")).0;
                grid.attach(&cell, (i % columns) as i32, (i / columns) as i32, 1, 1);
                graph
            })
            .collect();
        CoreGrid {
            grid,
            graphs,
            efficient: efficient.clone(),
        }
    }

    pub fn push(&self, values: &[f64], kernels: Option<&[f64]>) {
        for (i, graph) in self.graphs.iter().enumerate() {
            let total = percent_of(values, i);
            match kernels.map(|k| percent_of(k, i)) {
                Some(kernel) => graph.push(
                    &[kernel, (total - kernel).max(0.0)],
                    Some(format!(
                        "{:.0} %\nkernel {:.0} %",
                        total * 100.0,
                        kernel * 100.0
                    )),
                ),
                None => graph.push(&[total], None),
            }
        }
    }

    /// An E-core draws its user time in blue where the rest use green.
    pub fn set_series(&self, count: usize, colours: &[Rgb], stacked: bool) {
        for (i, graph) in self.graphs.iter().enumerate() {
            let own = |&c: &Rgb| {
                if c == XP_GREEN && self.efficient.contains(&i) {
                    XP_BLUE
                } else {
                    c
                }
            };
            graph.set_series(count, colours.iter().map(own).collect(), stacked);
        }
    }
}

/// A small graph with a line of text under it.
pub fn captioned(graph: &HistoryGraph, text: &str) -> (gtk::Box, gtk::Label) {
    let label = gtk::Label::builder().label(text).xalign(0.0).build();
    label.style_context().add_class("dim-label");
    label.set_widget_name("core-label");
    let cell = gtk::Box::new(gtk::Orientation::Vertical, 1);
    cell.pack_start(graph.widget(), true, true, 0);
    cell.pack_start(&label, false, false, 0);
    (cell, label)
}

#[cfg(test)]
mod tests {
    use super::*;

    const AXIS: Axis = Axis {
        capacity: 520,
        squash: true,
    };

    #[test]
    fn the_axis_is_linear_on_the_right_and_folds_the_rest() {
        let w = 700.0;
        let xs: Vec<f64> = (0..520).map(|i| AXIS.sample_x(f64::from(i), w)).collect();
        assert!(xs.windows(2).all(|p| p[0] <= p[1]));
        assert!((xs[519] - w).abs() < 0.01 && xs[0] < w * 0.02);
        let middle = AXIS.sample_x(519.0 - AXIS.linear_samples(), w);
        assert!((middle - w / 2.0).abs() < 0.01);
        let near = xs[519] - xs[518];
        assert!((near - (xs[509] - xs[508])).abs() < 0.01);
        assert!(xs[10] - xs[9] < near / 4.0);
    }

    #[test]
    fn the_axis_inverts() {
        for axis in [
            AXIS,
            Axis {
                capacity: 70,
                squash: false,
            },
        ] {
            for x in [1.0, 175.0, 350.0, 630.0, 699.0] {
                assert!((axis.sample_x(axis.x_sample(x, 700.0), 700.0) - x).abs() < 0.5);
            }
        }
    }

    #[test]
    fn samples_on_one_pixel_are_averaged() {
        let xs = [0.1, 0.5, 0.9, 1.5];
        let cols = columns(
            &xs,
            &[vec![0.0, 0.3, 0.6, 1.0]],
            &[true, true, false, false],
        );
        assert_eq!(cols.len(), 2);
        assert!((cols[0].values[0] - 0.3).abs() < 1e-9);
        assert!(cols[0].gone && !cols[1].gone);
    }

    #[test]
    fn holes_mask_the_samples_under_them() {
        let gone = damage_mask(10, &[(4.0, 1.0), (-5.0, 2.0), (9.5, 3.0)]);
        let hit: Vec<usize> = (0..10).filter(|&i| gone[i]).collect();
        assert_eq!(hit, [3, 4, 5, 6, 7, 8, 9]);
    }

    #[test]
    fn hues_turn_all_the_way_round() {
        let (r, g, b) = rotate((1.0, 0.0, 0.0), 1.0 / 3.0);
        assert!(r.abs() < 1e-9 && (g - 1.0).abs() < 1e-9 && b.abs() < 1e-9);
        assert_eq!(
            (grid_columns(1), grid_columns(8), grid_columns(28)),
            (1, 4, 7)
        );
    }
}
