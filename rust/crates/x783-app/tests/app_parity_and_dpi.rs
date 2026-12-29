//! Phase R2 `x783-app` verification tests:
//! - Multi-DPI (100%, 125%, 150%, 175%, 200%), multi-monitor, and 4-edge taskbar flyout placement
//!   anti-clipping guarantees.
//! - Windows Named Pipe control server live round-trip (`ping`, `wake status`, `busy`, `exit`).
//! - Dev-isolation path rules & HKCU Run guard.
//! - Headless `MinimalSoftwareWindow` renders of Concept D Flyout + Dashboard at 100% & 150% DPI
//!   via `run_self_test`.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tempfile::TempDir;
use x783_app::buildinfo::{BuildKind, classify_exe, resolve_runtime_paths};
use x783_app::control::{
    ControlHandler, ControlServer, control_pipe_name_for_localappdata, send_control_request,
};
use x783_app::selftest::run_self_test;
use x783_app::win_platform::{
    FLYOUT_MARGIN_LOGICAL, PREFERRED_FLYOUT_H, PREFERRED_FLYOUT_W, ScreenRect, TaskbarEdge,
    compute_flyout_placement,
};

#[test]
fn flyout_placement_never_clips_across_dpi_and_monitors() {
    let cases = [
        // 1920x1080 @ 100% (bottom taskbar)
        (
            ScreenRect { left: 0, top: 0, right: 1920, bottom: 1032 },
            ScreenRect { left: 0, top: 0, right: 1920, bottom: 1080 },
            1.0f32,
            TaskbarEdge::Bottom,
            false,
        ),
        // 1920x1080 @ 150% (work area 688 logical px -> preferred 608 fits UNCLAMPED!)
        (
            ScreenRect { left: 0, top: 0, right: 1920, bottom: 1032 },
            ScreenRect { left: 0, top: 0, right: 1920, bottom: 1080 },
            1.5,
            TaskbarEdge::Bottom,
            false,
        ),
        // 1920x1080 @ 175% (work area 590 logical px -> smoothly clamped so zero clipping!)
        (
            ScreenRect { left: 0, top: 0, right: 1920, bottom: 1032 },
            ScreenRect { left: 0, top: 0, right: 1920, bottom: 1080 },
            1.75,
            TaskbarEdge::Bottom,
            true,
        ),
        // 1366x768 @ 150% (small laptop screen -> clamped inside work area!)
        (
            ScreenRect { left: 0, top: 0, right: 1366, bottom: 720 },
            ScreenRect { left: 0, top: 0, right: 1366, bottom: 768 },
            1.5,
            TaskbarEdge::Bottom,
            true,
        ),
        // Left secondary monitor with negative X, top taskbar @ 125%
        (
            ScreenRect { left: -1920, top: 48, right: 0, bottom: 1080 },
            ScreenRect { left: -1920, top: 0, right: 0, bottom: 1080 },
            1.25,
            TaskbarEdge::Top,
            false,
        ),
        // 4K @ 200%, right taskbar
        (
            ScreenRect { left: 0, top: 0, right: 3744, bottom: 2160 },
            ScreenRect { left: 0, top: 0, right: 3840, bottom: 2160 },
            2.0,
            TaskbarEdge::Right,
            false,
        ),
        // 4K @ 200%, left taskbar
        (
            ScreenRect { left: 96, top: 0, right: 3840, bottom: 2160 },
            ScreenRect { left: 0, top: 0, right: 3840, bottom: 2160 },
            2.0,
            TaskbarEdge::Left,
            false,
        ),
    ];

    for (work, mon, scale, expected_edge, expect_clamped) in cases {
        let p = compute_flyout_placement(
            work,
            mon,
            PREFERRED_FLYOUT_W,
            PREFERRED_FLYOUT_H,
            scale,
            FLYOUT_MARGIN_LOGICAL,
        );
        assert_eq!(p.edge, expected_edge);
        assert_eq!(p.clamped_height, expect_clamped, "scale={scale} work={work:?}");
        assert!(p.phys_x >= work.left, "left clip: {p:?} vs {work:?}");
        assert!(p.phys_y >= work.top, "top clip: {p:?} vs {work:?}");
        assert!(p.phys_x + p.phys_w <= work.right, "right clip: {p:?} vs {work:?}");
        assert!(p.phys_y + p.phys_h <= work.bottom, "bottom clip: {p:?} vs {work:?}");
    }
}

#[test]
fn dev_isolation_and_pipe_name_parity() {
    // Pipe name matches Python `control.py` / `install_dashboard.ps1` SHA-256[:12] formula
    let n1 = control_pipe_name_for_localappdata(r"C:\Users\Owner\AppData\Local\");
    let n2 = control_pipe_name_for_localappdata(r"c:\users\owner\appdata\local");
    assert_eq!(n1, n2);
    assert!(n1.starts_with("UGREEN-X783-Dashboard-control-"));
    assert_eq!(n1.len(), "UGREEN-X783-Dashboard-control-".len() + 12);

    // Cargo target binaries classify as DevBuild and use dev/ isolated dirs
    let rust_root = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2).unwrap();
    let exe = rust_root.join("target").join("release").join("x783-app.exe");
    assert_eq!(classify_exe(&exe), BuildKind::DevBuild);

    // So do builds deployed by tools/build_dev.ps1: they must never run as a portable production build.
    for dir in ["dev", "dev-previous", "dev-debug"] {
        let deployed = rust_root.join("artifacts").join(dir).join("x783-app.exe");
        assert_eq!(classify_exe(&deployed), BuildKind::DevBuild, "{}", deployed.display());
    }

    let paths = resolve_runtime_paths(None, false, false);
    assert!(!paths.use_production);
    assert!(paths.settings_dir.ends_with("dev"));
    assert!(paths.local_dir.ends_with("dev"));
    assert_eq!(paths.app_user_model_id, "X783Dashboard.App.Dev");
}

#[cfg(windows)]
#[test]
fn windows_named_pipe_control_server_roundtrip() {
    struct TestHandler {
        busy: AtomicBool,
        exited: AtomicBool,
    }
    impl ControlHandler for TestHandler {
        fn busy_reason(&self) -> Option<String> {
            self.busy.load(Ordering::SeqCst).then(|| "mode change active".into())
        }
        fn request_exit(&self) {
            self.exited.store(true, Ordering::SeqCst);
        }
        fn request_show(&self) {}
        fn handle_wake_command(&self, cmd: &str) -> Option<String> {
            (cmd == "wake status")
                .then(|| "ok trace=off file=- transport=cloud state=Connected pause_left=0 quiet=- burst=0".into())
        }
    }

    let handler = Arc::new(TestHandler {
        busy: AtomicBool::new(true),
        exited: AtomicBool::new(false),
    });
    let pipe = format!("UGREEN-X783-test-pipe-{}", std::process::id());
    let server = ControlServer::start(&pipe, handler.clone());
    std::thread::sleep(Duration::from_millis(60));

    let ping = send_control_request(&pipe, "ping", 2000).unwrap();
    assert!(ping.starts_with("ok "));

    let wake = send_control_request(&pipe, "wake status", 2000).unwrap();
    assert!(wake.starts_with("ok trace=off "));

    let busy = send_control_request(&pipe, "exit", 2000).unwrap();
    assert_eq!(busy, "busy mode change active");
    assert!(!handler.exited.load(Ordering::SeqCst));

    handler.busy.store(false, Ordering::SeqCst);
    let ok_exit = send_control_request(&pipe, "exit", 2000).unwrap();
    assert!(ok_exit.starts_with("ok exiting "));
    std::thread::sleep(Duration::from_millis(280));
    assert!(handler.exited.load(Ordering::SeqCst));

    server.stop();
}

#[test]
fn headless_selftest_and_100_150_dpi_renders() {
    let tmp = TempDir::new().unwrap();
    let passed = run_self_test(tmp.path()).expect("run_self_test must pass cleanly");
    assert!(passed >= 18, "expected >= 18 self-test checks, got {passed}");

    for fname in [
        "selftest.json",
        "flyout_100dpi.png",
        "flyout_150dpi.png",
        "dashboard_100dpi.png",
        "dashboard_150dpi.png",
        "dashboard_devices_100dpi.png",
        "dashboard_devices_150dpi.png",
        "setup_welcome_100dpi.png",
        "setup_welcome_150dpi.png",
        "setup_connection_100dpi.png",
        "setup_connection_150dpi.png",
    ] {
        let p = tmp.path().join(fname);
        let meta = std::fs::metadata(&p).unwrap_or_else(|_| panic!("missing {fname}"));
        assert!(meta.len() > 200, "{fname} appears empty ({} bytes)", meta.len());
    }
}

#[test]
fn cloud_session_energy_integrates_10_25s_samples_and_preserves_gaps() {
    use x783_core::app_core::TelemetryStore;
    use x783_core::config::Settings;
    use x783_protocol::{PortIdentity, PortReading, PortSnapshot};

    let mut settings = Settings {
        poll_interval: 2.0,
        cloud_poll_interval: 10.0,
        transport: "cloud".into(),
        ..Default::default()
    };
    assert!((settings.effective_poll_interval() - 10.0).abs() < 1e-9);

    let mut store = TelemetryStore::new(settings.acquisition(), 0.0);
    assert!((store.port_states.max_dt - 30.0).abs() < 1e-9);

    let make_snap = |ts: f64, c1_w: f64| -> PortSnapshot {
        let mut ports = Vec::with_capacity(8);
        for i in 0..8 {
            let w = if i == 0 { c1_w } else { 0.0 };
            let v = if w > 0.0 { 20.0 } else { 0.0 };
            let a = if v > 0.0 { (w / v * 10.0).round() / 10.0 } else { 0.0 };
            ports.push(PortReading {
                identity: PortIdentity::for_record(i),
                volts: v,
                amps: a,
                watts: w,
                flag: u8::from(w > 0.0),
                extra_byte: if i < 7 { Some(if w > 0.0 { 5 } else { 0 }) } else { None },
                raw: String::new(),
            });
        }
        PortSnapshot {
            timestamp: ts,
            ports,
            total_watts: c1_w,
            raw_frame: String::new(),
            warnings: Vec::new(),
        }
    };

    // 10 Cloud samples spaced 10.25 s apart at 20.0 W (previously produced 0.0 Wh with 2 s poll_interval!)
    let t0 = 1_700_000_000.0;
    for k in 0..10 {
        let _ = store.on_ports(make_snap(t0 + (k as f64) * 10.25, 20.0), false);
    }
    let tr = store.port_states.get(0).expect("C1 tracker");
    let sess = tr.session.as_ref().expect("active C1 session");
    let expected_wh = 20.0 * (9.0 * 10.25) / 3600.0;
    assert!(
        (sess.energy_wh - expected_wh).abs() < 1e-6,
        "expected {expected_wh:.6} Wh, got {:.6} Wh",
        sess.energy_wh
    );
    assert!((sess.measured_s - 92.25).abs() < 1e-6);
    assert!((sess.unmeasured_s - 0.0).abs() < 1e-6);

    // Genuine 45 s missing-sample gap (> 30 s max_dt) must NOT integrate energy
    let t_after_gap = t0 + 9.0 * 10.25 + 45.0;
    let _ = store.on_ports(make_snap(t_after_gap, 20.0), false);
    let sess2 = store.port_states.get(0).unwrap().session.as_ref().unwrap();
    assert!((sess2.energy_wh - expected_wh).abs() < 1e-6);
    assert!((sess2.unmeasured_s - 45.0).abs() < 1e-6);

    // Planned Stay Dark gap (900 s > gap_end_s) must neither end the session nor integrate energy
    store.mark_planned_gap();
    let t_after_dark = t_after_gap + 900.0;
    let ended = store.on_ports(make_snap(t_after_dark, 20.0), false).0;
    assert!(ended.is_empty(), "planned Stay Dark gap must not end session");
    let sess3 = store.port_states.get(0).unwrap().session.as_ref().unwrap();
    assert!((sess3.energy_wh - expected_wh).abs() < 1e-6);
    assert!((sess3.unobserved_s - 900.0).abs() < 1e-6);

    // Switching back to Bluetooth tightens max_dt to 10.0 s (for 2.0 s BLE polling)
    settings.transport = "bluetooth".into();
    assert!((settings.effective_poll_interval() - 2.0).abs() < 1e-9);
    store.set_acquisition(settings.acquisition(), t_after_dark);
    assert!((store.port_states.max_dt - 10.0).abs() < 1e-9);
}

#[test]
fn historical_graphs_use_actual_timestamps_for_layout_gaps_and_inspection() {
    use x783_app::appearance::{AppearanceSettings, VizStyle, YAxisScaleMode};
    use x783_app::graphics::{ChartSample, PORT_COUNT, UiHealth};
    use x783_app::power_viz::styles::{MatrixColumn, matrix_columns};
    use x783_app::power_viz::{
        PowerVizInput, contiguous_segments, detect_latest_power_event, find_sample_at_timestamp,
        norm_x_to_timestamp, render_port_sparkline, render_power_viz,
        timestamp_to_norm_x,
    };
    use x783_core::history::Acquisition;
    use x783_core::transport::TransportKind;

    let w_end = 1_700_000_300.0;
    let w_start = w_end - 300.0; // 5-minute window
    // Cloud 10 s cadence -> 30 s gap limit
    let cloud = Acquisition { transport: TransportKind::Cloud, poll_s: 10.0 };

    // Sparse Cloud samples: only in the rightmost 120 s, with a genuine 55 s outage gap in the middle
    let mk = |age_s: f64, c1: f32, c2: f32| {
        let mut ports = [0.0f32; PORT_COUNT];
        ports[0] = c1;
        ports[1] = c2;
        ChartSample {
            timestamp: w_end - age_s,
            total: c1 + c2,
            ports,
            planned_gap: false,
            acquired: cloud,
            paused_from: f64::INFINITY,
            age_label: format!("-{}s", age_s as u64),
        }
    };
    let samples = vec![
        mk(120.0, 18.0, 0.0),
        mk(110.0, 18.2, 0.0),
        mk(100.0, 18.1, 0.0),
        // 55 s missing-sample gap (> 30 s) between -100 s and -45 s
        mk(45.0, 18.0, 12.0),
        mk(35.0, 18.0, 12.2),
        mk(25.0, 28.0, 12.0), // +10 W step event on C1
        mk(15.0, 27.8, 12.1),
        mk(5.0, 27.9, 12.0),
    ];

    // 1. Timestamps position honestly in [0.60, 0.983], NOT stretched across [0.0, 1.0]
    let x_first = timestamp_to_norm_x(samples[0].timestamp, w_start, w_end);
    let x_last = timestamp_to_norm_x(samples.last().unwrap().timestamp, w_start, w_end);
    assert!((x_first - 0.60).abs() < 1e-4, "expected 0.60, got {x_first}");
    assert!((x_last - (295.0 / 300.0)).abs() < 1e-4);

    // 2. Contiguous segments break cleanly across the 55 s gap
    let segs = contiguous_segments(&samples);
    assert_eq!(segs, vec![(0, 2), (3, 7)]);

    // 4. Inspection returns None when hovering empty left history or gap interior, and snaps to real sample
    let t_empty = norm_x_to_timestamp(0.20, w_start, w_end); // -240 s (no samples)
    assert!(find_sample_at_timestamp(&samples, t_empty, 300.0).is_none());
    let t_gap = norm_x_to_timestamp(228.0 / 300.0, w_start, w_end); // -72 s (inside 55 s gap)
    assert!(find_sample_at_timestamp(&samples, t_gap, 300.0).is_none());
    let t_hit = norm_x_to_timestamp(275.0 / 300.0, w_start, w_end); // -25 s (exact sample 5)
    assert_eq!(find_sample_at_timestamp(&samples, t_hit, 300.0), Some(5));

    // 5. Event detection skips the 55 s gap and catches the +10 W step at index 5
    let (ev_idx, ev_ts, ev_txt) = detect_latest_power_event(&samples).expect("event");
    assert_eq!(ev_idx, 5);
    assert!((ev_ts - (w_end - 25.0)).abs() < 1e-6);
    assert!(ev_txt.contains("C1 +10 W"), "unexpected event text: {ev_txt}");

    // 6. All historical renderers + sparklines render cleanly with timestamps & planned gaps
    let pal = AppearanceSettings::default().resolved_palette(Some(true));
    let planned = vec![(w_end - 260.0, w_end - 200.0)];
    for style in [VizStyle::PixelCurrent, VizStyle::Oscilloscope, VizStyle::Minimal] {
        let out = render_power_viz(&PowerVizInput {
            style,
            palette: &pal,
            health: UiHealth::Live,
            current_ports: samples.last().unwrap().ports,
            samples: &samples,
            window_start: w_start,
            window_end: w_end,
            planned_gaps: &planned,
            before: None,
            transport: None,
            inspected_port: None,
            y_scale_mode: YAxisScaleMode::Auto,
            y_max_override: None,
            pixel_pitch: 4,
            logical_w: 520.0,
            logical_h: 180.0,
            scale: 1.5,
        });
        assert!(out.peak_watts >= 39.9);
    }
    // 7. The pixel matrix shows measured values only: the highest one of each column, held until the
    //    next reading, with nothing in the outage, before the first reading or in the planned pause
    let columns = matrix_columns(
        &PowerVizInput {
            style: VizStyle::PixelCurrent,
            palette: &pal,
            health: UiHealth::Live,
            current_ports: samples.last().unwrap().ports,
            samples: &samples,
            window_start: w_start,
            window_end: w_end,
            planned_gaps: &planned,
            before: None,
            transport: None,
            inspected_port: None,
            y_scale_mode: YAxisScaleMode::Auto,
            y_max_override: None,
            pixel_pitch: 4,
            logical_w: 520.0,
            logical_h: 180.0,
            scale: 1.5,
        },
        60, // 5 s per column
    );
    let measured: Vec<f32> = samples.iter().map(|s| s.total).collect();
    for column in &columns {
        if let MatrixColumn::Reading { watts, .. } = column {
            assert!(measured.contains(watts), "{watts} W was never measured");
        }
    }
    assert_eq!(columns[4], MatrixColumn::Unknown, "before the first reading");
    assert_eq!(columns[10], MatrixColumn::Paused, "planned pause");
    assert_eq!(columns[45], MatrixColumn::Unknown, "outage");
    assert!(matches!(columns[55], MatrixColumn::Reading { watts, .. } if watts == samples[5].total));

    let _spark = render_port_sparkline(
        &samples,
        w_start,
        w_end,
        0,
        pal.port_ink(0),
        pal.rule,
        112,
        26,
    );
}

#[test]
#[cfg(simulator)]
fn flyout_and_overview_visualizations_persist_independently_and_stay_still() {
    use x783_app::appearance::{self, OverviewStyle, VizStyle};
    use x783_app::buildinfo::{BuildKind, RuntimePaths};
    use x783_app::sim::Scenario;
    use x783_app::state::AppController;

    let tmp = TempDir::new().unwrap();
    let paths = RuntimePaths {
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
    };

    let mut ctrl = AppController::new(paths.clone(), Some(true));
    ctrl.start_simulation(Scenario::MultiPort, 1.0).unwrap();
    ctrl.appearance.overview_style = OverviewStyle::Bars;
    ctrl.save_appearance();

    // Changing flyout visualization must NEVER overwrite Overview's Bars selection
    ctrl.set_viz_style(VizStyle::Oscilloscope.index());
    assert_eq!(ctrl.appearance.visualization, VizStyle::Oscilloscope);
    assert_eq!(ctrl.appearance.overview_style, OverviewStyle::Bars);

    // Reloading from disk preserves both independently
    let reloaded = appearance::load(&paths.settings_dir);
    assert_eq!(reloaded.visualization, VizStyle::Oscilloscope);
    assert_eq!(reloaded.overview_style, OverviewStyle::Bars);

    // No style draws on its own between readings, neither in the flyout nor in its preview
    for style in VizStyle::ALL {
        ctrl.set_viz_style(style.index());
        for flyout in [true, false] {
            ctrl.flyout_open = flyout;
            ctrl.dashboard_open = !flyout;
            assert!(!ctrl.needs_animation(), "{style:?} asks for frames");
        }
    }
}

#[test]
#[cfg(simulator)]
fn wallpaper_composition_state_transitions_duplicate_guard_and_thumbnail_cache() {
    use image::{Rgb, RgbImage};
    use x783_app::buildinfo::{BuildKind, RuntimePaths};
    use x783_app::sim::Scenario;
    use x783_app::state::{AppController, WallpaperUploadState};
    use x783_cloud::WallpaperFitMode;

    let tmp = TempDir::new().unwrap();
    let paths = RuntimePaths {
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
    };

    let mut ctrl = AppController::new(paths.clone(), Some(true));
    ctrl.start_simulation(Scenario::MultiPort, 1.0).unwrap();
    assert_eq!(ctrl.wp_upload_state, WallpaperUploadState::Empty);

    // Synthesize a 800x600 gradient test image
    let mut img = RgbImage::new(800, 600);
    for (x, y, px) in img.enumerate_pixels_mut() {
        *px = Rgb([((x * 255) / 800) as u8, ((y * 255) / 600) as u8, 120]);
    }
    ctrl.load_wallpaper_image_from_rgb("sunset.png".into(), img);
    assert_eq!(ctrl.wp_upload_state, WallpaperUploadState::Ready);
    let md5_initial = ctrl.wp_prepared.as_ref().unwrap().md5_hex.clone();

    // Panning & zooming updates composition and produces distinct JPEG bytes
    ctrl.set_wallpaper_zoom(180);
    assert!((ctrl.wp_adjust.zoom - 1.8).abs() < 1e-6);
    ctrl.pan_wallpaper(40.0, -25.0, 480.0);
    assert!(ctrl.wp_adjust.cx.abs() > 0.1 || ctrl.wp_adjust.cy.abs() > 0.1);
    let md5_zoomed = ctrl.wp_prepared.as_ref().unwrap().md5_hex.clone();
    assert_ne!(md5_initial, md5_zoomed);

    // Fit mode adds black letterbox borders on 4:3 image inside 560x170
    ctrl.set_wallpaper_fit_mode(1);
    assert_eq!(ctrl.wp_fit_mode, WallpaperFitMode::Fit);
    let left_edge = ctrl.wp_prepared.as_ref().unwrap().screen_rgb.get_pixel(0, 85).0;
    assert_eq!(left_edge, [0, 0, 0], "Fit mode must letterbox 4:3 image cleanly");

    // Reset returns to Fill 100% centered
    ctrl.reset_wallpaper_crop();
    assert_eq!(ctrl.wp_fit_mode, WallpaperFitMode::Fill);
    assert!((ctrl.wp_adjust.zoom - 1.0).abs() < 1e-6);
    assert_eq!(ctrl.wp_prepared.as_ref().unwrap().md5_hex, md5_initial);

    // Upload transitions Ready -> Uploaded -> Stored once the charger lists it, caches thumbnail locally, and blocks duplicate re-upload
    ctrl.start_wallpaper_upload();
    assert!(ctrl.wp_replace.is_none(), "the charger lists no custom wallpaper, so nothing is replaced");
    assert_eq!(ctrl.wp_upload_state, WallpaperUploadState::Uploaded);
    let t = ctrl.now();
    ctrl.advance_simulation_to(t + 2.0);
    assert_eq!(ctrl.wp_upload_state, WallpaperUploadState::Stored);
    let uploaded_id = ctrl.wp_last_uploaded_id.clone();
    assert!(!uploaded_id.is_empty());
    let kept = ctrl.simulation().unwrap().pictures.as_ref().unwrap().path().join(format!("{uploaded_id}.jpg"));
    assert!(kept.is_file(), "the gallery shows the uploaded picture");
    assert!(!paths.local_dir.join("wallpapers").exists(), "a simulated upload stays out of the real pictures");

    // Calling start_wallpaper_upload again in Stored state is a no-op (prevents duplicate upload)
    ctrl.start_wallpaper_upload();
    assert_eq!(ctrl.wp_upload_state, WallpaperUploadState::Stored);

    // Clicking "Set as wallpaper" transitions Stored -> Requested, and to Applied when the charger reports it
    ctrl.apply_uploaded_wallpaper();
    assert_eq!(ctrl.wp_upload_state, WallpaperUploadState::Requested);
    ctrl.advance_simulation_to(t + 10.0);
    assert_eq!(ctrl.wp_upload_state, WallpaperUploadState::Applied);
    assert_eq!(ctrl.active_wallpaper_id, uploaded_id);
}

#[test]
fn devices_inventory_auto_fetch_guards_dedup_staleness_and_offline_bluetooth() {
    use std::time::Instant;
    use x783_app::buildinfo::{BuildKind, RuntimePaths};
    use x783_app::state::{
        AppController, INVENTORY_ERROR_COOLDOWN_S, INVENTORY_STALE_AFTER_S, InventoryState,
    };

    let tmp = TempDir::new().unwrap();
    let paths = RuntimePaths {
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
    };

    let mut ctrl = AppController::new(paths, Some(true));
    let now = Instant::now();

    // Unauthenticated -> never auto-fetches or pops Sign-In Sheet
    ctrl.settings.transport = "cloud".into();
    assert!(!ctrl.should_auto_fetch_inventory(now));
    ctrl.on_devices_tab_opened();
    assert!(!ctrl.signin_sheet_open);
    assert_eq!(ctrl.inventory_state, InventoryState::Unauthenticated);

    // In-flight deduplication blocks concurrent fetches
    ctrl.inventory_inflight = true;
    assert!(!ctrl.should_auto_fetch_inventory(now));
    ctrl.inventory_inflight = false;

    // Fresh cache (< 120s) blocks unnecessary recurring Cloud requests
    ctrl.inventory_loaded_at = Some(now);
    assert!(!ctrl.should_auto_fetch_inventory(now + Duration::from_secs(INVENTORY_STALE_AFTER_S - 1)));

    // Error cooldown (< 30s) avoids hammering failing endpoint
    ctrl.inventory_loaded_at = None;
    ctrl.inventory_last_error_at = Some(now);
    assert!(!ctrl.should_auto_fetch_inventory(now + Duration::from_secs(INVENTORY_ERROR_COOLDOWN_S - 1)));

    // Offline Local Bluetooth mode never auto-fetches Cloud inventory
    ctrl.settings.transport = "bluetooth".into();
    ctrl.inventory_last_error_at = None;
    assert!(!ctrl.should_auto_fetch_inventory(now));
}
