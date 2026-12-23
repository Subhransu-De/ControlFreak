//! The pen: one hand-drawn line around the screen while an agent uses it, a loop in that line on
//! each side that keeps level with the pointer, and the marks around what the agent touches.
//!
//! Everything here is plain arithmetic on a pixel buffer. The glow helper draws the line along the
//! edges and the server draws the piece beside the words, each in its own process, so both get the
//! same pixels from the same numbers and the two pieces meet without a seam. No Windows call is
//! made, so the shapes are tested without a desktop.

use super::indicator::Rgb;

const TAU: f32 = std::f32::consts::TAU;

/// The ink of a session, of an administrator session, and of the warning that a key or button may
/// still be held.
pub(crate) const INK_BLUE: Rgb = Rgb(0x2b, 0x36, 0xf5);
pub(crate) const INK_RED: Rgb = Rgb(0xd8, 0x1f, 0x36);
pub(crate) const INK_AMBER: Rgb = Rgb(0xc2, 0x6a, 0x00);

/// Distance of the line from the edge of the area it runs around. All lengths here are DIPs.
pub(crate) const EDGE: f32 = 16.0;
/// How far from the edge the line, its loops included, can reach.
pub(crate) const REACH: f32 = 60.0;
const WIDTH: f32 = 2.4;
/// In High Contrast every ink is the highlight colour, so an administrator session is told apart
/// by a line twice as thick.
const WIDTH_BOLD: f32 = 5.0;
/// The pale edge that keeps the ink legible on dark applications.
const HALO: f32 = 1.6;
const CORNER: f32 = 30.0;
/// No two corners drawn by hand are the same: top right, bottom right, bottom left, top left.
const UNEVEN: [f32; 4] = [1.07, 0.93, 1.1, 0.96];
const WOBBLE: f32 = 0.8;
/// Distance between the two lines of a warning.
const DOUBLE_GAP: f32 = 5.5;
const LOOP_HIGH: f32 = 17.0;
const LOOP_WIDE: f32 = 18.0;
/// Half the straight length a loop takes from the line, as a share of its width.
const LOOP_SPAN: f32 = 1.15;
const LOOP_POINTS: u8 = 60;
/// Straight stretches are sampled on this grid from the area's corner, so two processes that draw
/// different parts of one side use the same points.
const STEP: f32 = 6.0;
/// The line is still where a loop grows out of it and wobbles in full this much further on.
const STILL: f32 = 40.0;
/// A cut opens this far to each side.
const CUT: f32 = 9.0;

pub(crate) fn smooth(value: f32) -> f32 {
    let value = value.clamp(0.0, 1.0);
    value * value * (3.0 - 2.0 * value)
}

fn lerp(from: f32, to: f32, share: f32) -> f32 {
    from + (to - from) * share
}

/// The slow unevenness of a hand, between about -1.85 and 1.85.
fn noise(at: f32, seed: f32) -> f32 {
    (at * 0.021 + seed).sin()
        + 0.55 * (at * 0.053 + seed * 2.3).sin()
        + 0.3 * (at * 0.11 + seed * 4.1).sin()
}

/// A round dab of ink, in physical pixels: its centre and radius. A stroke is a row of them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Dab {
    pub(crate) x: f32,
    pub(crate) y: f32,
    pub(crate) half: f32,
}

/// The area the line runs around, in physical pixels, and how many pixels one DIP is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Sheet {
    pub(crate) width: f32,
    pub(crate) height: f32,
    pub(crate) s: f32,
}

/// What the line looks like, apart from its colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LineStyle {
    Plain,
    /// An administrator session in High Contrast.
    Bold,
    /// Input may still be held: two lines and no loops, told apart by shape as well as colour.
    Double,
    /// The user stopped the agent: the line is cut through in five places.
    Cut,
}

/// The loop in one side of the line.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Bump {
    /// Where along the side, in pixels from the left or the top.
    pub(crate) at: f32,
    /// Height, in DIPs, and half width.
    pub(crate) high: f32,
    pub(crate) wide: f32,
    /// How far it leans towards where it is going, -0.55 to 0.55.
    pub(crate) lean: f32,
    /// 0 while the agent works, 1 once it waits.
    pub(crate) rest: f32,
    /// 0 to 1 while a click or a key pushes it in.
    pub(crate) push: f32,
}

/// Where the pointer is and what it is doing, which decides the four loops.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Motion {
    pub(crate) x: f32,
    pub(crate) y: f32,
    pub(crate) vx: f32,
    pub(crate) vy: f32,
    /// How far the loops have risen out of the line, 0 to 1.
    pub(crate) up: f32,
    pub(crate) rest: f32,
    pub(crate) push: f32,
}

/// The loops on the top, right, bottom and left, or `None` when they have not risen.
pub(crate) fn bumps(sheet: Sheet, motion: Motion) -> [Option<Bump>; 4] {
    if motion.up <= 0.01 {
        return [None; 4];
    }
    let across = motion.x / sheet.width;
    let down = motion.y / sheet.height;
    let bump = |at: f32, speed: f32, far: f32| {
        // Lower and wider the faster it moves, and lower the further away the pointer is.
        let speed = speed / sheet.s;
        let fast = (speed.abs() / 900.0).min(1.0);
        Some(Bump {
            at,
            high: motion.up * LOOP_HIGH * (1.0 - 0.18 * fast) * (1.2 - 0.42 * far.clamp(0.0, 1.0)),
            wide: LOOP_WIDE * (1.0 + 0.16 * fast),
            lean: (speed / 1500.0).clamp(-0.55, 0.55),
            rest: motion.rest,
            push: motion.push,
        })
    };
    [
        bump(motion.x, motion.vx, down),
        bump(motion.y, motion.vy, 1.0 - across),
        bump(motion.x, motion.vx, 1.0 - down),
        bump(motion.y, motion.vy, across),
    ]
}

/// One point of the bare line before the pen's own unevenness: where it is, which way is inwards,
/// its place along the perimeter in DIPs, how far a loop pushed it in, and how much it may wobble.
#[derive(Clone, Copy)]
struct Dot {
    x: f32,
    y: f32,
    nx: f32,
    ny: f32,
    at: f32,
    push: f32,
    calm: f32,
}

/// The line, clockwise from the top left corner, with the parts of it that are drawn.
pub(crate) struct Line {
    sheet: Sheet,
    dots: Vec<Dot>,
    touched: [Option<(f32, f32)>; 4],
}

/// The straight part of one side, from its first corner to its second.
#[derive(Clone, Copy)]
struct Side {
    index: usize,
    from: (f32, f32),
    along: (f32, f32),
    length: f32,
}

impl Sheet {
    fn perimeter(self) -> f32 {
        2.0 * (self.width + self.height) / self.s
    }

    /// Room for loops and full corners; a smaller area gets a plain, tighter line.
    fn roomy(self) -> bool {
        self.width.min(self.height) >= 4.0 * REACH * self.s
    }

    fn corners(self) -> [f32; 4] {
        let most = (self.width.min(self.height) / 2.0 - EDGE * self.s).max(0.0) * 0.8;
        UNEVEN.map(|uneven| (CORNER * uneven * self.s).min(most))
    }

    /// The place along the perimeter of a point `c` pixels along a side. The top side runs on past
    /// a full turn on its left half, so the unevenness meets itself behind the words and nowhere
    /// in sight.
    fn place(self, side: usize, c: f32) -> f32 {
        let (width, height) = (self.width, self.height);
        let pixels = match side {
            0 if c < width / 2.0 => 2.0 * (width + height) + c,
            0 => c,
            1 => width + c,
            2 => width + height + (width - c),
            _ => 2.0 * width + height + (height - c),
        };
        pixels / self.s
    }

    /// Whether the point `at` along the perimeter is reached by a line that has grown `grown` (0
    /// to 1) out of a gap in the middle of the top side.
    fn reached(self, at: f32, gap: f32, grown: f32) -> bool {
        if grown >= 1.0 {
            return true;
        }
        let whole = self.perimeter();
        let middle = self.width / 2.0 / self.s;
        let from_middle = (at - middle).min(whole + middle - at);
        // Where the words take the whole top side, the line starts below the corners they cover, so
        // its first piece is seen there too.
        let covered = if gap >= self.width { REACH } else { 0.0 };
        let start = gap / 2.0 / self.s + covered;
        from_middle <= lerp(start, whole / 2.0, grown.max(0.0))
    }
}

impl Line {
    /// The line around `sheet`. `gap` is the width kept free for the words in the middle of the
    /// top side; the top loop stays outside it.
    pub(crate) fn new(sheet: Sheet, gap: f32, bumps: [Option<Bump>; 4]) -> Self {
        let mut line = Self {
            sheet,
            dots: Vec::with_capacity(1024),
            touched: [None; 4],
        };
        let edge = EDGE * sheet.s;
        let (x0, y0) = (edge, edge);
        let (x1, y1) = (sheet.width - edge, sheet.height - edge);
        let [a, b, c, d] = sheet.corners();
        let bumps = if sheet.roomy() { bumps } else { [None; 4] };
        let mut run = |index: usize, from: (f32, f32), to: (f32, f32)| {
            let length = (to.0 - from.0).abs().max((to.1 - from.1).abs());
            let along = (
                (to.0 - from.0) / length.max(1.0),
                (to.1 - from.1) / length.max(1.0),
            );
            line.run(
                Side {
                    index,
                    from,
                    along,
                    length,
                },
                bumps[index],
                gap,
            );
        };
        run(0, (x0 + d, y0), (x1 - a, y0));
        run(1, (x1, y0 + a), (x1, y1 - b));
        run(2, (x1 - b, y1), (x0 + c, y1));
        run(3, (x0, y1 - c), (x0, y0 + d));
        // The corners go between the sides they join.
        let quarter = TAU / 4.0;
        let corners = [
            ((x1 - a, y0 + a), a, -quarter),
            ((x1 - b, y1 - b), b, 0.0),
            ((x0 + c, y1 - c), c, quarter),
            ((x0 + d, y0 + d), d, 2.0 * quarter),
        ];
        let sides = std::mem::take(&mut line.dots);
        let mut index = 0;
        for (dot, next) in sides.iter().zip(sides.iter().cycle().skip(1)) {
            line.dots.push(*dot);
            // The normal turns by a quarter exactly where one side ends and the next begins.
            if (dot.nx * next.nx + dot.ny * next.ny).abs() < 0.5 {
                let (centre, radius, from) = corners[index % 4];
                line.turn(centre, radius, from, dot.at, next.at);
                index += 1;
            }
        }
        // Close the ring.
        if let Some(first) = line.dots.first().copied() {
            line.dots.push(first);
        }
        line
    }

    fn run(&mut self, side: Side, bump: Option<Bump>, gap: f32) {
        let s = self.sheet.s;
        let (ux, uy) = side.along;
        let (nx, ny) = (-uy, ux);
        let flat = side.index.is_multiple_of(2);
        let from = if flat { side.from.0 } else { side.from.1 };
        let direction = if flat { ux } else { uy };
        let end = from + direction * side.length;
        let (low, high) = (from.min(end), from.max(end));
        let bump = bump.and_then(|bump| self.settle(side.index, bump, (low, high), gap));
        let middle = bump.map(|bump| (bump.at - from) * direction);
        let half = bump.map_or(0.0, |bump| LOOP_SPAN * bump.wide * s);
        let sheet = self.sheet;
        self.touched[side.index] = bump.map(|bump| {
            let around = half + (STILL + 2.0 * STEP) * s;
            (bump.at - around, bump.at + around)
        });
        let dot = |along: f32, slide: f32, push: f32| {
            let c = from + direction * along;
            Dot {
                x: side.from.0 + ux * (along + slide) + nx * push,
                y: side.from.1 + uy * (along + slide) + ny * push,
                nx,
                ny,
                at: sheet.place(side.index, c),
                push: push / s,
                // The line holds still where a loop grows out of it.
                calm: middle.map_or(1.0, |middle| {
                    smooth(((along - middle).abs() - half) / (STILL * s))
                }),
            }
        };
        // Points on a grid counted from the corner of the area, whichever way the side runs.
        let step = STEP * s;
        let mut grid = Vec::new();
        let mut c = (low / step).ceil() * step;
        while c < high {
            grid.push((c - from) * direction);
            c += step;
        }
        if direction < 0.0 {
            grid.reverse();
        }
        let before = |along: &f32| middle.is_none_or(|middle| *along < middle - half);
        let after = |along: &f32| middle.is_some_and(|middle| *along > middle + half);
        self.dots.push(dot(0.0, 0.0, 0.0));
        self.dots.extend(
            grid.iter()
                .copied()
                .filter(|along| before(along))
                .map(|along| dot(along, 0.0, 0.0)),
        );
        if let (Some(bump), Some(middle)) = (bump, middle) {
            for point in 0..=LOOP_POINTS {
                let (along, inwards) = loop_point(f32::from(point) / f32::from(LOOP_POINTS), bump);
                let lean = bump.lean * direction * inwards;
                self.dots
                    .push(dot(middle + along * s, lean * s, inwards * s));
            }
            self.dots.extend(
                grid.iter()
                    .copied()
                    .filter(|along| after(along))
                    .map(|along| dot(along, 0.0, 0.0)),
            );
        }
        self.dots.push(dot(side.length, 0.0, 0.0));
    }

    /// The stretch of each side that its loop changes, in pixels along it. The rest of the line is
    /// the same whatever the loops do.
    pub(crate) const fn touched(&self) -> [Option<(f32, f32)>; 4] {
        self.touched
    }

    /// Moves a loop to where its side has room for it, shrinking it as it runs out of straight
    /// line. On the top it stands beside the words, on the side of the middle the pointer is on.
    fn settle(&self, side: usize, bump: Bump, (low, high): (f32, f32), gap: f32) -> Option<Bump> {
        let s = self.sheet.s;
        let half = LOOP_SPAN * bump.wide * s;
        let (mut low, mut high) = (low + half + 15.0 * s, high - half - 15.0 * s);
        if side == 0 {
            // Far enough that the line is back to its own unevenness where the words begin, so it
            // meets the piece the other process draws there.
            let clear = gap / 2.0 + half + (STILL + STEP) * s;
            let middle = self.sheet.width / 2.0;
            if bump.at >= middle {
                low = low.max(middle + clear);
            } else {
                high = high.min(middle - clear);
            }
        }
        if low > high {
            return None;
        }
        let at = bump.at.clamp(low, high);
        // Lower while the pointer is somewhere the loop cannot follow it.
        let away = smooth(((bump.at - at).abs() / s - 10.0) / 70.0);
        let high = bump.high * (1.0 - 0.35 * away);
        (high > 0.6).then_some(Bump { at, high, ..bump })
    }

    /// A corner: softer than a quarter circle, so there is no point where straight becomes round.
    fn turn(&mut self, (cx, cy): (f32, f32), radius: f32, from: f32, start: f32, end: f32) {
        let steps = ((radius / self.sheet.s / 2.2).ceil()).clamp(6.0, 40.0);
        let mut step = 1.0;
        while step < steps {
            let share = step / steps;
            let angle = from + share * TAU / 4.0;
            let (sin, cos) = angle.sin_cos();
            let soft = |value: f32| value.signum() * value.abs().powf(0.84);
            self.dots.push(Dot {
                x: cx + soft(cos) * radius,
                y: cy + soft(sin) * radius,
                nx: -cos,
                ny: -sin,
                at: lerp(start, end, share),
                push: 0.0,
                calm: 1.0,
            });
            step += 1.0;
        }
    }

    /// The strokes to draw: `grown` (0 to 1) of the line, out of the gap both ways.
    pub(crate) fn strokes(&self, style: LineStyle, gap: f32, grown: f32) -> Vec<Vec<Dab>> {
        let width = if style == LineStyle::Bold {
            WIDTH_BOLD
        } else {
            WIDTH
        };
        let cuts = (style == LineStyle::Cut).then(|| self.cuts(gap));
        let shown = |dot: &Dot| {
            self.sheet.reached(dot.at, gap, grown)
                && cuts
                    .iter()
                    .flatten()
                    .all(|cut| (dot.at - cut).abs() > CUT + 4.0)
        };
        let mut strokes = self.trace(width, 0.0, shown);
        if style == LineStyle::Double {
            strokes.extend(self.trace(width, DOUBLE_GAP, shown));
        }
        for cut in cuts.iter().flatten() {
            strokes.extend(self.slash(*cut, width));
        }
        strokes
    }

    /// The part of the top side beside the words: from the gap's left edge to `left` and from
    /// `right` to its right edge, in pixels. The pen lifts off towards the words.
    pub(crate) fn beside_words(
        &self,
        style: LineStyle,
        gap: f32,
        left: f32,
        right: f32,
    ) -> Vec<Vec<Dab>> {
        let s = self.sheet.s;
        let middle = self.sheet.width / 2.0;
        let edges = (middle - gap / 2.0, middle + gap / 2.0);
        let style = match style {
            LineStyle::Cut => LineStyle::Plain,
            other => other,
        };
        let mut strokes = self.strokes(style, gap, 1.0);
        for stroke in &mut strokes {
            stroke.retain(|dab| {
                dab.y < REACH * s
                    && dab.x > edges.0 - 3.0 * STEP * s
                    && dab.x < edges.1 + 3.0 * STEP * s
                    && (dab.x < left || dab.x > right)
            });
            for dab in stroke.iter_mut() {
                let near = if dab.x < middle {
                    left - dab.x
                } else {
                    dab.x - right
                };
                dab.half *= lerp(0.42, 1.0, smooth(near / (20.0 * s)));
            }
        }
        // One stroke can hold both stretches; it must not cross the words.
        strokes
            .into_iter()
            .flat_map(|stroke| {
                let (before, after): (Vec<Dab>, Vec<Dab>) =
                    stroke.into_iter().partition(|dab| dab.x < middle);
                [before, after]
            })
            .filter(|stroke| stroke.len() > 1)
            .collect()
    }

    fn trace(&self, width: f32, shift: f32, shown: impl Fn(&Dot) -> bool) -> Vec<Vec<Dab>> {
        let s = self.sheet.s;
        let mut strokes = Vec::new();
        let mut current = Vec::new();
        for dot in &self.dots {
            if !shown(dot) {
                if current.len() > 1 {
                    strokes.push(std::mem::take(&mut current));
                }
                current.clear();
                continue;
            }
            let off = (dot.calm * WOBBLE * noise(dot.at, shift) + shift) * s;
            // The pen presses a little harder in a loop.
            let press =
                0.96 + 0.06 * noise(dot.at * 0.7, 3.0) + 0.22 * (dot.push.abs() / 16.0).min(1.0);
            current.push(Dab {
                x: dot.x + dot.nx * off,
                y: dot.y + dot.ny * off,
                half: width / 2.0 * press * s,
            });
        }
        if current.len() > 1 {
            strokes.push(current);
        }
        strokes
    }

    /// Where a cut line is cut: both halves of the top, and the middle of the other sides.
    fn cuts(&self, gap: f32) -> [f32; 5] {
        let Sheet { width, height, .. } = self.sheet;
        let beside = f32::midpoint(width, gap);
        [
            self.sheet.place(0, f32::midpoint(beside, width)),
            self.sheet.place(1, height / 2.0),
            self.sheet.place(2, width / 2.0),
            self.sheet.place(3, height / 2.0),
            self.sheet.place(0, (width - beside) / 2.0),
        ]
    }

    /// The two short scores that open a cut.
    fn slash(&self, cut: f32, width: f32) -> Vec<Vec<Dab>> {
        let s = self.sheet.s;
        let Some(dot) = self
            .dots
            .iter()
            .min_by(|a, b| (a.at - cut).abs().total_cmp(&(b.at - cut).abs()))
        else {
            return Vec::new();
        };
        let (ux, uy) = (dot.ny, -dot.nx);
        [-5.0_f32, 5.0]
            .map(|aside| {
                [(-4.0, 8.0), (4.0, -8.0)]
                    .map(|(along, inwards)| Dab {
                        x: dot.x + (ux * (aside + along) + dot.nx * inwards) * s,
                        y: dot.y + (uy * (aside + along) + dot.ny * inwards) * s,
                        half: f32::midpoint(width, 0.2) * s,
                    })
                    .to_vec()
            })
            .to_vec()
    }
}

/// One round loop drawn without lifting the pen: along the line and inwards, in DIPs.
fn loop_point(share: f32, bump: Bump) -> (f32, f32) {
    let high = bump.high * lerp(1.0, 0.5, bump.rest) * (1.0 + 0.35 * bump.push);
    let radius = high * 0.62;
    let (sin, cos) = (TAU * smooth(share)).sin_cos();
    (
        lerp(-LOOP_SPAN, LOOP_SPAN, share) * bump.wide + radius * 1.3 * sin,
        radius * (1.0 - cos),
    )
}

// ---------------------------------------------------------------------------------------------
// Marks
// ---------------------------------------------------------------------------------------------

const MARK_WIDTH: f32 = 3.0;

/// A stroke of the mark pen through `points`, which are already in pixels.
fn mark_stroke(points: &[(f32, f32)], s: f32) -> Vec<Dab> {
    points
        .iter()
        .map(|&(x, y)| Dab {
            x,
            y,
            half: MARK_WIDTH / 2.0 * s,
        })
        .collect()
}

/// The first `share` (0 to 1) of a stroke, at least its first dab.
fn part(mut stroke: Vec<Dab>, share: f32) -> Vec<Dab> {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    // Strokes have at most a few hundred points, and the share is clamped.
    let keep = (stroke.len() as f32 * share.clamp(0.0, 1.0)).ceil() as usize;
    stroke.truncate(keep);
    stroke
}

/// A smooth curve through a few points.
fn through(points: &[(f32, f32)]) -> Vec<(f32, f32)> {
    let last = points.len() - 1;
    let mut curve = Vec::with_capacity(last * 8 + 1);
    for index in 0..last {
        let p = [
            points[index.saturating_sub(1)],
            points[index],
            points[index + 1],
            points[(index + 2).min(last)],
        ];
        for step in 0..8_u8 {
            let t = f32::from(step) / 8.0;
            let axis = |v: [f32; 4]| {
                0.5 * (2.0 * v[1]
                    + (v[2] - v[0]) * t
                    + (2.0 * v[0] - 5.0 * v[1] + 4.0 * v[2] - v[3]) * t * t
                    + (3.0 * v[1] - v[0] - 3.0 * v[2] + v[3]) * t * t * t)
            };
            curve.push((axis(p.map(|v| v.0)), axis(p.map(|v| v.1))));
        }
    }
    curve.push(points[last]);
    curve
}

/// An ellipse drawn by hand around a point, `turns` times round: it does not quite close.
pub(crate) fn circle(
    centre: (f32, f32),
    radii: (f32, f32),
    turns: f32,
    share: f32,
    s: f32,
) -> Vec<Dab> {
    let seed = centre.0 * 0.013 + centre.1 * 0.007;
    let count = (44.0 * turns).ceil();
    let mut points = Vec::with_capacity(96);
    let mut index = 0.0;
    while index <= count {
        let q = index / count;
        let angle = -2.45 + q * TAU * turns;
        let radius = 1.0
            + (angle * 2.1 + seed).sin() * 0.045
            + (angle * 3.7 + seed * 2.0).sin() * 0.025
            + q * 0.09 * turns;
        points.push((
            centre.0 + angle.cos() * radii.0 * radius,
            centre.1 + angle.sin() * radii.1 * radius,
        ));
        index += 1.0;
    }
    part(mark_stroke(&points, s), share)
}

/// A question mark beside a circle: the click changed nothing.
pub(crate) fn question((x, y): (f32, f32), s: f32) -> [Vec<Dab>; 2] {
    let at = |&(dx, dy): &(f32, f32)| (x + dx * s, y + dy * s);
    let hook: Vec<_> = [
        (-6.2, -7.0),
        (-4.4, -11.8),
        (0.6, -13.6),
        (5.6, -11.2),
        (6.2, -6.6),
        (2.8, -2.4),
        (0.4, 0.8),
        (0.2, 4.0),
    ]
    .iter()
    .map(at)
    .collect();
    let dot: Vec<_> = [(0.0, 9.6), (0.5, 9.9)].iter().map(at).collect();
    [mark_stroke(&through(&hook), s), mark_stroke(&dot, s * 1.25)]
}

/// A wavy line under typed text, from `left` to `right` pixels at height `y`.
pub(crate) fn wave(left: f32, right: f32, y: f32, s: f32) -> Vec<Dab> {
    let mut points = Vec::new();
    let mut x = left;
    while x <= right {
        points.push((x, y + ((x - left) / (5.6 * s)).sin() * 3.0 * s));
        x += 3.0 * s;
    }
    mark_stroke(&points, s)
}

/// An arrow beside the pointer that points the way the page scrolls. `(dx, dy)` is that way.
pub(crate) fn arrow((x, y): (f32, f32), (dx, dy): (f32, f32), share: f32, s: f32) -> [Vec<Dab>; 2] {
    let length = lerp(20.0, 89.0, smooth(share)) * s;
    let from = (x + 42.0 * s - dx * 44.0 * s, y + 10.0 * s - dy * 44.0 * s);
    let tip = (from.0 + dx * length, from.1 + dy * length);
    let head = |along: f32, aside: f32| {
        (
            tip.0 - (dx * along - dy * aside) * s,
            tip.1 - (dy * along + dx * aside) * s,
        )
    };
    [
        mark_stroke(&[from, tip], s),
        mark_stroke(
            &through(&[
                head(12.0, -11.0),
                head(6.0, -5.0),
                head(0.0, 0.0),
                head(5.5, 5.0),
                head(11.0, 11.0),
            ]),
            s,
        ),
    ]
}

/// A dashed line from where a drag started to where it is now, with a ring at its start.
pub(crate) fn dashes(from: (f32, f32), to: (f32, f32), s: f32) -> Vec<Vec<Dab>> {
    let mut strokes = vec![circle(from, (7.0 * s, 7.0 * s), 1.1, 1.0, s)];
    let distance = (to.0 - from.0).hypot(to.1 - from.1);
    if distance < 1.0 {
        return strokes;
    }
    let (ux, uy) = ((to.0 - from.0) / distance, (to.1 - from.1) / distance);
    let mut at = 17.0 * s;
    while at < distance - 8.0 * s {
        let end = (at + 9.0 * s).min(distance - 6.0 * s);
        strokes.push(mark_stroke(
            &[
                (from.0 + ux * at, from.1 + uy * at),
                (from.0 + ux * end, from.1 + uy * end),
            ],
            s,
        ));
        at += 17.0 * s;
    }
    strokes
}

/// The edge of a box drawn by hand around `(left, top, right, bottom)`: four slightly uneven sides
/// with softened corners.
pub(crate) fn box_outline((x0, y0, x1, y1): (f32, f32, f32, f32), s: f32) -> Vec<(f32, f32)> {
    let seed = (x1 - x0) / s;
    let round = (4.0 * s).min((x1 - x0).min(y1 - y0) / 2.0);
    let corners = [(x0, y0), (x1, y0), (x1, y1), (x0, y1)];
    let mut points = Vec::new();
    for (index, side) in [0.0_f32, 1.0, 2.0, 3.0].into_iter().enumerate() {
        let (from, to) = (corners[index], corners[(index + 1) % 4]);
        let length = (to.0 - from.0).hypot(to.1 - from.1);
        let (ux, uy) = ((to.0 - from.0) / length, (to.1 - from.1) / length);
        let mut along = round;
        while along < length - round {
            // Level at the corners, so the softened turns meet the sides.
            let near = smooth(along.min(length - along) / (14.0 * s));
            let off = 0.5 * s * near * noise(along / s * 2.0, seed + side * 1.7);
            points.push((
                from.0 + ux * along - uy * off,
                from.1 + uy * along + ux * off,
            ));
            along += 5.0 * s;
        }
        let next = corners[(index + 2) % 4];
        let (vx, vy) = (
            (next.0 - to.0).signum() * (next.0 - to.0).abs().min(1.0),
            (next.1 - to.1).signum() * (next.1 - to.1).abs().min(1.0),
        );
        for share in [0.0_f32, 0.25, 0.5, 0.75, 1.0] {
            let (before, after) = ((1.0 - share).powi(2) * round, share.powi(2) * round);
            points.push((
                to.0 - ux * before + vx * after,
                to.1 - uy * before + vy * after,
            ));
        }
    }
    points.push(points[0]);
    points
}

// ---------------------------------------------------------------------------------------------
// Pixels
// ---------------------------------------------------------------------------------------------

/// The colours of one drawing: the ink, and the pale edge under it with its opacity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Inks {
    pub(crate) ink: Rgb,
    pub(crate) halo: Rgb,
    pub(crate) halo_alpha: u8,
}

/// A rectangle of the sheet, in whole pixels, on which strokes are collected before they become
/// colour. Each pixel keeps how much of it the ink and the halo cover, so strokes that touch or
/// cross never darken each other.
pub(crate) struct Canvas {
    left: i32,
    top: i32,
    width: usize,
    height: usize,
    ink: Vec<u8>,
    halo: Vec<u8>,
}

impl Canvas {
    pub(crate) fn new(left: i32, top: i32, width: usize, height: usize) -> Self {
        Self {
            left,
            top,
            width,
            height,
            ink: vec![0; width * height],
            halo: vec![0; width * height],
        }
    }

    /// Adds a stroke, with a halo `s` pixels per DIP wide.
    pub(crate) fn stroke(&mut self, stroke: &[Dab], s: f32) {
        match stroke {
            [only] => self.capsule(*only, *only, HALO * s),
            _ => {
                for pair in stroke.windows(2) {
                    self.capsule(pair[0], pair[1], HALO * s);
                }
            }
        }
    }

    /// The straight piece between two dabs, thicker at the thicker one.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    // Every conversion is of a pixel coordinate clamped to the canvas, or of a coverage clamped to
    // 0..=255.
    fn capsule(&mut self, a: Dab, b: Dab, halo: f32) {
        let margin = a.half.max(b.half) + halo + 1.0;
        let (left, top) = (self.left as f32, self.top as f32);
        let clamp = |value: f32, most: usize| value.clamp(0.0, most as f32) as usize;
        let x0 = clamp((a.x.min(b.x) - margin - left).floor(), self.width);
        let x1 = clamp((a.x.max(b.x) + margin - left).ceil(), self.width);
        let y0 = clamp((a.y.min(b.y) - margin - top).floor(), self.height);
        let y1 = clamp((a.y.max(b.y) + margin - top).ceil(), self.height);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let (dx, dy) = (b.x - a.x, b.y - a.y);
        let length = dx * dx + dy * dy;
        for y in y0..y1 {
            let py = top + y as f32 + 0.5 - a.y;
            let row = y * self.width;
            for x in x0..x1 {
                let px = left + x as f32 + 0.5 - a.x;
                let share = if length > 0.0 {
                    ((px * dx + py * dy) / length).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let far = (px - dx * share).hypot(py - dy * share);
                let cover = lerp(a.half, b.half, share) + 0.5 - far;
                if cover + halo <= 0.0 {
                    continue;
                }
                let ink = &mut self.ink[row + x];
                *ink = (*ink).max((cover.clamp(0.0, 1.0) * 255.0).round() as u8);
                let pale = &mut self.halo[row + x];
                *pale = (*pale).max(((cover + halo).clamp(0.0, 1.0) * 255.0).round() as u8);
            }
        }
    }

    /// Lays the strokes over premultiplied pixels of a bitmap `stride` pixels wide, in which this
    /// canvas starts at `(x, y)`.
    pub(crate) fn blend(
        &self,
        inks: Inks,
        pixels: &mut [u32],
        stride: usize,
        (x, y): (usize, usize),
    ) {
        for row in 0..self.height {
            let line = &mut pixels[(y + row) * stride + x..][..self.width];
            let start = row * self.width;
            for (offset, pixel) in line.iter_mut().enumerate() {
                let halo = self.halo[start + offset];
                if halo == 0 {
                    continue;
                }
                let pale = u32::from(halo) * u32::from(inks.halo_alpha) / 255;
                *pixel = over(*pixel, inks.halo, pale);
                *pixel = over(*pixel, inks.ink, u32::from(self.ink[start + offset]));
            }
        }
    }
}

/// `color` at `alpha` (0 to 255) over a premultiplied pixel.
fn over(under: u32, color: Rgb, alpha: u32) -> u32 {
    let rest = 255 - alpha;
    let channel = |shift: u32, value: u32| {
        let below = (under >> shift) & 0xff;
        ((value * alpha + below * rest + 127) / 255).min(255) << shift
    };
    channel(24, 255)
        | channel(16, u32::from(color.0))
        | channel(8, u32::from(color.1))
        | channel(0, u32::from(color.2))
}

#[cfg(test)]
mod tests {
    use super::*;

    const INKS: Inks = Inks {
        ink: INK_BLUE,
        halo: Rgb(255, 255, 255),
        halo_alpha: 204,
    };

    fn sheet(width: f32, height: f32, s: f32) -> Sheet {
        Sheet { width, height, s }
    }

    fn moving(x: f32, y: f32) -> Motion {
        Motion {
            x,
            y,
            vx: 0.0,
            vy: 0.0,
            up: 1.0,
            rest: 0.0,
            push: 0.0,
        }
    }

    fn all(strokes: &[Vec<Dab>]) -> impl Iterator<Item = &Dab> {
        strokes.iter().flatten()
    }

    #[test]
    fn the_line_is_one_closed_stroke_that_stays_near_the_edges() {
        for (width, height, s) in [
            (1920.0, 1032.0, 1.0),
            (3840.0, 2064.0, 2.0),
            (1080.0, 1872.0, 1.25),
            (320.0, 240.0, 1.0),
            (90.0, 70.0, 1.0),
        ] {
            let sheet = sheet(width, height, s);
            for motion in [
                moving(300.0, 400.0),
                moving(width - 5.0, 3.0),
                moving(-900.0, 9000.0),
            ] {
                let pushed = Motion {
                    push: 1.0,
                    ..motion
                };
                let line = Line::new(sheet, 200.0 * s, bumps(sheet, pushed));
                let strokes = line.strokes(LineStyle::Plain, 200.0 * s, 1.0);
                assert_eq!(strokes.len(), 1, "one stroke at {width}x{height}");
                let stroke = &strokes[0];
                let longest = stroke
                    .windows(2)
                    .map(|pair| (pair[1].x - pair[0].x).hypot(pair[1].y - pair[0].y))
                    .fold(0.0, f32::max);
                assert!(longest <= 2.0 * STEP * s, "a jump of {longest}");
                let reach = REACH * s;
                for dab in stroke {
                    let edge = dab.x.min(dab.y).min(width - dab.x).min(height - dab.y);
                    assert!(edge >= 0.0, "on the sheet: {dab:?}");
                    assert!(edge + dab.half + HALO * s < reach, "within reach: {dab:?}");
                }
            }
        }
    }

    #[test]
    fn each_side_has_a_loop_level_with_the_pointer() {
        let sheet = sheet(1920.0, 1040.0, 1.0);
        let line = Line::new(sheet, 500.0, bumps(sheet, moving(500.0, 620.0)));
        let strokes = line.strokes(LineStyle::Plain, 500.0, 1.0);
        let deep = |inside: &dyn Fn(&Dab) -> bool,
                    depth: &dyn Fn(&Dab) -> f32,
                    place: &dyn Fn(&Dab) -> f32| {
            let deepest = all(&strokes)
                .filter(|dab| inside(dab))
                .max_by(|a, b| depth(a).total_cmp(&depth(b)))
                .copied()
                .unwrap();
            (depth(&deepest), place(&deepest))
        };
        let middle = |dab: &Dab| dab.x > 60.0 && dab.x < 1860.0;
        let level = |dab: &Dab| dab.y > 60.0 && dab.y < 980.0;
        for (name, (depth, place), expected) in [
            (
                "top",
                deep(&|d| middle(d) && d.y < 100.0, &|d| d.y, &|d| d.x),
                500.0,
            ),
            (
                "bottom",
                deep(&|d| middle(d) && d.y > 900.0, &|d| 1040.0 - d.y, &|d| d.x),
                500.0,
            ),
            (
                "left",
                deep(&|d| level(d) && d.x < 100.0, &|d| d.x, &|d| d.y),
                620.0,
            ),
            (
                "right",
                deep(&|d| level(d) && d.x > 1800.0, &|d| 1920.0 - d.x, &|d| d.y),
                620.0,
            ),
        ] {
            assert!(depth > EDGE + 10.0, "{name} loop is {depth} deep");
            assert!((place - expected).abs() < 6.0, "{name} loop at {place}");
        }
    }

    #[test]
    fn the_top_loop_never_runs_into_the_words() {
        let sheet = sheet(1920.0, 1040.0, 1.0);
        let gap = 500.0;
        for x in [700.0, 940.0, 960.0, 1100.0, 1210.0] {
            let line = Line::new(sheet, gap, bumps(sheet, moving(x, 30.0)));
            for dab in all(&line.strokes(LineStyle::Plain, gap, 1.0)) {
                if (dab.x - 960.0).abs() < gap / 2.0 {
                    assert!(
                        dab.y < EDGE + 3.0 || dab.y > 900.0,
                        "a loop inside the gap at {dab:?} for a pointer at {x}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_line_grows_out_of_the_words_and_meets_below() {
        let sheet = sheet(1920.0, 1040.0, 1.0);
        let line = Line::new(sheet, 500.0, [None; 4]);
        let start = line.strokes(LineStyle::Plain, 500.0, 0.12);
        assert!(!start.is_empty(), "something is drawn at once");
        for dab in all(&start) {
            assert!(dab.y < 300.0, "only near the words: {dab:?}");
        }
        assert!(
            all(&start).any(|dab| dab.x < 700.0 && dab.y < 20.0),
            "to the left"
        );
        assert!(
            all(&start).any(|dab| dab.x > 1220.0 && dab.y < 20.0),
            "and to the right"
        );
        let most = line.strokes(LineStyle::Plain, 500.0, 0.97);
        let missing = |dab: &&Dab| dab.y > 1000.0 && (dab.x - 960.0).abs() < 60.0;
        assert_eq!(
            all(&most).filter(missing).count(),
            0,
            "it closes at the bottom"
        );
    }

    #[test]
    fn a_waiting_loop_is_lower_and_a_push_is_deeper() {
        let bump = bumps(sheet(1920.0, 1040.0, 1.0), moving(300.0, 300.0))[0].unwrap();
        let depth = |bump| {
            (0..=60_u8)
                .map(|point| loop_point(f32::from(point) / 60.0, bump).1)
                .fold(0.0, f32::max)
        };
        let still = depth(bump);
        assert!(depth(Bump { rest: 1.0, ..bump }) < still * 0.55);
        assert!(depth(Bump { push: 1.0, ..bump }) > still * 1.3);
    }

    #[test]
    fn a_warning_has_two_lines_and_a_stop_five_cuts() {
        let sheet = sheet(1920.0, 1040.0, 1.0);
        let line = Line::new(sheet, 500.0, [None; 4]);
        let warning = line.strokes(LineStyle::Double, 500.0, 1.0);
        assert_eq!(warning.len(), 2);
        let apart = warning[1][20].y - warning[0][20].y;
        assert!((4.0..7.0).contains(&apart), "{apart} apart");
        let cut = line.strokes(LineStyle::Cut, 500.0, 1.0);
        // Five cuts leave six stretches of the ring, and each is scored twice.
        assert_eq!(cut.len(), 6 + 10);
    }

    #[test]
    fn both_processes_draw_the_same_pixels_where_their_pieces_meet() {
        for (width, height, s, gap) in [
            (1920.0, 1032.0, 1.0, 500.0),
            (2560.0, 1392.0, 1.25, 625.0),
            (3840.0, 2064.0, 1.5, 750.0),
        ] {
            let sheet = sheet(width, height, s);
            for style in [LineStyle::Plain, LineStyle::Double, LineStyle::Bold] {
                // The helper's line has a loop close to the gap; the tab knows nothing of it.
                let loops = if style == LineStyle::Double {
                    [None; 4]
                } else {
                    bumps(sheet, moving(width / 2.0 + 10.0, 40.0))
                };
                let helper = Line::new(sheet, gap, loops).strokes(style, gap, 1.0);
                let (left, right) = (width / 2.0 - 100.0 * s, width / 2.0 + 100.0 * s);
                let tab = Line::new(sheet, gap, [None; 4]).beside_words(style, gap, left, right);
                #[allow(clippy::cast_possible_truncation)]
                let edges = [
                    (width / 2.0 - gap / 2.0) as i32,
                    (width / 2.0 + gap / 2.0) as i32,
                ];
                // The last column of one part and the first of the other, on both sides.
                let paint = |strokes: &[Vec<Dab>], edge: i32| {
                    let mut canvas = Canvas::new(edge - 1, 0, 2, 64);
                    for stroke in strokes {
                        canvas.stroke(stroke, s);
                    }
                    let mut pixels = vec![0_u32; 128];
                    canvas.blend(INKS, &mut pixels, 2, (0, 0));
                    pixels
                };
                for edge in edges {
                    let pixels = paint(&helper, edge);
                    assert!(pixels.iter().any(|pixel| pixel >> 24 == 255));
                    assert_eq!(pixels, paint(&tab, edge), "{style:?} at scale {s}, {edge}");
                }
            }
        }
    }

    #[test]
    fn the_piece_beside_the_words_stops_before_them() {
        let sheet = sheet(1920.0, 1032.0, 1.0);
        let line = Line::new(sheet, 500.0, [None; 4]);
        let strokes = line.beside_words(LineStyle::Plain, 500.0, 860.0, 1060.0);
        assert_eq!(strokes.len(), 2, "one on each side");
        for dab in all(&strokes) {
            assert!(dab.x < 860.0 || dab.x > 1060.0);
        }
        let last = strokes[0].last().unwrap();
        assert!(last.half < strokes[0][0].half * 0.7, "the pen lifts off");
    }

    #[test]
    fn strokes_are_opaque_ink_on_a_pale_edge_and_stay_premultiplied() {
        let mut canvas = Canvas::new(-10, -10, 20, 20);
        canvas.stroke(
            &[
                Dab {
                    x: -8.0,
                    y: 0.0,
                    half: 1.5,
                },
                Dab {
                    x: 8.0,
                    y: 0.0,
                    half: 1.5,
                },
            ],
            1.0,
        );
        // Crossing the same stroke again changes nothing.
        let mut once = vec![0_u32; 400];
        canvas.blend(INKS, &mut once, 20, (0, 0));
        canvas.stroke(
            &[
                Dab {
                    x: -8.0,
                    y: 0.0,
                    half: 1.5,
                },
                Dab {
                    x: 8.0,
                    y: 0.0,
                    half: 1.5,
                },
            ],
            1.0,
        );
        let mut twice = vec![0_u32; 400];
        canvas.blend(INKS, &mut twice, 20, (0, 0));
        assert_eq!(once, twice);
        assert_eq!(once[10 * 20 + 10], 0xff2b_36f5, "ink in the middle");
        let pale = once[12 * 20 + 10];
        assert!(
            pale >> 24 >= 200 && pale & 0xff == pale >> 24,
            "white edge: {pale:#x}"
        );
        assert_eq!(once[0], 0, "nothing elsewhere");
        for pixel in once {
            let alpha = pixel >> 24;
            assert!(
                [16, 8, 0]
                    .iter()
                    .all(|shift| (pixel >> shift) & 0xff <= alpha)
            );
        }
    }

    #[test]
    fn a_box_keeps_to_its_edges_at_every_size() {
        for (width, height) in [(60.0, 26.0), (120.0, 26.0), (484.0, 124.0), (900.0, 40.0)] {
            for s in [1.0, 1.5, 2.25] {
                let area = (10.0, 20.0, 10.0 + width * s, 20.0 + height * s);
                let outline = box_outline(area, s);
                for &(x, y) in &outline {
                    let out = (area.0 - x).max(x - area.2).max(area.1 - y).max(y - area.3);
                    assert!(
                        out < 1.2 * s,
                        "{width}x{height}: ({x}, {y}) is {out} outside"
                    );
                }
                let jump = outline
                    .windows(2)
                    .map(|pair| (pair[1].0 - pair[0].0).hypot(pair[1].1 - pair[0].1))
                    .fold(0.0, f32::max);
                assert!(jump <= 6.0 * s, "{width}x{height}: a gap of {jump}");
            }
        }
    }

    #[test]
    fn marks_are_drawn_where_they_belong() {
        let ring = circle((400.0, 300.0), (52.0, 27.0), 1.12, 1.0, 1.0);
        for dab in &ring {
            assert!((dab.x - 400.0).abs() < 66.0 && (dab.y - 300.0).abs() < 36.0);
        }
        assert!(circle((400.0, 300.0), (52.0, 27.0), 1.12, 0.3, 1.0).len() < ring.len() / 2);
        let line = wave(100.0, 200.0, 50.0, 1.0);
        assert!(line.iter().all(|dab| (100.0..=200.0).contains(&dab.x)));
        for (way, name) in [
            ((0.0, 1.0), "down"),
            ((0.0, -1.0), "up"),
            ((1.0, 0.0), "right"),
        ] {
            let [shaft, _] = arrow((0.0, 0.0), way, 1.0, 1.0);
            let moved = (shaft[1].x - shaft[0].x, shaft[1].y - shaft[0].y);
            assert!(
                moved.0 * way.0 + moved.1 * way.1 > 80.0,
                "{name}: {moved:?}"
            );
        }
        assert_eq!(
            dashes((5.0, 5.0), (5.0, 5.0), 1.0).len(),
            1,
            "no travel yet"
        );
        assert!(dashes((0.0, 0.0), (300.0, 0.0), 1.0).len() > 10);
    }
}
