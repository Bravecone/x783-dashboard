//! High-speed anti-aliased `tiny-skia` 2D graphics for Concept D (`x783-app`).
//!
//! Uses `Image::from_rgba8_premultiplied` directly from `tiny-skia`'s premultiplied RGBA8 `Pixmap`,
//! eliminating per-pixel un-premultiplication overhead for sub-millisecond UI updates.

use slint::{Image, Rgb8Pixel, Rgba8Pixel, SharedPixelBuffer};
use tiny_skia::{
    Color, FillRule, GradientStop, LineCap, LineJoin, LinearGradient, Paint, PathBuilder, Pixmap,
    Point, RadialGradient, Rect, SpreadMode, Stroke, StrokeDash, Transform,
};
use x783_core::history::Acquisition;

pub const PORT_COUNT: usize = 8;

/// Consistent per-port accent colors shared across allocation bar, legend, USB sockets, and charts.
pub const PORT_ACCENTS: [(u8, u8, u8); PORT_COUNT] = [
    (16, 217, 142), // C1 Emerald
    (56, 189, 248), // C2 Sky Cyan
    (167, 139, 250), // C3 Violet
    (251, 191, 36), // C4 Amber Gold
    (244, 114, 182), // C5 Rose Pink
    (45, 212, 191), // C6 Teal
    (251, 146, 60), // USB-A Orange
    (148, 163, 184), // DC Slate
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiHealth {
    Live = 0,
    Stale = 1,
    Paused = 2,
    Unavailable = 3,
    Connecting = 4,
    Disconnected = 5,
}

#[derive(Debug, Clone)]
pub struct ChartRenderOutput {
    pub image: Image,
    pub hover_label: String,
    pub y_top_label: String,
    pub y_mid_label: String,
    pub has_samples: bool,
}

#[derive(Debug, Clone)]
pub struct ChartSample {
    pub timestamp: f64,
    pub total: f32,
    pub ports: [f32; PORT_COUNT],
    pub planned_gap: bool,
    /// How this reading was acquired, whatever is connected now.
    pub acquired: Acquisition,
    /// Start of the suspension that ends its validity early, or infinity.
    pub paused_from: f64,
    pub age_label: String,
}

impl ChartSample {
    /// Whether this reading still holds at `ts`. Beyond that, nothing is known about the time between.
    pub fn holds_until(&self, ts: f64) -> bool {
        ts - self.timestamp <= self.acquired.gap_limit_s() && ts <= self.paused_from
    }
}

#[inline]
fn pixmap_to_image(pm: Pixmap) -> Image {
    let w = pm.width();
    let h = pm.height();
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
    buf.make_mut_bytes().copy_from_slice(pm.data());
    Image::from_rgba8_premultiplied(buf)
}

#[inline]
fn solid(r: u8, g: u8, b: u8, a: u8) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(Color::from_rgba8(r, g, b, a));
    p.anti_alias = true;
    p
}

fn fill_rounded_rect(pm: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, paint: &Paint) {
    if w <= 0.5 || h <= 0.5 {
        return;
    }
    let r = r.min(w * 0.5).min(h * 0.5);
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    if let Some(path) = pb.finish() {
        pm.fill_path(&path, paint, FillRule::Winding, Transform::identity(), None);
    }
}

#[allow(clippy::too_many_arguments)]
fn stroke_rounded_rect(
    pm: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
    paint: &Paint,
    width: f32,
) {
    if w <= 1.0 || h <= 1.0 {
        return;
    }
    let r = r.min(w * 0.5).min(h * 0.5);
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    if let Some(path) = pb.finish() {
        let stroke = Stroke {
            width,
            ..Stroke::default()
        };
        pm.stroke_path(&path, paint, &stroke, Transform::identity(), None);
    }
}

fn lerp_u8(a: u8, b: u8, t: f32) -> u8 {
    let t = t.clamp(0.0, 1.0);
    (a as f32 + (b as f32 - a as f32) * t)
        .round()
        .clamp(0.0, 255.0) as u8
}

fn gauge_gradient_color(t: f32, dark: bool) -> (u8, u8, u8) {
    let t = t.clamp(0.0, 1.0);
    let stops: [(f32, (u8, u8, u8)); 4] = if dark {
        [
            (0.00, (16, 217, 142)),
            (0.42, (56, 189, 248)),
            (0.76, (218, 210, 118)),
            (1.00, (245, 158, 11)),
        ]
    } else {
        [
            (0.00, (5, 150, 105)),
            (0.45, (2, 132, 199)),
            (0.78, (202, 138, 4)),
            (1.00, (217, 119, 6)),
        ]
    };
    for w in stops.windows(2) {
        let (t0, c0) = w[0];
        let (t1, c1) = w[1];
        if t <= t1 {
            let local = ((t - t0) / (t1 - t0).max(0.001)).clamp(0.0, 1.0);
            return (
                lerp_u8(c0.0, c1.0, local),
                lerp_u8(c0.1, c1.1, local),
                lerp_u8(c0.2, c1.2, local),
            );
        }
    }
    stops[3].1
}

fn arc_point(cx: f32, cy: f32, radius: f32, deg: f32) -> (f32, f32) {
    let rad = deg.to_radians();
    (cx + radius * rad.cos(), cy + radius * rad.sin())
}

fn build_arc_path(cx: f32, cy: f32, radius: f32, start_deg: f32, end_deg: f32, steps: usize) -> Option<tiny_skia::Path> {
    if steps == 0 || (end_deg - start_deg).abs() < 0.05 {
        return None;
    }
    let mut pb = PathBuilder::new();
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let deg = start_deg + (end_deg - start_deg) * t;
        let (x, y) = arc_point(cx, cy, radius, deg);
        if i == 0 {
            pb.move_to(x, y);
        } else {
            pb.line_to(x, y);
        }
    }
    pb.finish()
}

/// Render 260° open-bottom radial power gauge with 4-state telemetry visual treatment.
pub fn render_radial_gauge(total_watts: f32, health: UiHealth, size: u32, dark: bool) -> Image {
    let sz = size.max(120);
    let mut pm = Pixmap::new(sz, sz).unwrap();
    let s = sz as f32;
    let cx = s * 0.5;
    let cy = s * 0.51;
    let radius = s * 0.385;
    let stroke_w = s * 0.068;

    let ratio = match health {
        UiHealth::Live | UiHealth::Stale => (total_watts / 300.0).clamp(0.0, 1.0),
        UiHealth::Paused | UiHealth::Unavailable | UiHealth::Connecting | UiHealth::Disconnected => 0.0,
    };

    let start_deg = 140.0f32;
    let sweep_deg = 260.0f32;

    // 1. Interior recessed dial well
    let well_r = radius - stroke_w * 0.62;
    let glow_rgb = match health {
        UiHealth::Live => (16u8, 185u8, 129u8),
        UiHealth::Stale => (245, 158, 11),
        UiHealth::Paused => (99, 102, 241),
        UiHealth::Unavailable => (244, 63, 94),
        UiHealth::Connecting => (56, 189, 248),
        UiHealth::Disconnected => (100, 116, 139),
    };
    let well_outer = if dark {
        Color::from_rgba8(14, 19, 28, 210)
    } else {
        Color::from_rgba8(241, 245, 250, 220)
    };
    let well_inner = if dark {
        Color::from_rgba8(
            glow_rgb.0 / 5 + 14,
            glow_rgb.1 / 5 + 19,
            glow_rgb.2 / 5 + 26,
            235,
        )
    } else {
        Color::from_rgba8(255, 255, 255, 240)
    };
    if let Some(circle) = PathBuilder::from_circle(cx, cy, well_r) {
        let gp = Paint {
            anti_alias: true,
            shader: RadialGradient::new(
                Point::from_xy(cx, cy - well_r * 0.15),
                0.0,
                Point::from_xy(cx, cy),
                well_r,
                vec![
                    GradientStop::new(0.0, well_inner),
                    GradientStop::new(1.0, well_outer),
                ],
                SpreadMode::Pad,
                Transform::identity(),
            )
            .unwrap(),
            ..Default::default()
        };
        pm.fill_path(&circle, &gp, FillRule::Winding, Transform::identity(), None);
    }

    // 2. Outer radial ticks
    let tick_in = radius + stroke_w * 0.62;
    let tick_out_maj = tick_in + s * 0.036;
    let tick_out_min = tick_in + s * 0.022;
    let tick_col = match health {
        UiHealth::Unavailable => solid(244, 63, 94, 95),
        UiHealth::Stale => solid(245, 158, 11, 120),
        UiHealth::Paused => solid(129, 140, 248, 95),
        UiHealth::Connecting => solid(56, 189, 248, 115),
        UiHealth::Live | UiHealth::Disconnected => {
            if dark {
                solid(148, 163, 184, 88)
            } else {
                solid(100, 116, 139, 105)
            }
        }
    };
    for i in 0..=16 {
        let deg = start_deg + (i as f32 / 16.0) * sweep_deg;
        let is_maj = i % 4 == 0;
        let (x0, y0) = arc_point(cx, cy, tick_in, deg);
        let (x1, y1) = arc_point(cx, cy, if is_maj { tick_out_maj } else { tick_out_min }, deg);
        let mut pb = PathBuilder::new();
        pb.move_to(x0, y0);
        pb.line_to(x1, y1);
        if let Some(p) = pb.finish() {
            let st = Stroke {
                width: if is_maj { s * 0.009 } else { s * 0.0055 },
                line_cap: LineCap::Round,
                ..Stroke::default()
            };
            pm.stroke_path(&p, &tick_col, &st, Transform::identity(), None);
        }
    }

    // 3. Background arc track
    let track_col = if dark {
        solid(34, 43, 58, 255)
    } else {
        solid(214, 223, 234, 255)
    };
    if let Some(track_p) = build_arc_path(cx, cy, radius, start_deg, start_deg + sweep_deg, 64) {
        let st = Stroke {
            width: stroke_w,
            line_cap: LineCap::Round,
            ..Stroke::default()
        };
        pm.stroke_path(&track_p, &track_col, &st, Transform::identity(), None);
    }

    // 4. Active / State-specific arc
    match health {
        UiHealth::Live if ratio > 0.003 => {
            let segs = 40usize;
            let active_sweep = sweep_deg * ratio;
            for i in 0..segs {
                let t0 = i as f32 / segs as f32;
                let t1 = (i + 1) as f32 / segs as f32;
                let a0 = start_deg + t0 * active_sweep;
                let a1 = start_deg + t1 * active_sweep + 0.6;
                let (r, g, b) = gauge_gradient_color((t0 + t1) * 0.5 * ratio, dark);
                if let Some(seg_p) = build_arc_path(cx, cy, radius, a0, a1, 3) {
                    let st = Stroke {
                        width: stroke_w,
                        line_cap: if i == 0 || i + 1 == segs {
                            LineCap::Round
                        } else {
                            LineCap::Butt
                        },
                        ..Stroke::default()
                    };
                    pm.stroke_path(&seg_p, &solid(r, g, b, 255), &st, Transform::identity(), None);
                }
            }
            let (ex, ey) = arc_point(cx, cy, radius, start_deg + active_sweep);
            if let Some(dot) = PathBuilder::from_circle(ex, ey, stroke_w * 0.42) {
                pm.fill_path(&dot, &solid(255, 255, 255, 230), FillRule::Winding, Transform::identity(), None);
            }
        }
        UiHealth::Stale => {
            if ratio > 0.003
                && let Some(p) = build_arc_path(cx, cy, radius, start_deg, start_deg + sweep_deg * ratio, 48)
            {
                let st = Stroke {
                    width: stroke_w,
                    line_cap: LineCap::Round,
                    ..Stroke::default()
                };
                pm.stroke_path(&p, &solid(245, 158, 11, 220), &st, Transform::identity(), None);
            }
            if let Some(ring) = build_arc_path(cx, cy, radius + stroke_w * 0.95, start_deg, start_deg + sweep_deg, 56) {
                let st = Stroke {
                    width: s * 0.008,
                    dash: StrokeDash::new(vec![s * 0.03, s * 0.025], 0.0),
                    ..Stroke::default()
                };
                pm.stroke_path(&ring, &solid(245, 158, 11, 165), &st, Transform::identity(), None);
            }
        }
        UiHealth::Paused => {
            if let Some(top_arc) = build_arc_path(cx, cy, radius, 230.0, 310.0, 28) {
                let st = Stroke {
                    width: stroke_w * 0.72,
                    line_cap: LineCap::Round,
                    ..Stroke::default()
                };
                pm.stroke_path(&top_arc, &solid(129, 140, 248, 175), &st, Transform::identity(), None);
            }
        }
        UiHealth::Connecting => {
            if let Some(conn_arc) = build_arc_path(cx, cy, radius, 215.0, 325.0, 32) {
                let st = Stroke {
                    width: stroke_w * 0.75,
                    line_cap: LineCap::Round,
                    ..Stroke::default()
                };
                pm.stroke_path(&conn_arc, &solid(56, 189, 248, 195), &st, Transform::identity(), None);
            }
        }
        UiHealth::Unavailable | UiHealth::Disconnected | UiHealth::Live => {}
    }

    pixmap_to_image(pm)
}

/// Render segmented proportional 300 W power allocation bar.
pub fn render_capacity_bar(
    port_watts: &[f32; PORT_COUNT],
    health: UiHealth,
    width: u32,
    height: u32,
    dark: bool,
) -> Image {
    let w = width.max(40);
    let h = height.max(8);
    let mut pm = Pixmap::new(w, h).unwrap();
    let wf = w as f32;
    let hf = h as f32;
    let r = hf * 0.5;

    let track = if dark {
        solid(36, 41, 50, 255)
    } else {
        solid(223, 229, 237, 255)
    };
    fill_rounded_rect(&mut pm, 0.0, 0.0, wf, hf, r, &track);

    let total: f32 = port_watts.iter().sum();
    if total <= 0.1
        || matches!(
            health,
            UiHealth::Paused | UiHealth::Unavailable | UiHealth::Connecting | UiHealth::Disconnected
        )
    {
        if health == UiHealth::Paused {
            let tint = solid(99, 102, 241, if dark { 70 } else { 55 });
            fill_rounded_rect(&mut pm, 1.0, 1.0, (wf - 2.0).max(2.0), (hf - 2.0).max(2.0), r, &tint);
        } else if health == UiHealth::Connecting {
            let tint = solid(56, 189, 248, if dark { 64 } else { 52 });
            fill_rounded_rect(&mut pm, 1.0, 1.0, (wf - 2.0).max(2.0), (hf - 2.0).max(2.0), r, &tint);
        }
        return pixmap_to_image(pm);
    }

    let is_stale = health == UiHealth::Stale;
    let mut x = 1.0f32;
    let usable = (wf - 2.0).max(1.0);
    let gap = 2.0f32;
    for (idx, &watts) in port_watts.iter().enumerate() {
        if watts <= 0.2 {
            continue;
        }
        let seg_w = ((watts / 300.0) * usable).max(4.0).min(wf - x - 1.0);
        if seg_w <= 1.0 {
            break;
        }
        let (cr, cg, cb) = PORT_ACCENTS[idx];
        let paint = if is_stale {
            let rs = ((cr as f32 * 0.55) + (245.0 * 0.45)) as u8;
            let gs = ((cg as f32 * 0.55) + (158.0 * 0.45)) as u8;
            let bs = ((cb as f32 * 0.45) + (11.0 * 0.55)) as u8;
            solid(rs, gs, bs, 185)
        } else {
            solid(cr, cg, cb, 240)
        };
        fill_rounded_rect(&mut pm, x, 1.0, seg_w, (hf - 2.0).max(2.0), (hf - 2.0) * 0.45, &paint);
        x += seg_w + gap;
        if x >= wf - 2.0 {
            break;
        }
    }

    pixmap_to_image(pm)
}

/// Choose a clean, human-readable Y-axis ceiling (50, 100, 150, 200, 250, or 300 W).
fn nice_watt_ceiling(max_val: f32) -> f32 {
    let target = (max_val * 1.18).max(30.0);
    for &step in &[50.0f32, 100.0, 150.0, 200.0, 250.0, 300.0] {
        if target <= step {
            return step;
        }
    }
    300.0
}

/// Interactive dual-series power history chart with clean rounded Y-axis scaling,
/// timestamp-accurate X positioning, gap breaks, hover crosshair on both series,
/// Stay Dark bands, and Stale tail.
#[allow(clippy::too_many_arguments)]
pub fn render_interactive_chart(
    samples: &[ChartSample],
    window_start: f64,
    window_end: f64,
    health: UiHealth,
    selected_port: usize,
    selected_port_code: &str,
    hover_x: Option<f32>,
    width: u32,
    height: u32,
    dark: bool,
) -> ChartRenderOutput {
    let w = width.max(120);
    let h = height.max(60);
    let mut pm = Pixmap::new(w, h).unwrap();
    let wf = w as f32;
    let hf = h as f32;

    let pad_l = 6.0f32;
    let pad_r = 8.0f32;
    let pad_t = 10.0f32;
    let pad_b = 10.0f32;
    let plot_w = (wf - pad_l - pad_r).max(10.0);
    let plot_h = (hf - pad_t - pad_b).max(10.0);

    // Subtle horizontal grid aligned cleanly to top (y_max), mid (y_max/2), and 0 W baseline
    let grid_paint = if dark {
        solid(255, 255, 255, 20)
    } else {
        solid(15, 23, 42, 22)
    };
    let grid_dash = Stroke {
        width: 1.0,
        dash: StrokeDash::new(vec![4.0, 4.0], 0.0),
        ..Stroke::default()
    };
    let grid_solid = Stroke {
        width: 1.0,
        ..Stroke::default()
    };
    for (idx, frac) in [0.0f32, 0.5, 1.0].iter().enumerate() {
        let gy = pad_t + plot_h * frac;
        let mut pb = PathBuilder::new();
        pb.move_to(pad_l, gy);
        pb.line_to(pad_l + plot_w, gy);
        if let Some(p) = pb.finish() {
            let st = if idx == 2 { &grid_solid } else { &grid_dash };
            pm.stroke_path(&p, &grid_paint, st, Transform::identity(), None);
        }
    }

    if samples.is_empty() {
        return ChartRenderOutput {
            image: pixmap_to_image(pm),
            hover_label: String::new(),
            y_top_label: "100 W".into(),
            y_mid_label: "50 W".into(),
            has_samples: false,
        };
    }

    let span = (window_end - window_start).max(1.0);
    let max_val = samples
        .iter()
        .filter(|s| !s.planned_gap)
        .map(|s| s.total)
        .fold(0.0f32, f32::max);
    let y_max = nice_watt_ceiling(max_val);
    let y_top_label = format!("{:.0} W", y_max);
    let y_mid_label = format!("{:.0} W", y_max * 0.5);
    let n = samples.len();
    let x_for_ts = |ts: f64| {
        let u = ((ts - window_start) / span).clamp(0.0, 1.0) as f32;
        pad_l + u * plot_w
    };
    let x_for = |i: usize| x_for_ts(samples[i].timestamp);
    let y_for = |val: f32| pad_t + plot_h - (val / y_max).clamp(0.0, 1.0) * plot_h;

    // Indigo Stay Dark planned-gap bands
    let gap_paint = if dark {
        solid(99, 102, 241, 36)
    } else {
        solid(79, 70, 229, 28)
    };
    let gap_top = if dark {
        solid(129, 140, 248, 175)
    } else {
        solid(79, 70, 229, 155)
    };
    let mut in_gap = false;
    let mut gap_start = 0usize;
    for (i, s) in samples.iter().enumerate() {
        if s.planned_gap && !in_gap {
            in_gap = true;
            gap_start = i;
        } else if (!s.planned_gap || i + 1 == n) && in_gap {
            let end_i = if s.planned_gap { i } else { i.saturating_sub(1) };
            let x0 = x_for(gap_start);
            let x1 = x_for(end_i).max(x0 + 3.0);
            if let Some(rect) = Rect::from_xywh(x0, pad_t, x1 - x0, plot_h) {
                pm.fill_rect(rect, &gap_paint, Transform::identity(), None);
            }
            if let Some(bar) = Rect::from_xywh(x0, pad_t, x1 - x0, 2.5) {
                pm.fill_rect(bar, &gap_top, Transform::identity(), None);
            }
            in_gap = false;
        }
    }

    let line_rgb = match health {
        UiHealth::Stale => (245u8, 158u8, 11u8),
        UiHealth::Unavailable => (244, 63, 94),
        UiHealth::Paused => (129, 140, 248),
        UiHealth::Disconnected => (148, 163, 184),
        UiHealth::Live | UiHealth::Connecting => {
            if dark {
                (76, 194, 255)
            } else {
                (0, 103, 192)
            }
        }
    };

    // Split contiguous non-gap segments in which each reading holds until the next
    let mut segments: Vec<(usize, usize)> = Vec::new();
    let mut seg_start: Option<usize> = None;
    for i in 0..n {
        if samples[i].planned_gap {
            if let Some(s0) = seg_start.take() {
                segments.push((s0, i - 1));
            }
            continue;
        }
        if let Some(s0) = seg_start {
            if i > s0 && !samples[i - 1].holds_until(samples[i].timestamp) {
                segments.push((s0, i - 1));
                seg_start = Some(i);
            }
        } else {
            seg_start = Some(i);
        }
    }
    if let Some(s0) = seg_start {
        segments.push((s0, n - 1));
    }

    // Total series segments
    let mut last_pt: Option<(f32, f32)> = None;
    for &(s0, s1) in &segments {
        if s1 > s0 {
            let mut area = PathBuilder::new();
            area.move_to(x_for(s0), pad_t + plot_h);
            for (k, samp) in samples.iter().enumerate().take(s1 + 1).skip(s0) {
                area.line_to(x_for(k), y_for(samp.total));
            }
            area.line_to(x_for(s1), pad_t + plot_h);
            area.close();
            if let Some(ap) = area.finish() {
                let fp = Paint {
                    anti_alias: true,
                    shader: LinearGradient::new(
                        Point::from_xy(0.0, pad_t),
                        Point::from_xy(0.0, pad_t + plot_h),
                        vec![
                            GradientStop::new(
                                0.0,
                                Color::from_rgba8(line_rgb.0, line_rgb.1, line_rgb.2, 64),
                            ),
                            GradientStop::new(
                                1.0,
                                Color::from_rgba8(line_rgb.0, line_rgb.1, line_rgb.2, 4),
                            ),
                        ],
                        SpreadMode::Pad,
                        Transform::identity(),
                    )
                    .unwrap(),
                    ..Default::default()
                };
                pm.fill_path(&ap, &fp, FillRule::Winding, Transform::identity(), None);
            }

            let mut line = PathBuilder::new();
            line.move_to(x_for(s0), y_for(samples[s0].total));
            for (k, samp) in samples.iter().enumerate().take(s1 + 1).skip(s0 + 1) {
                line.line_to(x_for(k), y_for(samp.total));
            }
            if let Some(lp) = line.finish() {
                let stroke = Stroke {
                    width: 3.0,
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    dash: if health == UiHealth::Stale {
                        StrokeDash::new(vec![10.0, 6.0], 0.0)
                    } else {
                        None
                    },
                    ..Stroke::default()
                };
                pm.stroke_path(
                    &lp,
                    &solid(line_rgb.0, line_rgb.1, line_rgb.2, 255),
                    &stroke,
                    Transform::identity(),
                    None,
                );
            }
        } else if let Some(dot) = PathBuilder::from_circle(x_for(s0), y_for(samples[s0].total), 2.8) {
            pm.fill_path(
                &dot,
                &solid(line_rgb.0, line_rgb.1, line_rgb.2, 255),
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
        last_pt = Some((x_for(s1), y_for(samples[s1].total)));
    }

    // Selected-port overlay curve
    let pidx = selected_port.min(PORT_COUNT - 1);
    let (pr, pg, pb_c) = PORT_ACCENTS[pidx];
    for &(s0, s1) in &segments {
        if s1 > s0 {
            let mut pb = PathBuilder::new();
            pb.move_to(x_for(s0), y_for(samples[s0].ports[pidx]));
            for (k, samp) in samples.iter().enumerate().take(s1 + 1).skip(s0 + 1) {
                pb.line_to(x_for(k), y_for(samp.ports[pidx]));
            }
            if let Some(p) = pb.finish() {
                let stroke = Stroke {
                    width: 2.3,
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    ..Stroke::default()
                };
                pm.stroke_path(&p, &solid(pr, pg, pb_c, 235), &stroke, Transform::identity(), None);
            }
        }
    }

    // Live endpoint dot
    if let Some((lx, ly)) = last_pt
        && health == UiHealth::Live
    {
        if let Some(halo) = PathBuilder::from_circle(lx, ly, 7.5) {
            pm.fill_path(
                &halo,
                &solid(line_rgb.0, line_rgb.1, line_rgb.2, 64),
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
        if let Some(dot) = PathBuilder::from_circle(lx, ly, 3.8) {
            pm.fill_path(
                &dot,
                &solid(line_rgb.0, line_rgb.1, line_rgb.2, 255),
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
    }

    // Interactive hover vertical crosshair by timestamp + dual-series markers & readout
    let mut hover_label = String::new();
    if let Some(nx) = hover_x {
        let target_ts = window_start + (nx.clamp(0.0, 1.0) as f64) * span;
        let hx = x_for_ts(target_ts);
        let mut pb = PathBuilder::new();
        pb.move_to(hx, pad_t);
        pb.line_to(hx, pad_t + plot_h);
        if let Some(p) = pb.finish() {
            let st = Stroke {
                width: 1.4,
                dash: StrokeDash::new(vec![5.0, 4.0], 0.0),
                ..Stroke::default()
            };
            let col = if dark {
                solid(226, 232, 240, 155)
            } else {
                solid(30, 41, 59, 135)
            };
            pm.stroke_path(&p, &col, &st, Transform::identity(), None);
        }
        let pos = samples.partition_point(|s| s.timestamp < target_ts);
        let best = [pos.checked_sub(1), (pos < n).then_some(pos)]
            .into_iter()
            .flatten()
            .min_by(|&a, &b| {
                (samples[a].timestamp - target_ts)
                    .abs()
                    .total_cmp(&(samples[b].timestamp - target_ts).abs())
            });
        if let Some(idx) = best
            && (samples[idx].timestamp - target_ts).abs()
                <= (samples[idx].acquired.gap_limit_s() * 0.55).max(span * 0.02)
        {
            let samp = &samples[idx];
            if samp.planned_gap {
                hover_label = format!("{} · Stay Dark (screen kept off)", samp.age_label);
            } else {
                let sx = x_for(idx);
                let port_w = samp.ports[pidx];
                if let Some(dot) = PathBuilder::from_circle(sx, y_for(samp.total), 4.6) {
                    pm.fill_path(&dot, &solid(255, 255, 255, 245), FillRule::Winding, Transform::identity(), None);
                }
                if let Some(pdot) = PathBuilder::from_circle(sx, y_for(port_w), 3.6) {
                    pm.fill_path(&pdot, &solid(pr, pg, pb_c, 255), FillRule::Winding, Transform::identity(), None);
                }
                hover_label = format!(
                    "{} · Total {:.1} W · {} {:.1} W",
                    samp.age_label, samp.total, selected_port_code, port_w
                );
            }
        } else {
            let age = (window_end - target_ts).max(0.0).round() as u64;
            hover_label = format!("-{age}s · No sample");
        }
    }

    ChartRenderOutput {
        image: pixmap_to_image(pm),
        hover_label,
        y_top_label,
        y_mid_label,
        has_samples: true,
    }
}

/// Deterministic tasteful backdrop palette for custom wallpaper IDs.
fn custom_wallpaper_palette(wallpaper_id: &str) -> (Color, Color, Color) {
    let seed: u32 = wallpaper_id
        .bytes()
        .fold(0x517cc1b7u32, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u32));
    match seed % 4 {
        0 => (
            Color::from_rgba8(24, 34, 62, 255),
            Color::from_rgba8(62, 46, 98, 255),
            Color::from_rgba8(167, 139, 250, 92),
        ),
        1 => (
            Color::from_rgba8(16, 46, 56, 255),
            Color::from_rgba8(24, 88, 96, 255),
            Color::from_rgba8(45, 212, 191, 90),
        ),
        2 => (
            Color::from_rgba8(54, 24, 42, 255),
            Color::from_rgba8(116, 44, 72, 255),
            Color::from_rgba8(244, 114, 182, 88),
        ),
        _ => (
            Color::from_rgba8(26, 36, 50, 255),
            Color::from_rgba8(58, 78, 106, 255),
            Color::from_rgba8(147, 197, 253, 92),
        ),
    }
}

/// Render panoramic 560×170 X783 TFT screen backdrop.
#[allow(clippy::too_many_arguments)]
pub fn render_tft_backdrop(
    wallpaper_idx: usize,
    wallpaper_id: &str,
    brightness_pct: u8,
    screen_off: bool,
    has_state: bool,
    width: u32,
    height: u32,
) -> Image {
    let w = width.max(120);
    let h = height.max(36);
    let mut pm = Pixmap::new(w, h).unwrap();
    let wf = w as f32;
    let hf = h as f32;

    fill_rounded_rect(&mut pm, 0.0, 0.0, wf, hf, 10.0, &solid(10, 12, 16, 255));
    if screen_off || !has_state {
        let inner = if screen_off {
            solid(6, 8, 11, 255)
        } else {
            solid(15, 20, 29, 255)
        };
        fill_rounded_rect(&mut pm, 3.0, 3.0, wf - 6.0, hf - 6.0, 7.0, &inner);
        stroke_rounded_rect(&mut pm, 0.5, 0.5, wf - 1.0, hf - 1.0, 10.0, &solid(52, 60, 74, 150), 1.0);
        return pixmap_to_image(pm);
    }

    let (ix, iy, iw, ih) = (3.0, 3.0, wf - 6.0, hf - 6.0);
    let (c0, c1, accent) = match wallpaper_idx {
        0 => (
            Color::from_rgba8(8, 74, 62, 255),
            Color::from_rgba8(14, 52, 82, 255),
            Color::from_rgba8(22, 184, 146, 95),
        ), // Depths (FCA4BD)
        1 => (
            Color::from_rgba8(18, 22, 34, 255),
            Color::from_rgba8(38, 48, 74, 255),
            Color::from_rgba8(148, 163, 184, 80),
        ), // Vastness (31F207)
        2 => (
            Color::from_rgba8(14, 48, 66, 255),
            Color::from_rgba8(34, 96, 114, 255),
            Color::from_rgba8(103, 232, 249, 95),
        ), // Serenity (1D451E)
        3 => (
            Color::from_rgba8(54, 24, 16, 255),
            Color::from_rgba8(154, 72, 18, 255),
            Color::from_rgba8(251, 191, 36, 115),
        ), // Rhythm (C41073)
        _ => custom_wallpaper_palette(wallpaper_id),
    };

    let bg = Paint {
        anti_alias: true,
        shader: LinearGradient::new(
            Point::from_xy(ix, iy),
            Point::from_xy(ix + iw, iy + ih),
            vec![GradientStop::new(0.0, c0), GradientStop::new(1.0, c1)],
            SpreadMode::Pad,
            Transform::identity(),
        )
        .unwrap(),
        ..Default::default()
    };
    fill_rounded_rect(&mut pm, ix, iy, iw, ih, 7.0, &bg);

    let mut motif = Paint::default();
    motif.set_color(accent);
    motif.anti_alias = true;
    let mut wave = PathBuilder::new();
    wave.move_to(ix, iy + ih * 0.72);
    wave.cubic_to(
        ix + iw * 0.28,
        iy + ih * 0.28,
        ix + iw * 0.62,
        iy + ih * 0.96,
        ix + iw,
        iy + ih * 0.42,
    );
    wave.line_to(ix + iw, iy + ih);
    wave.line_to(ix, iy + ih);
    wave.close();
    if let Some(wp) = wave.finish() {
        pm.fill_path(&wp, &motif, FillRule::Winding, Transform::identity(), None);
    }

    let eff_brightness = brightness_pct.clamp(20, 100);
    let dim_alpha = (((100 - eff_brightness) as f32 / 100.0) * 195.0) as u8;
    if dim_alpha > 0 {
        fill_rounded_rect(&mut pm, ix, iy, iw, ih, 7.0, &solid(4, 6, 10, dim_alpha));
    }
    fill_rounded_rect(&mut pm, ix + 4.0, iy + 2.0, iw - 8.0, 2.0, 1.0, &solid(255, 255, 255, 38));
    stroke_rounded_rect(&mut pm, 0.5, 0.5, wf - 1.0, hf - 1.0, 10.0, &solid(75, 86, 102, 160), 1.0);

    pixmap_to_image(pm)
}

/// Convert a prepared 560×170 RGB wallpaper image directly into a Slint `Image` for preview.
pub fn rgb_image_to_slint(img: &image::RgbImage) -> Image {
    let (w, h) = img.dimensions();
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
    let dst = buf.make_mut_bytes();
    let (src_chunks, _) = img.as_raw().as_chunks::<3>();
    let (dst_chunks, _) = dst.as_chunks_mut::<4>();
    for (src_px, dst_px) in src_chunks.iter().zip(dst_chunks.iter_mut()) {
        dst_px[0] = src_px[0];
        dst_px[1] = src_px[1];
        dst_px[2] = src_px[2];
        dst_px[3] = 255;
    }
    Image::from_rgba8_premultiplied(buf)
}

/// Render crisp 32×32 dynamic Windows System Tray icon reflecting health color + load arc.
pub fn render_tray_icon(total_watts: f32, health: UiHealth) -> Image {
    let sz = 32u32;
    let mut pm = Pixmap::new(sz, sz).unwrap();
    let s = sz as f32;
    let cx = s * 0.5;
    let cy = s * 0.5;

    // Dark obsidian badge circle
    if let Some(bg) = PathBuilder::from_circle(cx, cy, 14.5) {
        pm.fill_path(&bg, &solid(14, 19, 28, 255), FillRule::Winding, Transform::identity(), None);
    }
    if let Some(ring) = PathBuilder::from_circle(cx, cy, 14.2) {
        let st = Stroke {
            width: 1.4,
            ..Stroke::default()
        };
        pm.stroke_path(&ring, &solid(46, 58, 76, 255), &st, Transform::identity(), None);
    }

    let accent = match health {
        UiHealth::Live => (16u8, 217u8, 142u8),
        UiHealth::Stale => (245, 158, 11),
        UiHealth::Paused => (129, 140, 248),
        UiHealth::Unavailable => (244, 63, 94),
        UiHealth::Connecting => (56, 189, 248),
        UiHealth::Disconnected => (148, 163, 184),
    };

    // Track arc
    if let Some(tr) = build_arc_path(cx, cy, 10.2, 135.0, 405.0, 24) {
        let st = Stroke {
            width: 3.2,
            line_cap: LineCap::Round,
            ..Stroke::default()
        };
        pm.stroke_path(&tr, &solid(38, 48, 64, 255), &st, Transform::identity(), None);
    }

    // Active load sweep
    let ratio = match health {
        UiHealth::Live | UiHealth::Stale => (total_watts / 300.0).clamp(0.08, 1.0),
        UiHealth::Paused => 0.35,
        UiHealth::Connecting => 0.25,
        UiHealth::Unavailable | UiHealth::Disconnected => 0.0,
    };
    if ratio > 0.01
        && let Some(act) = build_arc_path(cx, cy, 10.2, 135.0, 135.0 + 270.0 * ratio, 24)
    {
        let st = Stroke {
            width: 3.4,
            line_cap: LineCap::Round,
            ..Stroke::default()
        };
        pm.stroke_path(
            &act,
            &solid(accent.0, accent.1, accent.2, 255),
            &st,
            Transform::identity(),
            None,
        );
    }

    // Center status indicator dot
    if let Some(dot) = PathBuilder::from_circle(cx, cy, 3.6) {
        pm.fill_path(
            &dot,
            &solid(accent.0, accent.1, accent.2, 255),
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }

    pixmap_to_image(pm)
}

/// Convert a prepared `560×170` RGB wallpaper preview directly into a Slint `Image`.
pub fn rgb_image_to_slint_image(img: &image::RgbImage) -> Image {
    let (w, h) = img.dimensions();
    let mut buf = SharedPixelBuffer::<Rgb8Pixel>::new(w, h);
    buf.make_mut_bytes().copy_from_slice(img.as_raw());
    Image::from_rgb8(buf)
}

/// Render a cached `560×170` landscape RGB wallpaper inside the TFT bezel with truthful
/// brightness.
pub fn render_tft_from_rgb(
    src: &image::RgbImage,
    brightness_pct: u8,
) -> Image {
    let eff_brightness = brightness_pct.clamp(20, 100);
    let dim_factor = 1.0 - ((100 - eff_brightness) as f32 / 100.0) * 0.72;
    let (w, h) = src.dimensions();
    let mut buf = SharedPixelBuffer::<Rgb8Pixel>::new(w, h);
    let dst = buf.make_mut_bytes();
    for (s_px, d_px) in src
        .as_raw()
        .as_chunks::<3>()
        .0
        .iter()
        .zip(dst.as_chunks_mut::<3>().0.iter_mut())
    {
        d_px[0] = (s_px[0] as f32 * dim_factor).round().clamp(0.0, 255.0) as u8;
        d_px[1] = (s_px[1] as f32 * dim_factor).round().clamp(0.0, 255.0) as u8;
        d_px[2] = (s_px[2] as f32 * dim_factor).round().clamp(0.0, 255.0) as u8;
    }
    Image::from_rgb8(buf)
}
