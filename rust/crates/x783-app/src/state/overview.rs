use crate::power_viz::detect_latest_power_event;
use super::*;
use crate::appearance::OverviewStyle;
use crate::power_viz::overview::{self, Window};
use crate::power_viz::transport::{self, Label};

#[derive(Default)]
pub(super) struct Inspector {
    hits: Vec<overview::Hit>,
    samples: Vec<ChartSample>,
    selected: Option<f64>,
    port: Option<usize>,
    /// Shown range in seconds, and the least distance at which a reading is picked up.
    seconds: f64,
    min_tolerance: f32,
    /// What the transport strip shows, while it is shown.
    transport: Option<TransportHistory>,
    /// Pointer position on the strip.
    strip_at: Option<f32>,
    /// Length of the time axis in logical pixels.
    axis: f32,
}

impl AppController {
    /// Colours of the Dashboard. The port colours are the assigned ones, as in the Flyout.
    pub(super) fn overview_palette(&self) -> ResolvedPalette {
        self.overview_palette_in(self.dark)
    }

    pub(super) fn overview_palette_in(&self, dark: bool) -> ResolvedPalette {
        let mut pal = self.appearance.resolved_palette(Some(dark));
        pal.mapping = ColourMapping::ByPort;
        pal.stops = self.appearance.graph_palette.stops(dark);
        pal.window_bg = if dark {
            (13, 16, 21)
        } else {
            (238, 241, 244)
        };
        pal.surface = if dark {
            (22, 26, 33)
        } else {
            (255, 255, 255)
        };
        pal.glass = if dark {
            (16, 20, 26)
        } else {
            (238, 241, 244)
        };
        pal.rule = if dark {
            (42, 48, 57)
        } else {
            (220, 225, 231)
        };
        pal.track = if dark {
            (49, 57, 68)
        } else {
            (215, 222, 229)
        };
        pal.ink = if dark {
            (244, 246, 249)
        } else {
            (22, 32, 42)
        };
        pal.quiet = if dark {
            (160, 172, 187)
        } else {
            (83, 96, 112)
        };
        pal.accent = if dark {
            (99, 235, 192)
        } else {
            (0, 142, 116)
        };
        pal
    }

    pub fn clear_inspector(&mut self) {
        self.inspector = Inspector::default();
    }

    pub fn inspect_overview(&mut self, win: &FullDashboardWindow, nx: Option<f32>, delta: i32) {
        let data = &mut self.inspector;
        let hits = &data.hits;
        // Half of the time a reading holds, so nothing is reported in the middle of a gap
        let near = |i: usize, x: f32| {
            let held = data.samples[hits[i].index].acquired.gap_limit_s();
            (hits[i].x - x).abs() <= ((held * 0.5 / data.seconds) as f32).max(data.min_tolerance)
        };
        let index = if let Some(x) = nx {
            let right = hits.partition_point(|h| h.x < x);
            [right.checked_sub(1), Some(right)]
                .into_iter()
                .flatten()
                .filter(|&i| x >= 0. && i < hits.len() && near(i, x))
                .min_by(|&a, &b| (hits[a].x - x).abs().total_cmp(&(hits[b].x - x).abs()))
        } else if hits.is_empty() {
            None
        } else {
            let pos = data.selected.map_or(hits.len() - 1, |ts| {
                hits.partition_point(|h| data.samples[h.index].timestamp < ts)
            });
            Some(
                pos.saturating_add_signed(delta as isize)
                    .min(hits.len() - 1),
            )
        };
        let Some(hit) = index.map(|i| &hits[i]) else {
            data.selected = None;
            win.set_scrub_text(SharedString::new());
            return;
        };
        let sample = &data.samples[hit.index];
        data.selected = Some(sample.timestamp);
        let watts = data.port.map_or(sample.total, |i| sample.ports[i]);
        let mut tip = format!(
            "{}{}     {watts:.1} W",
            if hit.bucket { "Peak · " } else { "" },
            overview::time_label(sample.timestamp, true)
        );
        let readings = self
            .telemetry
            .history
            .electrical_at(sample.timestamp)
            .unwrap_or_default();
        if let Some(p) = data.port
            && let Some(r) = readings.get(p)
            && watts > 0.
        {
            let proto = r
                .protocol
                .and_then(x783_protocol::handshake_protocol_name)
                .filter(|s| *s != "None")
                .unwrap_or("");
            tip.push_str(&format!("\n{proto}   {:.1} V · {:.1} A", r.volts, r.amps));
        }
        if data.port.is_none() {
            for (i, w) in sample.ports.iter().enumerate().filter(|(_, w)| **w > 0.) {
                let proto = readings
                    .get(i)
                    .and_then(|r| r.protocol)
                    .and_then(x783_protocol::handshake_protocol_name)
                    .filter(|s| *s != "None")
                    .unwrap_or("");
                tip.push_str(&format!(
                    "\n{}  {proto}     {w:.1} W",
                    PortIdentity::for_record(i).short
                ));
            }
        }
        if watts == 0. {
            tip.push_str("\nIdle");
        }
        if let Some(t) = &data.transport
            && let Some(c) = t.change_near(hit.x, data.axis)
        {
            tip.push_str(&format!("\n{}", t.change_note(c)));
        }
        // The centre of a bin at the edge of the range can lie just outside it
        win.set_scrub_x(hit.x.clamp(0., 1.));
        win.set_scrub_y(hit.y);
        win.set_scrub_text(tip.into());
    }

    /// Explain the transport strip below the graph at `nx`, or stop with a negative position.
    pub fn inspect_transport(&mut self, win: &FullDashboardWindow, nx: f32) {
        let data = &mut self.inspector;
        data.strip_at = (nx >= 0.).then_some(nx.min(1.));
        let text = match (&data.transport, data.strip_at) {
            (Some(t), Some(x)) => t.describe(x, data.axis),
            _ => String::new(),
        };
        win.set_strip_x(nx.clamp(0., 1.));
        win.set_strip_text(text.into());
    }

    pub(super) fn sync_overview(
        &mut self,
        win: &FullDashboardWindow,
        pal: &ResolvedPalette,
        window: Window<'_>,
        scale: f32,
    ) {
        let poll = self.settings.effective_poll_interval();
        let health = win.get_health();
        let live = health == UiHealth::Live as i32;
        let stale = health == UiHealth::Stale as i32;
        let cadence = overview::observed_cadence(window.samples).unwrap_or(poll);
        let age = window
            .samples
            .iter()
            .rev()
            .find(|s| !s.planned_gap)
            .map(|s| (window.end - s.timestamp).max(0.));
        let fresh = live && age.is_some_and(|dt| dt <= cadence * 1.5 + 2.0);
        win.set_reading_age(match age {
            Some(dt) if stale => {
                format!("Delayed · last reading {dt:.0}s ago").into()
            }
            Some(dt) if live && !fresh => {
                format!("Waiting · last reading {dt:.0}s ago").into()
            }
            Some(dt) if live => {
                let cadence_r = cadence.round() as u64;
                let poll_r = poll.round() as u64;
                if cadence_r != poll_r {
                    format!("Updated {dt:.0}s ago · ~{cadence_r}s cadence").into()
                } else {
                    format!("Updated {dt:.0}s ago · ~{poll_r}s interval").into()
                }
            }
            _ => SharedString::new(),
        });
        let size = (win.get_plot_w().max(120.), win.get_plot_h().max(64.), scale);
        let axis = size.0 - 16.;
        let transport = self.appearance.overview_transport.then(|| self.transport_history(&window));
        let labels = transport.as_ref().map(|t| Self::label_rows(t, axis)).unwrap_or_default();
        if let Some(t) = &transport {
            win.set_transport_strip(t.strip(size.0, 8., scale, pal));
            win.set_transport_summary(Self::transport_summary(t));
        }
        update_rows(win.get_transport_labels(), labels, |m| win.set_transport_labels(m));

        let timing = overview::Timing {
            fresh,
            stale,
            before: self
                .telemetry
                .history
                .before(window.start, self.inspected_port),
            transport: transport.as_ref(),
        };
        let stats = window.stats(self.inspected_port);
        let (average, peak) = Self::range_texts(&stats);
        win.set_overview_average(average);
        win.set_overview_peak(peak);
        win.set_graph_message(Self::range_message(&stats, self.ui_health()).into());

        // The right rail is always charger-wide, independent of isolation and zoom.
        let cutoff = window.end - 3600.;
        let energy = window.summarize(
            self.telemetry
                .history
                .totals_since(cutoff)
                .map(|(ts, w, acquired)| (ts, Some(w as f32), acquired)),
        );
        // Unmeasured by nature: up to one interval at each end of the hour
        let mut held = self.telemetry.history.totals_since(cutoff).map(|(.., how)| how.gap_limit_s());
        let ends = held.next().map_or(0., |first| held.last().map_or(first, |last| last.max(first)));
        // The last hour and the open sessions, whatever range the graph shows.
        win.set_hour_energy(if energy.seconds > 0. {
            format!("{:.2} Wh", energy.watt_seconds / 3600.).into()
        } else {
            "—".into()
        });
        win.set_hour_peak(energy.peak.map_or_else(|| "—".into(), |p| format!("{p:.1} W").into()));
        win.set_hour_coverage(
            if energy.seconds <= 0. {
                "None in the last hour".to_string()
            } else if energy.seconds + ends < 3600. {
                format!("Partial · {} of 60 min", ((energy.seconds / 60.).floor() as u32).clamp(1, 59))
            } else {
                "Complete · 60 min".to_string()
            }
            .into(),
        );
        let (label, sessions) = self.open_sessions_text();
        win.set_open_sessions_label(label.into());
        win.set_open_sessions(sessions.into());

        let fixed = self.appearance.y_scale_mode == YAxisScaleMode::Fixed300W;
        let style = self.appearance.overview_style;
        let chart = overview::render(
            &window,
            self.inspected_port,
            style,
            pal,
            fixed,
            stats.peak.unwrap_or(0.),
            size,
            timing,
        );
        win.set_viz_image(chart.image);
        update_rows(win.get_graph_ticks(), chart.labels, |m| win.set_graph_ticks(m));
        update_rows(win.get_graph_times(), chart.times, |m| win.set_graph_times(m));
        win.set_graph_style(style as i32);
        win.set_graph_palette(self.appearance.graph_palette as i32);

        // Show a single observed protocol transition if it fits. Fall back to a measured step.
        win.set_event_summary_text(SharedString::new());
        let mut taken = None;
        if !fixed && style != OverviewStyle::Bars {
            let event = detect_latest_power_event(window.samples);
            let mut fallback = None;
            for h in chart.hits.iter().rev() {
                let i = h.index;
                if i == 0
                    || h.x * size.0 < 80.
                    || (1. - h.x) * size.0 < 85.
                    || h.y * (size.1 - 16.) < 50.
                    // The label must not lie on the mark of a change
                    || transport.as_ref().is_some_and(|t| t.crosses(h.x, 46., axis))
                {
                    continue;
                }
                let (a, b) = (&window.samples[i - 1], &window.samples[i]);
                if !window.continuous(a, b) {
                    continue;
                }
                let details = |ts| self.telemetry.history.electrical_at(ts).unwrap_or_default();
                let transition = details(a.timestamp)
                    .iter()
                    .zip(details(b.timestamp))
                    .enumerate()
                    .find_map(|(p, (old, new))| {
                        if self.inspected_port.is_some_and(|idx| idx != p)
                            || old.protocol == new.protocol
                            || a.ports[p] <= 0.
                            || b.ports[p] <= 0.
                        {
                            return None;
                        }
                        let before = x783_protocol::handshake_protocol_name(old.protocol?)?;
                        let after = x783_protocol::handshake_protocol_name(new.protocol?)?;
                        if before == "None" || after == "None" {
                            return None;
                        }
                        Some(format!(
                            "{} · {before} → {after}",
                            PortIdentity::for_record(p).short
                        ))
                    });
                if let Some(label) = transition {
                    fallback = Some((h, label));
                    break;
                }
                if let Some((idx, _, txt)) = &event
                    && *idx == i
                    && let Some((_, description)) = txt.split_once("  ·  ")
                    && self
                        .inspected_port
                        .is_none_or(|p| description.starts_with(&PortIdentity::for_record(p).short))
                {
                    fallback = Some((
                        h,
                        description
                            .split("   ")
                            .next()
                            .unwrap_or_default()
                            .to_owned(),
                    ));
                }
            }
            if let Some((h, description)) = fallback {
                win.set_event_x(h.x);
                win.set_event_y(h.y);
                let lift = event_lift(&chart.hits, h, size);
                win.set_event_lift(lift);
                // Its text, 144 wide, can reach up to the names of the changes above the graph
                if h.y * (size.1 - 16.) - 24. - lift < 0. {
                    taken = Some((h.x * axis - 72., h.x * axis + 72.));
                }
                win.set_event_summary_text(description.into());
            }
        }

        let marks = transport.as_ref().map(|t| Self::mark_rows(t, axis, taken, pal.dark)).unwrap_or_default();
        update_rows(win.get_transport_marks(), marks, |m| win.set_transport_marks(m));

        let selected = self
            .inspector
            .selected
            .filter(|_| self.inspected_port == self.inspector.port);
        self.inspector = Inspector {
            hits: chart.hits,
            samples: window.samples.to_vec(),
            selected,
            port: self.inspected_port,
            seconds: window.end - window.start,
            min_tolerance: if style == OverviewStyle::Bars { 4. / size.0 } else { 0. },
            transport,
            strip_at: self.inspector.strip_at,
            axis,
        };
        let strip_at = self.inspector.strip_at.unwrap_or(-1.);
        self.inspect_transport(win, strip_at);
        if let Some(ts) = selected
            && self
                .inspector
                .hits
                .iter()
                .any(|h| window.samples[h.index].timestamp == ts)
        {
            self.inspect_overview(win, None, 0);
        } else {
            self.inspect_overview(win, Some(-1.), 0);
        }
    }
}

impl AppController {
    /// Keep what the flyout's strip shows, and explain it again if the pointer rests on it.
    pub(super) fn show_flyout_transport(
        &mut self,
        win: &QuickFlyoutWindow,
        history: Option<TransportHistory>,
        axis: Option<(f32, f32)>,
    ) {
        self.flyout_strip = history.zip(axis.map(|(x0, x1)| x1 - x0));
        win.set_transport_strip(self.flyout_strip.is_some());
        if let Some((t, _)) = &self.flyout_strip {
            let (x0, x1) = axis.unwrap_or_default();
            win.set_strip_x0(x0);
            win.set_strip_w(x1 - x0);
            win.set_transport_summary(Self::transport_summary(t));
        }
        self.inspect_flyout_transport(win);
    }

    /// Explain the flyout's strip at the pointer.
    pub fn inspect_flyout_transport(&self, win: &QuickFlyoutWindow) {
        let at = win.get_strip_at();
        win.set_strip_text(match &self.flyout_strip {
            Some((t, axis)) if at >= 0. => t.describe(at.min(1.), *axis).into(),
            _ => SharedString::new(),
        });
    }

    /// Average and peak of the range.
    pub(super) fn range_texts(stats: &overview::Stats) -> (SharedString, SharedString) {
        let average = (stats.seconds > 0.).then(|| stats.watt_seconds / stats.seconds);
        (
            average.map_or_else(|| "—".into(), |w| format!("{w:.1} W").into()),
            stats.peak.map_or_else(|| "—".into(), |w| format!("{w:.1} W").into()),
        )
    }

    /// Text in the graph when there is nothing to draw.
    pub(super) fn range_message(stats: &overview::Stats, health: UiHealth) -> &'static str {
        match stats.peak {
            None if health as i32 >= 2 => "No readings in this range",
            None => "Waiting for readings",
            Some(0.) => "No power drawn",
            _ => "",
        }
    }

    /// Names in the strip.
    pub(super) fn label_rows(t: &TransportHistory, axis: f32) -> Vec<TransportLabelData> {
        let row = |Label { x, width, text }| TransportLabelData { x, width, text: text.into() };
        t.labels(axis).into_iter().map(row).collect()
    }

    /// Changes above the graph, with their names where `taken` leaves room.
    pub(super) fn mark_rows(
        t: &TransportHistory,
        axis: f32,
        taken: Option<(f32, f32)>,
        dark: bool,
    ) -> Vec<TransportMarkData> {
        t.marks(axis, taken)
            .into_iter()
            .map(|m| TransportMarkData {
                x: m.x,
                text: m.text.into(),
                left: m.left,
                fill: ResolvedPalette::slint_color(transport::colour(m.to, dark)),
            })
            .collect()
    }

    /// The strip in words, for assistive technology.
    pub(super) fn transport_summary(t: &TransportHistory) -> SharedString {
        let mut used: Vec<&str> = Vec::new();
        for s in &t.spans {
            if let transport::SpanKind::Read(kind) = s.kind
                && !used.contains(&transport::name(kind))
            {
                used.push(transport::name(kind));
            }
        }
        if used.is_empty() {
            return "No readings in this range".into();
        }
        let changes = match t.changes().count() {
            0 => "no change".into(),
            1 => "1 change".into(),
            n => format!("{n} changes"),
        };
        format!("Readings over {}, {changes}", used.join(" and ")).into()
    }
}

/// Height of an event label's leader line: the usual 28 px, or enough to clear the highest part of
/// the trace beneath the label, without leaving the plot.
fn event_lift(hits: &[overview::Hit], at: &overview::Hit, size: (f32, f32, f32)) -> f32 {
    const HALF_LABEL: f32 = 42.0;
    let depth = size.1 - 16.;
    let reach = HALF_LABEL / size.0;
    let (from, to) = (at.x - reach, at.x + reach);
    let highest = hits
        .windows(2)
        .filter(|w| w[1].x > w[0].x && w[1].x >= from && w[0].x <= to)
        .flat_map(|w| {
            let y = |x: f32| w[0].y + (w[1].y - w[0].y) * (x - w[0].x) / (w[1].x - w[0].x);
            [y(w[0].x.max(from)), y(w[1].x.min(to))]
        })
        .fold(at.y, f32::min);
    let clear = (at.y - highest) * depth + 8.;
    clear.max(28.).min((at.y * depth - 20.).max(28.)).round()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(x: f32, y: f32) -> overview::Hit {
        overview::Hit { x, y, index: 0, bucket: false }
    }

    #[test]
    fn event_labels_clear_the_trace_and_stay_in_the_plot() {
        let size = (600., 216., 1.);
        let flat = [hit(0.4, 0.5), hit(0.5, 0.5), hit(0.6, 0.5)];
        assert_eq!(event_lift(&flat, &flat[1], size), 28.);
        // Falls from 0.2 to 0.5 just left of the event: 60 px higher, plus 8 px of clearance.
        let step = [hit(0.4, 0.2), hit(0.46, 0.2), hit(0.5, 0.5), hit(0.6, 0.5)];
        assert_eq!(event_lift(&step, &step[2], size), 68.);
        // A high trace farther away than the label reaches does not matter.
        let far = [hit(0.1, 0.1), hit(0.2, 0.5), hit(0.5, 0.5), hit(0.6, 0.5)];
        assert_eq!(event_lift(&far, &far[2], size), 28.);
        // Never above the top of the plot.
        let top = [hit(0.45, 0.0), hit(0.5, 0.3), hit(0.6, 0.3)];
        assert_eq!(event_lift(&top, &top[1], size), 40.);
    }
}
