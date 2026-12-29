//! Regression tests for r5.6.8:
//! - Structured passive Bluetooth check lifecycle across Dashboard, Devices and Flyout
//! - Neutral slate historical missing-telemetry shading across all styles, themes and palettes
//! - Shared missing-telemetry graph empty-state semantics (exact non-zero threshold, zero accounting drift)

use std::rc::Rc;

use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{self, WindowAdapter};
use slint::PhysicalSize;
use tempfile::TempDir;
use tokio::sync::mpsc;
use x783_app::appearance::{ColourTheme, GraphPalette, OverviewStyle, VizStyle};
use x783_app::buildinfo::{BuildKind, RuntimePaths};
use x783_app::graphics::{ChartSample, UiHealth};
use x783_app::power_viz::overview::{self, Timing, Window};
use x783_app::power_viz::{PowerVizInput, render_power_viz};
use x783_app::state::{AppController, BLE_CHECK_HEALTHY_EXPIRY_S, BleCheckOutcome, now_epoch_s};
use x783_app::{FullDashboardWindow, QuickFlyoutWindow};
use x783_ble::probe::ProbeResult;
use x783_cloud::CloudEvent;
use x783_core::config::{self, Settings};
use x783_core::history::Acquisition;
use x783_core::transport::{ConnState, TransportKind};
use x783_protocol::{SOF_QUERY, build_frame, parse_frame, parse_port_frame};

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

fn probe_result(outcome: &str, rssi: Option<i16>, detail: &str) -> ProbeResult {
    let now = now_epoch_s();
    ProbeResult {
        outcome: outcome.into(),
        started: now - 12.0,
        finished: now,
        window_s: 12.0,
        seen_at: (outcome == "found").then_some(now - 3.0),
        rssi,
        matched_by: if outcome == "found" { vec!["address".into()] } else { Vec::new() },
        advertising_address: (outcome == "found").then(|| ADDR.into()),
        adverts: u64::from(outcome == "found") * 3,
        others_heard: 24,
        detail: detail.into(),
    }
}

fn sample(ts: f64, watts: f32) -> ChartSample {
    ChartSample {
        timestamp: ts,
        total: watts,
        ports: [watts, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        planned_gap: false,
        acquired: CLOUD,
        paused_from: f64::INFINITY,
        age_label: String::new(),
    }
}

#[test]
fn bluetooth_check_outcomes_overlap_guard_and_no_auto_connect() {
    let _sw = ensure_headless();
    let tmp = TempDir::new().unwrap();
    let (mut ctrl, tx) = cloud_controller(&tmp);
    let dash = FullDashboardWindow::new().unwrap();
    let fly = QuickFlyoutWindow::new().unwrap();

    // Start in Cloud offline/reconnecting state.
    tx.send(CloudEvent::StateChanged {
        state: ConnState::Reconnecting,
        detail: "charger offline in the UGREEN cloud (status 3)".into(),
    })
    .unwrap();
    ctrl.tick();

    let t0 = now_epoch_s();
    ctrl.begin_ble_check_state(t0);
    assert!(ctrl.ble_probe_busy);
    assert_eq!(ctrl.ble_check.outcome, BleCheckOutcome::Checking);
    // Overlapping start attempt must be refused cleanly while busy.
    assert!(!ctrl.run_ble_probe(), "duplicate overlapping check must be blocked");
    // Explicit dismiss is ignored while checking is in progress.
    ctrl.dismiss_ble_check();
    assert!(ctrl.ble_check.is_visible());

    // Sync Dashboard (Overview & Devices) and Flyout during checking.
    dash.set_active_tab(0);
    ctrl.sync_dashboard(&dash);
    ctrl.sync_flyout(&fly);
    assert!(dash.get_ble_probe_busy());
    assert!(dash.get_ble_check_visible());
    assert_eq!(dash.get_ble_check_tone(), 1);
    assert_eq!(dash.get_ble_check_text(), fly.get_ble_check_text());
    assert!(fly.get_ble_probe_busy());
    assert!(fly.get_ble_check_visible());

    // Navigate to Devices during the check — same state persists without duplication.
    dash.set_active_tab(3);
    ctrl.sync_dashboard(&dash);
    assert!(dash.get_ble_check_visible());
    assert_eq!(dash.get_ble_check_tone(), 1);

    // Outcome 1: Detected — must NOT switch transport or open a Bluetooth connection!
    ctrl.handle_ble_probe_result(probe_result("found", Some(-61), ""), t0 + 12.0);
    assert!(!ctrl.ble_probe_busy);
    assert_eq!(ctrl.ble_check.outcome, BleCheckOutcome::Detected);
    assert!(ctrl.is_cloud_mode(), "detection must never switch transport to Bluetooth");
    assert!(ctrl.ble_check.user_text.contains("detected nearby"));
    assert!(ctrl.ble_check.user_text.contains("No connection was opened"));
    assert!(ctrl.diagnostics_text().contains("-61 dBm"));

    // Sync across Overview and Flyout (including closing and reopening Flyout).
    dash.set_active_tab(0);
    ctrl.sync_dashboard(&dash);
    ctrl.flyout_open = false;
    ctrl.flyout_open = true;
    ctrl.sync_flyout(&fly);
    assert_eq!(dash.get_ble_check_text(), fly.get_ble_check_text());
    assert_eq!(dash.get_ble_check_tone(), 2);
    assert_eq!(fly.get_ble_check_tone(), 2);

    // Outcome 2: Not detected
    ctrl.begin_ble_check_state(t0 + 20.0);
    ctrl.handle_ble_probe_result(probe_result("not_found", None, ""), t0 + 32.0);
    assert_eq!(ctrl.ble_check.outcome, BleCheckOutcome::NotDetected);
    assert!(ctrl.ble_check.user_text.contains("not detected nearby"));
    assert!(ctrl.diagnostics_text().contains("24 other devices heard"));

    // Outcome 3: Bluetooth unavailable
    ctrl.begin_ble_check_state(t0 + 40.0);
    ctrl.handle_ble_probe_result(probe_result("adapter", None, "radio off"), t0 + 41.0);
    assert_eq!(ctrl.ble_check.outcome, BleCheckOutcome::Unavailable);
    assert!(ctrl.ble_check.user_text.contains("unavailable"));
    assert!(ctrl.diagnostics_text().contains("radio off"));

    // Outcome 4: Scan failed
    ctrl.begin_ble_check_state(t0 + 50.0);
    ctrl.handle_ble_probe_result(probe_result("error", None, "watcher fault"), t0 + 51.0);
    assert_eq!(ctrl.ble_check.outcome, BleCheckOutcome::Failed);
    assert!(ctrl.ble_check.user_text.contains("could not finish"));
    assert!(ctrl.diagnostics_text().contains("watcher fault"));

    // Explicit dismissal clears visible feedback across Dashboard and Flyout.
    ctrl.dismiss_ble_check();
    assert!(!ctrl.ble_check.is_visible());
    ctrl.sync_dashboard(&dash);
    ctrl.sync_flyout(&fly);
    assert!(!dash.get_ble_check_visible());
    assert!(!fly.get_ble_check_visible());
}

#[test]
fn bluetooth_check_survives_cloud_recovery_and_expires_after_60s_healthy() {
    let _sw = ensure_headless();
    let tmp = TempDir::new().unwrap();
    let (mut ctrl, tx) = cloud_controller(&tmp);
    let dash = FullDashboardWindow::new().unwrap();
    let fly = QuickFlyoutWindow::new().unwrap();

    // Cloud offline when user starts Check Bluetooth.
    tx.send(CloudEvent::StateChanged {
        state: ConnState::Reconnecting,
        detail: "charger offline (status 3)".into(),
    })
    .unwrap();
    ctrl.tick();

    let t0 = now_epoch_s();
    ctrl.begin_ble_check_state(t0);
    assert!(ctrl.ble_check.started_while_unavailable);

    // Cloud recovers while the passive check is still running (mirrors 27 Dec 03:03:55 -> 03:04:01).
    tx.send(CloudEvent::StateChanged {
        state: ConnState::Connected,
        detail: "connected via UGREEN Cloud".into(),
    })
    .unwrap();
    ctrl.tick();
    assert!(ctrl.ble_check.cloud_recovered_during);

    // Check finishes AFTER Cloud recovered (still no fresh power snapshot yet, so not fully healthy).
    ctrl.handle_ble_probe_result(probe_result("not_found", None, ""), t0 + 12.0);
    assert!(ctrl.ble_check.is_visible());
    assert!(
        ctrl.ble_check.user_text.contains("Cloud is back online"),
        "expected recovery note, got: {}",
        ctrl.ble_check.user_text
    );
    assert!(ctrl.ble_check.healthy_since.is_none(), "healthy expiry must wait for live power telemetry");

    // Outage banner is gone, yet completion feedback stays visible on both Dashboard and Flyout.
    ctrl.sync_dashboard(&dash);
    ctrl.sync_flyout(&fly);
    assert!(dash.get_outage_banner_text().is_empty());
    assert!(dash.get_ble_check_visible());
    assert!(fly.get_ble_check_visible());

    // Even after 120 s WITHOUT fresh power telemetry, result is NOT auto-dismissed.
    ctrl.tick_ble_check(t0 + 132.0);
    assert!(ctrl.ble_check.is_visible());

    // Now live power telemetry arrives -> both Cloud and telemetry are healthy.
    let live_t = now_epoch_s();
    tx.send(port_event(live_t, 450)).unwrap();
    ctrl.tick();
    assert!(ctrl.cloud_and_telemetry_healthy());
    assert!(ctrl.ble_check.is_visible());
    let healthy_start = ctrl.ble_check.healthy_since.expect("healthy countdown started");

    // 59 s of healthy Cloud + telemetry: still visible.
    ctrl.tick_ble_check(healthy_start + BLE_CHECK_HEALTHY_EXPIRY_S - 1.0);
    assert!(ctrl.ble_check.is_visible());

    // Brief Cloud drop resets the healthy countdown.
    tx.send(CloudEvent::StateChanged {
        state: ConnState::Reconnecting,
        detail: "brief drop".into(),
    })
    .unwrap();
    ctrl.tick();
    assert!(ctrl.ble_check.healthy_since.is_none());
    assert!(ctrl.ble_check.is_visible());

    // Cloud + live telemetry become healthy again; after full 60 s continuous health it auto-dismisses.
    let live_t2 = now_epoch_s();
    tx.send(CloudEvent::StateChanged {
        state: ConnState::Connected,
        detail: "connected".into(),
    })
    .unwrap();
    tx.send(port_event(live_t2, 450)).unwrap();
    ctrl.tick();
    let healthy_start2 = ctrl.ble_check.healthy_since.expect("countdown restarted");
    ctrl.tick_ble_check(healthy_start2 + BLE_CHECK_HEALTHY_EXPIRY_S);
    assert!(!ctrl.ble_check.is_visible(), "must auto-dismiss after 60 s healthy Cloud + telemetry");

    // Flyout consumes zero space for Bluetooth check bar once healthy and dismissed.
    ctrl.sync_flyout(&fly);
    assert!(!fly.get_ble_check_visible());
    assert_eq!(fly.get_health(), UiHealth::Live as i32);
    let healthy_plot_h = fly.get_plot_h();

    // Fresh healthy Flyout without any check ever run has identical plot height.
    let fly_clean = QuickFlyoutWindow::new().unwrap();
    ctrl.sync_flyout(&fly_clean);
    assert!((healthy_plot_h - fly_clean.get_plot_h()).abs() < 0.01);
}

#[test]
fn graph_empty_state_semantics_cover_all_states_without_misclassifying_low_power() {
    let start = 1000.0;
    let end = 1300.0;

    // 1. Live continuous 0.0 W readings -> "No power drawn"
    let zeros = vec![sample(1260.0, 0.0), sample(1270.0, 0.0), sample(1280.0, 0.0), sample(1290.0, 0.0)];
    let w_zero = Window { samples: &zeros, start, end, gaps: &[] };
    assert_eq!(overview::graph_empty_message(&w_zero, None, None, UiHealth::Live), "No power drawn");

    // 2. Valid measured low power (e.g. 0.03 W or 0.1 W) must NEVER be classified as zero!
    let tiny_pos = vec![sample(1280.0, 0.03), sample(1290.0, 0.03)];
    let w_tiny = Window { samples: &tiny_pos, start, end, gaps: &[] };
    assert_eq!(overview::graph_empty_message(&w_tiny, None, None, UiHealth::Live), "");
    let tenth_w = vec![sample(1280.0, 0.1), sample(1290.0, 0.1)];
    let w_tenth = Window { samples: &tenth_w, start, end, gaps: &[] };
    assert_eq!(overview::graph_empty_message(&w_tenth, None, None, UiHealth::Live), "");

    // 3. Historical 0.0 W readings during non-live states must NEVER claim "No power drawn"!
    assert_eq!(overview::graph_empty_message(&w_zero, None, None, UiHealth::Unavailable), "Readings unavailable");
    assert_eq!(overview::graph_empty_message(&w_zero, None, None, UiHealth::Disconnected), "Readings unavailable");
    assert_eq!(overview::graph_empty_message(&w_zero, None, None, UiHealth::Stale), "Readings delayed");
    assert_eq!(overview::graph_empty_message(&w_zero, None, None, UiHealth::Paused), "Readings paused");
    assert_eq!(overview::graph_empty_message(&w_zero, None, None, UiHealth::Connecting), "Waiting for readings");

    // 4. Empty range (no measured samples at all)
    let w_empty = Window { samples: &[], start, end, gaps: &[] };
    assert_eq!(overview::graph_empty_message(&w_empty, None, None, UiHealth::Connecting), "Waiting for readings");
    assert_eq!(overview::graph_empty_message(&w_empty, None, None, UiHealth::Live), "Waiting for readings");
    assert_eq!(overview::graph_empty_message(&w_empty, None, None, UiHealth::Stale), "Readings delayed");
    assert_eq!(overview::graph_empty_message(&w_empty, None, None, UiHealth::Paused), "Readings paused");
    assert_eq!(overview::graph_empty_message(&w_empty, None, None, UiHealth::Unavailable), "Readings unavailable");
    assert_eq!(overview::graph_empty_message(&w_empty, None, None, UiHealth::Disconnected), "Readings unavailable");

    // 5. Planned-gap-only samples are not measured readings
    let mut pg = sample(1200.0, 0.0);
    pg.planned_gap = true;
    let w_pg_only = Window { samples: &[pg], start, end, gaps: &[(1150.0, 1300.0)] };
    assert_eq!(overview::graph_empty_message(&w_pg_only, None, None, UiHealth::Paused), "Readings paused");

    // 6. Recovered live connection with historical outage gap and only 0.0 W readings -> suppress "No power drawn"
    let with_outage = vec![sample(1100.0, 0.0), sample(1110.0, 0.0), sample(1280.0, 0.0), sample(1290.0, 0.0)];
    let w_recovered = Window { samples: &with_outage, start, end, gaps: &[] };
    assert_eq!(overview::graph_empty_message(&w_recovered, None, None, UiHealth::Live), "");

    // 7. Recovered live connection with historical planned pause and only 0.0 W readings -> suppress "No power drawn"
    let w_after_pause = Window { samples: &zeros, start, end, gaps: &[(1050.0, 1200.0)] };
    assert_eq!(overview::graph_empty_message(&w_after_pause, None, None, UiHealth::Live), "");

    // 8. Meaningful historical non-zero readings stay unobscured in EVERY health state!
    let nonzero = vec![sample(1100.0, 45.0), sample(1110.0, 44.5), sample(1280.0, 0.0), sample(1290.0, 0.0)];
    let w_nonzero = Window { samples: &nonzero, start, end, gaps: &[] };
    for health in [
        UiHealth::Live,
        UiHealth::Stale,
        UiHealth::Paused,
        UiHealth::Unavailable,
        UiHealth::Connecting,
        UiHealth::Disconnected,
    ] {
        assert_eq!(
            overview::graph_empty_message(&w_nonzero, None, None, health),
            "",
            "non-zero graph should have no overlay in {health:?}"
        );
    }

    // 9. Energy accounting and peak stats are unaffected by presentation helper.
    let stats = w_nonzero.stats(None);
    assert_eq!(stats.peak, Some(45.0));
    assert!((stats.seconds - 20.0).abs() < 1e-6, "only the two contiguous 10s intervals count");
    assert!((stats.watt_seconds - 447.5).abs() < 1e-4, "outage gap must integrate zero energy");
}

#[test]
fn historical_outage_bands_are_neutral_slate_across_themes_styles_and_palettes() {
    let start = 1000.0;
    let end = 1300.0;
    // Readings at 1050..1080 and 1230..1290 with a genuine 150 s unplanned outage in the middle (1080..1230).
    let samples = vec![
        sample(1050.0, 0.0),
        sample(1060.0, 0.0),
        sample(1070.0, 0.0),
        sample(1080.0, 0.0),
        sample(1230.0, 0.0),
        sample(1240.0, 0.0),
        sample(1250.0, 0.0),
        sample(1260.0, 0.0),
        sample(1270.0, 0.0),
        sample(1280.0, 0.0),
        sample(1290.0, 0.0),
    ];
    let window = Window { samples: &samples, start, end, gaps: &[] };

    let check_no_amber_in_outage = |rgba: &[u8], w: usize, h: usize, dark: bool, label: &str| {
        let mut slate_or_hatch = 0usize;
        let mut amber_brown = 0usize;
        let card: [i32; 3] = if dark { [22, 26, 33] } else { [255, 255, 255] };
        // Middle third horizontally corresponds cleanly to the 1080..1230 outage gap.
        let (x0, x1) = (w * 35 / 100, w * 65 / 100);
        for y in (h / 5)..(h * 98 / 100) {
            for x in x0..x1 {
                let p = &rgba[(y * w + x) * 4..][..4];
                if p[3] == 0 {
                    continue;
                }
                let comp = |i: usize| (i32::from(p[i]) * i32::from(p[3]) + card[i] * (255 - i32::from(p[3]))) / 255;
                let (r, g, b) = (comp(0), comp(1), comp(2));
                if r > b + 20 && r > g + 12 {
                    amber_brown += 1;
                }
                if (b - r).abs() <= 35 && (g - r).abs() <= 20 && p[3] >= 18 {
                    slate_or_hatch += 1;
                }
            }
        }
        assert_eq!(amber_brown, 0, "{label}: found {amber_brown} warm amber/brown pixels in outage band");
        assert!(slate_or_hatch > 50, "{label}: expected neutral slate band/hatch pixels, got {slate_or_hatch}");
    };

    // Overview styles x dark/light x palettes (Aurora, Jade, Sunset, Spectrum/Rainbow)
    for dark in [true, false] {
        for gpal in [GraphPalette::Aurora, GraphPalette::Jade, GraphPalette::Sunset, GraphPalette::Spectrum] {
            let app = x783_app::appearance::AppearanceSettings {
                graph_palette: gpal,
                ..Default::default()
            };
            let mut pal = app.resolved_palette(Some(dark));
            pal.stops = gpal.stops(dark);
            for style in [OverviewStyle::Line, OverviewStyle::Pixel, OverviewStyle::Bars] {
                let chart = overview::render(
                    &window,
                    None,
                    style,
                    &pal,
                    false,
                    0.0,
                    (480.0, 220.0, 1.0),
                    Timing { fresh: true, stale: false, before: None, transport: None },
                );
                let img = chart.image.to_rgba8().unwrap();
                check_no_amber_in_outage(
                    img.as_bytes(),
                    img.width() as usize,
                    img.height() as usize,
                    dark,
                    &format!("Overview {style:?} {gpal:?} dark={dark}"),
                );
            }
        }
    }

    // Flyout historical styles x dark/light x themes (Default Green, Rainbow, Cyberpunk)
    for dark in [true, false] {
        for theme in [ColourTheme::DefaultGreen, ColourTheme::Rainbow, ColourTheme::Cyberpunk] {
            let app = x783_app::appearance::AppearanceSettings {
                theme,
                ..Default::default()
            };
            let pal = app.resolved_palette(Some(dark));
            for style in [VizStyle::PixelCurrent, VizStyle::Oscilloscope, VizStyle::Minimal] {
                let out = render_power_viz(&PowerVizInput {
                    style,
                    palette: &pal,
                    health: UiHealth::Live,
                    current_ports: [0.0; 8],
                    samples: &samples,
                    window_start: start,
                    window_end: end,
                    planned_gaps: &[],
                    before: None,
                    transport: None,
                    inspected_port: None,
                    y_scale_mode: x783_app::appearance::YAxisScaleMode::Auto,
                    y_max_override: None,
                    pixel_pitch: 4,
                    logical_w: 390.0,
                    logical_h: 110.0,
                    scale: 1.0,
                });
                let img = out.image.to_rgba8().unwrap();
                check_no_amber_in_outage(
                    img.as_bytes(),
                    img.width() as usize,
                    img.height() as usize,
                    dark,
                    &format!("Flyout {style:?} {theme:?} dark={dark}"),
                );
            }
        }
    }

    // Active delayed/stale live warning indicator retains amber even while historical gaps stay neutral slate.
    let stale_app = x783_app::appearance::AppearanceSettings::default();
    let stale_pal = stale_app.resolved_palette(Some(true));
    let stale_chart = overview::render(
        &window,
        None,
        OverviewStyle::Line,
        &stale_pal,
        false,
        0.0,
        (480.0, 220.0, 1.0),
        Timing { fresh: false, stale: true, before: None, transport: None },
    );
    let stale_img = stale_chart.image.to_rgba8().unwrap();
    let (sw, sh) = (stale_img.width() as usize, stale_img.height() as usize);
    let mut active_stale_amber = 0usize;
    for y in (sh * 65 / 100)..sh {
        for x in (sw * 85 / 100)..sw {
            let p = &stale_img.as_bytes()[(y * sw + x) * 4..][..4];
            if p[3] > 180 && p[0] > 190 && p[1] > 110 && p[2] < 70 {
                active_stale_amber += 1;
            }
        }
    }
    assert!(active_stale_amber > 10, "active stale endpoint dot must retain amber warning colour");
}
