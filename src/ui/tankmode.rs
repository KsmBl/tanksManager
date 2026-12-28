//! Tank Mode: shell the charts.
//!
//! Options > Tank Mode turns every history graph into a firing range. A tank
//! parks itself on the baseline, and clicking anywhere on the plate lays the
//! barrel onto that point and puts a round through it: muzzle flash, a shell
//! on a ballistic arc, an airburst of fire and debris, a crater blown clean
//! through the graph, and the trace left burning until it goes out.
//!
//! Damage is anchored to the samples it landed on, not to a place on the
//! screen, so a hole travels left with the data that was under it and finally
//! scrolls off the plate like everything else. The readings themselves are
//! never altered - the trace is simply not drawn across a stretch that has
//! been blown away.

use std::f64::consts::{PI, TAU};
use std::sync::OnceLock;
use std::time::Instant;

use gtk::cairo::{Context, LineCap, LinearGradient, Operator, RadialGradient};

use super::graph::{Axis, Rgb};

/// 60 fps while anything is burning.
pub const FRAME_MS: u64 = 16;

const FLIGHT_TIME: f64 = 0.42; // seconds from muzzle to target
const MUZZLE_FLASH: f64 = 0.13;
const BLAST_TIME: f64 = 0.55;
const SHOCKWAVE_TIME: f64 = 0.42;
const DEBRIS_TIME: f64 = 1.5;
const BURN_TIME: f64 = 11.0; // how long the trace stays alight
const SMOULDER_TIME: f64 = 4.0; // embers cooling in the crater afterwards

/// Craters are not on a timer: they live exactly as long as the samples they
/// destroyed are on the plate. This is the sample index at which one is gone.
const OFF_PLATE: f64 = -6.0;
const MAX_CRATERS: usize = 14;
const MAX_FIRES: usize = 8;

// Fire is the same colour whatever the desktop theme is doing: on the XP
// plate it wants to read as heat against the green, not as another series.
const EMBER: Rgb = (1.0, 0.36, 0.06);
const FLAME_DEEP: Rgb = (0.85, 0.16, 0.02);
const FLAME_MID: Rgb = (1.0, 0.48, 0.05);
const FLAME_HOT: Rgb = (1.0, 0.85, 0.35);
const FLAME_CORE: Rgb = (1.0, 0.98, 0.86);
const SMOKE: Rgb = (0.30, 0.29, 0.28);
const SOOT: Rgb = (0.05, 0.03, 0.02);
const STEEL: Rgb = (0.32, 0.36, 0.30);
const STEEL_LIT: Rgb = (0.50, 0.55, 0.45);
const STEEL_DARK: Rgb = (0.16, 0.19, 0.15);

type Drawn = Result<(), gtk::cairo::Error>;

/// Seconds on a clock of our own.
fn clock() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
}

/// A small generator (splitmix64); this is confetti, not cryptography.
struct Rng(u64);

impl Rng {
    fn seeded(a: f64, b: f64) -> Self {
        Rng(a.to_bits() ^ b.to_bits().rotate_left(17))
    }

    fn unit(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
    }

    fn range(&mut self, low: f64, high: f64) -> f64 {
        low + self.unit() * (high - low)
    }
}

fn ease_out(t: f64) -> f64 {
    1.0 - (1.0 - t).powi(3)
}

/// Layered sines - a candle flame's wobble. A random number per frame would
/// look like static rather than like burning.
fn flicker(t: f64, seed: f64, speed: f64) -> f64 {
    0.62 + 0.24 * (t * speed + seed).sin()
        + 0.10 * (t * speed * 2.31 + seed * 1.7).sin()
        + 0.06 * (t * speed * 4.13 + seed * 2.9).sin()
}

/// Gradient stops of (offset, colour, alpha).
fn stops(grad: &gtk::cairo::Gradient, stops: &[(f64, Rgb, f64)]) {
    for &(at, (r, g, b), a) in stops {
        grad.add_color_stop_rgba(at, r, g, b, a);
    }
}

fn radial(cr: &Context, x: f64, y: f64, r0: f64, r1: f64, list: &[(f64, Rgb, f64)]) -> Drawn {
    let grad = RadialGradient::new(x, y, r0, x, y, r1);
    stops(&grad, list);
    cr.set_source(&grad)
}

fn linear(cr: &Context, from: (f64, f64), to: (f64, f64), list: &[(f64, Rgb, f64)]) -> Drawn {
    let grad = LinearGradient::new(from.0, from.1, to.0, to.1);
    stops(&grad, list);
    cr.set_source(&grad)
}

fn paint(cr: &Context, (r, g, b): Rgb, a: f64) {
    cr.set_source_rgba(r, g, b, a);
}

fn dot(cr: &Context, x: f64, y: f64, r: f64) -> Drawn {
    cr.new_path();
    cr.arc(x, y, r, 0.0, TAU);
    cr.fill()
}

fn polygon(cr: &Context, points: &[(f64, f64)]) -> Drawn {
    for &(x, y) in points {
        cr.line_to(x, y);
    }
    cr.close_path();
    cr.fill()
}

/// Run `draw` between a save and a restore.
fn saved(cr: &Context, draw: impl FnOnce() -> Drawn) -> Drawn {
    cr.save()?;
    draw()?;
    cr.restore()
}

/// Translates between pixels and positions in the sample history. Built afresh
/// for every use, because a resize changes the answer.
pub struct Geometry<'a> {
    pub axis: Axis,
    pub w: f64,
    pub h: f64,
    /// The topmost series, 0..1 per sample.
    pub outline: &'a [f64],
}

impl Geometry<'_> {
    fn to_x(&self, index: f64) -> f64 {
        self.axis.sample_x(index, self.w)
    }

    fn to_index(&self, x: f64) -> f64 {
        self.axis.x_sample(x, self.w)
    }

    /// How many samples a pixel radius covers at an index. The axis is not
    /// linear, so this differs along the plate - which is the point: a crater
    /// is recorded as the readings it destroyed, and those stay destroyed
    /// however tightly they are packed later on.
    fn samples_for(&self, pixels: f64, index: f64) -> f64 {
        let x = self.to_x(index);
        let low = self.to_index((x - pixels).max(0.5));
        let high = self.to_index((x + pixels).min(self.w));
        ((high - low) * 0.5).max(0.5)
    }

    /// And back again: how wide that damage is on screen right now.
    fn pixels_for(&self, half: f64, index: f64) -> f64 {
        ((self.to_x(index + half) - self.to_x(index - half)) * 0.5).max(1.0)
    }

    /// Pixel y of the topmost series at a sample position.
    fn trace_y(&self, index: f64) -> f64 {
        if self.outline.is_empty() {
            return self.h - 1.0;
        }
        let i = index.round().clamp(0.0, (self.outline.len() - 1) as f64) as usize;
        self.h - self.outline[i] * (self.h - 1.0)
    }
}

/// A round in flight, on a quadratic arc from the muzzle to the target.
struct Shell {
    from: (f64, f64),
    to: (f64, f64),
    born: f64,
    arc: f64,
}

impl Shell {
    fn new(from: (f64, f64), to: (f64, f64), born: f64) -> Self {
        // Lob it: the further the shot, the higher the arc.
        let distance = (to.0 - from.0).hypot(to.1 - from.1);
        Shell {
            from,
            to,
            born,
            arc: (26.0 + distance * 0.34).min(90.0),
        }
    }

    fn position(&self, t: f64) -> (f64, f64) {
        let control = (
            (self.from.0 + self.to.0) * 0.5,
            self.from.1.min(self.to.1) - self.arc,
        );
        let u = 1.0 - t;
        let along = |a: f64, b: f64, c: f64| u * u * a + 2.0 * u * t * b + t * t * c;
        (
            along(self.from.0, control.0, self.to.0),
            along(self.from.1, control.1, self.to.1),
        )
    }
}

struct Debris {
    velocity: (f64, f64),
    size: f64,
    life: f64,
    ember: bool,
    clockwise: bool,
}

struct Spark {
    velocity: (f64, f64),
    life: f64,
}

/// The moment of impact: flash, fireball, shockwave, debris and sparks.
struct Blast {
    x: f64,
    y: f64,
    born: f64,
    radius: f64,
    debris: Vec<Debris>,
    sparks: Vec<Spark>,
}

impl Blast {
    fn new(x: f64, y: f64, born: f64, radius: f64) -> Self {
        let mut rng = Rng::seeded(x, y);
        let mut throw = |low: f64, high: f64, slow: f64, fast: f64| {
            let (angle, speed) = (rng.range(low, high), rng.range(slow, fast));
            (
                (angle.cos() * speed, angle.sin() * speed),
                rng.unit(),
                rng.unit(),
                rng.unit(),
            )
        };
        let debris = (0..22)
            .map(|_| {
                let (velocity, a, b, kind) = throw(-PI * 0.96, -PI * 0.04, 70.0, 260.0);
                Debris {
                    velocity,
                    size: 1.0 + 1.8 * a,
                    life: 0.55 + 0.45 * b,
                    ember: kind > 0.45,
                    clockwise: kind > 0.5,
                }
            })
            .collect();
        let sparks = (0..26)
            .map(|_| {
                let (velocity, a, ..) = throw(0.0, TAU, 180.0, 520.0);
                Spark {
                    velocity,
                    life: 0.25 + 0.25 * a,
                }
            })
            .collect();
        Blast {
            x,
            y,
            born,
            radius,
            debris,
            sparks,
        }
    }
}

struct Scorch {
    angle: f64,
    reach: f64,
    weight: f64,
}

/// A hole blown through the chart, with a charred rim that cools.
struct Crater {
    /// A position in the sample history: the damage drifts left with the
    /// data it destroyed.
    index: f64,
    /// What the round destroyed, in readings. That never changes; how many
    /// pixels it takes up does.
    half_samples: f64,
    /// How far below the trace the round buried itself. The crater is damage
    /// to the line, so it is hung off the line afresh every frame.
    offset: f64,
    born: f64,
    radius: f64,
    // Where it is on screen this frame, and how wide.
    x: f64,
    y: f64,
    rx: f64,
    /// A stable jagged outline: made afresh per frame it would crawl.
    rim: Vec<(f64, f64)>,
    scorch: Vec<Scorch>,
    /// (angle, distance, phase)
    embers: Vec<(f64, f64, f64)>,
}

impl Crater {
    fn new(
        index: f64,
        half_samples: f64,
        offset: f64,
        at: (f64, f64),
        born: f64,
        radius: f64,
    ) -> Self {
        let mut rng = Rng::seeded(at.0 + radius, at.1);
        let points = 15;
        Crater {
            index,
            half_samples,
            offset,
            born,
            radius,
            x: at.0,
            y: at.1,
            rx: radius,
            rim: (0..points)
                .map(|i| {
                    (
                        TAU * f64::from(i) / f64::from(points),
                        rng.range(0.72, 1.24),
                    )
                })
                .collect(),
            scorch: (0..9)
                .map(|_| Scorch {
                    angle: rng.range(0.0, TAU),
                    reach: rng.range(1.25, 2.1),
                    weight: rng.range(0.5, 1.0),
                })
                .collect(),
            embers: (0..7)
                .map(|_| {
                    (
                        rng.range(0.0, TAU),
                        rng.range(0.15, 0.85),
                        rng.range(0.0, TAU),
                    )
                })
                .collect(),
        }
    }

    fn path(&self, cr: &Context, scale: f64) {
        let points: Vec<(f64, f64)> = self
            .rim
            .iter()
            .map(|&(angle, jitter)| {
                let j = jitter * scale;
                (
                    self.x + angle.cos() * self.rx * j,
                    self.y + angle.sin() * self.radius * j * 0.52,
                )
            })
            .collect();
        // Close the ring smoothly through the midpoints of each edge, which
        // keeps the outline ragged without turning it into a starburst.
        for (i, &(ax, ay)) in points.iter().enumerate() {
            let (bx, by) = points[(i + 1) % points.len()];
            let (mx, my) = ((ax + bx) * 0.5, (ay + by) * 0.5);
            if i == 0 {
                cr.move_to(mx, my);
            } else {
                cr.curve_to(ax, ay, ax, ay, mx, my);
            }
        }
        cr.close_path();
    }

    fn draw(&self, cr: &Context, now: f64) -> Drawn {
        // The only fading is at the very edge of the plate, so damage slides
        // off rather than vanishing on the last pixel.
        let fade = (self.index / 4.0).clamp(0.0, 1.0);
        if fade <= 0.0 {
            return Ok(());
        }
        let heat = (1.0 - (now - self.born) / SMOULDER_TIME).max(0.0);
        // Everything soft is drawn under one transform that squeezes it to
        // the width the damage now occupies. Fills take a non-uniform scale
        // without complaint; the stroked rim below does not.
        let squeeze = self.rx / self.radius;

        saved(cr, || {
            cr.translate(self.x, self.y);
            cr.scale(squeeze, 1.0);
            for s in &self.scorch {
                let r = self.radius * s.reach;
                radial(
                    cr,
                    0.0,
                    0.0,
                    0.0,
                    r,
                    &[(0.0, SOOT, 0.55 * fade * s.weight), (1.0, SOOT, 0.0)],
                )?;
                cr.move_to(0.0, 0.0);
                cr.arc(0.0, 0.0, r, s.angle - 0.42, s.angle + 0.42);
                cr.close_path();
                cr.fill()?;
            }
            Ok(())
        })?;

        // A faint dark wash, so the grid does not show through the middle.
        saved(cr, || {
            cr.translate(self.x, self.y);
            cr.scale(squeeze, 0.52);
            let dark = (0.03, 0.02, 0.01);
            let r = self.radius * 1.25;
            radial(
                cr,
                0.0,
                0.0,
                0.0,
                r,
                &[
                    (0.0, dark, 0.92 * fade),
                    (0.70, dark, 0.80 * fade),
                    (1.0, dark, 0.0),
                ],
            )?;
            dot(cr, 0.0, 0.0, r)
        })?;

        // Charred lip, still glowing while it is fresh.
        cr.new_path();
        self.path(cr, 1.0);
        cr.set_line_width(1.5);
        paint(
            cr,
            (0.20 + 0.60 * heat, 0.09 + 0.24 * heat, 0.06),
            (0.34 + 0.52 * heat) * fade,
        );
        cr.stroke()?;

        // Chunks of the graph that did not land far, which is what sells it
        // as a hole rather than a smudge.
        for s in &self.scorch[..5] {
            let x = self.x + s.angle.cos() * self.rx * (0.9 + s.reach * 0.12);
            let y = self.y + s.angle.sin() * self.radius * 0.55;
            paint(cr, (0.10, 0.08, 0.05), 0.8 * fade);
            dot(cr, x, y, 1.3 + s.weight * 1.4)?;
        }
        if heat <= 0.01 {
            return Ok(());
        }
        saved(cr, || {
            cr.set_operator(Operator::Add);
            self.path(cr, 1.06);
            radial(
                cr,
                self.x,
                self.y,
                self.rx * 0.35,
                self.rx * 1.25,
                &[
                    (0.0, EMBER, 0.0),
                    (0.75, EMBER, 0.42 * heat * fade),
                    (1.0, EMBER, 0.0),
                ],
            )?;
            cr.fill()?;
            // Individual coals winking in the bottom of the hole.
            for &(angle, dist, phase) in &self.embers {
                let pulse = 0.45 + 0.55 * (0.5 + 0.5 * (now * 6.0 + phase).sin());
                paint(cr, FLAME_MID, 0.9 * heat * pulse * fade);
                let x = self.x + angle.cos() * self.rx * dist;
                let y = self.y + angle.sin() * self.radius * dist * 0.7;
                dot(cr, x, y, 1.1)?;
            }
            Ok(())
        })
    }
}

struct Tongue {
    offset: f64,
    scale: f64,
    phase: f64,
    speed: f64,
}

/// The trace, alight. Sits wherever the round landed and burns out.
struct Fire {
    index: f64,
    x: f64,
    y: f64,
    /// It never climbs above the point of impact.
    floor: f64,
    born: f64,
    width: f64,
    tongues: Vec<Tongue>,
    /// (offset, speed, size, phase)
    embers: Vec<(f64, f64, f64, f64)>,
    /// (offset, speed, size)
    smoke: Vec<(f64, f64, f64)>,
}

impl Fire {
    fn new(index: f64, x: f64, y: f64, born: f64, width: f64) -> Self {
        let mut rng = Rng::seeded(y, x);
        let count = (width / 7.0).max(4.0) as u32;
        Fire {
            index,
            x,
            y,
            floor: y,
            born,
            width,
            tongues: (0..count)
                .map(|i| {
                    // Spread across the burning span, tallest in the middle.
                    let u = (f64::from(i) + 0.5) / f64::from(count);
                    Tongue {
                        offset: (u - 0.5) * width,
                        scale: (1.0 - (u - 0.5).abs() * 1.7).max(0.25),
                        phase: rng.range(0.0, TAU),
                        speed: rng.range(0.85, 1.2),
                    }
                })
                .collect(),
            embers: (0..10)
                .map(|_| {
                    (
                        rng.range(-0.5, 0.5),
                        rng.unit(),
                        rng.range(0.5, 1.0),
                        rng.range(0.0, TAU),
                    )
                })
                .collect(),
            smoke: (0..7)
                .map(|_| (rng.range(-0.35, 0.35), rng.unit(), rng.range(0.7, 1.4)))
                .collect(),
        }
    }

    fn dead(&self, now: f64) -> bool {
        now - self.born > BURN_TIME + SMOULDER_TIME || self.index < OFF_PLATE
    }

    /// 1 while it rages, easing to 0 as it burns out.
    fn intensity(&self, now: f64) -> f64 {
        let age = now - self.born;
        if age < 0.35 {
            age / 0.35 // catching light
        } else {
            ((BURN_TIME - age) / (BURN_TIME * 0.4)).clamp(0.0, 1.0)
        }
    }

    fn draw(&self, cr: &Context, now: f64) -> Drawn {
        let power = self.intensity(now);
        if power <= 0.005 {
            // Burnt out: a last thread of smoke.
            let left = 1.0 - (now - self.born - BURN_TIME) / SMOULDER_TIME;
            return self.draw_smoke(cr, now, 0.25 * left.max(0.0));
        }
        self.draw_smoke(cr, now, 0.5 + 0.5 * power)?;
        let base = 30.0 + self.width * 0.62;

        // Char the line first. Flame painted straight onto saturated green
        // adds up to yellow and stops reading as fire at all.
        let wide = self.width * 0.72;
        let high = (self.width * 0.30).max(4.0);
        let alpha = 0.92 * (0.35 + power).min(1.0);
        radial(
            cr,
            self.x,
            self.y,
            0.0,
            wide,
            &[
                (0.0, SOOT, alpha),
                (0.62, SOOT, alpha * 0.8),
                (1.0, SOOT, 0.0),
            ],
        )?;
        saved(cr, || {
            cr.translate(self.x, self.y);
            cr.scale(1.0, high / wide);
            cr.arc(0.0, 0.0, wide, 0.0, TAU);
            Ok(())
        })?;
        cr.fill()?;

        for tongue in &self.tongues {
            self.draw_tongue(cr, tongue, now, base, power)?;
        }
        // Embers lifting off the fire.
        saved(cr, || {
            cr.set_operator(Operator::Add);
            for &(dx, speed, size, phase) in &self.embers {
                let travel = (now * (0.35 + speed * 0.4) + phase).rem_euclid(1.0);
                let x = self.x + dx * self.width + (travel * 7.0 + phase).sin() * 5.0;
                let y = self.y - travel * base * 1.5;
                paint(cr, FLAME_MID, (1.0 - travel) * power * 0.9);
                dot(cr, x, y, size * 0.9)?;
            }
            Ok(())
        })
    }

    fn draw_tongue(&self, cr: &Context, tongue: &Tongue, now: f64, base: f64, power: f64) -> Drawn {
        let (phase, speed) = (tongue.phase, tongue.speed);
        let height = base * tongue.scale * power * flicker(now, phase, 9.5 * speed);
        if height < 1.5 {
            return Ok(());
        }
        let (x, y) = (self.x + tongue.offset, self.y);
        let sway = (now * 2.6 * speed + phase).sin() * height * 0.16;
        let half = (height * 0.21).max(2.0);

        // Three nested tongues: deep red outside, yellow-white core.
        for (layer, colour, shrink, alpha) in [
            (0.0, FLAME_DEEP, 1.0, 0.80),
            (1.0, FLAME_MID, 0.66, 0.85),
            (2.0, FLAME_HOT, 0.34, 0.90),
        ] {
            let lh = height * (1.0 - layer * 0.19);
            let lw = half * shrink;
            let tip = (x + sway * (1.0 + layer * 0.25), y - lh);
            let a = alpha * power;
            linear(
                cr,
                (x, y),
                tip,
                &[
                    (0.0, colour, a),
                    (0.45, colour, a * 0.85),
                    (0.80, colour, a * 0.35),
                    (1.0, colour, 0.0),
                ],
            )?;
            cr.move_to(x - lw, y);
            cr.curve_to(
                x - lw * 0.9,
                y - lh * 0.45,
                tip.0 - lw * 0.55,
                y - lh * 0.75,
                tip.0,
                tip.1,
            );
            cr.curve_to(
                tip.0 + lw * 0.55,
                y - lh * 0.75,
                x + lw * 0.9,
                y - lh * 0.45,
                x + lw,
                y,
            );
            cr.close_path();
            cr.fill()?;
        }
        // White-hot root where the trace itself is alight.
        saved(cr, || {
            cr.set_operator(Operator::Add);
            let r = half * 1.5;
            radial(
                cr,
                x,
                y,
                0.0,
                r,
                &[
                    (0.0, FLAME_CORE, 0.55 * power),
                    (0.45, FLAME_MID, 0.30 * power),
                    (1.0, FLAME_MID, 0.0),
                ],
            )?;
            dot(cr, x, y, r)
        })
    }

    fn draw_smoke(&self, cr: &Context, now: f64, weight: f64) -> Drawn {
        if weight <= 0.01 {
            return Ok(());
        }
        let base = 34.0 + self.width * 0.7;
        for &(dx, speed, size) in &self.smoke {
            let travel = (now * (0.18 + speed * 0.12) + dx * 3.0).rem_euclid(1.0);
            let x = self.x + dx * self.width + (travel * 3.4 + dx * 9.0).sin() * 9.0;
            let y = self.y - travel * base * 2.1;
            let r = (3.0 + travel * 13.0) * size;
            radial(
                cr,
                x,
                y,
                0.0,
                r,
                &[
                    (0.0, SMOKE, (1.0 - travel) * 0.20 * weight),
                    (1.0, SMOKE, 0.0),
                ],
            )?;
            dot(cr, x, y, r)?;
        }
        Ok(())
    }
}

/// Everything currently happening to one graph.
#[derive(Default)]
pub struct Battlefield {
    shells: Vec<Shell>,
    blasts: Vec<Blast>,
    craters: Vec<Crater>,
    fires: Vec<Fire>,
    fired_at: Option<f64>,
    /// The last target, so the barrel stays put.
    aim: Option<(f64, f64)>,
}

fn keep_last<T>(list: &mut Vec<T>, most: usize) {
    let extra = list.len().saturating_sub(most);
    list.drain(..extra);
}

impl Battlefield {
    /// Forget what is over. Returns whether anything still moves; craters do
    /// not, so a plate full of them costs nothing once the fires are out.
    pub fn tick(&mut self) -> bool {
        let now = clock();
        self.blasts.retain(|b| now - b.born <= DEBRIS_TIME);
        self.fires.retain(|f| !f.dead(now));
        !(self.shells.is_empty() && self.blasts.is_empty() && self.fires.is_empty())
    }

    /// A new reading arrived: every anchor moves one sample to the left, and
    /// leaves the plate when the data it was done to does.
    pub fn scroll(&mut self) {
        self.craters.iter_mut().for_each(|c| c.index -= 1.0);
        self.fires.iter_mut().for_each(|f| f.index -= 1.0);
        self.craters.retain(|c| c.index >= OFF_PLATE);
        self.fires.retain(|f| f.index >= OFF_PLATE);
    }

    /// (centre index, half width in samples) of every crater: the graph
    /// breaks its trace across these.
    pub fn holes(&self) -> Vec<(f64, f64)> {
        self.craters
            .iter()
            .map(|c| (c.index, c.half_samples))
            .collect()
    }

    fn tank_position(h: f64) -> (f64, f64) {
        (26.0, h - 3.0)
    }

    pub fn fire_at(&mut self, x: f64, y: f64, geo: &Geometry) {
        let now = clock();
        // The chart is the ground: a round aimed at empty sky still comes
        // down on the terrain below it, so every crater is bitten out of the
        // graph instead of hanging in the black.
        let y = y.max(geo.trace_y(geo.to_index(x))).min(geo.h - 2.0);
        let (x0, y0) = Self::tank_position(geo.h);
        let pivot = y0 - 9.0;
        let angle = (y - pivot).atan2(x - x0);
        self.aim = Some((x, y));
        self.fired_at = Some(now);
        let muzzle = (x0 + angle.cos() * 22.0, pivot + angle.sin() * 22.0);
        self.shells.push(Shell::new(muzzle, (x, y), now));
    }

    fn impact(&mut self, (x, y): (f64, f64), now: f64, geo: &Geometry) {
        let radius = (geo.h * 0.21).clamp(10.0, 24.0);
        let index = geo.to_index(x);
        let offset = y - geo.trace_y(index);
        let half = geo.samples_for(radius * 0.82, index);
        self.blasts.push(Blast::new(x, y, now, radius));
        self.craters
            .push(Crater::new(index, half, offset, (x, y), now, radius));
        // The crater goes where the round landed; the fire goes on the line,
        // because a burning chart is the point of the exercise.
        self.fires.push(Fire::new(index, x, y, now, radius * 2.1));
        keep_last(&mut self.craters, MAX_CRATERS);
        keep_last(&mut self.fires, MAX_FIRES);
    }

    /// Over the finished graph: the holes through it, then whatever is
    /// alight or in the air, then the tank.
    pub fn draw(&mut self, cr: &Context, geo: &Geometry) -> Drawn {
        let now = clock();
        for c in &mut self.craters {
            c.x = geo.to_x(c.index);
            c.y = (geo.trace_y(c.index) + c.offset).min(geo.h - 1.0);
            // Narrows as it drifts into the compressed half, so the scar
            // keeps covering the readings it actually destroyed.
            c.rx = (geo.pixels_for(c.half_samples, c.index) / 0.82).min(c.radius);
        }
        for f in &mut self.fires {
            f.x = geo.to_x(f.index);
            // Ride the line as the reading under it rises and falls.
            f.y = geo.trace_y(f.index).max(f.floor).min(geo.h - 1.0);
        }
        for crater in &self.craters {
            crater.draw(cr, now)?;
        }
        cr.save()?;
        cr.rectangle(0.0, 0.0, geo.w, geo.h);
        cr.clip();
        for fire in &self.fires {
            fire.draw(cr, now)?;
        }
        for blast in &self.blasts {
            draw_blast(cr, blast, now)?;
        }
        let (landed, flying): (Vec<Shell>, Vec<Shell>) = std::mem::take(&mut self.shells)
            .into_iter()
            .partition(|s| now - s.born >= FLIGHT_TIME);
        for shell in landed {
            self.impact(shell.to, now, geo);
        }
        for shell in &flying {
            draw_shell(cr, shell, (now - shell.born) / FLIGHT_TIME)?;
        }
        self.shells = flying;
        self.draw_tank(cr, geo, now)?;
        cr.restore()
    }

    fn draw_tank(&self, cr: &Context, geo: &Geometry, now: f64) -> Drawn {
        let (x, y) = Self::tank_position(geo.h);
        let since = self.fired_at.map_or(f64::INFINITY, |at| now - at);
        // Kick back hard, settle back slowly.
        let recoil = if since < 0.34 {
            (-since * 11.0).exp() * (since * 26.0).cos() * 5.0
        } else {
            0.0
        };
        let target = self.aim.unwrap_or((geo.w * 0.6, geo.h * 0.35));
        let angle = (target.1 - (y - 9.0))
            .atan2((target.0 - x).max(1.0))
            .clamp(-PI * 0.48, -0.02);
        let solid = |colour| paint(cr, colour, 1.0);

        cr.save()?;
        cr.translate(x - recoil, y);
        saved(cr, || {
            cr.set_source_rgba(0.0, 0.0, 0.0, 0.45);
            cr.scale(1.0, 0.3);
            dot(cr, 0.0, 4.0, 19.0)
        })?;

        // Barrel, from the turret pivot.
        saved(cr, || {
            cr.translate(0.0, -9.0);
            cr.rotate(angle);
            for (colour, x, y, w, h) in [
                (STEEL_DARK, 2.0, -2.6, 24.0, 5.2),
                (STEEL, 2.0, -2.0, 23.0, 3.4),
                (STEEL_LIT, 22.0, -3.0, 4.0, 6.0), // muzzle brake
            ] {
                solid(colour);
                cr.rectangle(x, y, w, h);
                cr.fill()?;
            }
            if since >= MUZZLE_FLASH {
                return Ok(());
            }
            let left = 1.0 - since / MUZZLE_FLASH;
            cr.set_operator(Operator::Add);
            let tip = 26.0 + 30.0 * left + 8.0;
            linear(
                cr,
                (26.0, 0.0),
                (tip, 0.0),
                &[
                    (0.0, FLAME_CORE, 0.95 * left),
                    (0.45, FLAME_HOT, 0.65 * left),
                    (1.0, FLAME_MID, 0.0),
                ],
            )?;
            let spread = 7.5 * left + 2.0;
            polygon(cr, &[(26.0, 0.0), (tip, -spread), (tip, spread)])
        })?;

        // Hull.
        solid(STEEL_DARK);
        polygon(
            cr,
            &[(-20.0, 0.0), (20.0, 0.0), (18.0, -7.0), (-18.0, -7.0)],
        )?;
        linear(
            cr,
            (0.0, -7.0),
            (0.0, 0.0),
            &[(0.0, STEEL_LIT, 1.0), (1.0, STEEL, 1.0)],
        )?;
        polygon(
            cr,
            &[(-19.0, -1.0), (19.0, -1.0), (17.0, -6.4), (-17.0, -6.4)],
        )?;
        // Turret.
        solid(STEEL);
        polygon(
            cr,
            &[(-10.0, -7.0), (10.0, -7.0), (7.0, -14.0), (-8.0, -14.0)],
        )?;
        solid(STEEL_LIT);
        cr.rectangle(-8.0, -14.0, 15.0, 1.4);
        cr.fill()?;
        // Road wheels.
        solid(STEEL_DARK);
        for wheel in [-14.0, -7.0, 0.0, 7.0, 14.0] {
            dot(cr, wheel, 0.0, 3.2)?;
        }
        cr.restore()
    }
}

fn draw_shell(cr: &Context, shell: &Shell, t: f64) -> Drawn {
    let (x, y) = shell.position(t);
    let (px, py) = shell.position((t - 0.075).max(0.0));
    saved(cr, || {
        cr.set_operator(Operator::Add);
        // Tracer trail.
        linear(
            cr,
            (px, py),
            (x, y),
            &[(0.0, FLAME_MID, 0.0), (1.0, FLAME_HOT, 0.85)],
        )?;
        cr.set_line_width(2.6);
        cr.set_line_cap(LineCap::Round);
        cr.move_to(px, py);
        cr.line_to(x, y);
        cr.stroke()?;
        // The round itself, pointing where it is going.
        cr.translate(x, y);
        cr.rotate((y - py).atan2(x - px));
        paint(cr, FLAME_CORE, 0.95);
        polygon(cr, &[(4.2, 0.0), (-3.0, 2.0), (-3.0, -2.0)])?;
        radial(
            cr,
            0.0,
            0.0,
            0.0,
            9.0,
            &[(0.0, FLAME_HOT, 0.55), (1.0, FLAME_HOT, 0.0)],
        )?;
        dot(cr, 0.0, 0.0, 9.0)
    })
}

fn draw_blast(cr: &Context, blast: &Blast, now: f64) -> Drawn {
    let age = now - blast.born;
    let (x, y) = (blast.x, blast.y);
    saved(cr, || {
        cr.set_operator(Operator::Add);
        if age < BLAST_TIME {
            let t = age / BLAST_TIME;
            let r = blast.radius * (0.45 + 2.3 * ease_out(t));
            let a = (1.0 - t).powf(1.6);
            radial(
                cr,
                x,
                y,
                0.0,
                r,
                &[
                    (0.0, FLAME_CORE, 0.95 * a),
                    (0.22, FLAME_HOT, 0.85 * a),
                    (0.55, FLAME_MID, 0.55 * a),
                    (0.82, FLAME_DEEP, 0.28 * a),
                    (1.0, FLAME_DEEP, 0.0),
                ],
            )?;
            dot(cr, x, y, r)?;
        }
        if age < SHOCKWAVE_TIME {
            let t = age / SHOCKWAVE_TIME;
            cr.set_line_width((2.6 * (1.0 - t)).max(0.6));
            paint(cr, FLAME_HOT, 0.30 * (1.0 - t).powf(2.4));
            cr.new_path();
            cr.arc(x, y, blast.radius * (0.6 + 4.4 * ease_out(t)), 0.0, TAU);
            cr.stroke()?;
        }
        // Sparks: fast, thin, gone almost at once.
        cr.set_line_width(1.2);
        for s in blast.sparks.iter().filter(|s| age <= s.life) {
            let (vx, vy) = s.velocity;
            let (sx, sy) = (x + vx * age, y + vy * age + 240.0 * age * age);
            paint(cr, FLAME_CORE, (1.0 - age / s.life) * 0.8);
            cr.move_to(sx, sy);
            cr.line_to(sx - vx * 0.012, sy - vy * 0.012);
            cr.stroke()?;
        }
        // Debris arcing away under gravity.
        for d in &blast.debris {
            let t = age / (DEBRIS_TIME * d.life);
            if t > 1.0 {
                continue;
            }
            let (vx, vy) = d.velocity;
            let colour = if d.ember { EMBER } else { (0.25, 0.22, 0.20) };
            paint(cr, colour, (1.0 - t).powf(1.4));
            saved(cr, || {
                cr.translate(x + vx * age, y + vy * age + 420.0 * age * age);
                cr.rotate(age * if d.clockwise { 9.0 } else { -9.0 });
                cr.rectangle(-d.size, -d.size * 0.7, d.size * 2.0, d.size * 1.4);
                cr.fill()
            })?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn damage_scrolls_with_the_data_and_leaves_the_plate() {
        let outline = vec![0.5; 100];
        let geo = Geometry {
            axis: Axis {
                capacity: 100,
                squash: true,
            },
            w: 400.0,
            h: 100.0,
            outline: &outline,
        };
        let mut field = Battlefield::default();
        field.fire_at(300.0, 5.0, &geo);
        // Aimed at the sky, it still comes down on the line.
        assert_eq!(field.shells[0].to.1, geo.trace_y(50.0));
        field.impact(field.shells[0].to, clock(), &geo);
        let before = field.holes()[0];
        field.scroll();
        field.scroll();
        assert_eq!(field.holes()[0], (before.0 - 2.0, before.1));
        (0..110).for_each(|_| field.scroll());
        assert!(field.holes().is_empty());
        assert!(field.fires.is_empty());
    }

    #[test]
    fn the_generator_stays_in_range() {
        let mut rng = Rng::seeded(1.5, 2.5);
        assert!((0..1000).all(|_| (2.0..3.0).contains(&rng.range(2.0, 3.0))));
    }
}
