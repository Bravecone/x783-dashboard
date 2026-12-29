//! Nexode overview. All geometry and hover targets use the same time axis.
use super::*;
use crate::appearance::OverviewStyle;
use jiff::{Timestamp, tz::TimeZone};
use tiny_skia::{BlendMode, PixmapPaint};
use x783_core::history::{Acquisition, measured, paused_from};

pub struct Window<'a> {
    pub samples: &'a [ChartSample],
    pub start: f64,
    pub end: f64,
    pub gaps: &'a [(f64, f64)],
}

#[derive(Default)]
pub struct Stats {
    pub peak: Option<f32>,
    pub seconds: f64,
    pub watt_seconds: f64,
}

impl Window<'_> {
    /// Whether the time from the reading at `a` to the next one at `b` was measured.
    pub(super) fn contiguous(&self, a: f64, acquired: Acquisition, b: f64) -> bool {
        measured(a, acquired, b, paused_from(a, self.gaps.iter().copied()))
    }

    pub(crate) fn continuous(&self, a: &ChartSample, b: &ChartSample) -> bool {
        !a.planned_gap && !b.planned_gap && self.contiguous(a.timestamp, a.acquired, b.timestamp)
    }

    /// Stretches in which readings are missing although nobody suspended them, whether or not the transport history is
    /// shown. `before` is the reading just before the range; `late` whether the next reading is overdue already.
    pub(super) fn interruptions(&self, before: Option<(f64, Acquisition)>, late: bool) -> Vec<(f64, f64)> {
        let mut out = Vec::new();
        let mut add = |from: f64, how: Acquisition, to: f64, overdue: bool| {
            if self.contiguous(from, how, to) && !overdue {
                return;
            }
            // What a pause covers is no interruption, nor is the usual wait before and after it
            let least = if self.gaps.iter().any(|g| g.0 < to && g.1 > from) { how.gap_limit_s() } else { 0. };
            let mut at = from;
            let mut paused: Vec<_> = self.gaps.iter().copied().filter(|g| g.0 < to && g.1 > from).collect();
            paused.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
            for (a, b) in paused.into_iter().chain([(to, to)]) {
                if a - at > least {
                    out.push((at.max(self.start), a.min(self.end)));
                }
                at = at.max(b);
            }
        };
        let mut previous = before;
        for s in self.samples {
            if let Some((ts, how)) = previous
                && !s.planned_gap
            {
                add(ts, how, s.timestamp, false);
            }
            previous = (!s.planned_gap).then_some((s.timestamp, s.acquired));
        }
        if let Some((ts, how)) = previous {
            add(ts, how, self.end, late);
        }
        out.retain(|(a, b)| b > a);
        out
    }

    pub fn stats(&self, port: Option<usize>) -> Stats {
        self.summarize(
            self.samples
                .iter()
                .map(|s| (s.timestamp, (!s.planned_gap).then(|| sample_value(s, port)), s.acquired)),
        )
    }

    pub(crate) fn summarize(&self, readings: impl Iterator<Item = (f64, Option<f32>, Acquisition)>) -> Stats {
        let mut out = Stats::default();
        let mut previous = None;
        for (timestamp, value, acquired) in readings {
            let Some(watts) = value else {
                previous = None;
                continue;
            };
            out.peak = Some(out.peak.unwrap_or(0.).max(watts));
            if let Some((ts, w, how)) = previous
                && self.contiguous(ts, how, timestamp)
            {
                let dt = timestamp - ts;
                out.seconds += dt;
                out.watt_seconds += f64::from(w + watts) * 0.5 * dt;
            }
            previous = Some((timestamp, watts, acquired));
        }
        out
    }

    /// Whether the range contains any planned monitoring pause or unplanned interruption.
    pub(crate) fn has_missing_or_paused(&self, before: Option<(f64, Acquisition)>, late: bool) -> bool {
        let has_planned = self.gaps.iter().any(|&(a, b)| b > self.start && a < self.end)
            || self.samples.iter().any(|s| s.planned_gap);
        has_planned || !self.interruptions(before, late).is_empty()
    }
}

/// Shared empty-state overlay text for Overview, Flyout history styles, and Appearance previews.
///
/// Uses the protocol's exact non-zero semantics (`watts > 0.0` is positive power; `0.0` is zero)
/// so valid measured low power is never silently classified as zero, and suppresses "No power
/// drawn" whenever current telemetry is unavailable, delayed, paused, connecting, or incomplete
/// due to historical gaps in the visible range.
pub fn graph_empty_message(
    window: &Window<'_>,
    port: Option<usize>,
    before: Option<(f64, Acquisition)>,
    health: UiHealth,
) -> &'static str {
    let peak = window
        .samples
        .iter()
        .filter(|s| !s.planned_gap)
        .map(|s| sample_value(s, port))
        .fold(None::<f32>, |acc, w| Some(acc.map_or(w, |m| m.max(w))));
    if peak.is_some_and(|w| w > 0.0) {
        return "";
    }
    match health {
        UiHealth::Stale => "Readings delayed",
        UiHealth::Paused => "Readings paused",
        UiHealth::Unavailable | UiHealth::Disconnected => "Readings unavailable",
        UiHealth::Connecting => "Waiting for readings",
        UiHealth::Live => match peak {
            None => "Waiting for readings",
            Some(_) => {
                if window.has_missing_or_paused(before, false) {
                    ""
                } else {
                    "No power drawn"
                }
            }
        },
    }
}

pub struct Hit {
    pub x: f32,
    pub y: f32,
    pub index: usize,
    pub bucket: bool,
}
pub struct Chart {
    pub image: Image,
    pub hits: Vec<Hit>,
    pub labels: Vec<slint::SharedString>,
    pub times: Vec<slint::SharedString>,
}

pub fn time_label(seconds: f64, precise: bool) -> String {
    let Ok(ts) = Timestamp::from_second(seconds as i64) else {
        return "—".into();
    };
    let dt = TimeZone::system().to_datetime(ts);
    if precise {
        format!("{:02}:{:02}:{:02}", dt.hour(), dt.minute(), dt.second())
    } else {
        format!("{:02}:{:02}", dt.hour(), dt.minute())
    }
}

fn axis(peak: f32, fixed: bool) -> (f32, Vec<slint::SharedString>) {
    let top = if fixed {
        300
    } else if peak <= IDLE_WATTS {
        IDLE_CEILING_W as i32
    } else {
        [
            1, 2, 4, 5, 10, 15, 20, 25, 30, 40, 50, 60, 80, 100, 120, 150, 200, 250, 300,
        ]
        .into_iter()
        .find(|&w| w as f32 >= peak * 1.1)
        .unwrap_or(300)
    };
    let n = match top {
        1 => 2,
        5 | 10 | 25 | 50 | 100 | 150 | 200 | 250 | 300 => 5,
        15 | 30 | 60 | 120 => 3,
        _ => 4,
    };
    (
        top as f32,
        (0..=n)
            .map(|i| {
                if i == n {
                    format!("{top} W").into()
                } else {
                    format!("{}", top as f32 * i as f32 / n as f32).into()
                }
            })
            .collect(),
    )
}

// Harmonic mean of neighbouring slopes prevents overshoot at extrema and plateaus.
fn tangent(p: &[(f32, f32)], i: usize) -> f32 {
    let slope = |a: usize| (p[a + 1].1 - p[a].1) / (p[a + 1].0 - p[a].0).max(0.0001);
    if i == 0 {
        return slope(0);
    }
    if i + 1 == p.len() {
        return slope(i - 1);
    }
    let (l, r) = (slope(i - 1), slope(i));
    if l * r <= 0. {
        0.
    } else {
        2. * l * r / (l + r)
    }
}

pub(super) fn trace(p: &[(f32, f32)], pixel: bool, baseline: Option<f32>) -> Option<tiny_skia::Path> {
    let mut path = PathBuilder::new();
    path.move_to(p[0].0, p[0].1);
    for i in 1..p.len() {
        let (x, y) = p[i];
        let (a, b) = p[i - 1];
        if pixel {
            path.line_to(x, b);
            path.line_to(x, y);
        } else {
            let d = (x - a) / 3.;
            path.cubic_to(
                a + d,
                b + d * tangent(p, i - 1),
                x - d,
                y - d * tangent(p, i),
                x,
                y,
            );
        }
    }
    if let Some(bottom) = baseline {
        path.line_to(p.last()?.0, bottom);
        path.line_to(p[0].0, bottom);
        path.close();
    }
    path.finish()
}

fn texture(pm: &mut Pixmap, s: f32, bottom: f32, pixel: bool) {
    let pitch = if pixel && pm.width() as f32 / s >= 430. {
        6.
    } else {
        5.
    };
    let step = pitch * s;
    let xs: Vec<_> = (0..pm.width())
        .map(|x| ((x as f32 + 0.5) % step - step * 0.5).abs())
        .collect();
    let stride = pm.width() as usize * 4;
    for (row, line) in pm.data_mut().chunks_exact_mut(stride).enumerate() {
        let h = bottom - row as f32 - 0.5;
        let t = (h / (bottom - 8. * s)).clamp(0., 1.);
        let dy = (h % step - step * 0.5).abs();
        let wash = if pixel {
            0.003 + 0.177 * t
        } else {
            0.014 + 0.292 * t
        };
        let ink = (0.015 + 0.635 * t) * if pixel { 1. } else { 0.45 };
        for (rgba, &dx) in line.as_chunks_mut::<4>().0.iter_mut().zip(&xs) {
            if rgba[3] == 0 {
                continue;
            }
            let mask = if pixel {
                (step - 1.5 * s) * 0.5 - dx.max(dy)
            } else {
                0.85 * s - (dx * dx + dy * dy).sqrt()
            };
            let opacity = wash + (1. - wash) * ink * (mask + 0.5).clamp(0., 1.);
            for c in rgba {
                *c = (*c as f32 * opacity + 0.5) as u8;
            }
        }
    }
}

pub struct Timing<'a> {
    pub fresh: bool,
    pub stale: bool,
    pub before: Option<(f64, f32, Acquisition)>,
    /// Changes to mark in the graph, if transport history is shown.
    pub transport: Option<&'a super::transport::TransportHistory>,
}

/// Observed spacing of the readings acquired in one way.
struct Cadence {
    acquired: Acquisition,
    /// Median interval.
    typical: f64,
    /// 90th percentile: bins this wide are not left empty by ordinary jitter.
    upper: f64,
    /// Otherwise both are the interval that was asked for.
    measured: bool,
}

/// Spacing per way of acquisition. Real Cloud cycles take 12-16 s at a polling interval of 10 s, so
/// it is measured. Gaps, planned pauses, immediate read-backs and changes of transport do not count.
fn cadences(samples: &[ChartSample]) -> Vec<Cadence> {
    let mut groups: Vec<(Acquisition, Vec<f64>)> = Vec::new();
    let mut previous: Option<&ChartSample> = None;
    for s in samples {
        if s.planned_gap {
            previous = None;
            continue;
        }
        let group = match groups.iter().position(|g| g.0 == s.acquired) {
            Some(i) => &mut groups[i].1,
            None => {
                groups.push((s.acquired, Vec::new()));
                &mut groups.last_mut().unwrap().1
            }
        };
        if let Some(p) = previous
            && p.acquired == s.acquired
            && p.holds_until(s.timestamp)
            && s.timestamp - p.timestamp >= (s.acquired.poll_s * 0.4).max(0.25)
        {
            group.push(s.timestamp - p.timestamp);
        }
        previous = Some(s);
    }
    groups
        .into_iter()
        .map(|(acquired, mut intervals)| {
            let poll = acquired.poll_s.max(0.5);
            let n = intervals.len();
            if n == 0 {
                return Cadence { acquired, typical: poll, upper: poll, measured: false };
            }
            let mut rank = |i: usize| *intervals.select_nth_unstable_by(i, f64::total_cmp).1;
            Cadence {
                acquired,
                typical: rank(n / 2),
                upper: rank(((n as f64 * 0.90).floor() as usize).min(n - 1)).max(poll),
                measured: true,
            }
        })
        .collect()
}

/// Typical interval of the readings acquired like the latest one. `None` until two of them have followed each other:
/// what was asked for is not what was measured.
pub fn observed_cadence(samples: &[ChartSample]) -> Option<f64> {
    let latest = samples.iter().rev().find(|s| !s.planned_gap)?.acquired;
    cadences(samples).iter().find(|c| c.acquired == latest && c.measured).map(|c| c.typical)
}

/// Draw a restrained 45-degree diagonal hatch clipped strictly to `[x0, x1] × [top_y, bottom_y]`.
/// Echoes the transport history strip's missing-data texture without visually dominating the graph.
#[allow(clippy::too_many_arguments)]
fn draw_diagonal_hatch(
    pm: &mut Pixmap,
    x0: f32,
    x1: f32,
    top_y: f32,
    bottom_y: f32,
    s: f32,
    rgb: (u8, u8, u8),
    alpha: f32,
) {
    let w = x1 - x0;
    let h = bottom_y - top_y;
    if w < 3.0 * s || h < 4.0 * s {
        return;
    }
    let step = (8.5 * s).max(6.0);
    // Lines have slope -1: x + y = c, sweeping c across [x0 + top_y, x1 + bottom_y].
    // Align c to world-space grid so adjacent or scrolling bands never shimmer.
    let c_min = x0 + top_y;
    let c_max = x1 + bottom_y;
    let mut c = (c_min / step).ceil() * step;
    let mut pb = PathBuilder::new();
    while c < c_max {
        // Clip line y = c - x to x in [x0, x1] and y in [top_y, bottom_y].
        let xa = x0.max(c - bottom_y);
        let xb = x1.min(c - top_y);
        if xb - xa > 0.5 {
            pb.move_to(xa, c - xa);
            pb.line_to(xb, c - xb);
        }
        c += step;
    }
    if let Some(path) = pb.finish() {
        pm.stroke_path(
            &path,
            &solid(rgb, alpha),
            &Stroke {
                width: (1.0 * s).max(1.0),
                ..Default::default()
            },
            Transform::identity(),
            None,
        );
    }
}

/// Render a neutral-slate historical missing-telemetry band (shared across Overview & Flyout).
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_missing_band(
    pm: &mut Pixmap,
    x0: f32,
    x1: f32,
    top_y: f32,
    bottom_y: f32,
    s: f32,
    dark: bool,
    ongoing: bool,
) {
    let w = x1 - x0;
    if w < 1.5 * s {
        return;
    }
    let tok = missing_telemetry_tokens(dark);
    let fill_alpha = if ongoing { tok.ongoing_fill_alpha } else { tok.fill_alpha };
    let dash_alpha = if ongoing { tok.ongoing_dash_alpha } else { tok.dash_alpha };
    let identity = Transform::identity();
    if let Some(rect) = Rect::from_xywh(x0, top_y, w, (bottom_y - top_y).max(1.0)) {
        pm.fill_rect(rect, &solid(tok.fill_rgb, fill_alpha), identity, None);
    }
    draw_diagonal_hatch(pm, x0, x1, top_y, bottom_y, s, tok.hatch_rgb, tok.hatch_alpha);
    // Crisp neutral-slate dashed baseline marker so missing regions never look like genuine 0.0 W.
    let mut dash = PathBuilder::new();
    let mut at = x0 + 2.0 * s;
    let dash_len = 3.5 * s;
    let step = 7.0 * s;
    let base_y = bottom_y - 1.0 * s;
    while at < x1 - 1.0 * s {
        dash.move_to(at, base_y);
        dash.line_to((at + dash_len).min(x1 - 1.0 * s), base_y);
        at += step;
    }
    if let Some(path) = dash.finish() {
        pm.stroke_path(
            &path,
            &solid(tok.dash_rgb, dash_alpha),
            &Stroke {
                width: (1.4 * s).max(1.0),
                ..Default::default()
            },
            identity,
            None,
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_gap_band(
    pm: &mut Pixmap,
    x0: f32,
    x1: f32,
    top_y: f32,
    bottom_y: f32,
    s: f32,
    rgb: (u8, u8, u8),
    fill_alpha: f32,
    dash_alpha: f32,
    top_bar: bool,
) {
    let w = x1 - x0;
    if w < 1.5 * s {
        return;
    }
    let identity = Transform::identity();
    if let Some(rect) = Rect::from_xywh(x0, top_y, w, (bottom_y - top_y).max(1.0)) {
        pm.fill_rect(rect, &solid(rgb, fill_alpha), identity, None);
    }
    if top_bar
        && let Some(bar) = Rect::from_xywh(x0, top_y, w, (2.0 * s).max(1.0))
    {
        pm.fill_rect(bar, &solid(rgb, dash_alpha), identity, None);
    }
    // Crisp dashed baseline marker so missing/paused regions never look like genuine 0.0 W samples.
    let mut dash = PathBuilder::new();
    let mut at = x0 + 2.0 * s;
    let dash_len = 3.5 * s;
    let step = 7.0 * s;
    let base_y = bottom_y - 1.0 * s;
    while at < x1 - 1.0 * s {
        dash.move_to(at, base_y);
        dash.line_to((at + dash_len).min(x1 - 1.0 * s), base_y);
        at += step;
    }
    if let Some(path) = dash.finish() {
        pm.stroke_path(
            &path,
            &solid(rgb, dash_alpha),
            &Stroke {
                width: (1.4 * s).max(1.0),
                ..Default::default()
            },
            identity,
            None,
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub fn render(
    window: &Window<'_>,
    port: Option<usize>,
    style: OverviewStyle,
    pal: &ResolvedPalette,
    fixed: bool,
    peak: f32,
    viewport: (f32, f32, f32),
    timing: Timing<'_>,
) -> Chart {
    let (width, height, s) = viewport;
    let (top, labels) = axis(peak, fixed);
    let mut pm = Pixmap::new((width * s).round() as u32, (height * s).round() as u32).unwrap();
    let inset = 8. * s;
    let bottom = pm.height() as f32 - inset;
    let span = pm.width() as f32 - 2. * inset;
    let depth = bottom - inset;
    let seconds = (window.end - window.start).max(1.0);
    let ticks = if width < 380. {
        2
    } else if seconds <= 60. {
        3
    } else if seconds >= 3600. {
        4
    } else {
        5
    };
    let times = (0..=ticks)
        .map(|i| {
            if i == ticks {
                "Now".into()
            } else {
                time_label(
                    window.start + seconds * i as f64 / ticks as f64,
                    seconds <= 60.,
                )
                .into()
            }
        })
        .collect();
    let bars = style == OverviewStyle::Bars;
    let pixel = style == OverviewStyle::Pixel;
    let alpha = if bars { 0.9 } else { 1. };
    let paint = if let Some(i) = port {
        solid(pal.ports[i], alpha)
    } else {
        horizontal_spectrum_paint(pal, inset, span + inset, alpha)
    };
    let colour = |x| port.map_or_else(|| pal.spectrum(x), |i| pal.ports[i]);
    let samples = window.samples;
    let x_for_ts = |ts: f64| inset + ((ts - window.start) / seconds).clamp(0., 1.) as f32 * span;

    // 1. Render subtle planned Stay Dark bands (indigo) and neutral-slate missing-telemetry gap bands
    //    underneath all three graph styles (Line, Pixel, Bars) without fabricating any samples.
    let planned_rgb = PAUSED_BAND_RGB;

    for &(g0, g1) in window.gaps {
        let a = g0.max(window.start);
        let b = g1.min(window.end);
        if b > a {
            draw_gap_band(
                &mut pm,
                x_for_ts(a),
                x_for_ts(b),
                inset,
                bottom,
                s,
                planned_rgb,
                if pal.dark { 0.11 } else { 0.08 },
                0.55,
                true,
            );
        }
    }
    // Also shade contiguous runs of `planned_gap` samples (used by Night demo / fixtures).
    let mut pg_start: Option<f64> = None;
    let mut pg_last: f64 = 0.0;
    for samp in samples {
        if samp.planned_gap {
            if pg_start.is_none() {
                pg_start = Some(samp.timestamp);
            }
            pg_last = samp.timestamp;
        } else if let Some(a) = pg_start.take() {
            draw_gap_band(
                &mut pm,
                x_for_ts(a),
                x_for_ts(pg_last.max(a + samp.acquired.poll_s)),
                inset,
                bottom,
                s,
                planned_rgb,
                if pal.dark { 0.11 } else { 0.08 },
                0.55,
                true,
            );
        }
    }
    if let Some(a) = pg_start {
        draw_gap_band(
            &mut pm,
            x_for_ts(a),
            x_for_ts(window.end),
            inset,
            bottom,
            s,
            planned_rgb,
            if pal.dark { 0.11 } else { 0.08 },
            0.55,
            true,
        );
    }

    // Shade genuine unplanned missing-telemetry interruptions (outside planned gaps). The last one is still going on.
    let before = timing.before.map(|(ts, _, how)| (ts, how));
    for (a, b) in window.interruptions(before, timing.stale) {
        draw_missing_band(
            &mut pm,
            x_for_ts(a),
            x_for_ts(b),
            inset,
            bottom,
            s,
            pal.dark,
            b >= window.end,
        );
    }

    // 2. Collect hits & paths.
    //    For Bars: use dense uniform time bins ONLY when bin width >= normal upper interval
    //    (guaranteeing zero aliasing gaps on continuous Cloud/BLE streams), and sparse true-timestamp
    //    bars otherwise (with uniform visual width & zero-reading baseline caps).
    let mut hits = Vec::<Hit>::new();
    let mut runs = Vec::<Vec<(f32, f32)>>::new();
    let mut previous = None;
    let mut last_bucket = None;

    //    When the range mixes transports, the fastest one decides whether bins are needed and the
    //    slowest one how wide they are, so neither overlaps nor shows false gaps.
    let cadences = if bars { cadences(samples) } else { Vec::new() };
    let cadence_s = cadences.iter().map(|c| c.typical).fold(f64::INFINITY, f64::min);
    let upper_dt = cadences.iter().map(|c| c.upper).fold(0.0, f64::max);
    let max_bins = ((span / (9.0 * s)).floor() as usize).clamp(4, 120);
    // Dense binned mode triggers when there are more samples than visually clean slots;
    // bin width is strictly >= upper_dt so irregular 12-16s Cloud polling never skips a bin.
    let bin_n = if bars && seconds > upper_dt * 1.5 {
        let max_safe_bins = ((seconds / (upper_dt * 1.05)).floor() as usize).max(4);
        max_bins.min(max_safe_bins)
    } else {
        max_bins
    };
    let sparse = !bars || (seconds / cadence_s) <= (max_bins as f64) * 0.92;
    // Bins are fixed in time, not to the scrolling window: a reading stays in the bin it was drawn in,
    // so finished bars move with the time axis and never change their height.
    let bin_s = seconds / bin_n as f64;

    for (index, b) in samples.iter().enumerate() {
        if b.planned_gap {
            continue;
        }
        let x = ((b.timestamp - window.start) / seconds).clamp(0., 1.) as f32;
        let y = 1. - (sample_value(b, port) / top).clamp(0., 1.);
        if bars {
            if sparse {
                // Keep every true sample on its accurate time axis; merge only near-identical
                // duplicate timestamps within 1.5 logical px so bars never collide.
                let min_sep = (2.0 * s) / span.max(1.0);
                if let Some(last) = hits.last_mut()
                    && (x - last.x) < min_sep
                {
                    last.bucket = true;
                    if last.y >= y {
                        last.x = x;
                        last.y = y;
                        last.index = index;
                    }
                    continue;
                }
                hits.push(Hit {
                    x,
                    y,
                    index,
                    bucket: false,
                });
            } else {
                let bucket = (b.timestamp / bin_s).floor();
                if last_bucket == Some(bucket) {
                    let last = hits.last_mut().unwrap();
                    last.bucket = true;
                    if last.y >= y {
                        last.y = y;
                        last.index = index;
                    }
                    continue;
                }
                last_bucket = Some(bucket);
                hits.push(Hit {
                    // The first and last bin are only partly inside the range
                    x: (((bucket + 0.5) * bin_s - window.start) / seconds) as f32,
                    y,
                    index,
                    bucket: false,
                });
            }
        } else {
            if previous.is_none_or(|i| i + 1 != index || !window.continuous(&samples[i], b)) {
                runs.push(Vec::new());
            }
            previous = Some(index);
            runs.last_mut()
                .unwrap()
                .push((inset + x * span, inset + y * depth));
            hits.push(Hit {
                x,
                y,
                index,
                bucket: false,
            });
        }
    }

    // Behind the bars and the curve, but above its filled area
    let mark_changes = |pm: &mut Pixmap| {
        if let Some(t) = timing.transport {
            // Up to the badge above the graph
            t.draw_marks(pm, inset, inset + span, inset - 1.5 * s, bottom, s, true, pal);
        }
    };
    let identity = Transform::identity();
    if bars {
        mark_changes(&mut pm);
        // Gap and half width of a bar. A single bar is as wide as the interval its reading came with.
        let proportions = |slot_px: f32| {
            let gap_px = (slot_px * 0.24).clamp(2.0 * s, 10.0 * s);
            (gap_px, ((slot_px - gap_px) * 0.5).max(1.5 * s))
        };
        let binned = proportions(span / (bin_n as f32));
        let single: Vec<_> = cadences
            .iter()
            // Bars keep the proportions of a standard window up to a width at which they still read as bars
            .map(|c| (c.acquired, proportions(((c.typical / seconds) as f32 * span).min(52.0 * s).max(5.0 * s))))
            .collect();
        let zero_paint = solid(
            mix_rgb(pal.quiet, pal.accent, if pal.dark { 0.28 } else { 0.22 }),
            if pal.dark { 0.58 } else { 0.50 },
        );

        for (i, hit) in hits.iter().enumerate() {
            let cx = inset + hit.x * span;
            let acquired = samples[hit.index].acquired;
            let (gap_px, nominal_half_px) =
                single.iter().find(|c| sparse && c.0 == acquired).map_or(binned, |c| c.1);
            let left_lim = if i == 0 {
                nominal_half_px
            } else {
                let prev_cx = inset + hits[i - 1].x * span;
                nominal_half_px.min(((cx - prev_cx) - gap_px).max(0.0) * 0.5)
            };
            let right_lim = match hits.get(i + 1) {
                None => nominal_half_px,
                Some(next) => {
                    let next_cx = inset + next.x * span;
                    nominal_half_px.min(((next_cx - cx) - gap_px).max(0.0) * 0.5)
                }
            };
            let x0 = (cx - left_lim).max(inset);
            let x1 = (cx + right_lim).min(inset + span);
            let w = x1 - x0;
            if w <= 0.5 {
                continue;
            }
            let y = inset + hit.y * depth;
            if y >= bottom - 0.5 * s {
                // Genuine 0.0 W reading: render a crisp baseline cap so measured zero is
                // unmistakably distinct from missing telemetry / connection interruptions.
                let cap_h = (2.6 * s).max(2.0);
                let cap_y = bottom - cap_h;
                let r = (1.2 * s).min(w * 0.5).min(cap_h * 0.5);
                let mut cap = PathBuilder::new();
                cap.move_to(x0 + r, cap_y);
                cap.line_to(x0 + w - r, cap_y);
                cap.quad_to(x0 + w, cap_y, x0 + w, cap_y + r);
                cap.line_to(x0 + w, bottom);
                cap.line_to(x0, bottom);
                cap.line_to(x0, cap_y + r);
                cap.quad_to(x0, cap_y, x0 + r, cap_y);
                cap.close();
                if let Some(path) = cap.finish() {
                    pm.fill_path(&path, &zero_paint, FillRule::Winding, identity, None);
                }
                continue;
            }
            // Positive reading: enforce a 3 px minimum visible height so tiny loads (e.g. 0.9 W on 300 W scale) remain legible.
            let y_draw = y.min(bottom - (3.0 * s).max(2.5));
            let r = (3. * s).min(w / 2.).min((bottom - y_draw) / 2.);
            let mut bar = PathBuilder::new();
            bar.move_to(x0 + r, y_draw);
            bar.line_to(x0 + w - r, y_draw);
            bar.quad_to(x0 + w, y_draw, x0 + w, y_draw + r);
            bar.line_to(x0 + w, bottom - r);
            bar.quad_to(x0 + w, bottom, x0 + w - r, bottom);
            bar.line_to(x0 + r, bottom);
            bar.quad_to(x0, bottom, x0, bottom - r);
            bar.line_to(x0, y_draw + r);
            bar.quad_to(x0, y_draw, x0 + r, y_draw);
            bar.close();
            if let Some(path) = bar.finish() {
                pm.fill_path(&path, &paint, FillRule::Winding, identity, None);
            }
        }
    } else if !hits.is_empty() {
        // Clip the crossing segment instead of dropping it every time a point ages out.
        if let Some((ts, watts, acquired)) = timing.before
            && let Some(first) = samples.first()
            && !first.planned_gap
            && first.timestamp > window.start
            && window.contiguous(ts, acquired, first.timestamp)
        {
            let t = ((window.start - ts) / (first.timestamp - ts)) as f32;
            let value = if pixel {
                watts
            } else {
                watts + t * (sample_value(first, port) - watts)
            };
            runs[0].insert(0, (inset, bottom - depth * (value / top).clamp(0., 1.)));
        }
        // The area below the curve fades out downwards. The marked stretches without readings must not: they are put
        // aside for that and go back underneath.
        let bands = pm.data().iter().any(|v| *v != 0).then(|| pm.clone());
        if bands.is_some() {
            pm.fill(Color::TRANSPARENT);
        }
        for p in &runs {
            if let Some(path) = trace(p, pixel, Some(bottom)) {
                pm.fill_path(&path, &paint, FillRule::Winding, identity, None);
            }
        }
        texture(&mut pm, s, bottom, pixel);
        if let Some(bands) = bands {
            let under = PixmapPaint { blend_mode: BlendMode::DestinationOver, ..Default::default() };
            pm.draw_pixmap(0, 0, bands.as_ref(), &under, identity, None);
        }
        mark_changes(&mut pm);
        let stroke = Stroke {
            width: if pixel { 2. * s } else { 2.45 * s },
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Default::default()
        };
        for p in &runs {
            if p.len() == 1 {
                let (x, y) = p[0];
                fill_dot(&mut pm, x, y, 2.5 * s, colour((x - inset) / span), 1., 1.);
            } else if let Some(path) = trace(p, pixel, None) {
                pm.stroke_path(&path, &paint, &stroke, identity, None);
            }
        }
        if let Some(h) = hits.last() {
            let (x, y) = (inset + span * h.x, inset + depth * h.y);
            let dot_rgb = if timing.stale {
                (245, 158, 11)
            } else {
                colour(h.x)
            };
            // A dashed guide spans normal polling latency. Keep the measured dot at its
            // true time and keep the guide out of history, hover targets and statistics.
            if timing.fresh && !timing.stale && window.contiguous(samples[h.index].timestamp, samples[h.index].acquired, window.end) {
                let mut guide = PathBuilder::new();
                let mut at = x + 7. * s;
                while at < inset + span {
                    guide.move_to(at, y);
                    guide.line_to((at + 3. * s).min(inset + span), y);
                    at += 7. * s;
                }
                if let Some(path) = guide.finish() {
                    pm.stroke_path(
                        &path,
                        &solid(dot_rgb, 0.65),
                        &Stroke {
                            width: 1.5 * s,
                            ..Default::default()
                        },
                        identity,
                        None,
                    );
                }
            }
            fill_dot(&mut pm, x, y, 8. * s, dot_rgb, 0.16, 1.);
            fill_dot(&mut pm, x, y, 5.2 * s, pal.surface, 1., 1.);
            fill_dot(&mut pm, x, y, 3.7 * s, dot_rgb, 1., 1.);
        }
    }
    Chart {
        image: pixmap_to_image(pm),
        hits,
        labels,
        times,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use x783_core::transport::TransportKind;

    const CLOUD: Acquisition = Acquisition { transport: TransportKind::Cloud, poll_s: 10. };
    const BLE: Acquisition = Acquisition { transport: TransportKind::Bluetooth, poll_s: 2. };

    fn reading(timestamp: f64, total: f32, acquired: Acquisition) -> ChartSample {
        ChartSample {
            timestamp,
            total,
            ports: [total, 0., 0., 0., 0., 0., 0., 0.],
            planned_gap: false,
            acquired,
            paused_from: f64::INFINITY,
            age_label: String::new(),
        }
    }

    #[test]
    fn stats_only_use_observed_intervals() {
        let samples =
            [(0., 1.), (10., 3.), (12., 1.), (72., 12.), (82., 24.)].map(|(timestamp, total)| {
                ChartSample {
                    timestamp,
                    total,
                    ports: [total / 2.; 8],
                    planned_gap: false,
                    acquired: Acquisition { poll_s: 5., ..CLOUD },
                    paused_from: f64::INFINITY,
                    age_label: String::new(),
                }
            });
        let w = Window {
            samples: &samples,
            start: 0.,
            end: 82.,
            gaps: &[(74., 75.)],
        };
        let stats = w.stats(None);
        assert_eq!(stats.peak, Some(24.));
        assert_eq!(stats.seconds, 12.);
        assert_eq!(stats.watt_seconds, 24.);
        assert_eq!(w.stats(Some(0)).watt_seconds, 12.);
    }
    #[test]
    fn cloud_pitch_captures_12_to_16s_cycles_and_ignores_readbacks_and_missed_polls() {
        let samples = [0., 10.25, 20.5, 21., 31.2, 52.].map(|t| reading(t, 23.3, CLOUD));
        assert_eq!(cadences(&samples)[0].typical, 10.25);
        assert_eq!(cadences(&samples[..1])[0].typical, 10.);

        // Real observed Cloud diagnostic timestamps (12-16s due to 10s sleep + 2.5s settle + AA 01)
        let real_cloud = [0., 12., 27., 40., 53., 65., 78., 93., 106., 118., 131., 143., 159.]
            .map(|t| reading(t, 0.9, CLOUD));
        assert_eq!(cadences(&real_cloud)[0].typical, 13.0);
        assert!(cadences(&real_cloud)[0].upper >= 15.0);
        // Bluetooth readings in the same range change neither value, and are measured on their own
        let mut mixed = real_cloud.to_vec();
        mixed.extend((0..400).map(|i| reading(167. + 2. * f64::from(i), 0.9, BLE)));
        let both = cadences(&mixed);
        assert_eq!((both[0].typical, both[0].upper), (13.0, cadences(&real_cloud)[0].upper));
        assert_eq!((both[1].typical, both[1].upper), (2.0, 2.0));
        assert_eq!(observed_cadence(&mixed), Some(2.0));
        assert_eq!(observed_cadence(&real_cloud), Some(13.0));
        // The first reading after a change of transport measures nothing yet
        mixed.truncate(real_cloud.len() + 1);
        assert_eq!(observed_cadence(&mixed), None);
    }

    #[test]
    fn each_reading_holds_as_long_as_its_own_transport_allows() {
        // Cloud every 13 s, a handover, Bluetooth with a 14 s gap, a handover, Cloud with a 14 s interval
        let samples: Vec<_> = [
            (0., CLOUD), (13., CLOUD), (26., CLOUD), (40., BLE), (42., BLE), (56., BLE), (58., BLE),
            (72., CLOUD), (86., CLOUD), (130., CLOUD),
        ]
        .map(|(t, how)| reading(t, 36., how))
        .to_vec();
        assert_eq!(contiguous_segments(&samples), [(0, 4), (5, 6), (7, 8), (9, 9)]);
        let w = Window { samples: &samples, start: 0., end: 130., gaps: &[] };
        let stats = w.stats(None);
        assert_eq!(stats.seconds, 42. + 2. + 14.);
        assert!((stats.watt_seconds - 36. * 58.).abs() < 1e-6);
    }

    #[test]
    fn bars_of_both_transports_share_a_range_without_false_gaps() {
        let pal = crate::appearance::AppearanceSettings::default().resolved_palette(Some(true));
        let draw = |samples: &[ChartSample], start: f64, end: f64| {
            let timing = Timing { fresh: true, stale: false, before: None, transport: None };
            let w = Window { samples, start, end, gaps: &[] };
            render(&w, None, OverviewStyle::Bars, &pal, false, 2., (620., 220., 1.), timing)
        };
        // 15 minutes: ten of Cloud readings, then five of Bluetooth
        let cloud: Vec<_> = (0..46).map(|i| reading(13. * f64::from(i), 1.8, CLOUD)).collect();
        let mut mixed = cloud.clone();
        mixed.extend((0..150).map(|i| reading(588. + 2. * f64::from(i), 1.2, BLE)));
        let hits = draw(&mixed, 0., 900.).hits;
        let steps: Vec<f32> = hits.windows(2).map(|p| p[1].x - p[0].x).collect();
        let (min, max) = steps.iter().fold((1f32, 0f32), |(a, b), &d| (a.min(d), b.max(d)));
        assert!(hits.len() > 40 && max <= min * 1.15, "{} bars, steps {min}..{max}", hits.len());

        // One minute: every reading has its own bar, and the Cloud bars keep their width
        let start = 543.;
        let mut short: Vec<_> = cloud.iter().filter(|s| s.timestamp >= start).cloned().collect();
        let rows = |c: &Chart, x0: f32, x1: f32| {
            let px = c.image.to_rgba8().unwrap();
            let y = px.height() as usize - 30;
            let row = &px.as_slice()[y * px.width() as usize..][..px.width() as usize];
            (x0 as usize..x1 as usize).filter(|&x| row[x].a > 200).count()
        };
        let alone = draw(&short, start, start + 60.);
        let edge = 8. + alone.hits[2].x * 604.;
        short.extend((0..6).map(|i| reading(592. + 2. * f64::from(i), 1.2, BLE)));
        let joined = draw(&short, start, start + 60.);
        assert_eq!(joined.hits.len(), alone.hits.len() + 6);
        assert_eq!(rows(&joined, 0., edge), rows(&alone, 0., edge));
    }
    #[test]
    fn low_load_axis_does_not_change_rating() {
        assert_eq!(axis(1.5, false).0, 2.);
        assert_eq!(axis(37.1, false).0, 50.);
        assert_eq!(axis(1.5, true).0, 300.);
    }
    #[test]
    fn bars_render_genuine_zeros_and_distinguish_missing_telemetry_across_windows() {
        let pal = crate::appearance::AppearanceSettings::default().resolved_palette(Some(true));
        // Deterministic fixture reproducing an observed Cloud sequence plus a 65s outage
        let seq: &[(f64, f32)] = &[
            (0.0, 2.7),
            (12.0, 0.0),
            (27.0, 0.9),
            (40.0, 0.0),
            (53.0, 0.9),
            (65.0, 0.0),
            (78.0, 0.9),
            (93.0, 0.9),
            (106.0, 0.0),
            (118.0, 0.0),
            (131.0, 0.0),
            (143.0, 0.0),
            (159.0, 0.0),
            // Genuine 65 s connection interruption (> 30 s)
            (224.0, 1.8),
            (237.0, 0.0),
            (250.0, 0.9),
        ];
        let samples: Vec<ChartSample> = seq
            .iter()
            .map(|&(timestamp, total)| ChartSample {
                timestamp,
                total,
                ports: [total, 0., 0., 0., 0., 0., 0., 0.],
                planned_gap: false,
                acquired: CLOUD,
                paused_from: f64::INFINITY,
                age_label: String::new(),
            })
            .collect();
        for &(win_s, expected_min_hits) in &[(60.0, 3usize), (300.0, 16), (900.0, 14), (3600.0, 4)] {
            let end = 260.0;
            let start = end - win_s;
            let in_win: Vec<ChartSample> = samples
                .iter()
                .filter(|s| s.timestamp >= start)
                .cloned()
                .collect();
            let w = Window {
                samples: &in_win,
                start,
                end,
                gaps: &[],
            };
            for style in [OverviewStyle::Line, OverviewStyle::Pixel, OverviewStyle::Bars] {
                let chart = render(
                    &w,
                    None,
                    style,
                    &pal,
                    false,
                    2.7,
                    (620.0, 220.0, 1.0),
                    Timing {
                        fresh: true,
                        stale: false,
                        before: None,
                        transport: None,
                    },
                );
                // The 16 readings share 15.8 s bins over 15 minutes. How many bins they fill depends on
                // where the bin edges fall: 13 or 14, with edges fixed in time or to the window alike.
                let expected_min_hits = if win_s == 900.0 && style == OverviewStyle::Bars { 13 } else { expected_min_hits };
                assert!(
                    chart.hits.len() >= expected_min_hits,
                    "style={style:?} win={win_s} hits={} < {expected_min_hits}",
                    chart.hits.len()
                );
                // Verify zero readings are preserved in hits (never dropped)
                assert!(
                    chart.hits.iter().any(|h| in_win[h.index].total == 0.0),
                    "style={style:?} win={win_s} dropped genuine 0.0 W readings"
                );
                // Verify rendered image is non-empty (has painted pixels for bars/caps/gaps)
                let buf = chart.image.to_rgba8().unwrap();
                assert!(buf.as_bytes().iter().any(|&b| b != 0));
            }
        }
    }
    #[test]
    fn dense_15m_and_1h_bars_never_alias_irregular_cloud_polling_into_false_gaps() {
        let pal = crate::appearance::AppearanceSettings::default().resolved_palette(Some(true));
        // Continuous 1h of irregular 12-16s Cloud polling (exact AA 01 every 60s pattern)
        let mut samples = Vec::new();
        let mut t = 0.0;
        let mut step_idx = 0usize;
        while t <= 3600.0 {
            samples.push(ChartSample {
                timestamp: t,
                total: if step_idx.is_multiple_of(3) { 0.0 } else { 1.8 },
                ports: [if step_idx.is_multiple_of(3) { 0.0 } else { 1.8 }, 0., 0., 0., 0., 0., 0., 0.],
                planned_gap: false,
                acquired: CLOUD,
                paused_from: f64::INFINITY,
                age_label: String::new(),
            });
            // Every 5th sample (~60s) adds AA 01 latency (+3s -> 15.5s), others alternate 12.2-13.2s
            t += if step_idx % 5 == 4 { 15.5 } else if step_idx.is_multiple_of(2) { 12.2 } else { 13.1 };
            step_idx += 1;
        }
        for win_s in [900.0, 3600.0] {
            let end = 3600.0;
            let start = end - win_s;
            let in_win: Vec<ChartSample> = samples
                .iter()
                .filter(|s| s.timestamp >= start)
                .cloned()
                .collect();
            let w = Window {
                samples: &in_win,
                start,
                end,
                gaps: &[],
            };
            let chart = render(
                &w,
                None,
                OverviewStyle::Bars,
                &pal,
                false,
                2.0,
                (620.0, 220.0, 1.0),
                Timing {
                    fresh: true,
                    stale: false,
                    before: None,
                    transport: None,
                },
            );
            // Consecutive bins in continuous data must have uniform spacing with zero skipped empty bins!
            let dxs: Vec<f32> = chart.hits.windows(2).map(|p| p[1].x - p[0].x).collect();
            assert!(!dxs.is_empty());
            let min_dx = dxs.iter().copied().fold(f32::INFINITY, f32::min);
            // A finished bin keeps its peak while the window scrolls on
            let later = Window { samples: &in_win, start: start + 7.0, end: end + 7.0, gaps: &[] };
            let moved = render(&later, None, OverviewStyle::Bars, &pal, false, 2.0, (620.0, 220.0, 1.0), Timing {
                fresh: true, stale: false, before: None, transport: None,
            });
            let bins = |c: &Chart| c.hits.iter().map(|h| (h.index, h.y)).collect::<Vec<_>>();
            assert_eq!(bins(&chart), bins(&moved), "win={win_s}: readings changed their bins");
            let max_dx = dxs.iter().copied().fold(0.0f32, f32::max);
            assert!(
                max_dx <= min_dx * 1.15,
                "win={win_s}: aliasing gap detected! min_dx={min_dx:.5} max_dx={max_dx:.5}"
            );
        }
    }
}
