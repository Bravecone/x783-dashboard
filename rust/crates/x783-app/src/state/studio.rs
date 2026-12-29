//! The previews of the Appearance workspace.
//!
//! They are drawn from the fixed readings in `preview.rs` with the renderers and wording of the real
//! Overview and Flyout. Nothing here reads telemetry, history or the port selected on the Dashboard, and
//! nothing here writes: the only input besides the example is the user's appearance settings.

use super::*;
use crate::IconOptionData;
use crate::appearance::OverviewStyle;
use crate::power_viz::overview::{self, Timing};
use crate::preview::{Example, ExampleData};
use crate::{FlyoutPreviewData, OverviewPreviewData, Studio, TrayStateData};

const OVERVIEW: i32 = 0;
const FLYOUT: i32 = 1;
const COLOURS: i32 = 2;

/// Everything the previews depend on. While it stays the same there is nothing to draw.
#[derive(PartialEq)]
pub(super) struct Drawn {
    section: i32,
    example: Example,
    port: Option<usize>,
    /// Graph of the Overview, of the Flyout, and of a theme sample, in logical pixels.
    sizes: [(f32, f32); 3],
    scale: f32,
    dark: bool,
    appearance: AppearanceSettings,
}

impl AppController {
    /// Draw the open section again if anything it shows has changed.
    pub fn sync_studio(&mut self, win: &FullDashboardWindow) {
        let studio = win.global::<Studio>();
        if win.get_active_tab() != 1 {
            if self.studio_drawn.take().is_some() {
                Self::release_studio(&studio);
            }
            return;
        }
        let section = studio.get_section();
        let drawn = Drawn {
            section,
            // Only the first two sections offer a choice of examples
            example: if section <= FLYOUT { Example::from_index(studio.get_example()) } else { Example::SeveralPorts },
            port: match section {
                OVERVIEW | FLYOUT => usize::try_from(studio.get_port()).ok().filter(|p| *p < PORT_COUNT),
                COLOURS => self.editing_colour_slot.checked_sub(1),
                _ => None,
            },
            sizes: [
                (studio.get_plot_w().max(120.0), studio.get_plot_h().max(64.0)),
                (studio.get_fly_w().max(220.0), studio.get_fly_h().max(60.0)),
                (studio.get_sample_w().max(120.0), studio.get_sample_h().max(12.0)),
            ],
            scale: Self::effective_window_scale(win.window().scale_factor()),
            dark: self.dark,
            appearance: self.appearance.clone(),
        };
        // A new window has not been given anything yet
        let new_window = studio.get_examples().row_count() == 0;
        if !new_window && self.studio_drawn.as_ref() == Some(&drawn) {
            return;
        }
        if new_window {
            let names: Vec<SharedString> = Example::ALL.iter().map(|e| e.label().into()).collect();
            studio.set_examples(ModelRc::new(VecModel::from(names)));
        }

        let data = ExampleData::new(drawn.example);
        match section {
            OVERVIEW => {
                studio.set_overview(self.overview_preview(&data, &drawn));
                studio.set_graph_thumbs(model(self.graph_thumbs(drawn.scale)));
            }
            FLYOUT => {
                studio.set_flyout(self.flyout_preview(&data, &drawn));
                studio.set_viz_thumbs(model(self.viz_thumbs(drawn.scale)));
            }
            COLOURS => {
                studio.set_overview(self.overview_preview(&data, &drawn));
                studio.set_flyout(self.flyout_preview(&data, &drawn));
            }
            _ => {
                studio.set_overview(self.overview_preview(&data, &drawn));
                self.show_theme_samples(&studio, &data, &drawn);
                win.set_icon_options(model(Self::icon_options(drawn.scale)));
            }
        }
        self.studio_drawn = Some(drawn);
    }

    /// Pictures are kept only while the page is open.
    fn release_studio(studio: &Studio) {
        studio.set_overview(OverviewPreviewData::default());
        studio.set_flyout(FlyoutPreviewData::default());
        studio.set_graph_thumbs(ModelRc::default());
        studio.set_viz_thumbs(ModelRc::default());
        studio.set_dark_graph(slint::Image::default());
        studio.set_light_graph(slint::Image::default());
        studio.set_tray_states(ModelRc::default());
    }

    /// The history of the example, when the chosen setting would show it.
    fn example_history(&self, data: &ExampleData) -> Option<TransportHistory> {
        data.transport_history().shown_by(self.appearance.overview_history)
    }

    fn overview_preview(&self, data: &ExampleData, drawn: &Drawn) -> OverviewPreviewData {
        let (port, health) = (drawn.port, data.example.health());
        let pal = self.overview_palette_in(drawn.dark);
        let window = data.window();
        let (tiles, watts, total, active) = Self::tiles_of(Some(&data.ports), &pal, None);
        let (cap, number, has_unit, ..) = Self::compute_hero_metrics(
            port, &|| PAUSED.into(), health, &watts, total, &data.samples, data.end, &data.gaps, None, None,
        );
        let (w, h) = drawn.sizes[0];
        let axis = w - 16.0;
        let transport = self.example_history(data);
        let chart = self.example_chart(data, port, self.appearance.overview_style, &pal, (w, h, drawn.scale));
        let stats = window.stats(port);
        let (average, peak) = Self::range_texts(&stats);
        let (lead, note) = Self::reading_note(health, port, no_reading(health).then_some(cap), &tiles, active, false);
        OverviewPreviewData {
            pal: Self::palette_data(&pal, health, port),
            health: health as i32,
            title: port.map_or_else(|| "All ports".into(), |p| tiles[p].label.clone()),
            accent: ResolvedPalette::slint_color(port.map_or(pal.accent, |p| pal.ports[p])),
            watts: number.into(),
            has_unit,
            lead,
            note,
            strip_shown: transport.is_some(),
            average,
            peak,
            trace: chart.image,
            ticks: ModelRc::new(VecModel::from(Self::spaced_labels(chart.labels, h))),
            times: ModelRc::new(VecModel::from(chart.times)),
            message: crate::power_viz::overview::graph_empty_message(&window, port, None, health).into(),
            strip: transport.as_ref().map(|t| t.strip(w, 8.0, drawn.scale, &pal)).unwrap_or_default(),
            strip_labels: model(transport.as_ref().map(|t| Self::label_rows(t, axis)).unwrap_or_default()),
            strip_marks: model(transport.as_ref().map(|t| Self::mark_rows(t, axis, None, pal.dark)).unwrap_or_default()),
            strip_summary: transport.as_ref().map(Self::transport_summary).unwrap_or_default(),
            ports: model(tiles),
        }
    }

    /// A preview can be lower than the graph of the page ever is. Leaves out the labels that would touch.
    fn spaced_labels(mut labels: Vec<SharedString>, height: f32) -> Vec<SharedString> {
        let steps = labels.len().saturating_sub(1).max(1);
        let every = (1..=steps).find(|n| steps.is_multiple_of(*n) && height / steps as f32 * *n as f32 >= 15.0).unwrap_or(steps);
        for (_, label) in labels.iter_mut().enumerate().filter(|(i, _)| i % every != 0) {
            *label = SharedString::default();
        }
        labels
    }

    fn flyout_preview(&self, data: &ExampleData, drawn: &Drawn) -> FlyoutPreviewData {
        let (port, health) = (drawn.port, data.example.health());
        let style = self.appearance.visualization;
        let pal = self.appearance.resolved_palette(Some(drawn.dark));
        let sparks = style.uses_port_sparklines().then_some((&data.samples[..], data.start, data.end));
        let (tiles, watts, total, active) = Self::tiles_of(Some(&data.ports), &pal, sparks);
        let (cap, number, has_unit, _, load, _, free) = Self::compute_hero_metrics(
            port, &|| PAUSED.into(), health, &watts, total, &data.samples, data.end, &data.gaps, None, None,
        );
        let (w, h) = drawn.sizes[1];
        let (out, strip) = self.example_viz(data, style, port, &pal, (w, h, drawn.scale));
        let strip = strip.zip(out.axis);
        let whole = data.window().stats(None);
        let (summary_lead, summary) = match port {
            Some(p) => Self::port_summary(&tiles[p], no_reading(health)),
            None if health == UiHealth::Paused => (String::new(), PAUSED_REASON.into()),
            None => (
                format!("Peak {:.1} W in the last hour", whole.peak.unwrap_or(0.0)),
                format!("Session {:.2} Wh", whole.watt_seconds / 3600.0),
            ),
        };
        let (age, age_note) =
            Self::reading_age(health, &data.samples, data.end, &|at| overview::time_label(at, false));
        let (lead, note) = Self::reading_note(health, port, no_reading(health).then_some(cap), &tiles, active, true);
        let (connection, connection_state) = data.example.connection();
        FlyoutPreviewData {
            pal: Self::palette_data(&pal, health, port),
            health: health as i32,
            viz_image: out.image,
            y_max: out.y_max_label.into(),
            peak: Self::range_peak_text(&data.samples, out.peak_watts),
            watts: number.into(),
            has_unit,
            unit_accent: port.map_or_else(|| ResolvedPalette::slint_color(pal.accent), |p| tiles[p].accent),
            load: load.into(),
            free: free.into(),
            lead,
            note,
            connection: connection.into(),
            connection_state: connection_state.into(),
            age: age.into(),
            age_note: age_note.into(),
            message: if style.supports_history_scrub() {
                crate::power_viz::overview::graph_empty_message(&data.window(), port, None, health).into()
            } else {
                SharedString::new()
            },
            summary_lead: summary_lead.into(),
            summary: summary.into(),
            ports: model(tiles),
            strip: strip.is_some(),
            strip_x0: strip.as_ref().map_or(0.0, |(_, (x0, _))| *x0),
            strip_w: strip.as_ref().map_or(0.0, |(_, (x0, x1))| x1 - x0),
            strip_summary: strip.as_ref().map(|(t, _)| Self::transport_summary(t)).unwrap_or_default(),
        }
    }

    /// The Dashboard in both themes, and the icon beside the clock in every state.
    fn show_theme_samples(&self, studio: &Studio, data: &ExampleData, drawn: &Drawn) {
        let (w, h) = drawn.sizes[2];
        for dark in [true, false] {
            let pal = self.overview_palette_in(dark);
            let colours = Self::palette_data(&pal, UiHealth::Live, None);
            let graph = self.example_chart(data, None, self.appearance.overview_style, &pal, (w, h, drawn.scale)).image;
            let ports = model(pal.ports.iter().map(|c| ResolvedPalette::slint_color(*c)).collect());
            if dark {
                studio.set_dark_pal(colours);
                studio.set_dark_graph(graph);
                studio.set_dark_ports(ports);
            } else {
                studio.set_light_pal(colours);
                studio.set_light_graph(graph);
                studio.set_light_ports(ports);
            }
        }
        let icon = self.appearance.icon_choice;
        let px = (24.0 * drawn.scale).round() as u32;
        let total = data.ports.total_watts as f32;
        let states = [
            ("Live", UiHealth::Live),
            ("Delayed", UiHealth::Stale),
            ("Paused", UiHealth::Paused),
            ("Connecting", UiHealth::Connecting),
            ("Offline", UiHealth::Unavailable),
            ("Not connected", UiHealth::Disconnected),
        ]
        .map(|(name, health)| TrayStateData {
            name: name.into(),
            icon: render_dynamic_tray_image(icon, px, total, health),
        });
        studio.set_tray_states(model(states.into()));
        studio.set_icon_name(icon.name().into());
    }

    fn icon_options(scale: f32) -> Vec<IconOptionData> {
        let option = |ic: AppIconChoice| IconOptionData {
            id: ic.index(),
            name: ic.name().into(),
            subtitle: ic.subtitle().into(),
            // The size it has on the page, so that no pixel is dropped
            preview: render_brand_icon_image(ic, (42.0 * scale).round() as u32),
        };
        AppIconChoice::ALL.map(option).into()
    }

    fn example_chart(
        &self,
        data: &ExampleData,
        port: Option<usize>,
        style: OverviewStyle,
        pal: &ResolvedPalette,
        size: (f32, f32, f32),
    ) -> overview::Chart {
        let window = data.window();
        let transport = self.example_history(data);
        overview::render(
            &window,
            port,
            style,
            pal,
            self.appearance.y_scale_mode == YAxisScaleMode::Fixed300W,
            window.stats(port).peak.unwrap_or(0.0),
            size,
            Timing {
                fresh: data.example.health() == UiHealth::Live,
                stale: false,
                before: data.samples.first().map(|s| (data.start, port.map_or(s.total, |p| s.ports[p]), s.acquired)),
                transport: transport.as_ref(),
            },
        )
    }

    fn example_viz(
        &self,
        data: &ExampleData,
        style: VizStyle,
        port: Option<usize>,
        palette: &ResolvedPalette,
        (logical_w, logical_h, scale): (f32, f32, f32),
    ) -> (PowerVizOutput, Option<TransportHistory>) {
        let watts: [f32; PORT_COUNT] = std::array::from_fn(|p| data.ports.ports[p].watts as f32);
        let of = |ports: &[f32; PORT_COUNT]| port.map_or_else(|| ports.iter().sum(), |p| ports[p]);
        let peak = data.samples.iter().map(|s| of(&s.ports)).fold(of(&watts), f32::max);
        // A scale of its own: the one of the real Flyout remembers what it showed before
        let mode = self.appearance.y_scale_mode;
        let (y_max, ..) = AdaptiveScaleTracker::default().update(peak, port, mode, true);
        let transport = style
            .supports_history_scrub()
            .then(|| data.transport_history())
            .and_then(|t| t.shown_by(self.appearance.flyout_history));
        let out = render_power_viz(&PowerVizInput {
            style,
            palette,
            health: data.example.health(),
            current_ports: watts,
            samples: &data.samples,
            window_start: data.start,
            window_end: data.end,
            planned_gaps: &data.gaps,
            before: None,
            transport: transport.as_ref(),
            inspected_port: port,
            y_scale_mode: mode,
            y_max_override: Some(y_max),
            pixel_pitch: self.appearance.pixel_pitch,
            logical_w,
            logical_h,
            scale,
        });
        (out, transport)
    }

    /// The three graph styles in the chosen palette, as pictures for their buttons.
    fn graph_thumbs(&self, scale: f32) -> Vec<slint::Image> {
        let data = ExampleData::new(Example::SeveralPorts);
        let pal = self.overview_palette();
        [OverviewStyle::Line, OverviewStyle::Pixel, OverviewStyle::Bars]
            .map(|style| shrink(&self.example_chart(&data, None, style, &pal, (152.0, 68.0, 2.0 * scale)).image, (76.0, 34.0), scale))
            .into()
    }

    /// The five styles of the Flyout in its colours.
    fn viz_thumbs(&self, scale: f32) -> Vec<slint::Image> {
        let data = ExampleData::new(Example::SeveralPorts);
        let pal = self.appearance.resolved_palette(Some(self.dark));
        VizStyle::ALL
            .map(|style| shrink(&self.example_viz(&data, style, None, &pal, (192.0, 120.0, scale)).0.image, (48.0, 30.0), scale))
            .into()
    }

    /// Reset one part of the appearance, as the workspace numbers them. Returns whether the icon changed.
    pub fn reset_appearance(&mut self, part: i32) -> bool {
        let icon = self.appearance.icon_choice;
        self.appearance_feedback.clear();
        match part {
            0 => self.appearance.reset_overview(),
            1 => self.appearance.reset_flyout(),
            2 => {
                self.appearance.reset_port_colours();
                self.appearance_feedback = "All port colours are back to their defaults.".into();
            }
            3 => self.appearance.reset_accent(),
            4 => self.appearance.reset_all(),
            _ => {
                let Some(p) = usize::try_from(part - 5).ok().filter(|p| *p < PORT_COUNT) else { return false };
                self.appearance.port_colours[p] = appearance::DEFAULT_PORT_HEX[p].into();
            }
        }
        if matches!(part, 0 | 4) {
            // The scale may have changed with it
            self.y_scale_tracker.reset();
            self.y_scale_easing = false;
        }
        self.save_appearance();
        let changed = self.appearance.icon_choice != icon;
        if changed {
            self.last_tray_icon_key = None;
        }
        changed
    }
}

/// Text of the night example in place of a reading.
const PAUSED: &str = "Paused until 06:30";
const PAUSED_REASON: &str =
    "Readings are suspended because every charger query wakes the screen. They resume at 06:30.";

fn no_reading(health: UiHealth) -> bool {
    matches!(health, UiHealth::Unavailable | UiHealth::Paused | UiHealth::Connecting | UiHealth::Disconnected)
}

fn model<T: Clone + 'static>(rows: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(rows))
}

/// A picture at `size` logical pixels. The window itself would only drop pixels when it draws one smaller.
pub(super) fn shrink(image: &slint::Image, (w, h): (f32, f32), scale: f32) -> slint::Image {
    let px = |v: f32| (v * scale).round().max(1.0) as u32;
    let Some(full) = image
        .to_rgba8_premultiplied()
        .and_then(|b| image::RgbaImage::from_raw(b.width(), b.height(), b.as_bytes().to_vec()))
    else {
        return image.clone();
    };
    let small = image::imageops::resize(&full, px(w), px(h), image::imageops::FilterType::Triangle);
    slint::Image::from_rgba8_premultiplied(slint::SharedPixelBuffer::clone_from_slice(
        small.as_raw(),
        small.width(),
        small.height(),
    ))
}
