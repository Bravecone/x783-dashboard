//! Regression tests for r5.6.9:
//! - Telemetry presentation consistency across Live, Stale, Offline/Unavailable, Disconnected,
//!   Paused, Connecting and Recovered states on both Dashboard and Flyout
//! - Clean-profile factory defaults, legacy preference preservation, accent independence and resets
//! - Quantitative Rainbow rendering consistency between Dashboard Line and Flyout Minimal

use std::rc::Rc;

use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{self, WindowAdapter};
use slint::PhysicalSize;
use tempfile::TempDir;
use tokio::sync::mpsc;
use x783_app::appearance::{
    self, AppearanceSettings, ColourMapping, ColourTheme, GraphPalette, OverviewStyle, VizStyle,
    YAxisScaleMode,
};
use x783_app::buildinfo::{BuildKind, RuntimePaths};
use x783_app::graphics::{ChartSample, UiHealth};
use x783_app::power_viz::overview::{self, Timing, Window};
use x783_app::power_viz::{PowerVizInput, render_power_viz};
use x783_app::state::{AppController, now_epoch_s};
use x783_app::{FullDashboardWindow, QuickFlyoutWindow};
use x783_cloud::CloudEvent;
use x783_core::config::{self, Settings};
use x783_core::history::Acquisition;
use x783_core::transport::{ConnState, TransportKind};
use x783_protocol::{SOF_QUERY, StateSnapshot, build_frame, parse_frame, parse_port_frame, parse_state_frame};

const ADDR: &str = "C0:FF:EE:12:34:56";
const CLOUD: Acquisition = Acquisition {
    transport: TransportKind::Cloud,
    poll_s: 10.0,
};

struct Headless(Rc<MinimalSoftwareWindow>);
impl platform::Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

fn ensure_headless() -> Rc<MinimalSoftwareWindow> {
    let sw = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let _ = platform::set_platform(Box::new(Headless(sw.clone())));
    sw.set_size(PhysicalSize::new(1120, 720));
    sw
}

fn paths(tmp: &TempDir) -> RuntimePaths {
    RuntimePaths {
        build_kind: BuildKind::DevBuild,
        use_production: false,
        settings_dir: tmp.path().join("settings"),
        local_dir: tmp.path().join("local"),
        shared_lock_dir: tmp.path().join("lock"),
        csv_default_dir: tmp.path().join("csv"),
        provisioning_dir: tmp.path().join("prov"),
        custom_settings_dir: true,
        instance_badge: String::new(),
        app_user_model_id: "X783Dashboard.App.Dev",
    }
}

fn cloud_controller(tmp: &TempDir) -> (AppController, mpsc::UnboundedSender<CloudEvent>) {
    let p = paths(tmp);
    std::fs::create_dir_all(&p.settings_dir).unwrap();
    let mut s = Settings::default();
    let prof = s.new_profile(ADDR, "Desk", None);
    s.add_profile(prof, true);
    s.transport = "cloud".into();
    s.store_active();
    config::save(&s, &p.settings_dir).unwrap();
    let mut ctrl = AppController::new(p, Some(true));
    let (tx, rx) = mpsc::unbounded_channel();
    ctrl.cloud_rx = Some(rx);
    (ctrl, tx)
}

fn state_snap(ts: f64) -> StateSnapshot {
    let mut data = vec![0u8; 86];
    data[1] = 0x3A;
    data[2] = 80;
    data[3] = 5;
    data[40] = 1;
    data[41] = 1;
    data[43..49].copy_from_slice(b"FCA4BD");
    data[49] = 1;
    data[50..56].copy_from_slice(b"FCA4BD");
    let raw = build_frame(SOF_QUERY, 0x01, &data).unwrap();
    parse_state_frame(&parse_frame(&raw).unwrap(), ts).unwrap()
}

fn port_event(ts: f64, watts_x10: u16) -> CloudEvent {
    let mut data = vec![0u8; 63];
    data[0..2].copy_from_slice(&200u16.to_be_bytes());
    data[2..4].copy_from_slice(&(watts_x10 / 20).to_be_bytes());
    data[4..6].copy_from_slice(&watts_x10.to_be_bytes());
    data[6] = u8::from(watts_x10 > 0);
    let raw = build_frame(SOF_QUERY, 0x06, &data).unwrap();
    CloudEvent::PortSnapshot {
        snapshot: parse_port_frame(&parse_frame(&raw).unwrap(), ts).unwrap(),
        reply_time_s: ts,
    }
}

#[test]
fn telemetry_presentation_is_consistent_across_all_health_states() {
    let _sw = ensure_headless();
    let tmp = TempDir::new().unwrap();
    let (mut ctrl, tx) = cloud_controller(&tmp);
    let dash = FullDashboardWindow::new().unwrap();
    let fly = QuickFlyoutWindow::new().unwrap();

    let now = now_epoch_s();
    // 1. Live with continuous 0.0 W readings
    tx.send(CloudEvent::StateChanged { state: ConnState::Connected, detail: "connected".into() }).unwrap();
    tx.send(CloudEvent::DeviceState(state_snap(now - 5.0))).unwrap();
    tx.send(port_event(now - 15.0, 0)).unwrap();
    tx.send(port_event(now - 5.0, 0)).unwrap();
    ctrl.tick();
    ctrl.sync_dashboard(&dash);
    ctrl.sync_flyout(&fly);

    assert_eq!(dash.get_health(), UiHealth::Live as i32);
    assert_eq!(dash.get_hero_watts_num().as_str(), "0.0");
    assert_eq!(dash.get_overview_sub().as_str(), "All ports idle");
    assert_eq!(dash.get_load_text().as_str(), "0.0%");
    assert_eq!(dash.get_free_text().as_str(), "300.0 W free");
    assert_eq!(dash.get_graph_message().as_str(), "No power drawn");
    assert_eq!(fly.get_graph_message().as_str(), "No power drawn");
    assert!(dash.get_reading_age().starts_with("Updated "));
    assert_eq!(dash.get_mode_status_text().as_str(), "Adaptive (verified)");
    assert_eq!(fly.get_mode_status_text().as_str(), "Adaptive (verified)");

    // 2. Stale / delayed telemetry (last snapshot > 35 s old while still Connected)
    if let Some(ref mut p) = ctrl.telemetry.last_ports {
        p.timestamp = now - 65.0;
    }
    ctrl.sync_dashboard(&dash);
    ctrl.sync_flyout(&fly);
    assert_eq!(dash.get_health(), UiHealth::Stale as i32);
    assert!(dash.get_overview_sub().contains("delayed"));
    assert!(dash.get_free_text().contains("(delayed)"), "stale headroom must indicate delay: {}", dash.get_free_text());
    assert_eq!(dash.get_graph_message().as_str(), "Readings delayed");
    assert_eq!(fly.get_graph_message().as_str(), "Readings delayed");
    assert_eq!(dash.get_reading_age().as_str(), "Delayed");
    assert_eq!(dash.get_mode_status_text().as_str(), "Adaptive (last known, delayed)");
    assert_eq!(fly.get_mode_status_text().as_str(), "Adaptive (last known, delayed)");

    // 3. Disconnected: must never say "All ports idle", "0.0%", "300.0 W free", "Updated ...", or "(verified)"
    tx.send(CloudEvent::StateChanged { state: ConnState::Disconnected, detail: "stopped".into() }).unwrap();
    ctrl.tick();
    ctrl.sync_dashboard(&dash);
    ctrl.sync_flyout(&fly);
    assert_eq!(dash.get_health(), UiHealth::Disconnected as i32);
    assert_eq!(dash.get_hero_watts_num().as_str(), "—");
    assert_eq!(dash.get_overview_sub().as_str(), "Not connected");
    assert_eq!(fly.get_hero_note().as_str(), "Not connected");
    assert_eq!(dash.get_load_text().as_str(), "—");
    assert_eq!(dash.get_free_text().as_str(), "—");
    assert_eq!(dash.get_graph_message().as_str(), "Readings unavailable");
    assert_eq!(fly.get_graph_message().as_str(), "Readings unavailable");
    assert!(!dash.get_reading_age().starts_with("Updated "), "footer must not show normal polling: {}", dash.get_reading_age());
    assert!(!fly.get_reading_age().starts_with("Updated "), "flyout footer must not show normal polling: {}", fly.get_reading_age());
    assert_eq!(dash.get_mode_status_text().as_str(), "Adaptive (last known)");
    assert_eq!(fly.get_mode_status_text().as_str(), "Adaptive (last known)");

    // 4. Connecting / Reconnecting
    tx.send(CloudEvent::StateChanged { state: ConnState::Reconnecting, detail: "reconnecting".into() }).unwrap();
    ctrl.tick();
    ctrl.sync_dashboard(&dash);
    ctrl.sync_flyout(&fly);
    assert_eq!(dash.get_health(), UiHealth::Connecting as i32);
    assert_eq!(dash.get_overview_sub().as_str(), "Syncing charger");
    assert_eq!(dash.get_load_text().as_str(), "—");
    assert_eq!(dash.get_free_text().as_str(), "—");
    assert_eq!(dash.get_graph_message().as_str(), "Waiting for readings");
    assert_eq!(dash.get_mode_status_text().as_str(), "Adaptive (last known)");

    // 5. Recovery back to Live with fresh power telemetry restores live verification
    let t_rec = now_epoch_s();
    tx.send(CloudEvent::StateChanged { state: ConnState::Connected, detail: "connected".into() }).unwrap();
    tx.send(port_event(t_rec, 650)).unwrap();
    ctrl.tick();
    ctrl.sync_dashboard(&dash);
    ctrl.sync_flyout(&fly);
    assert_eq!(dash.get_health(), UiHealth::Live as i32);
    assert_eq!(dash.get_hero_watts_num().as_str(), "65.0");
    assert_eq!(dash.get_mode_status_text().as_str(), "Adaptive (verified)");
    assert_eq!(fly.get_mode_status_text().as_str(), "Adaptive (verified)");
    assert_eq!(dash.get_graph_message().as_str(), "");
    assert_eq!(fly.get_graph_message().as_str(), "");
}

#[cfg(simulator)]
#[test]
fn simulated_cloud_offline_exercises_real_unavailable_presentation_without_contradictions() {
    let _sw = ensure_headless();
    let tmp = TempDir::new().unwrap();
    let mut ctrl = AppController::new(paths(&tmp), Some(true));
    ctrl.start_simulation(x783_app::sim::Scenario::Idle, 1.0).unwrap();
    ctrl.set_simulated_cloud_offline(true);

    let dash = FullDashboardWindow::new().unwrap();
    let fly = QuickFlyoutWindow::new().unwrap();
    ctrl.sync_dashboard(&dash);
    ctrl.sync_flyout(&fly);

    assert_eq!(ctrl.ui_health(), UiHealth::Unavailable);
    assert_eq!(dash.get_health(), UiHealth::Unavailable as i32);
    assert_eq!(fly.get_health(), UiHealth::Unavailable as i32);
    assert_eq!(dash.get_hero_watts_num().as_str(), "—");
    assert_eq!(dash.get_overview_sub().as_str(), "Charger offline");
    assert_eq!(fly.get_hero_note().as_str(), "Charger offline");
    assert_eq!(dash.get_load_text().as_str(), "—");
    assert_eq!(dash.get_free_text().as_str(), "—");
    assert_eq!(dash.get_graph_message().as_str(), "Readings unavailable");
    assert_eq!(fly.get_graph_message().as_str(), "Readings unavailable");
    assert!(!dash.get_reading_age().starts_with("Updated "));
    assert!(!fly.get_reading_age().starts_with("Updated "));
    assert_eq!(dash.get_mode_status_text().as_str(), "Adaptive (last known)");
    assert_eq!(fly.get_mode_status_text().as_str(), "Adaptive (last known)");
    assert!(dash.get_charger_display().caption.starts_with("Last known"));
    assert!(fly.get_can_check_bluetooth());
}

#[test]
fn fresh_factory_defaults_preserve_existing_users_and_keep_accent_independent() {
    let tmp = TempDir::new().unwrap();
    let fresh_dir = tmp.path().join("fresh");
    std::fs::create_dir_all(&fresh_dir).unwrap();

    // 1. Clean profile (no appearance.json) gets the r5.6.9 factory defaults
    let fresh = appearance::load(&fresh_dir);
    assert!(fresh.dark);
    assert_eq!(fresh.accent_theme, ColourTheme::DefaultGreen);
    assert_eq!(fresh.resolved_palette(Some(true)).accent, (92, 230, 177));
    assert_eq!(fresh.resolved_palette(Some(false)).accent, (0, 123, 91));
    assert_eq!(fresh.overview_style, OverviewStyle::Line);
    assert_eq!(fresh.graph_palette, GraphPalette::Spectrum);
    assert_eq!(fresh.visualization, VizStyle::Minimal);
    assert_eq!(fresh.theme, ColourTheme::Rainbow);
    assert_eq!(fresh.mapping, ColourMapping::Gradient);

    // 2. Existing user's saved preferences (full & partial legacy files) are NEVER overwritten on upgrade
    let existing_dir = tmp.path().join("existing");
    std::fs::create_dir_all(&existing_dir).unwrap();
    let legacy_json = serde_json::json!({
        "version": 4,
        "dark": false,
        "visualization": "pixel_current",
        "overview_style": "bars",
        "graph_palette": "jade",
        "theme": "default_green",
        "mapping": "single_colour",
        "y_scale_mode": "auto",
        "custom_accent": "",
        "pixel_pitch": 5,
        "reduced_motion": false,
        "overview_transport": true,
        "overview_history": "on_change",
        "flyout_transport": true,
        "flyout_history": "on_change",
        "icon_choice": "matrix_core"
    });
    std::fs::write(existing_dir.join("appearance.json"), legacy_json.to_string()).unwrap();
    let migrated = appearance::load(&existing_dir);
    assert!(!migrated.dark);
    assert_eq!(migrated.visualization, VizStyle::PixelCurrent);
    assert_eq!(migrated.overview_style, OverviewStyle::Bars);
    assert_eq!(migrated.graph_palette, GraphPalette::Jade);
    assert_eq!(migrated.theme, ColourTheme::DefaultGreen);
    assert_eq!(migrated.mapping, ColourMapping::SingleColour);
    assert_eq!(migrated.accent_theme, ColourTheme::DefaultGreen, "legacy users retain green accent");

    // Partial legacy v2 file (omits graph_palette, accent_theme, history fields) backfills legacy defaults
    let partial_dir = tmp.path().join("partial");
    std::fs::create_dir_all(&partial_dir).unwrap();
    std::fs::write(
        partial_dir.join("appearance.json"),
        r#"{"version":2,"dark":true,"visualization":"oscilloscope","theme":"ice","mapping":"gradient"}"#,
    )
    .unwrap();
    let partial = appearance::load(&partial_dir);
    assert_eq!(partial.visualization, VizStyle::Oscilloscope);
    assert_eq!(partial.theme, ColourTheme::Ice);
    assert_eq!(partial.graph_palette, GraphPalette::Aurora, "partial legacy file keeps legacy Aurora default");
    assert_eq!(partial.accent_theme, ColourTheme::DefaultGreen);

    // 3. Application accent stays independent when graph palettes change and across Flyout/Overview resets
    let mut cfg = fresh;
    cfg.custom_accent = "#ff8b51".into();
    cfg.graph_palette = GraphPalette::Aurora;
    cfg.apply_theme(ColourTheme::Cyberpunk);
    assert_eq!(cfg.custom_accent, "#ff8b51");
    assert_eq!(cfg.resolved_palette(Some(true)).accent, (255, 139, 81));
    cfg.reset_flyout();
    assert_eq!(cfg.visualization, VizStyle::Minimal);
    assert_eq!(cfg.theme, ColourTheme::Rainbow);
    assert_eq!(cfg.custom_accent, "#ff8b51", "Reset Flyout preserves independent application accent");
    cfg.reset_accent();
    assert!(cfg.custom_accent.is_empty());
    assert_eq!(cfg.accent_theme, ColourTheme::DefaultGreen);
    assert_eq!(cfg.resolved_palette(Some(true)).accent, (92, 230, 177));
    assert_eq!(cfg.graph_palette, GraphPalette::Aurora, "Reset accent preserves Overview palette");
    assert_eq!(cfg.theme, ColourTheme::Rainbow, "Reset accent preserves Flyout palette");
}

#[test]
fn dashboard_line_and_flyout_minimal_render_consistent_rainbow_colours() {
    let start = 1000.0;
    let end = 1300.0;
    // Identical deterministic steady telemetry across the full range (140 W flat curve so both
    // renderers sample the exact same horizontal spectrum positions with zero shape mismatch).
    let samples: Vec<ChartSample> = (0..=30)
        .map(|i| {
            let ts = start + i as f64 * 10.0;
            ChartSample {
                timestamp: ts,
                total: 140.0,
                ports: [85.0, 55.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                planned_gap: false,
                acquired: CLOUD,
                paused_from: f64::INFINITY,
                age_label: String::new(),
            }
        })
        .collect();
    let window = Window { samples: &samples, start, end, gaps: &[] };

    for dark in [true, false] {
        let cfg = AppearanceSettings::default(); // Rainbow on both Overview (Spectrum) & Flyout (Rainbow)
        let mut ov_pal = cfg.resolved_palette(Some(dark));
        ov_pal.stops = cfg.graph_palette.stops(dark);
        let fl_pal = cfg.resolved_palette(Some(dark));
        assert_eq!(ov_pal.stops, fl_pal.stops, "Rainbow stops must match identically (dark={dark})");

        let ov = overview::render(
            &window,
            None,
            OverviewStyle::Line,
            &ov_pal,
            false,
            140.0,
            (520.0, 200.0, 1.0),
            Timing { fresh: true, stale: false, before: None, transport: None },
        );
        let fl = render_power_viz(&PowerVizInput {
            style: VizStyle::Minimal,
            palette: &fl_pal,
            health: UiHealth::Live,
            current_ports: [85.0, 55.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            samples: &samples,
            window_start: start,
            window_end: end,
            planned_gaps: &[],
            before: None,
            transport: None,
            inspected_port: None,
            y_scale_mode: YAxisScaleMode::Auto,
            y_max_override: None,
            pixel_pitch: 4,
            logical_w: 396.0,
            logical_h: 112.0,
            scale: 1.0,
        });

        let ov_rgba = ov.image.to_rgba8().unwrap();
        let fl_rgba = fl.image.to_rgba8().unwrap();

        // Find the peak-opacity stroke pixel in a column at fraction `u` of the plot span.
        let stroke_rgb = |rgba: &[u8], w: usize, h: usize, pad_x: f32, u: f32| -> (u8, u8, u8) {
            let x = (pad_x + u * (w as f32 - 2.0 * pad_x)).round() as usize;
            let mut best = (0u8, 0u8, 0u8, 0u8);
            for y in 4..(h - 14) {
                let p = &rgba[(y * w + x) * 4..][..4];
                if p[3] > best.3 {
                    best = (p[0], p[1], p[2], p[3]);
                }
            }
            assert!(best.3 >= 230, "expected opaque stroke pixel at u={u}, got alpha={}", best.3);
            (best.0, best.1, best.2)
        };

        for u in [0.12f32, 0.28, 0.45, 0.62, 0.78, 0.90] {
            let a = stroke_rgb(ov_rgba.as_bytes(), ov_rgba.width() as usize, ov_rgba.height() as usize, 8.0, u);
            let b = stroke_rgb(fl_rgba.as_bytes(), fl_rgba.width() as usize, fl_rgba.height() as usize, 12.0, u);
            let max_diff = (i32::from(a.0) - i32::from(b.0))
                .abs()
                .max((i32::from(a.1) - i32::from(b.1)).abs())
                .max((i32::from(a.2) - i32::from(b.2)).abs());
            assert!(
                max_diff <= 14,
                "Rainbow stroke mismatch at u={u} (dark={dark}): Overview={a:?} vs Flyout={b:?} (max_diff={max_diff})"
            );
        }
    }
}

#[test]
fn option_c_flyout_popover_persists_style_and_palette_independently_of_scale_and_accent() {
    use slint::Model;

    let _sw = ensure_headless();
    let tmp = TempDir::new().unwrap();
    let (mut ctrl, _tx) = cloud_controller(&tmp);
    let fly = QuickFlyoutWindow::new().unwrap();
    ctrl.sync_flyout(&fly);

    // Popover exposes all 6 named palettes with swatches on first sync.
    assert_eq!(fly.get_theme_options().row_count(), 6);
    assert_eq!(fly.get_viz_style(), VizStyle::Minimal.index());
    assert_eq!(fly.get_theme_id(), ColourTheme::Rainbow.index());
    assert_eq!(fly.get_y_scale_mode(), YAxisScaleMode::Auto.index());

    // Pin Fixed 300 W scale and custom application accent; changing style/palette must not disturb either.
    ctrl.set_y_scale_mode(YAxisScaleMode::Fixed300W.index());
    ctrl.appearance.custom_accent = "#ff8b51".into();
    ctrl.save_appearance();

    for style in VizStyle::ALL {
        ctrl.set_viz_style(style.index());
        ctrl.sync_flyout(&fly);
        assert_eq!(fly.get_viz_style(), style.index());
        assert_eq!(fly.get_viz_name().as_str(), style.name());
        assert_eq!(
            fly.get_y_scale_mode(),
            YAxisScaleMode::Fixed300W.index(),
            "style switch keeps scale independent"
        );
        let saved = appearance::load(&ctrl.paths.settings_dir);
        assert_eq!(saved.visualization, style);
        assert_eq!(saved.y_scale_mode, YAxisScaleMode::Fixed300W);
        assert_eq!(saved.custom_accent, "#ff8b51", "style switch keeps application accent independent");
    }

    for theme in ColourTheme::ALL {
        ctrl.set_colour_theme(theme.index());
        ctrl.sync_flyout(&fly);
        assert_eq!(fly.get_theme_id(), theme.index());
        assert_eq!(fly.get_theme_name().as_str(), theme.name());
        assert_eq!(
            fly.get_y_scale_mode(),
            YAxisScaleMode::Fixed300W.index(),
            "palette switch keeps scale independent"
        );
        let saved = appearance::load(&ctrl.paths.settings_dir);
        assert_eq!(saved.theme, theme);
        assert_eq!(saved.y_scale_mode, YAxisScaleMode::Fixed300W);
        assert_eq!(saved.custom_accent, "#ff8b51", "palette switch keeps application accent independent");
    }
}
