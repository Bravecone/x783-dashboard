//! The five flyout visualisations. Precision and Radial show the present load on a fixed 0-300 W
//! scale. Pixel Current, Oscilloscope and Minimal show readings over time.
//!
//! Everything is static between readings. A stretch without readings stays visibly empty, and a
//! curve between two readings never leaves the range of these two readings.
//!
//! `flyout_hero.slint` places the numbers of the two gauges with the geometry defined here
//! (`precision_layout`, `radial_layout`). Change both together.

use std::f32::consts::PI;

use tiny_skia::{
    BlendMode, Color, FillRule, GradientStop, LinearGradient, LineCap, LineJoin, Paint, PathBuilder,
    Pixmap, PixmapPaint, Point, SpreadMode, Stroke, StrokeDash, Transform,
};

use super::overview::{Window, draw_gap_band, draw_missing_band, trace};
use super::{
    IDLE_WATTS, MAX_WATTS, PAUSED_BAND_RGB, PowerVizInput, blend_rect_px, contiguous_segments,
    fill_dot, health_override_rgb, horizontal_spectrum_paint, is_in_planned_gap,
    missing_telemetry_tokens, sample_value, solid, stroke_line, timestamp_to_norm_x,
};
use crate::appearance::{ColourMapping, PORT_COUNT, mix_rgb};
use crate::graphics::{ChartSample, UiHealth};

type Rgb = (u8, u8, u8);

/// Segments of both gauges: 5 W each.
const SEGMENTS: usize = 60;
const PAUSED_RGB: Rgb = PAUSED_BAND_RGB;
/// Free space around a history plot, in logical pixels. The scale label sits in the upper part.
const PLOT_PAD_X: f32 = 12.0;
const PLOT_TOP: f32 = 20.0;
const PLOT_BOTTOM: f32 = 10.0;

/// The colour of a gauge at `watts`, following the colour mapping and the connection state.
fn gauge_rgb(inp: &PowerVizInput<'_>, watts: f32) -> Rgb {
    health_override_rgb(
        inp.health,
        inp.palette.meter_colour(&inp.current_ports, watts, inp.inspected_port),
    )
}

/// How much of gauge segment `i` is lit. Any real load lights a visible part of the first one.
fn segment_fill(i: usize, power: f32) -> f32 {
    let filled = (power / MAX_WATTS).clamp(0.0, 1.0) * SEGMENTS as f32 - i as f32;
    if i == 0 && power > IDLE_WATTS { filled.clamp(0.34, 1.0) } else { filled.clamp(0.0, 1.0) }
}

// ------------------------------------------------------------------------------------ Precision

struct PrecisionLayout {
    /// Left edge and segment pitch in physical pixels: whole numbers, so all gaps are equal.
    x0: f32,
    step: f32,
    tick_top: f32,
    bar_y: f32,
    bar_h: f32,
}

fn precision_layout(w: f32, h: f32, scale: f32) -> PrecisionLayout {
    let step = ((w - 28.0) * scale / SEGMENTS as f32).floor().max(2.0);
    let x0 = ((w * scale - step * SEGMENTS as f32) * 0.5).floor();
    let bar_h = (h * 0.42).clamp(28.0, 64.0);
    let top = (h - bar_h - 42.0) * 0.5;
    PrecisionLayout { x0, step, tick_top: top + 16.0, bar_y: top + 35.0, bar_h }
}

pub(super) fn precision(pm: &mut Pixmap, inp: &PowerVizInput<'_>, w: f32, h: f32, scale: f32, power: f32, peak: f32) {
    let pal = inp.palette;
    let l = precision_layout(w, h, scale);
    let (pw, ph) = (pm.width() as i32, pm.height() as i32);
    let data = pm.data_mut();
    let line = scale.round().max(1.0);
    let tick_bottom = (l.tick_top + 14.0) * scale;
    let seg_w = (l.step * 0.7).round().clamp(1.0, l.step - 1.0);
    let (bar_y, bar_h) = ((l.bar_y * scale).round(), (l.bar_h * scale).round());

    for i in 0..=SEGMENTS {
        let major = i % 15 == 0;
        let tick_h = if major { 14.0 } else { 7.0 } * scale;
        let (rgb, alpha) = if major { (pal.quiet, 0.95) } else { (pal.quiet, 0.5) };
        blend_rect_px(data, pw, ph, l.x0 + i as f32 * l.step, (tick_bottom - tick_h).round(), line, tick_h.round(), rgb, alpha);
    }
    for i in 0..SEGMENTS {
        let x = l.x0 + i as f32 * l.step;
        blend_rect_px(data, pw, ph, x, bar_y, seg_w, bar_h, pal.track, if pal.dark { 0.75 } else { 1.0 });
        let lit = segment_fill(i, power);
        if lit > 0.0 {
            let rgb = gauge_rgb(inp, (i as f32 + 0.5) * MAX_WATTS / SEGMENTS as f32);
            blend_rect_px(data, pw, ph, x, bar_y, (seg_w * lit).round().max(1.0), bar_h, rgb, 1.0);
        }
    }
    if peak > IDLE_WATTS {
        let x = (l.x0 + peak.min(MAX_WATTS) / MAX_WATTS * l.step * SEGMENTS as f32).round();
        let mark_w = (1.6 * scale).round().max(1.0);
        blend_rect_px(data, pw, ph, x, bar_y - 3.0 * scale, mark_w, bar_h + 6.0 * scale, pal.ink, 0.95);
        let (cx, y) = ((x + mark_w * 0.5) / scale, l.bar_y + l.bar_h + 3.0);
        let mut pb = PathBuilder::new();
        pb.move_to(cx * scale, y * scale);
        pb.line_to((cx - 3.5) * scale, (y + 4.0) * scale);
        pb.line_to((cx + 3.5) * scale, (y + 4.0) * scale);
        pb.close();
        if let Some(p) = pb.finish() {
            pm.fill_path(&p, &solid(pal.ink, 0.95), FillRule::Winding, Transform::identity(), None);
        }
    }
}

// --------------------------------------------------------------------------------------- Radial

struct RadialLayout {
    cx: f32,
    cy: f32,
    r: f32,
}

fn radial_layout(w: f32, h: f32) -> RadialLayout {
    let r = ((h - 34.0) / 1.588).min(w * 0.32);
    RadialLayout { cx: w * 0.5, cy: (h - r * 1.588 - 18.0) * 0.5 + r, r }
}

/// Angle at `t` in `0.0..=1.0` of the scale: 252 degrees, open at the bottom.
fn radial_angle(t: f32) -> f32 {
    PI * (0.80 + t * 1.40)
}

pub(super) fn radial(pm: &mut Pixmap, inp: &PowerVizInput<'_>, w: f32, h: f32, scale: f32, power: f32, peak: f32) {
    let pal = inp.palette;
    let RadialLayout { cx, cy, r } = radial_layout(w, h);
    let inner = r * 0.82;
    let at = |t: f32, radius: f32| {
        let a = radial_angle(t);
        ((cx + a.cos() * radius) * scale, (cy + a.sin() * radius) * scale)
    };
    let block = |pm: &mut Pixmap, t0: f32, t1: f32, rgb: Rgb, alpha: f32| {
        let mut pb = PathBuilder::new();
        for (i, (t, radius)) in [(t0, inner), (t0, r), (t1, r), (t1, inner)].into_iter().enumerate() {
            let (x, y) = at(t, radius);
            if i == 0 { pb.move_to(x, y) } else { pb.line_to(x, y) }
        }
        pb.close();
        if let Some(p) = pb.finish() {
            pm.fill_path(&p, &solid(rgb, alpha), FillRule::Winding, Transform::identity(), None);
        }
    };
    let step = 1.0 / SEGMENTS as f32;
    for i in 0..SEGMENTS {
        let (t0, width) = (i as f32 * step + step * 0.14, step * 0.72);
        block(pm, t0, t0 + width, pal.track, if pal.dark { 0.85 } else { 1.0 });
        let lit = segment_fill(i, power);
        if lit > 0.0 {
            block(pm, t0, t0 + width * lit, gauge_rgb(inp, (i as f32 + 0.5) * MAX_WATTS * step), 1.0);
        }
    }
    if peak > IDLE_WATTS {
        let t = (peak / MAX_WATTS).min(1.0);
        let ((x0, y0), (x1, y1)) = (at(t, inner - 3.0), at(t, r + 3.0));
        stroke_line(pm, x0 / scale, y0 / scale, x1 / scale, y1 / scale, pal.ink, 1.6, 0.95, scale);
    }
}

// ----------------------------------------------------------------------------- Transport history

/// Marks at the changes and a thin strip in the free space below the plot, on the same time axis
/// (`x0` to `x1`, physical pixels). The plot keeps its size whether the strip is shown or not.
fn transport_strip(pm: &mut Pixmap, inp: &PowerVizInput<'_>, x0: f32, x1: f32, top: f32, bottom: f32, scale: f32) {
    if let Some(t) = inp.transport {
        t.draw_marks(pm, x0, x1, top, bottom, scale, false, inp.palette);
        let (y, h) = ((bottom + 3.0 * scale).round(), (4.0 * scale).round());
        t.draw_strip(pm, x0, x1, y, h, scale, inp.palette.dark, inp.palette.glass);
    }
}

// --------------------------------------------------------------------------------- Pixel Current

/// What one column of the pixel matrix knows about its share of the time axis.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MatrixColumn {
    /// No reading: before the first one, after the last one, or a lost connection.
    Unknown,
    /// Readings were suspended on purpose.
    Paused,
    /// The highest reading that applied during the column, and its ports.
    Reading { watts: f32, ports: [f32; PORT_COUNT] },
}

/// Assign readings to `cols` equal parts of the time axis. A reading applies until the next one, but
/// not across a gap. Nothing is interpolated, so every shown value was measured.
pub fn matrix_columns(inp: &PowerVizInput<'_>, cols: usize) -> Vec<MatrixColumn> {
    let span = (inp.window_end - inp.window_start).max(1.0);
    let col = |ts: f64| (((ts - inp.window_start) / span * cols as f64).floor().max(0.0) as usize).min(cols - 1);
    let mut out: Vec<_> = (0..cols)
        .map(|c| {
            let mid = inp.window_start + (c as f64 + 0.5) / cols as f64 * span;
            if is_in_planned_gap(mid, inp.planned_gaps) { MatrixColumn::Paused } else { MatrixColumn::Unknown }
        })
        .collect();
    for (i, s) in inp.samples.iter().enumerate() {
        if s.timestamp > inp.window_end {
            break;
        }
        let next = inp.samples.get(i + 1);
        if s.planned_gap {
            let end = next.map_or(inp.window_end, |n| n.timestamp);
            if end >= inp.window_start {
                out[col(s.timestamp)..=col(end)].fill(MatrixColumn::Paused);
            }
            continue;
        }
        let end = match next {
            Some(n) if !n.planned_gap && s.holds_until(n.timestamp) => n.timestamp,
            _ => s.timestamp,
        };
        if end < inp.window_start {
            continue;
        }
        let value = sample_value(s, inp.inspected_port);
        for c in &mut out[col(s.timestamp)..=col(end)] {
            if !matches!(c, MatrixColumn::Reading { watts, .. } if *watts >= value) {
                *c = MatrixColumn::Reading { watts: value, ports: s.ports };
            }
        }
    }
    out
}

/// The stretches of the range in which readings are missing although nobody suspended them.
fn interruptions(inp: &PowerVizInput<'_>) -> Vec<(f64, f64)> {
    Window { samples: inp.samples, start: inp.window_start, end: inp.window_end, gaps: inp.planned_gaps }
        .interruptions(inp.before, inp.health == UiHealth::Stale)
}

/// Like the other two historical styles it returns both ends of its time axis in physical pixels.
pub(super) fn pixel_current(pm: &mut Pixmap, inp: &PowerVizInput<'_>, w: f32, h: f32, scale: f32, max_w: f32, live_rgb: Rgb) -> (f32, f32) {
    let pal = inp.palette;
    // The setting offers five cell sizes, 3 to 7; the cells are drawn 5 to 9 logical pixels apart.
    let pitch = (f32::from(inp.pixel_pitch.clamp(3, 7) + 2) * scale).round();
    let cell = pitch - (pitch * 0.17).round().max(1.0);
    let cols = (((w - PLOT_PAD_X * 2.0) * scale / pitch) as usize).max(8);
    let rows = (((h - PLOT_TOP - PLOT_BOTTOM) * scale / pitch) as usize).max(4);
    let x0 = ((w * scale - cols as f32 * pitch) * 0.5).round();
    let bottom = ((h - PLOT_BOTTOM) * scale).round();
    let by_port = inp.inspected_port.is_none() && pal.mapping == ColourMapping::ByPort;
    let gradient = inp.inspected_port.is_none() && pal.mapping == ColourMapping::Gradient;
    let (off_rgb, off) = if pal.dark { (pal.track, 0.52) } else { (pal.track, 0.72) };
    let (pw, ph) = (pm.width() as i32, pm.height() as i32);
    let data = pm.data_mut();
    let missing = interruptions(inp);
    let span = inp.window_end - inp.window_start;

    for (c, column) in matrix_columns(inp, cols).into_iter().enumerate() {
        let x = x0 + c as f32 * pitch;
        let (watts, ports) = match column {
            MatrixColumn::Reading { watts, ports } => (watts, ports),
            _ => (0.0, [0.0; PORT_COUNT]),
        };
        let known = matches!(column, MatrixColumn::Reading { .. });
        // Unlit cells alone would also stand for the time before the first reading
        let mid = inp.window_start + (c as f64 + 0.5) / cols as f64 * span;
        let lost = column == MatrixColumn::Unknown && missing.iter().any(|&(a, b)| mid >= a && mid <= b);
        let lit = if watts > IDLE_WATTS {
            ((watts / max_w).clamp(0.0, 1.0) * rows as f32).round().max(1.0) as usize
        } else {
            0
        };
        let column_rgb = if gradient {
            health_override_rgb(inp.health, pal.spectrum(c as f32 / (cols - 1) as f32))
        } else {
            live_rgb
        };
        for r in 0..rows {
            let y = bottom - (r + 1) as f32 * pitch + (pitch - cell);
            let (rgb, alpha) = if r < lit {
                let rgb = if by_port {
                    health_override_rgb(inp.health, pal.band_colour(&ports, (r as f32 + 0.5) / rows as f32 * max_w))
                } else {
                    column_rgb
                };
                (rgb, 1.0)
            } else if known && r == 0 {
                // A measured 0 W is a value: its lowest cell is tinted.
                (column_rgb, 0.42)
            } else if lost {
                let tok = missing_telemetry_tokens(pal.dark);
                let alpha = if r == 0 {
                    tok.pixel_base_alpha
                } else if (c + r).is_multiple_of(2) {
                    tok.pixel_hatch_hi_alpha
                } else {
                    tok.pixel_hatch_lo_alpha
                };
                (tok.pixel_rgb, alpha)
            } else {
                match column {
                    MatrixColumn::Reading { .. } => (off_rgb, off),
                    MatrixColumn::Paused if r == 0 => (PAUSED_RGB, 0.50),
                    MatrixColumn::Paused => (PAUSED_RGB, if pal.dark { 0.20 } else { 0.24 }),
                    MatrixColumn::Unknown => (off_rgb, off * 0.38),
                }
            };
            blend_rect_px(data, pw, ph, x, y, cell, cell, rgb, alpha);
        }
    }
    let top = bottom - rows as f32 * pitch;
    let x1 = x0 + cols as f32 * pitch;
    transport_strip(pm, inp, x0, x1, top, bottom, scale);
    (x0, x1)
}

// ----------------------------------------------------------------------- Oscilloscope and Minimal

struct Plot<'a> {
    inp: &'a PowerVizInput<'a>,
    max_w: f32,
    x0: f32,
    x1: f32,
    top: f32,
    bottom: f32,
    scale: f32,
}

impl<'a> Plot<'a> {
    /// Coordinates are physical pixels.
    fn new(inp: &'a PowerVizInput<'a>, w: f32, h: f32, scale: f32, max_w: f32) -> Self {
        Self {
            inp,
            max_w,
            x0: PLOT_PAD_X * scale,
            x1: (w - PLOT_PAD_X) * scale,
            top: PLOT_TOP * scale,
            bottom: (h - PLOT_BOTTOM) * scale,
            scale,
        }
    }

    fn x(&self, ts: f64) -> f32 {
        self.x0 + timestamp_to_norm_x(ts, self.inp.window_start, self.inp.window_end) * (self.x1 - self.x0)
    }

    fn y(&self, watts: f32) -> f32 {
        self.bottom - (watts / self.max_w).clamp(0.0, 1.0) * (self.bottom - self.top)
    }

    fn points(&self, run: (usize, usize), value: impl Fn(&ChartSample) -> f32) -> Vec<(f32, f32)> {
        self.inp.samples[run.0..=run.1].iter().map(|s| (self.x(s.timestamp), self.y(value(s)))).collect()
    }

    fn rule(&self, pm: &mut Pixmap, y: f32, dashed: bool) {
        let mut pb = PathBuilder::new();
        let y = y.round() + 0.5;
        pb.move_to(self.x0, y);
        pb.line_to(self.x1, y);
        let stroke = Stroke {
            width: self.scale.round().max(1.0),
            dash: dashed.then(|| StrokeDash::new(vec![5.0 * self.scale, 5.0 * self.scale], 0.0)).flatten(),
            ..Stroke::default()
        };
        if let Some(p) = pb.finish() {
            let pal = self.inp.palette;
            let paint = solid(pal.quiet, if pal.dark { 0.30 } else { 0.42 });
            pm.stroke_path(&p, &paint, &stroke, Transform::identity(), None);
        }
    }

    /// Planned pauses and lost readings, marked like in the Overview graph.
    fn gaps(&self, pm: &mut Pixmap) {
        let pal = self.inp.palette;
        let (start, end) = (self.inp.window_start, self.inp.window_end);
        let mut band = |a: f64, b: f64, rgb: Rgb, fill: f32, dash: f32| {
            let (a, b) = (a.max(start), b.min(end));
            if b > a {
                draw_gap_band(pm, self.x(a), self.x(b), self.top, self.bottom, self.scale, rgb, fill, dash, false);
            }
        };
        let paused = if pal.dark { 0.12 } else { 0.10 };
        for &(a, b) in self.inp.planned_gaps {
            band(a, b, PAUSED_RGB, paused, 0.55);
        }
        for pair in self.inp.samples.windows(2) {
            let (a, b) = (pair[0].timestamp, pair[1].timestamp);
            if pair[0].planned_gap {
                band(a, b, PAUSED_RGB, paused, 0.55);
            }
        }
        for (a, b) in interruptions(self.inp) {
            let (a, b) = (a.max(start), b.min(end));
            if b > a {
                draw_missing_band(
                    pm,
                    self.x(a),
                    self.x(b),
                    self.top,
                    self.bottom,
                    self.scale,
                    pal.dark,
                    b >= end,
                );
            }
        }
    }

    /// Colour along the time axis, from `old` to `new` opacity.
    fn paint(&self, live_rgb: Rgb, old: f32, new: f32) -> Paint<'static> {
        let pal = self.inp.palette;
        let gradient = self.inp.inspected_port.is_none()
            && pal.mapping == ColourMapping::Gradient
            && self.inp.health == UiHealth::Live;
        // When opacity is uniform across X (e.g. Minimal curve and area), use the exact same
        // multi-stop spectrum shader as Dashboard Overview so Rainbow stops match cleanly.
        if gradient && (old - new).abs() < 1e-4 {
            return horizontal_spectrum_paint(pal, self.x0, self.x1, new);
        }
        let stops = (0..=8)
            .map(|i| {
                let t = i as f32 / 8.0;
                let (r, g, b) = if gradient { pal.spectrum(t) } else { live_rgb };
                let alpha = ((old + (new - old) * t) * 255.0).round() as u8;
                GradientStop::new(t, Color::from_rgba8(r, g, b, alpha))
            })
            .collect();
        LinearGradient::new(
            Point::from_xy(self.x0, 0.0),
            Point::from_xy(self.x1, 0.0),
            stops,
            SpreadMode::Pad,
            Transform::identity(),
        )
        .map_or_else(|| solid(live_rgb, new), |shader| Paint { anti_alias: true, shader, ..Default::default() })
    }

    fn stroke(&self, pm: &mut Pixmap, points: &[(f32, f32)], paint: &Paint, width: f32) {
        if points.len() < 2 {
            return;
        }
        if let Some(path) = trace(points, false, None) {
            let stroke = Stroke {
                width: (width * self.scale).max(1.0),
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                ..Stroke::default()
            };
            pm.stroke_path(&path, paint, &stroke, Transform::identity(), None);
        }
    }

    /// The latest reading. A delayed one is drawn hollow, so it differs in shape and not only in colour.
    fn latest(&self, pm: &mut Pixmap, live_rgb: Rgb) {
        let Some(s) = self.inp.samples.iter().rev().find(|s| !s.planned_gap) else { return };
        if !matches!(self.inp.health, UiHealth::Live | UiHealth::Stale) {
            return;
        }
        let pal = self.inp.palette;
        let rgb = if self.inp.inspected_port.is_none()
            && pal.mapping == ColourMapping::Gradient
            && self.inp.health == UiHealth::Live
        {
            pal.spectrum(1.0)
        } else {
            live_rgb
        };
        let (x, y) = (self.x(s.timestamp), self.y(sample_value(s, self.inp.inspected_port)));
        fill_dot(pm, x, y, 4.8 * self.scale, pal.glass, 1.0, 1.0);
        fill_dot(pm, x, y, 3.4 * self.scale, rgb, 1.0, 1.0);
        if self.inp.health == UiHealth::Stale {
            fill_dot(pm, x, y, 1.9 * self.scale, pal.glass, 1.0, 1.0);
        }
    }

    fn by_port(&self) -> bool {
        self.inp.inspected_port.is_none() && self.inp.palette.mapping == ColourMapping::ByPort
    }

    fn port_used(&self, port: usize) -> bool {
        self.inp.samples.iter().any(|s| !s.planned_gap && s.ports[port] > 0.1)
    }
}

/// A phosphor trace: reference lines, a narrow glow, and older readings that fade a little.
pub(super) fn oscilloscope(pm: &mut Pixmap, inp: &PowerVizInput<'_>, w: f32, h: f32, scale: f32, max_w: f32, live_rgb: Rgb) -> (f32, f32) {
    let plot = Plot::new(inp, w, h, scale, max_w);
    for i in 0..=4 {
        plot.rule(pm, plot.bottom - (plot.bottom - plot.top) * i as f32 / 4.0, true);
    }
    plot.gaps(pm);
    let runs = contiguous_segments(inp.samples);
    if plot.by_port() {
        for port in (0..PORT_COUNT).filter(|&p| plot.port_used(p)) {
            let paint = solid(health_override_rgb(inp.health, inp.palette.port_ink(port)), 0.85);
            for &run in &runs {
                plot.stroke(pm, &plot.points(run, |s| s.ports[port]), &paint, 1.2);
            }
        }
    }
    let glow = plot.paint(live_rgb, 0.05, if inp.palette.dark { 0.20 } else { 0.14 });
    let core = plot.paint(live_rgb, 0.50, 1.0);
    // With few readings each one is marked, which tells measured points from the line between them.
    let mark = inp.samples.len() <= 90;
    for &run in &runs {
        let points = plot.points(run, |s| sample_value(s, inp.inspected_port));
        plot.stroke(pm, &points, &glow, 6.0);
        plot.stroke(pm, &points, &core, 1.9);
        if mark || points.len() == 1 {
            for &(x, y) in &points {
                if let Some(dot) = PathBuilder::from_circle(x, y, 1.9 * scale) {
                    pm.fill_path(&dot, &core, FillRule::Winding, Transform::identity(), None);
                }
            }
        }
    }
    transport_strip(pm, inp, plot.x0, plot.x1, plot.top, plot.bottom, scale);
    plot.latest(pm, live_rgb);
    (plot.x0, plot.x1)
}

/// A calm area chart: one baseline, an even fill and a clean line.
pub(super) fn minimal(pm: &mut Pixmap, inp: &PowerVizInput<'_>, w: f32, h: f32, scale: f32, max_w: f32, live_rgb: Rgb) -> (f32, f32) {
    let pal = inp.palette;
    let plot = Plot::new(inp, w, h, scale, max_w);
    plot.gaps(pm);
    let runs = contiguous_segments(inp.samples);
    let fill = |pm: &mut Pixmap, points: &[(f32, f32)], paint: &Paint| {
        if points.len() > 1
            && let Some(area) = trace(points, false, Some(plot.bottom))
        {
            pm.fill_path(&area, paint, FillRule::Winding, Transform::identity(), None);
        }
    };
    if plot.by_port() && inp.health == UiHealth::Live {
        // Stacked from the top down. Each opaque band covers the lower part of the one above it.
        for port in (0..PORT_COUNT).rev().filter(|&p| plot.port_used(p)) {
            let paint = solid(mix_rgb(pal.glass, pal.port_ink(port), 0.40), 1.0);
            let edge = solid(pal.port_ink(port), 1.0);
            for &run in &runs {
                let points = plot.points(run, |s| s.ports[..=port].iter().sum());
                fill(pm, &points, &paint);
                plot.stroke(pm, &points, &edge, 1.3);
            }
        }
    } else {
        // Vertical luminance fade matching Overview Line's calm glow: brighter near the curve,
        // softly fading toward the baseline while keeping pre-drawn gap bands un-faded underneath.
        let bands = pm.data().iter().any(|v| *v != 0).then(|| pm.clone());
        if bands.is_some() {
            pm.fill(Color::TRANSPARENT);
        }
        let area = plot.paint(live_rgb, 1.0, 1.0);
        let line = plot.paint(live_rgb, 1.0, 1.0);
        for &run in &runs {
            let points = plot.points(run, |s| sample_value(s, inp.inspected_port));
            fill(pm, &points, &area);
        }
        let (low_a, high_a) = if pal.dark { (0.03f32, 0.30f32) } else { (0.04f32, 0.27f32) };
        let span_y = (plot.bottom - plot.top).max(1.0);
        let stride = pm.width() as usize * 4;
        for (row, scanline) in pm.data_mut().chunks_exact_mut(stride).enumerate() {
            let t = ((plot.bottom - row as f32 - 0.5) / span_y).clamp(0.0, 1.0);
            let opacity = low_a + (high_a - low_a) * t;
            for px in scanline.as_chunks_mut::<4>().0.iter_mut() {
                if px[3] == 0 {
                    continue;
                }
                for c in px {
                    *c = (*c as f32 * opacity + 0.5) as u8;
                }
            }
        }
        if let Some(bands) = bands {
            let under = PixmapPaint {
                blend_mode: BlendMode::DestinationOver,
                ..Default::default()
            };
            pm.draw_pixmap(0, 0, bands.as_ref(), &under, Transform::identity(), None);
        }
        for &run in &runs {
            let points = plot.points(run, |s| sample_value(s, inp.inspected_port));
            plot.stroke(pm, &points, &line, 2.0);
            if let [(x, y)] = points[..] {
                fill_dot(pm, x, y, 2.4 * scale, live_rgb, 1.0, 1.0);
            }
        }
    }
    plot.rule(pm, plot.bottom, false);
    transport_strip(pm, inp, plot.x0, plot.x1, plot.top, plot.bottom, scale);
    plot.latest(pm, live_rgb);
    (plot.x0, plot.x1)
}
