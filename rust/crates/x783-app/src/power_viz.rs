//! Flyout visualisations and the helpers shared with the Overview graph.
//!
//! `styles` draws the five flyout styles, `overview` the graph of the Overview page. Both draw at
//! the exact size and DPI scale (`1.0..=2.5`) of their place, so nothing is stretched.

pub mod overview;
pub mod styles;
pub mod transport;

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use tiny_skia::{
    Color, FillRule, GradientStop, LineCap, LineJoin, LinearGradient, Paint, PathBuilder, Pixmap,
    Point, Rect, SpreadMode, Stroke, Transform,
};

use crate::appearance::{
    PORT_COUNT, ResolvedPalette, VizStyle, YAxisScaleMode, mix_rgb,
};
use crate::graphics::{ChartSample, UiHealth};

const MAX_WATTS: f32 = 300.0;

/// Human-friendly adaptive Y-axis ceiling ladder covering 0.5 W standby through 300 W full burn.
pub const ADAPTIVE_CEILING_STEPS: [f32; 13] = [
    1.0, 2.5, 5.0, 10.0, 20.0, 35.0, 50.0, 75.0, 100.0, 150.0, 200.0, 250.0, 300.0,
];

/// Below the charger's 0.1 W resolution: nothing is being delivered.
pub const IDLE_WATTS: f32 = 0.05;
/// Shared idle scale for every graph. A 1 W axis would dramatise an empty chart.
pub const IDLE_CEILING_W: f32 = 10.0;

/// Shared indigo tint for scheduled monitoring pauses (Stay Dark / Periodic sampling).
pub(crate) const PAUSED_BAND_RGB: (u8, u8, u8) = (129, 140, 248);

/// Authoritative neutral-slate visual tokens for historical missing-telemetry spans across
/// Overview (Line, Pixel, Bars), Flyout (Pixel Current, Oscilloscope, Minimal), Appearance
/// previews and the transport history strip.
///
/// Active delayed/stale warnings remain amber and active connection failures remain rose/red;
/// historical missing-telemetry regions stay neutral so they never dominate the graph or clash
/// with colour palettes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MissingTelemetryTokens {
    pub fill_rgb: (u8, u8, u8),
    pub fill_alpha: f32,
    pub ongoing_fill_alpha: f32,
    pub hatch_rgb: (u8, u8, u8),
    pub hatch_alpha: f32,
    pub dash_rgb: (u8, u8, u8),
    pub dash_alpha: f32,
    pub ongoing_dash_alpha: f32,
    pub strip_fill_rgb: (u8, u8, u8),
    pub strip_fill_alpha: f32,
    pub strip_hatch_rgb: (u8, u8, u8),
    pub strip_hatch_alpha: f32,
    pub pixel_rgb: (u8, u8, u8),
    pub pixel_base_alpha: f32,
    pub pixel_hatch_hi_alpha: f32,
    pub pixel_hatch_lo_alpha: f32,
}

pub(crate) fn missing_telemetry_tokens(dark: bool) -> MissingTelemetryTokens {
    if dark {
        MissingTelemetryTokens {
            fill_rgb: (88, 100, 116),
            fill_alpha: 0.13,
            ongoing_fill_alpha: 0.16,
            hatch_rgb: (138, 152, 170),
            hatch_alpha: 0.17,
            dash_rgb: (148, 163, 184),
            dash_alpha: 0.58,
            ongoing_dash_alpha: 0.66,
            strip_fill_rgb: (49, 57, 68),
            strip_fill_alpha: 0.45,
            strip_hatch_rgb: (129, 141, 156),
            strip_hatch_alpha: 0.34,
            pixel_rgb: (138, 152, 170),
            pixel_base_alpha: 0.60,
            pixel_hatch_hi_alpha: 0.24,
            pixel_hatch_lo_alpha: 0.10,
        }
    } else {
        MissingTelemetryTokens {
            fill_rgb: (110, 123, 138),
            fill_alpha: 0.11,
            ongoing_fill_alpha: 0.14,
            hatch_rgb: (100, 114, 130),
            hatch_alpha: 0.16,
            dash_rgb: (100, 116, 139),
            dash_alpha: 0.54,
            ongoing_dash_alpha: 0.62,
            strip_fill_rgb: (215, 222, 229),
            strip_fill_alpha: 0.55,
            strip_hatch_rgb: (110, 123, 138),
            strip_hatch_alpha: 0.38,
            pixel_rgb: (100, 114, 130),
            pixel_base_alpha: 0.56,
            pixel_hatch_hi_alpha: 0.22,
            pixel_hatch_lo_alpha: 0.09,
        }
    }
}

/// Format a watt scale label cleanly (`1 W`, `2.5 W`, `17.5 W`, `35 W`, `300 W`).
pub fn format_watt_scale(watts: f32) -> String {
    let w = watts.max(0.0);
    if (w - w.round()).abs() < 0.05 {
        format!("{:.0} W", w.round())
    } else {
        format!("{w:.1} W")
    }
}

/// Pure ceiling selector for a peak wattage (used when initializing or resetting scale).
pub fn choose_adaptive_ceiling_idx(peak_watts: f32) -> usize {
    if peak_watts <= IDLE_WATTS {
        return ADAPTIVE_CEILING_STEPS.iter().position(|&w| w == IDLE_CEILING_W).unwrap_or(3);
    }
    let target = peak_watts * 1.24;
    for (idx, &step) in ADAPTIVE_CEILING_STEPS.iter().enumerate() {
        if target <= step + 0.001 {
            return idx;
        }
    }
    ADAPTIVE_CEILING_STEPS.len() - 1
}

/// Hysteresis-stabilised adaptive Y-axis ceiling tracker so readings near a step boundary never
/// jitter between scales, while always stepping up immediately to prevent clipping.
#[derive(Debug, Clone)]
pub struct AdaptiveScaleTracker {
    step_idx: Option<usize>,
    displayed_max: f32,
    scope_key: (Option<usize>, YAxisScaleMode),
}

impl Default for AdaptiveScaleTracker {
    fn default() -> Self {
        Self {
            step_idx: None,
            displayed_max: MAX_WATTS,
            scope_key: (None, YAxisScaleMode::Auto),
        }
    }
}

impl AdaptiveScaleTracker {
    /// Update and return `(effective_ceiling_watts, snapped_target_watts, still_easing)`.
    pub fn update(
        &mut self,
        peak_watts: f32,
        inspected_port: Option<usize>,
        mode: YAxisScaleMode,
        reduced_motion: bool,
    ) -> (f32, f32, bool) {
        let key = (inspected_port, mode);
        let scope_changed = self.scope_key != key || self.step_idx.is_none();
        self.scope_key = key;

        if mode == YAxisScaleMode::Fixed300W {
            self.step_idx = Some(ADAPTIVE_CEILING_STEPS.len() - 1);
            self.displayed_max = MAX_WATTS;
            return (MAX_WATTS, MAX_WATTS, false);
        }

        let target_idx = if scope_changed {
            choose_adaptive_ceiling_idx(peak_watts)
        } else {
            let cur_idx = self.step_idx.unwrap_or(3);
            let cur_cap = ADAPTIVE_CEILING_STEPS[cur_idx];
            if peak_watts > cur_cap * 0.94 {
                // Step up immediately with headroom so curves never clip the top border
                choose_adaptive_ceiling_idx(peak_watts)
            } else if cur_idx > 0 {
                // Step down only with generous hysteresis margin (<= 72% of lower step)
                let prev_cap = ADAPTIVE_CEILING_STEPS[cur_idx - 1];
                if peak_watts <= 0.05 {
                    choose_adaptive_ceiling_idx(0.0)
                } else if peak_watts <= prev_cap * 0.72 {
                    choose_adaptive_ceiling_idx(peak_watts)
                } else {
                    cur_idx
                }
            } else {
                cur_idx
            }
        };

        self.step_idx = Some(target_idx);
        let target_max = ADAPTIVE_CEILING_STEPS[target_idx];

        if scope_changed || reduced_motion {
            self.displayed_max = target_max;
            (target_max, target_max, false)
        } else {
            let diff = target_max - self.displayed_max;
            if diff.abs() <= (target_max * 0.012).max(0.05) {
                self.displayed_max = target_max;
                (target_max, target_max, false)
            } else {
                self.displayed_max += diff * 0.28;
                (self.displayed_max, target_max, true)
            }
        }
    }

    pub fn reset(&mut self) {
        self.step_idx = None;
    }
}

#[derive(Debug, Clone)]
pub struct PowerVizInput<'a> {
    pub style: VizStyle,
    pub palette: &'a ResolvedPalette,
    pub health: UiHealth,
    pub current_ports: [f32; PORT_COUNT],
    pub samples: &'a [ChartSample],
    /// Left edge of the time axis in epoch seconds (`window_end - window_s`).
    pub window_start: f64,
    /// Right edge of the time axis in epoch seconds (`now` or latest demo timestamp).
    pub window_end: f64,
    /// Explicit planned Stay Dark intervals `(start_ts, end_ts)` in epoch seconds.
    pub planned_gaps: &'a [(f64, f64)],
    /// The reading just before the range, so that a gap does not lose its shading while it leaves the graph.
    pub before: Option<(f64, x783_core::history::Acquisition)>,
    /// Drawn below the historical styles; the two gauges have no time axis.
    pub transport: Option<&'a transport::TransportHistory>,
    pub inspected_port: Option<usize>,
    /// Y-axis scaling mode (`Auto` vs `Fixed300W`).
    pub y_scale_mode: YAxisScaleMode,
    /// Optional explicit Y-axis ceiling override (from `AdaptiveScaleTracker` for hysteresis/easing).
    pub y_max_override: Option<f32>,
    /// Cell size setting (`3..=7`, default `4`) for Pixel Current.
    pub pixel_pitch: u8,
    /// Actual logical viewport dimensions (`width`, `height`) and DPI scale factor (`1.0..=2.5`).
    pub logical_w: f32,
    pub logical_h: f32,
    pub scale: f32,
}

/// Map a measurement timestamp onto normalized `[0.0, 1.0]` X within `[window_start, window_end]`.
#[inline]
pub fn timestamp_to_norm_x(ts: f64, window_start: f64, window_end: f64) -> f32 {
    let span = (window_end - window_start).max(1.0);
    ((ts - window_start) / span).clamp(0.0, 1.0) as f32
}

/// Map a normalized pointer X `[0.0, 1.0]` onto an epoch timestamp within `[window_start, window_end]`.
#[inline]
pub fn norm_x_to_timestamp(nx: f32, window_start: f64, window_end: f64) -> f64 {
    let span = (window_end - window_start).max(1.0);
    window_start + (nx.clamp(0.0, 1.0) as f64) * span
}

/// Check whether `ts` falls inside any recorded planned Stay Dark interval.
#[inline]
pub fn is_in_planned_gap(ts: f64, planned_gaps: &[(f64, f64)]) -> bool {
    planned_gaps.iter().any(|&(g0, g1)| ts >= g0 && ts <= g1)
}

/// Split the samples into runs `(first, last)` in which each reading holds until the next.
pub fn contiguous_segments(samples: &[ChartSample]) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::new();
    for (i, s) in samples.iter().enumerate().filter(|(_, s)| !s.planned_gap) {
        match out.last_mut() {
            Some(run) if run.1 + 1 == i && samples[run.1].holds_until(s.timestamp) => run.1 = i,
            _ => out.push((i, i)),
        }
    }
    out
}

/// Resolve the nearest measured (non-gap) sample to `target_ts`, returning `None` when pointing
/// into empty history or the interior of an unplanned/planned gap.
pub fn find_sample_at_timestamp(
    samples: &[ChartSample],
    target_ts: f64,
    window_span: f64,
) -> Option<usize> {
    if samples.is_empty() {
        return None;
    }
    let pos = samples.partition_point(|s| s.timestamp < target_ts);
    let prev_i = pos.checked_sub(1);
    let next_i = (pos < samples.len()).then_some(pos);

    // Determine whether target_ts sits strictly inside a gap
    let inside_gap = match (prev_i, next_i) {
        (Some(a), Some(b)) => {
            samples[a].planned_gap
                || samples[b].planned_gap
                || !samples[a].holds_until(samples[b].timestamp)
        }
        _ => false,
    };

    let tolerance = |s: &ChartSample| {
        let limit = s.acquired.gap_limit_s();
        if inside_gap {
            (limit * 0.25).min((window_span * 0.025).max(1.0))
        } else {
            (limit * 0.60).max(window_span * 0.015).min(limit)
        }
    };

    [prev_i, next_i]
        .into_iter()
        .flatten()
        .filter(|&idx| !samples[idx].planned_gap)
        .filter(|&idx| (samples[idx].timestamp - target_ts).abs() <= tolerance(&samples[idx]))
        .min_by(|&a, &b| {
            (samples[a].timestamp - target_ts)
                .abs()
                .total_cmp(&(samples[b].timestamp - target_ts).abs())
        })
}

#[derive(Debug, Clone)]
pub struct PowerVizOutput {
    pub image: Image,
    pub y_max_label: String,
    pub y_max_watts: f32,
    pub peak_watts: f32,
    /// Both ends of the time axis in logical pixels; a gauge has none.
    pub axis: Option<(f32, f32)>,
}

#[inline]
fn pixmap_to_image(pm: Pixmap) -> Image {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(pm.width(), pm.height());
    buf.make_mut_bytes().copy_from_slice(pm.data());
    Image::from_rgba8_premultiplied(buf)
}

#[inline]
fn solid(rgb: (u8, u8, u8), alpha: f32) -> Paint<'static> {
    let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
    let mut p = Paint::default();
    p.set_color(Color::from_rgba8(rgb.0, rgb.1, rgb.2, a));
    p.anti_alias = true;
    p
}

#[inline]
fn health_override_rgb(health: UiHealth, default_rgb: (u8, u8, u8)) -> (u8, u8, u8) {
    match health {
        UiHealth::Live => default_rgb,
        UiHealth::Stale => (245, 158, 11),
        UiHealth::Paused => (129, 140, 248),
        UiHealth::Unavailable => (244, 63, 94),
        UiHealth::Connecting => (56, 189, 248),
        UiHealth::Disconnected => (120, 134, 150),
    }
}

/// Fast alpha-over premultiplied rectangle fill directly into `tiny-skia`'s RGBA8 buffer.
/// Gives <0.25 ms frame times for thousands of Bayer dithered pixels!
#[inline]
#[allow(clippy::too_many_arguments)]
fn blend_rect_px(
    data: &mut [u8],
    pw: i32,
    ph: i32,
    x0: f32,
    y0: f32,
    w: f32,
    h: f32,
    rgb: (u8, u8, u8),
    alpha: f32,
) {
    let a = alpha.clamp(0.0, 1.0);
    if a <= 0.004 || w <= 0.0 || h <= 0.0 {
        return;
    }
    let ix0 = (x0.floor() as i32).max(0);
    let iy0 = (y0.floor() as i32).max(0);
    let ix1 = ((x0 + w).ceil() as i32).min(pw);
    let iy1 = ((y0 + h).ceil() as i32).min(ph);
    if ix0 >= ix1 || iy0 >= iy1 {
        return;
    }

    let sa = (a * 255.0).round() as u32;
    let sr = ((rgb.0 as u32 * sa) + 127) / 255;
    let sg = ((rgb.1 as u32 * sa) + 127) / 255;
    let sb = ((rgb.2 as u32 * sa) + 127) / 255;
    let inv = 255 - sa;
    let stride = (pw as usize) * 4;

    for y in iy0..iy1 {
        let row = (y as usize) * stride;
        for x in ix0..ix1 {
            let idx = row + (x as usize) * 4;
            if sa == 255 {
                data[idx] = sr as u8;
                data[idx + 1] = sg as u8;
                data[idx + 2] = sb as u8;
                data[idx + 3] = 255;
            } else {
                data[idx] = (sr + ((data[idx] as u32 * inv + 127) / 255)).min(255) as u8;
                data[idx + 1] = (sg + ((data[idx + 1] as u32 * inv + 127) / 255)).min(255) as u8;
                data[idx + 2] = (sb + ((data[idx + 2] as u32 * inv + 127) / 255)).min(255) as u8;
                data[idx + 3] = (sa + ((data[idx + 3] as u32 * inv + 127) / 255)).min(255) as u8;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn stroke_line(
    pm: &mut Pixmap,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    rgb: (u8, u8, u8),
    width: f32,
    alpha: f32,
    scale: f32,
) {
    let mut pb = PathBuilder::new();
    pb.move_to(x0 * scale, y0 * scale);
    pb.line_to(x1 * scale, y1 * scale);
    if let Some(p) = pb.finish() {
        let st = Stroke {
            width: (width * scale).max(1.0),
            line_cap: LineCap::Butt,
            ..Stroke::default()
        };
        pm.stroke_path(&p, &solid(rgb, alpha), &st, Transform::identity(), None);
    }
}

fn fill_dot(
    pm: &mut Pixmap,
    cx: f32,
    cy: f32,
    r: f32,
    rgb: (u8, u8, u8),
    alpha: f32,
    scale: f32,
) {
    if let Some(c) = PathBuilder::from_circle(cx * scale, cy * scale, r * scale) {
        pm.fill_path(
            &c,
            &solid(rgb, alpha),
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
}

fn horizontal_spectrum_paint(
    palette: &ResolvedPalette,
    x0: f32,
    x1: f32,
    alpha: f32,
) -> Paint<'static> {
    let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
    let stops = palette.stops;
    let gs: Vec<GradientStop> = if stops.len() >= 2 {
        stops
            .iter()
            .enumerate()
            .map(|(i, &(r, g, b))| {
                GradientStop::new(
                    i as f32 / (stops.len() - 1) as f32,
                    Color::from_rgba8(r, g, b, a),
                )
            })
            .collect()
    } else {
        let c = palette.accent;
        vec![
            GradientStop::new(0.0, Color::from_rgba8(c.0, c.1, c.2, a)),
            GradientStop::new(1.0, Color::from_rgba8(c.0, c.1, c.2, a)),
        ]
    };
    Paint {
        anti_alias: true,
        shader: LinearGradient::new(
            Point::from_xy(x0, 0.0),
            Point::from_xy(x1.max(x0 + 1.0), 0.0),
            gs,
            SpreadMode::Pad,
            Transform::identity(),
        )
        .unwrap(),
        ..Default::default()
    }
}

fn sample_value(sample: &ChartSample, inspected_port: Option<usize>) -> f32 {
    if sample.planned_gap {
        return 0.0;
    }
    match inspected_port {
        Some(p) => sample.ports[p.min(PORT_COUNT - 1)],
        None => sample.total,
    }
}

fn current_power(ports: &[f32; PORT_COUNT], inspected_port: Option<usize>) -> f32 {
    match inspected_port {
        Some(p) => ports[p.min(PORT_COUNT - 1)],
        None => ports.iter().sum(),
    }
}

/// Detect the most recent significant wattage jump (`>= 5 W` delta) between contiguous
/// measured samples in `samples`, returning `(sample_index, timestamp, summary)`.
pub fn detect_latest_power_event(samples: &[ChartSample]) -> Option<(usize, f64, String)> {
    const NAMES: [&str; PORT_COUNT] = ["C1", "C2", "C3", "C4", "C5", "C6", "A", "DC"];
    if samples.len() < 2 {
        return None;
    }
    for i in (1..samples.len()).rev() {
        let prev = &samples[i - 1];
        let curr = &samples[i];
        if prev.planned_gap || curr.planned_gap || !prev.holds_until(curr.timestamp) {
            continue;
        }
        let mut deltas: Vec<(usize, f32)> = Vec::new();
        for p in 0..PORT_COUNT {
            let d = curr.ports[p] - prev.ports[p];
            if d.abs() >= 5.0 {
                deltas.push((p, d));
            }
        }
        if !deltas.is_empty() {
            deltas.sort_by(|a, b| b.1.abs().total_cmp(&a.1.abs()));
            let parts: Vec<String> = deltas
                .iter()
                .take(2)
                .map(|&(p, d)| {
                    if d > 0.0 {
                        format!("{} +{:.0} W", NAMES[p], d)
                    } else {
                        format!("{} −{:.0} W", NAMES[p], d.abs())
                    }
                })
                .collect();
            return Some((i, curr.timestamp, parts.join(", ")));
        }
    }
    None
}

fn resolve_history_y_max(inp: &PowerVizInput<'_>, peak: f32) -> (f32, String) {
    let raw_max = match inp.y_scale_mode {
        YAxisScaleMode::Fixed300W => MAX_WATTS,
        YAxisScaleMode::Auto => inp
            .y_max_override
            .filter(|v| v.is_finite() && *v >= 0.5)
            .unwrap_or_else(|| ADAPTIVE_CEILING_STEPS[choose_adaptive_ceiling_idx(peak)]),
    };
    let label = match inp.y_scale_mode {
        YAxisScaleMode::Fixed300W => "300 W".into(),
        YAxisScaleMode::Auto => {
            let snapped = ADAPTIVE_CEILING_STEPS[choose_adaptive_ceiling_idx(peak)];
            let disp = if (raw_max - snapped).abs() < 0.25 {
                snapped
            } else {
                raw_max
            };
            format_watt_scale(disp)
        }
    };
    (raw_max.max(0.5), label)
}

/// Render the active Live Power Delivery visualisation at exact viewport dimensions & DPI.
pub fn render_power_viz(inp: &PowerVizInput<'_>) -> PowerVizOutput {
    let scale = inp.scale.clamp(1.0, 2.5);
    let w = inp.logical_w.clamp(120.0, 2600.0);
    let h = inp.logical_h.clamp(64.0, 1400.0);
    let pw = (w * scale).round().max(120.0) as u32;
    let ph = (h * scale).round().max(64.0) as u32;
    let mut pm = Pixmap::new(pw, ph).unwrap();

    let live_base = inp.palette.live_ink(inp.inspected_port);
    let live_rgb = health_override_rgb(inp.health, live_base);
    let no_live = matches!(
        inp.health,
        UiHealth::Paused | UiHealth::Unavailable | UiHealth::Connecting | UiHealth::Disconnected
    );
    let power = if no_live {
        0.0
    } else {
        current_power(&inp.current_ports, inp.inspected_port)
    };
    let peak = inp
        .samples
        .iter()
        .map(|s| sample_value(s, inp.inspected_port))
        .fold(power, f32::max);

    let (y_max_watts, y_max_label) = if inp.style.supports_history_scrub() {
        resolve_history_y_max(inp, peak)
    } else {
        (MAX_WATTS, "300 W".into())
    };
    let history = match inp.style {
        VizStyle::Precision => {
            styles::precision(&mut pm, inp, w, h, scale, power, peak);
            None
        }
        VizStyle::Radial => {
            styles::radial(&mut pm, inp, w, h, scale, power, peak);
            None
        }
        VizStyle::PixelCurrent => Some(styles::pixel_current(&mut pm, inp, w, h, scale, y_max_watts, live_rgb)),
        VizStyle::Oscilloscope => Some(styles::oscilloscope(&mut pm, inp, w, h, scale, y_max_watts, live_rgb)),
        VizStyle::Minimal => Some(styles::minimal(&mut pm, inp, w, h, scale, y_max_watts, live_rgb)),
    };
    let axis = history.map(|(x0, x1)| (x0 / scale, x1 / scale));
    PowerVizOutput { image: pixmap_to_image(pm), y_max_label, y_max_watts, peak_watts: peak, axis }
}

// ========================================================================= PORT SPARKLINES & SWATCHES

/// Render a compact mini-sparkline for one port (used by `Oscilloscope` and `Minimal` port banks)
/// positioned strictly by actual timestamps and breaking cleanly across gaps.
#[allow(clippy::too_many_arguments)]
pub fn render_port_sparkline(
    samples: &[ChartSample],
    window_start: f64,
    window_end: f64,
    port_idx: usize,
    stroke_rgb: (u8, u8, u8),
    idle_rgb: (u8, u8, u8),
    width: u32,
    height: u32,
) -> Image {
    let w = width.max(40);
    let h = height.max(16);
    let mut pm = Pixmap::new(w, h).unwrap();
    let wf = w as f32;
    let hf = h as f32;
    let pidx = port_idx.min(PORT_COUNT - 1);

    let max_v = samples
        .iter()
        .filter(|s| !s.planned_gap)
        .map(|s| s.ports[pidx])
        .fold(0.0f32, f32::max);
    let active = max_v > 0.05;
    let col = if active { stroke_rgb } else { idle_rgb };

    let segments = contiguous_segments(samples);
    let x_for = |i: usize| {
        2.0 + timestamp_to_norm_x(samples[i].timestamp, window_start, window_end) * (wf - 4.0)
    };
    let denom = ADAPTIVE_CEILING_STEPS[choose_adaptive_ceiling_idx(max_v)];
    let y_for = |val: f32| (hf - 3.0) - (val / denom).clamp(0.0, 1.0) * (hf - 6.0);

    let mut pb = PathBuilder::new();
    let mut drew_any = false;
    if !segments.is_empty() {
        for &(s0, s1) in &segments {
            if s1 > s0 {
                drew_any = true;
                let mut area = PathBuilder::new();
                area.move_to(x_for(s0), hf - 2.0);
                for (k, s) in samples.iter().enumerate().take(s1 + 1).skip(s0) {
                    let x = x_for(k);
                    let y = y_for(s.ports[pidx]);
                    if k == s0 {
                        pb.move_to(x, y);
                    } else {
                        pb.line_to(x, y);
                    }
                    area.line_to(x, y);
                }
                area.line_to(x_for(s1), hf - 2.0);
                area.close();

                if active
                    && let Some(ap) = area.finish()
                    && let Some(shader) = LinearGradient::new(
                        Point::from_xy(0.0, 2.0),
                        Point::from_xy(0.0, hf - 2.0),
                        vec![
                            GradientStop::new(0.0, Color::from_rgba8(col.0, col.1, col.2, 54)),
                            GradientStop::new(1.0, Color::from_rgba8(col.0, col.1, col.2, 4)),
                        ],
                        SpreadMode::Pad,
                        Transform::identity(),
                    )
                {
                    let paint = Paint {
                        anti_alias: true,
                        shader,
                        ..Default::default()
                    };
                    pm.fill_path(&ap, &paint, FillRule::Winding, Transform::identity(), None);
                }
            } else if active {
                fill_dot(&mut pm, x_for(s0), y_for(samples[s0].ports[pidx]), 1.6, col, 0.95, 1.0);
            }
        }
    } else {
        drew_any = true;
        pb.move_to(2.0, hf - 3.0);
        pb.line_to(wf - 2.0, hf - 3.0);
    }

    if drew_any && let Some(path) = pb.finish() {
        let st = Stroke {
            width: if active { 1.85 } else { 1.25 },
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Stroke::default()
        };
        pm.stroke_path(
            &path,
            &solid(col, if active { 0.96 } else { 0.65 }),
            &st,
            Transform::identity(),
            None,
        );
    }

    pixmap_to_image(pm)
}

/// Render a smooth gradient swatch bar for Appearance Studio's Theme buttons.
pub fn render_theme_swatch(stops: &[(u8, u8, u8)], width: u32, height: u32) -> Image {
    let w = width.max(16);
    let h = height.max(8);
    let mut pm = Pixmap::new(w, h).unwrap();
    let wf = w as f32;
    let hf = h as f32;
    let gs: Vec<GradientStop> = if stops.len() >= 2 {
        stops
            .iter()
            .enumerate()
            .map(|(i, &(r, g, b))| {
                GradientStop::new(
                    i as f32 / (stops.len() - 1) as f32,
                    Color::from_rgba8(r, g, b, 255),
                )
            })
            .collect()
    } else {
        let c = stops.first().copied().unwrap_or((92, 230, 177));
        vec![
            GradientStop::new(0.0, Color::from_rgba8(c.0, c.1, c.2, 255)),
            GradientStop::new(1.0, Color::from_rgba8(c.0, c.1, c.2, 255)),
        ]
    };
    let paint = Paint {
        anti_alias: true,
        shader: LinearGradient::new(
            Point::from_xy(0.0, 0.0),
            Point::from_xy(wf, hf * 0.25),
            gs,
            SpreadMode::Pad,
            Transform::identity(),
        )
        .unwrap(),
        ..Default::default()
    };
    if let Some(rect) = Rect::from_xywh(0.0, 0.0, wf, hf) {
        pm.fill_rect(rect, &paint, Transform::identity(), None);
    }
    pixmap_to_image(pm)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adaptive_ceiling_ladder_covers_low_and_high_loads_with_hysteresis() {
        let mut tr = AdaptiveScaleTracker::default();
        // Low realistic loads get rich vertical occupancy
        let (c05, _, _) = tr.update(0.5, None, YAxisScaleMode::Auto, true);
        assert_eq!(c05, 1.0);
        tr.reset();
        let (c15, _, _) = tr.update(1.5, None, YAxisScaleMode::Auto, true);
        assert_eq!(c15, 2.5);
        tr.reset();
        let (c22, _, _) = tr.update(22.0, None, YAxisScaleMode::Auto, true);
        assert_eq!(c22, 35.0);
        // Hysteresis: slight drop to 18 W stays on 35 W instead of oscillating to 20 W
        let (c18_hold, _, _) = tr.update(18.0, None, YAxisScaleMode::Auto, true);
        assert_eq!(c18_hold, 35.0);
        // Substantial drop to 12 W (< 20 * 0.72 = 14.4 W) steps cleanly down to 20 W
        let (c12_down, _, _) = tr.update(12.0, None, YAxisScaleMode::Auto, true);
        assert_eq!(c12_down, 20.0);
        // Spike up to 80 W steps up immediately to 100 W
        let (c80, _, _) = tr.update(80.0, None, YAxisScaleMode::Auto, true);
        assert_eq!(c80, 100.0);
        let (c150, _, _) = tr.update(150.0, None, YAxisScaleMode::Auto, true);
        assert_eq!(c150, 200.0);
        let (c270, _, _) = tr.update(270.0, None, YAxisScaleMode::Auto, true);
        assert_eq!(c270, 300.0);
        // Fixed 300 W always returns 300 W
        let (fixed, _, _) = tr.update(1.5, None, YAxisScaleMode::Fixed300W, true);
        assert_eq!(fixed, 300.0);
    }
}
