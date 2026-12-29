//! Transport history: which transport supplied the readings on a graph's time axis, and what happened
//! to the connection.
//!
//! The spans come from the readings themselves, the marks from the recorded connection events. A gap
//! is never derived from an event, nor an event from a gap. Everything is drawn once with its graph;
//! nothing here needs a timer. The colours are fixed: they do not follow the graph palette.

use tiny_skia::Pixmap;
use x783_core::connection_log::{ConnectionEvent, ConnectionLoss, LossCause, TransportChange};
use x783_core::history::Acquisition;
use x783_core::port_state::format_duration;
use x783_core::transport::TransportKind;

use super::overview::{Window, time_label};
use super::{Image, PAUSED_BAND_RGB, blend_rect_px, missing_telemetry_tokens, pixmap_to_image};
use crate::appearance::{ResolvedPalette, TransportDisplay};

type Rgb = (u8, u8, u8);

/// Height of the strip below the Overview graph, in logical pixels.
pub const STRIP_H: f32 = 12.0;
/// Changes closer together than this keep only a short mark, so lines never cover the graph.
const LINE_SPACING: f32 = 36.0;
/// Pointer distance to an event that still means this event.
const REACH: f32 = 6.0;
/// Space above the Overview graph for the badge of a change (to each side) and for its name.
const BADGE: f32 = 9.0;
const MARK_LABEL: f32 = 100.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpanKind {
    Read(TransportKind),
    Missing,
    /// Suspended on purpose for the night display.
    Paused,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Span {
    pub start: f64,
    pub end: f64,
    pub kind: SpanKind,
}

/// A name inside a span that is wide enough for it. Positions are fractions of the time axis.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Label {
    pub x: f32,
    pub width: f32,
    pub text: &'static str,
}

/// A completed change, marked above the Overview graph.
#[derive(Debug, Clone, PartialEq)]
pub struct Mark {
    /// Fraction of the time axis.
    pub x: f32,
    pub to: TransportKind,
    /// "Cloud → Bluetooth", or empty where it has no room.
    pub text: String,
    /// The name stands left of the badge instead of right.
    pub left: bool,
}

#[derive(Debug)]
pub struct TransportHistory {
    start: f64,
    end: f64,
    /// Without overlap and in order, covering the whole range.
    pub spans: Vec<Span>,
    /// Suspended periods. They lie on top of the spans.
    paused: Vec<(f64, f64)>,
    pub events: Vec<ConnectionEvent>,
    /// Time of each reading, starting with the one before the range, and whether it held until the next.
    readings: Vec<(f64, bool)>,
}

pub fn name(kind: TransportKind) -> &'static str {
    match kind {
        TransportKind::Cloud => "Cloud",
        TransportKind::Bluetooth => "Bluetooth",
    }
}

pub fn colour(kind: TransportKind, dark: bool) -> Rgb {
    span_colour(SpanKind::Read(kind), dark).0
}

fn route(c: &TransportChange) -> String {
    format!("{} → {}", name(c.from), name(c.to))
}

/// Whether the mark at `at[i]` is far enough from its neighbours for a full line.
fn stands_alone(at: &[f32], i: usize, spacing: f32) -> bool {
    let near = |j: Option<usize>| j.and_then(|j| at.get(j)).is_some_and(|&other| (other - at[i]).abs() < spacing);
    !near(i.checked_sub(1)) && !near(Some(i + 1))
}

fn span_colour(kind: SpanKind, dark: bool) -> (Rgb, f32) {
    let missing = missing_telemetry_tokens(dark);
    match (kind, dark) {
        (SpanKind::Read(TransportKind::Cloud), true) => ((38, 98, 86), 1.0),
        (SpanKind::Read(TransportKind::Cloud), false) => ((176, 217, 205), 1.0),
        (SpanKind::Read(TransportKind::Bluetooth), true) => ((40, 82, 130), 1.0),
        (SpanKind::Read(TransportKind::Bluetooth), false) => ((178, 206, 236), 1.0),
        (SpanKind::Missing, _) => (missing.strip_fill_rgb, missing.strip_fill_alpha),
        (SpanKind::Paused, true) => (PAUSED_BAND_RGB, 0.26),
        (SpanKind::Paused, false) => (PAUSED_BAND_RGB, 0.24),
    }
}

impl TransportHistory {
    /// `before` is the reading just before the range; `up` whether the connection exists now.
    pub fn new<'e>(
        window: &Window<'_>,
        before: Option<(f64, f32, Acquisition)>,
        events: impl Iterator<Item = &'e ConnectionEvent>,
        up: bool,
    ) -> Self {
        let (start, end) = (window.start, window.end);
        let mut spans: Vec<Span> = Vec::new();
        let mut add = |from: f64, to: f64, kind: SpanKind| {
            let (from, to) = (from.max(start), to.min(end));
            if to <= from {
                return;
            }
            match spans.last_mut() {
                Some(last) if last.kind == kind => last.end = to,
                _ => spans.push(Span { start: from, end: to, kind }),
            }
        };
        let mut readings = Vec::with_capacity(window.samples.len() + 1);
        let mut previous = before.map(|(ts, _, how)| (ts, how));
        if previous.is_none() {
            add(start, window.samples.first().map_or(end, |s| s.timestamp), SpanKind::Missing);
        }
        for s in window.samples.iter().filter(|s| !s.planned_gap) {
            if let Some((ts, how)) = previous {
                let held = window.contiguous(ts, how, s.timestamp);
                readings.push((ts, held));
                add(ts, s.timestamp, if held { SpanKind::Read(how.transport) } else { SpanKind::Missing });
            }
            previous = Some((s.timestamp, s.acquired));
        }
        if let Some((ts, how)) = previous {
            // Without a connection nothing more can arrive, so the last reading is not extended
            let held = up && window.contiguous(ts, how, end);
            readings.push((ts, held));
            add(ts, end, if held { SpanKind::Read(how.transport) } else { SpanKind::Missing });
        }
        Self {
            start,
            end,
            spans,
            paused: window.gaps.iter().copied().filter(|&(a, b)| b > start && a < end).collect(),
            events: events.copied().filter(|e| e.at() <= end).collect(),
            readings,
        }
    }

    fn norm(&self, ts: f64) -> f32 {
        ((ts - self.start) / (self.end - self.start).max(1.0)) as f32
    }

    /// Completed changes of transport within the range.
    pub fn changes(&self) -> impl Iterator<Item = &TransportChange> {
        self.events.iter().filter_map(|e| match e {
            ConnectionEvent::Change(c) if c.completed.is_some_and(|t| t >= self.start) => Some(c),
            _ => None,
        })
    }

    /// Whether the range contains a change of transport that was really made. The first connection, a reconnection over
    /// the same transport, a change that failed, a new interval and missing readings are none.
    pub fn has_change(&self) -> bool {
        self.changes().next().is_some()
    }

    /// The history if `display` has it shown. The one rule for the Overview, the Flyout and their previews.
    pub fn shown_by(self, display: TransportDisplay) -> Option<Self> {
        display.shows(self.has_change()).then_some(self)
    }

    fn kind_at(&self, ts: f64) -> Option<SpanKind> {
        if self.paused.iter().any(|&(a, b)| a <= ts && ts < b) {
            return Some(SpanKind::Paused);
        }
        self.spans.iter().find(|s| s.start <= ts && ts <= s.end).map(|s| s.kind)
    }

    /// Times at which the strip is cut: completed changes, and other events that left no gap.
    fn notches(&self) -> impl Iterator<Item = f64> + '_ {
        self.events
            .iter()
            .filter(|e| {
                matches!(e, ConnectionEvent::Change(c) if c.completed.is_some())
                    || matches!(self.kind_at(e.at()), Some(SpanKind::Read(_)))
            })
            .map(ConnectionEvent::at)
            .filter(|&t| t > self.start && t < self.end)
    }

    /// Fill the strip between `x0` and `x1` (physical pixels) and cut it at the events.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw_strip(&self, pm: &mut Pixmap, x0: f32, x1: f32, y: f32, h: f32, scale: f32, dark: bool, ground: Rgb) {
        let (pw, ph) = (pm.width() as i32, pm.height() as i32);
        // Whole pixels, so that neighbouring spans neither overlap nor leave a seam
        let px = |ts: f64| (x0 + self.norm(ts).clamp(0.0, 1.0) * (x1 - x0)).round();
        let data = pm.data_mut();
        let mut bar = |a: f64, b: f64, y: f32, h: f32, (rgb, alpha): (Rgb, f32)| {
            blend_rect_px(data, pw, ph, px(a), y, px(b) - px(a), h, rgb, alpha);
        };
        for s in &self.spans {
            bar(s.start, s.end, y, h, span_colour(s.kind, dark));
        }
        // Missing readings are hatched where the strip is high enough, so they never pass for a transport
        if h >= 8.0 * scale {
            let (pitch, line) = ((5.0 * scale).round() as i32, scale.round().max(1.0) as i32);
            let missing = missing_telemetry_tokens(dark);
            let (rgb, alpha) = (missing.strip_hatch_rgb, missing.strip_hatch_alpha);
            for s in self.spans.iter().filter(|s| s.kind == SpanKind::Missing) {
                for row in 0..h as i32 {
                    for x in (px(s.start) as i32..px(s.end) as i32).filter(|x| (x + row).rem_euclid(pitch) < line) {
                        blend_rect_px(data, pw, ph, x as f32, y + row as f32, 1.0, 1.0, rgb, alpha);
                    }
                }
            }
        }
        let mut bar = |a: f64, b: f64, y: f32, h: f32, (rgb, alpha): (Rgb, f32)| {
            blend_rect_px(data, pw, ph, px(a), y, px(b) - px(a), h, rgb, alpha);
        };
        // Paused: tinted, with an edge above as in the graph, so it does not rely on colour alone
        let edge = scale.round().max(1.0);
        for &(a, b) in &self.paused {
            bar(a, b, y, h, (ground, 1.0));
            bar(a, b, y, h, span_colour(SpanKind::Paused, dark));
            bar(a, b, y, edge, ((129, 140, 248), 0.75));
        }
        let cut = (1.5 * scale).round().max(1.0);
        for t in self.notches() {
            blend_rect_px(data, pw, ph, px(t) - (cut * 0.5).floor(), y, cut, h, ground, 1.0);
        }
    }

    /// Vertical marks at completed changes, from `top` to `bottom` in physical pixels. They are solid in
    /// the Overview, where each one ends in a badge, and dashed in the flyout.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw_marks(&self, pm: &mut Pixmap, x0: f32, x1: f32, top: f32, bottom: f32, scale: f32, solid: bool, pal: &ResolvedPalette) {
        let at: Vec<f32> =
            self.changes().filter_map(|c| c.completed).map(|t| x0 + self.norm(t) * (x1 - x0)).collect();
        let (pw, ph) = (pm.width() as i32, pm.height() as i32);
        let data = pm.data_mut();
        let line = scale.round().max(1.0);
        let (dash, step) = ((3.0 * scale).round(), (6.0 * scale).round());
        let alpha = if pal.dark { 0.62 } else { 0.70 };
        for (i, &x) in at.iter().enumerate() {
            let from = if stands_alone(&at, i, LINE_SPACING * scale) { top } else { bottom - 7.0 * scale };
            if solid {
                let from = from.round();
                blend_rect_px(data, pw, ph, (x - line * 0.5).round(), from, line, bottom.round() - from, pal.quiet, alpha);
                continue;
            }
            let mut y = bottom - dash;
            while y >= from {
                blend_rect_px(data, pw, ph, (x - line * 0.5).round(), y.round(), line, dash, pal.quiet, alpha);
                y -= step;
            }
        }
    }

    /// Badges for the changes that have a full line, on an axis of `axis` logical pixels. A name is left
    /// out where it would reach another change, another name, the end of the axis or `taken`.
    pub fn marks(&self, axis: f32, taken: Option<(f32, f32)>) -> Vec<Mark> {
        let changes: Vec<_> = self.changes().filter_map(|c| Some((self.norm(c.completed?) * axis, c))).collect();
        let at: Vec<f32> = changes.iter().map(|c| c.0).collect();
        let mut used: Vec<(f32, f32)> = at.iter().map(|x| (x - BADGE, x + BADGE)).chain(taken).collect();
        let mut out = Vec::new();
        for (i, (x, c)) in changes.into_iter().enumerate() {
            if !stands_alone(&at, i, LINE_SPACING) {
                continue;
            }
            let sides = [(false, x + BADGE), (true, x - BADGE - MARK_LABEL)];
            let side = sides.into_iter().find(|&(_, from)| {
                let to = from + MARK_LABEL;
                from >= 0.0 && to <= axis && !used.iter().any(|u| from < u.1 && to > u.0)
            });
            if let Some((_, from)) = side {
                used.push((from, from + MARK_LABEL));
            }
            out.push(Mark {
                x: x / axis,
                to: c.to,
                text: if side.is_some() { route(c) } else { String::new() },
                left: side.is_some_and(|s| s.0),
            });
        }
        out
    }

    /// The strip as its own image, with the same free margin at both ends as the graph above it.
    pub fn strip(&self, width: f32, margin: f32, scale: f32, pal: &ResolvedPalette) -> Image {
        let mut pm = Pixmap::new((width * scale).round().max(1.0) as u32, (STRIP_H * scale).round() as u32).unwrap();
        let (x0, x1, h) = (margin * scale, pm.width() as f32 - margin * scale, pm.height() as f32);
        self.draw_strip(&mut pm, x0, x1, 0.0, h, scale, pal.dark, pal.surface);
        pixmap_to_image(pm)
    }

    /// Names for the parts that have room, given the length of the time axis in logical pixels.
    pub fn labels(&self, axis: f32) -> Vec<Label> {
        let mut cuts: Vec<f64> = self.notches().collect();
        cuts.extend(self.paused.iter().flat_map(|p| [p.0, p.1]));
        cuts.sort_unstable_by(f64::total_cmp);
        let mut out = Vec::new();
        let paused = self.paused.iter().map(|&(start, end)| Span { start, end, kind: SpanKind::Paused });
        for span in self.spans.iter().copied().chain(paused) {
            let (text, need) = match span.kind {
                SpanKind::Read(TransportKind::Cloud) => ("Cloud", 40.0),
                SpanKind::Read(TransportKind::Bluetooth) => ("Bluetooth", 60.0),
                SpanKind::Paused => ("Paused", 46.0),
                SpanKind::Missing => continue,
            };
            let (from, to) = (span.start.max(self.start), span.end.min(self.end));
            // The widest part between two cuts, so a name is never crossed by one
            let inner = cuts.iter().copied().filter(|&c| c > from && c < to);
            let mut edge = from;
            let mut best = (0.0, from);
            for c in inner.chain([to]) {
                if c - edge > best.0 {
                    best = (c - edge, edge);
                }
                edge = c;
            }
            let label = Label { x: self.norm(best.1), width: self.norm(best.1 + best.0) - self.norm(best.1), text };
            if label.width * axis >= need {
                out.push(label);
            }
        }
        out.sort_by(|a, b| a.x.total_cmp(&b.x));
        out
    }

    /// The readings around `ts`: the last one before it, the first one after it, and whether the first
    /// of them held until the second.
    fn around(&self, ts: f64) -> (Option<f64>, Option<f64>, bool) {
        let i = self.readings.partition_point(|r| r.0 < ts);
        let last = i.checked_sub(1).map(|i| self.readings[i]);
        (last.map(|r| r.0), self.readings.get(i).map(|r| r.0), last.is_some_and(|r| r.1))
    }

    /// Time without readings around `ts`, or that there was none.
    fn missing_text(&self, ts: f64) -> String {
        match self.around(ts) {
            (_, _, true) => "No readings missed".into(),
            (Some(a), Some(b), _) if self.paused.iter().any(|&(g0, g1)| a < g1 && b > g0) => {
                "Readings were paused for the night display".into()
            }
            (Some(a), b, _) => format!("{} without readings", format_duration(b.unwrap_or(self.end) - a)),
            (None, ..) => "No earlier readings in this range".into(),
        }
    }

    /// One line for the reading that completed a change, for the graph's own tooltip.
    pub fn change_note(&self, c: &TransportChange) -> String {
        format!("{}, {}", route(c), lower_first(&self.missing_text(c.completed.unwrap_or(c.requested))))
    }

    /// Whether a mark at a change would cross a label that reaches `half` logical pixels to both sides.
    pub fn crosses(&self, x: f32, half: f32, axis: f32) -> bool {
        self.changes().filter_map(|c| c.completed).any(|t| (self.norm(t) - x).abs() * axis < half)
    }

    /// The change closest to `x` (fraction of the axis) within reach of the pointer.
    pub fn change_near(&self, x: f32, axis: f32) -> Option<&TransportChange> {
        self.changes()
            .map(|c| (c, (self.norm(c.completed.unwrap_or(c.requested)) - x).abs() * axis))
            .filter(|(_, d)| *d <= REACH)
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(c, _)| c)
    }

    fn change_text(&self, c: &TransportChange) -> String {
        let route = route(c);
        let requested = format!("Requested {}", time_label(c.requested, true));
        if let Some(done) = c.completed {
            let mut text = format!("{route}\n{requested}");
            if let Some(t) = c.connected {
                text.push_str(&format!("\nConnected {}", time_label(t, true)));
            }
            format!("{text}\nFirst reading {}\n{}", time_label(done, true), self.missing_text(done))
        } else if let Some(t) = c.abandoned {
            let missing = self.missing_text(c.requested);
            format!("{route} did not complete\n{requested}\nBack to {} {}\n{missing}", name(c.from), time_label(t, true))
        } else {
            let state = match c.connected {
                Some(t) => format!("Connected {}, no reading yet", time_label(t, true)),
                None => "Not connected yet".into(),
            };
            format!("Switching to {}\n{requested}\n{state}", name(c.to))
        }
    }

    fn loss_text(&self, l: &ConnectionLoss) -> String {
        let what = match l.cause {
            LossCause::Requested => "disconnected on request",
            LossCause::Resume => "connection lost while the computer slept",
            LossCause::Unexpected => "connection lost",
        };
        let mut text = format!("{} {what}\n{}", name(l.transport), time_label(l.at, true));
        if let Some(t) = l.restored {
            text.push_str(&format!(", back {}", time_label(t, true)));
        }
        format!("{text}\n{}", self.missing_text(l.at))
    }

    fn event_text(&self, e: &ConnectionEvent) -> String {
        match e {
            ConnectionEvent::Change(c) => self.change_text(c),
            ConnectionEvent::Loss(l) => self.loss_text(l),
            ConnectionEvent::Polling(p) => format!(
                "{} polling changed\n{}\nFrom every {} s to every {} s",
                name(p.transport),
                time_label(p.at, true),
                p.from_s,
                p.to_s
            ),
        }
    }

    /// Explain the strip at `x` (fraction of the axis): the nearest event within reach, else the span.
    pub fn describe(&self, x: f32, axis: f32) -> String {
        let ts = self.start + f64::from(x) * (self.end - self.start);
        let distance = |e: &ConnectionEvent| (self.norm(e.at()) - x).abs() * axis;
        let near = |e: &&ConnectionEvent| e.at() >= self.start && distance(e) <= REACH;
        if let Some(e) = self.events.iter().filter(near).min_by(|a, b| distance(a).total_cmp(&distance(b))) {
            let others = self.events.iter().filter(near).count() - 1;
            let more = match others {
                0 => String::new(),
                1 => "\n1 more event here. Choose a shorter range.".into(),
                n => format!("\n{n} more events here. Choose a shorter range."),
            };
            return self.event_text(e) + &more;
        }
        let period = |a: f64, b: f64| {
            let from = if a <= self.start { "Earlier".into() } else { time_label(a, true) };
            let to = if b >= self.end { "now".into() } else { time_label(b, true) };
            format!("{from} to {to}")
        };
        if let Some(&(a, b)) = self.paused.iter().find(|&&(a, b)| a <= ts && ts < b) {
            return format!("Readings paused for the night display\n{}", period(a, b));
        }
        let Some(span) = self.spans.iter().find(|s| s.start <= ts && ts <= s.end) else {
            return String::new();
        };
        match span.kind {
            SpanKind::Read(kind) => format!("{}\n{}", name(kind), period(span.start, span.end)),
            _ => self.gap_text(ts, &period(span.start, span.end)),
        }
    }

    /// A stretch without readings: the event that began in it, or that the connection itself stayed up.
    fn gap_text(&self, ts: f64, period: &str) -> String {
        let (last, next, _) = self.around(ts);
        let Some(from) = last else { return format!("No readings\n{period}") };
        let to = next.unwrap_or(self.end);
        // The change that ends this gap, or whatever began in it
        let cause = self.events.iter().rev().find(|e| match e {
            ConnectionEvent::Change(c) => c.requested >= from && c.requested <= to,
            ConnectionEvent::Loss(l) => l.at >= from && l.at <= to,
            ConnectionEvent::Polling(_) => false,
        });
        match cause {
            Some(e) => self.event_text(e),
            None => format!("No readings for {}\n{period}\nThe connection stayed up", format_duration(to - from)),
        }
    }
}

/// For a sentence that goes on inside another one.
pub fn lower_first(s: &str) -> String {
    let mut chars = s.chars();
    chars.next().map_or_else(String::new, |c| c.to_lowercase().chain(chars).collect())
}
