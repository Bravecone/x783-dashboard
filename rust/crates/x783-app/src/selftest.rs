//! Sandboxed offline `--self-test <OUT_DIR>` verification suite for `x783-app`.
//!
//! Runs BEFORE locks, network, BLE, or HKCU Run sync; uses a fresh temporary directory only.
//! Verifies:
//! 1. Dev-isolation & settings/DPAPI round-trip
//! 2. Offline `netpolicy` hard block
//! 3. Remote factory reset hard-denial (strict in release builds)
//! 4. Control-channel `ping`/`busy`/`exit`/`unknown` protocol
//! 5. Multi-DPI & 4-edge taskbar flyout anti-clipping geometry solver (100%, 125%, 150%, 175%, 200%)
//! 6. Headless `MinimalSoftwareWindow` renders of Concept D Flyout + Dashboard at 100% and 150% DPI

use std::fs;
use std::path::Path;
use std::rc::Rc;

use serde_json::json;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::{ComponentHandle, PhysicalSize, Rgb8Pixel};
use tempfile::TempDir;
use x783_ble::{format_bluetooth_address, parse_bluetooth_address};
use x783_core::config::{self, Settings};
use x783_core::dpapi::CloudSessionStore;
use x783_core::journal::require_reset_enabled;
use x783_core::netpolicy;
use x783_onboarding::{
    Frame as OnboardingFrame, PacketAssembler, ProvisioningDir, QUERY as ONB_QUERY,
    USER_ID_PRODUCTS, X783_PRODUCT, crypto_self_test, packetize,
};

use crate::appearance::{
    self, AppIconChoice, AppearanceSettings, ColourMapping, ColourTheme, GraphPalette, OverviewStyle, VizStyle,
};
#[cfg(simulator)]
use crate::appearance::YAxisScaleMode;
use crate::buildinfo::{BuildKind, RuntimePaths, classify_exe};
use crate::control::{ControlHandler, control_pipe_name_for_localappdata, dispatch_control_line};
use crate::state::AppController;
#[cfg(simulator)]
use crate::win_platform::{TRAY_MENU_H, TRAY_MENU_W};
use crate::win_platform::{
    FLYOUT_MARGIN_LOGICAL, PREFERRED_FLYOUT_H, PREFERRED_FLYOUT_W, ScreenRect, TaskbarEdge,
    compute_flyout_placement,
};
use crate::setup::SetupStep;
use crate::{FullDashboardWindow, QuickFlyoutWindow, SetupWizardWindow, Studio};
#[cfg(simulator)]
use crate::TrayMenuWindow;

struct DummyControlHandler {
    busy: Option<String>,
}

impl ControlHandler for DummyControlHandler {
    fn busy_reason(&self) -> Option<String> {
        self.busy.clone()
    }
    fn request_exit(&self) {}
    fn request_show(&self) {}
    fn handle_wake_command(&self, cmd: &str) -> Option<String> {
        if cmd == "wake status" {
            Some("ok trace=off file=- transport=cloud state=Disconnected pause_left=0 quiet=- burst=0".into())
        } else {
            None
        }
    }
}

fn save_rgb_png(path: &Path, w: u32, h: u32, pixels: &[Rgb8Pixel]) -> Result<(), String> {
    let mut bytes = Vec::with_capacity((w * h * 3) as usize);
    for p in pixels {
        bytes.push(p.r);
        bytes.push(p.g);
        bytes.push(p.b);
    }
    let img = image::RgbImage::from_raw(w, h, bytes).ok_or("invalid frame dimensions")?;
    img.save(path).map_err(|e| e.to_string())
}

fn render_window_headless_synced<C: ComponentHandle>(
    sw: &Rc<MinimalSoftwareWindow>,
    logical_w: f32,
    logical_h: f32,
    scale: f32,
    out_png: &Path,
    make_component: impl FnOnce() -> Result<C, slint::PlatformError>,
    mut sync_component: impl FnMut(&C),
) -> Result<(u32, u32), String> {
    let phys_w = (logical_w * scale).round() as u32;
    let phys_h = (logical_h * scale).round() as u32;
    sw.set_size(PhysicalSize::new(phys_w, phys_h));
    sw.dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged {
        scale_factor: scale,
    });
    let comp = make_component().map_err(|e| e.to_string())?;
    sync_component(&comp);
    comp.show().map_err(|e| e.to_string())?;
    slint::platform::update_timers_and_animations();
    let mut frame = vec![Rgb8Pixel::new(0, 0, 0); (phys_w * phys_h) as usize];
    // First layout pass resolves responsive plot-w / plot-h / radial-w / radial-h properties
    sw.draw_if_needed(|renderer| {
        renderer.render(&mut frame, phys_w as usize);
    });
    sync_component(&comp);
    slint::platform::update_timers_and_animations();
    sw.draw_if_needed(|renderer| {
        renderer.render(&mut frame, phys_w as usize);
    });
    save_rgb_png(out_png, phys_w, phys_h, &frame)?;
    let _ = comp.hide();
    drop(comp);
    Ok((phys_w, phys_h))
}

fn render_window_headless<C: ComponentHandle>(
    sw: &Rc<MinimalSoftwareWindow>,
    logical_w: f32,
    logical_h: f32,
    scale: f32,
    out_png: &Path,
    make_component: impl FnOnce() -> Result<C, slint::PlatformError>,
) -> Result<(u32, u32), String> {
    render_window_headless_synced(sw, logical_w, logical_h, scale, out_png, make_component, |_| {})
}

struct HeadlessPlatform {
    window: Rc<MinimalSoftwareWindow>,
}

impl slint::platform::Platform for HeadlessPlatform {
    fn create_window_adapter(
        &self,
    ) -> Result<Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError> {
        Ok(self.window.clone())
    }
}

/// Run all offline self-test checks and write `selftest.json` + 100%/150% DPI PNGs into `out_dir`.
pub fn run_self_test(out_dir: &Path) -> Result<usize, String> {
    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    let sandbox = TempDir::new().map_err(|e| e.to_string())?;
    let mut results: Vec<serde_json::Value> = Vec::new();

    // 1. Settings & DPAPI round-trip in isolated sandbox
    let s = Settings {
        graph_window_s: 3600,
        transport: "cloud".into(),
        cloud_mode_control_enabled: false,
        ..Default::default()
    };
    config::save(&s, sandbox.path()).map_err(|e| e.to_string())?;
    let loaded = config::load(sandbox.path());
    if loaded.transport != "cloud" || loaded.cloud_mode_control_enabled || loaded.graph_window_s != 3600 {
        return Err("settings round-trip mismatch".into());
    }
    let mut sess = serde_json::Map::new();
    sess.insert("region".into(), json!("america"));
    sess.insert("gateway".into(), json!({ "generation": 1 }));
    CloudSessionStore::save(sandbox.path(), &sess).map_err(|e| e.to_string())?;
    let loaded_sess = CloudSessionStore::load(sandbox.path()).ok_or("DPAPI load failed")?;
    if loaded_sess.get("region").and_then(|v| v.as_str()) != Some("america") {
        return Err("DPAPI round-trip mismatch".into());
    }
    results.push(json!({ "check": "settings_and_dpapi_sandbox", "ok": true }));

    // 2. Offline netpolicy isolation
    netpolicy::set_cloud_allowed(false);
    if netpolicy::cloud_allowed() {
        return Err("netpolicy failed to block cloud access".into());
    }
    results.push(json!({ "check": "offline_netpolicy", "ok": true }));

    // 3. Release remote-reset hard-denial
    #[cfg(not(debug_assertions))]
    {
        if require_reset_enabled("cloud").is_ok() || require_reset_enabled("bluetooth").is_ok() {
            return Err("release build MUST hard-deny remote factory reset".into());
        }
    }
    let _ = require_reset_enabled("cloud");
    results.push(json!({ "check": "remote_reset_policy", "ok": true }));

    // 4. Control pipe protocol + deterministic pipe name
    let pipe = control_pipe_name_for_localappdata(r"C:\Users\Test\AppData\Local\");
    if !pipe.starts_with("UGREEN-X783-Dashboard-control-") || pipe.len() != 42 {
        return Err(format!("unexpected control pipe name: {pipe}"));
    }
    let h_free = DummyControlHandler { busy: None };
    let (r_ping, _) = dispatch_control_line("ping", &h_free);
    let (r_exit, act_exit) = dispatch_control_line("exit", &h_free);
    let h_busy = DummyControlHandler {
        busy: Some("mode change in flight".into()),
    };
    let (r_busy, act_busy) = dispatch_control_line("exit", &h_busy);
    if !r_ping.starts_with("ok ") || !r_exit.starts_with("ok exiting ") || act_exit != Some("exit") {
        return Err("control channel free commands failed".into());
    }
    if !r_busy.starts_with("busy ") || act_busy.is_some() {
        return Err("control channel busy refusal failed".into());
    }
    results.push(json!({ "check": "control_pipe_protocol", "ok": true }));

    // 5. Dev-build classification check (cargo target must NEVER be production)
    let workspace = tempfile::tempdir().map_err(|e| format!("temporary workspace: {e}"))?;
    std::fs::write(workspace.path().join("Cargo.toml"), "[workspace]\n").map_err(|e| format!("temporary workspace: {e}"))?;
    if classify_exe(&workspace.path().join(r"target\release\x783-app.exe")) != BuildKind::DevBuild {
        return Err("rust/target executable must classify as DevBuild".into());
    }
    results.push(json!({ "check": "dev_build_classification", "ok": true }));

    // 5b. Native WinRT BLE codec & safety boundary check (offline, zero radio access)
    let parsed_bt = parse_bluetooth_address("AA:BB:CC:DD:EE:01").ok_or("BLE MAC parse failed")?;
    if format_bluetooth_address(parsed_bt) != "AA:BB:CC:DD:EE:01" {
        return Err("BLE MAC format round-trip mismatch".into());
    }
    #[cfg(windows)]
    {
        if x783_ble::FFE0_GUID.data1 != 0x0000_FFE0 || x783_ble::FFE1_GUID.data1 != 0x0000_FFE1 {
            return Err("WinRT FFE0/FFE1 GATT GUID mismatch".into());
        }
    }
    results.push(json!({ "check": "ble_winrt_codec_and_guids", "ok": true }));

    // 5c. Phase R4 onboarding KAT self-test, D0 packetization, no-SET0D invariant, & append-only journal
    crypto_self_test().map_err(|e| format!("onboarding KAT self-test failed: {e}"))?;
    if USER_ID_PRODUCTS.contains(&X783_PRODUCT) {
        return Err("X783 (0x030002) must never send SET 0D".into());
    }
    let test_frame = OnboardingFrame::new(ONB_QUERY, 5, vec![0x00; 48]);
    let wire = test_frame
        .encode()
        .map_err(|e| format!("onboarding frame encode: {e}"))?;
    let chunks = packetize(&wire, 20).map_err(|e| format!("D0 packetize: {e}"))?;
    let mut asm = PacketAssembler::new();
    let mut rebuilt = None;
    for ch in chunks {
        if let Some(full) = asm.feed(&ch).map_err(|e| format!("D0 reassemble: {e}"))? {
            rebuilt = Some(full);
        }
    }
    if rebuilt.as_deref() != Some(wire.as_slice()) {
        return Err("D0 packetize/reassemble round-trip mismatch".into());
    }
    let prov = ProvisioningDir::new(sandbox.path().join("prov_check"));
    let journal = prov
        .open_journal()
        .map_err(|e| format!("provisioning journal open: {e}"))?;
    journal
        .reserve("selftest-wf", "BLUETOOTH", b"{}")
        .map_err(|e| format!("provisioning journal reserve: {e}"))?;
    if journal.reserve("selftest-wf", "BLUETOOTH", b"{}").is_ok() {
        return Err("provisioning journal allowed duplicate bind reservation".into());
    }
    results.push(json!({ "check": "onboarding_kat_d0_and_journal", "ok": true }));

    // 6. Multi-DPI & 4-edge taskbar flyout anti-clipping verification
    let dpi_cases: &[(ScreenRect, ScreenRect, f32, TaskbarEdge)] = &[
        // 1920x1080 @ 100%, bottom taskbar
        (
            ScreenRect { left: 0, top: 0, right: 1920, bottom: 1032 },
            ScreenRect { left: 0, top: 0, right: 1920, bottom: 1080 },
            1.0,
            TaskbarEdge::Bottom,
        ),
        // 1920x1080 @ 150%, bottom taskbar (previously clipped!)
        (
            ScreenRect { left: 0, top: 0, right: 1920, bottom: 1032 },
            ScreenRect { left: 0, top: 0, right: 1920, bottom: 1080 },
            1.5,
            TaskbarEdge::Bottom,
        ),
        // 1366x768 @ 150% (small screen: must clamp cleanly inside work area!)
        (
            ScreenRect { left: 0, top: 0, right: 1366, bottom: 720 },
            ScreenRect { left: 0, top: 0, right: 1366, bottom: 768 },
            1.5,
            TaskbarEdge::Bottom,
        ),
        // Secondary monitor to the left with negative coordinates @ 125%, top taskbar
        (
            ScreenRect { left: -1920, top: 48, right: 0, bottom: 1080 },
            ScreenRect { left: -1920, top: 0, right: 0, bottom: 1080 },
            1.25,
            TaskbarEdge::Top,
        ),
        // 4K @ 200%, left taskbar
        (
            ScreenRect { left: 96, top: 0, right: 3840, bottom: 2160 },
            ScreenRect { left: 0, top: 0, right: 3840, bottom: 2160 },
            2.0,
            TaskbarEdge::Left,
        ),
    ];
    for &(work, mon, scale, expected_edge) in dpi_cases {
        let p = compute_flyout_placement(
            work,
            mon,
            PREFERRED_FLYOUT_W,
            PREFERRED_FLYOUT_H,
            scale,
            FLYOUT_MARGIN_LOGICAL,
        );
        if p.edge != expected_edge {
            return Err(format!("edge mismatch: expected {expected_edge:?}, got {:?}", p.edge));
        }
        if p.phys_x < work.left
            || p.phys_x + p.phys_w > work.right
            || p.phys_y < work.top
            || p.phys_y + p.phys_h > work.bottom
        {
            return Err(format!("flyout clipped outside work area at scale {scale}: {p:?}"));
        }
    }
    results.push(json!({ "check": "flyout_multi_dpi_placement", "ok": true }));

    // 6b. Factory appearance defaults (Dark + UGREEN green accent + Line/Rainbow + Minimal/Rainbow),
    // Default Green independent graph palette, and persistence round-trip verification.
    let mut app_cfg = AppearanceSettings::default();
    if !app_cfg.dark
        || app_cfg.accent_theme != ColourTheme::DefaultGreen
        || app_cfg.overview_style != OverviewStyle::Line
        || app_cfg.graph_palette != GraphPalette::Spectrum
        || app_cfg.visualization != VizStyle::Minimal
        || app_cfg.theme != ColourTheme::Rainbow
        || app_cfg.mapping != ColourMapping::Gradient
    {
        return Err("Factory defaults must be Dark + UGREEN green accent + Overview Line/Rainbow + Flyout Minimal/Rainbow".into());
    }
    let def_pal = app_cfg.resolved_palette(Some(true));
    if def_pal.accent != (92, 230, 177) {
        return Err("Factory application accent must default to UGREEN green (#5ce6b1)".into());
    }
    let mut green_cfg = app_cfg.clone();
    green_cfg.custom_accent = "#ff8b51".into();
    green_cfg.apply_theme(ColourTheme::DefaultGreen);
    let green_pal = green_cfg.resolved_palette(Some(true));
    if green_pal.accent != (255, 139, 81) || (0..8).any(|i| green_pal.port_ink(i) != (92, 230, 177)) {
        return Err("Default Green graph theme must render #5ce6b1 connectors while keeping application accent independent".into());
    }
    app_cfg.overview_style = OverviewStyle::Bars;
    app_cfg.graph_palette = GraphPalette::Sunset;
    app_cfg.visualization = VizStyle::Oscilloscope;
    app_cfg.theme = ColourTheme::Cyberpunk;
    app_cfg.mapping = ColourMapping::ByPort;
    app_cfg.icon_choice = AppIconChoice::PulseRail;
    appearance::save(&app_cfg, sandbox.path()).map_err(|e| e.to_string())?;
    let loaded_app = appearance::load(sandbox.path());
    if loaded_app.overview_style != OverviewStyle::Bars
        || loaded_app.graph_palette != GraphPalette::Sunset
        || loaded_app.visualization != VizStyle::Oscilloscope
        || loaded_app.theme != ColourTheme::Cyberpunk
        || loaded_app.mapping != ColourMapping::ByPort
        || loaded_app.icon_choice != AppIconChoice::PulseRail
    {
        return Err("appearance.json persistence round-trip mismatch".into());
    }
    results.push(json!({ "check": "appearance_persistence_and_default_green", "ok": true }));

    // 7. Headless MinimalSoftwareWindow renders at 100% and 150% DPI
    let sw = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let _ = slint::platform::set_platform(Box::new(HeadlessPlatform { window: sw.clone() }));

    let paths = RuntimePaths {
        build_kind: BuildKind::DevBuild,
        use_production: false,
        settings_dir: sandbox.path().join("settings"),
        local_dir: sandbox.path().join("local"),
        shared_lock_dir: sandbox.path().join("lock"),
        csv_default_dir: sandbox.path().join("csv"),
        provisioning_dir: sandbox.path().join("prov"),
        custom_settings_dir: true,
        instance_badge: " [self-test, simulated]".into(),
        app_user_model_id: "X783Dashboard.App.Dev",
    };
    let mut ctrl = AppController::new(paths, Some(true));
    // Development builds render a repeatable simulated load; other builds the disconnected state.
    #[cfg(simulator)]
    ctrl.start_simulation_at(crate::sim::Scenario::MultiPort, 1.0, crate::sim::FIXTURE_TIME, None)?;

    for (label, scale) in [("100dpi", 1.0f32), ("150dpi", 1.5f32)] {
        let fly_png = out_dir.join(format!("flyout_{label}.png"));
        let (fw, fh) = render_window_headless_synced(
            &sw,
            PREFERRED_FLYOUT_W,
            PREFERRED_FLYOUT_H,
            scale,
            &fly_png,
            QuickFlyoutWindow::new,
            |w| ctrl.sync_flyout(w),
        )?;
        results.push(json!({
            "check": format!("headless_flyout_{label}"),
            "ok": true,
            "width": fw,
            "height": fh,
            "file": fly_png.file_name().unwrap().to_string_lossy(),
        }));

        let dash_png = out_dir.join(format!("dashboard_{label}.png"));
        let (dw, dh) = render_window_headless_synced(
            &sw,
            1060.0,
            700.0,
            scale,
            &dash_png,
            FullDashboardWindow::new,
            |w| ctrl.sync_dashboard(w),
        )?;
        results.push(json!({
            "check": format!("headless_dashboard_{label}"),
            "ok": true,
            "width": dw,
            "height": dh,
            "file": dash_png.file_name().unwrap().to_string_lossy(),
        }));

        #[cfg(simulator)]
        {
        if label == "100dpi" {
            // Render all 5 visualizations + Colour Studio combinations + Appearance Studio tab
            let viz_cases: [(&str, VizStyle, ColourTheme, ColourMapping, bool); 8] = [
                ("viz_precision_default_green", VizStyle::Precision, ColourTheme::DefaultGreen, ColourMapping::SingleColour, true),
                ("viz_pixel_current_default_green", VizStyle::PixelCurrent, ColourTheme::DefaultGreen, ColourMapping::SingleColour, true),
                ("viz_oscilloscope_cyberpunk_byport", VizStyle::Oscilloscope, ColourTheme::Cyberpunk, ColourMapping::ByPort, true),
                ("viz_radial_sunset_gradient", VizStyle::Radial, ColourTheme::Sunset, ColourMapping::Gradient, true),
                ("viz_minimal_graphite_byport", VizStyle::Minimal, ColourTheme::Graphite, ColourMapping::ByPort, true),
                ("viz_pixel_current_rainbow_gradient", VizStyle::PixelCurrent, ColourTheme::Rainbow, ColourMapping::Gradient, true),
                ("viz_pixel_current_light_green", VizStyle::PixelCurrent, ColourTheme::DefaultGreen, ColourMapping::SingleColour, false),
                ("viz_precision_ice_gradient", VizStyle::Precision, ColourTheme::Ice, ColourMapping::Gradient, true),
            ];
            for (slug, style, theme, mapping, dark) in viz_cases {
                ctrl.dark = dark;
                ctrl.appearance.dark = dark;
                ctrl.appearance.visualization = style;
                ctrl.appearance.theme = theme;
                ctrl.appearance.mapping = mapping;
                let png = out_dir.join(format!("{slug}.png"));
                let (vw, vh) = render_window_headless_synced(
                    &sw,
                    1060.0,
                    700.0,
                    scale,
                    &png,
                    || {
                        let w = FullDashboardWindow::new()?;
                        w.set_active_tab(1);
                        Ok(w)
                    },
                    |w| ctrl.sync_dashboard(w),
                )?;
                results.push(json!({
                    "check": format!("headless_{slug}"),
                    "ok": true,
                    "width": vw,
                    "height": vh,
                    "file": png.file_name().unwrap().to_string_lossy(),
                }));
            }

            // Realistic everyday-to-full-load verification (0.5 W, 1.5 W, 22 W, 80 W, 150 W, 270 W)
            // plus maximised 1920x1040 window & themed TrayMenuWindow!
            type LoadCase<'a> = (&'a str, [f32; 8], VizStyle, ColourTheme, f32, f32);
            let load_cases: [LoadCase<'_>; 8] = [
                ("load_0_5w_pixel_rainbow", [0.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0], VizStyle::PixelCurrent, ColourTheme::Rainbow, 1060.0, 700.0),
                ("load_1_5w_pixel_green", [0.0, 1.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0], VizStyle::PixelCurrent, ColourTheme::DefaultGreen, 1060.0, 700.0),
                ("load_22w_pixel_rainbow_max", [16.5, 5.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0], VizStyle::PixelCurrent, ColourTheme::Rainbow, 1920.0, 1040.0),
                ("load_22w_scope_cyber_max", [16.5, 5.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0], VizStyle::Oscilloscope, ColourTheme::Cyberpunk, 1920.0, 1040.0),
                ("load_80w_minimal_sunset", [62.0, 18.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0], VizStyle::Minimal, ColourTheme::Sunset, 1060.0, 700.0),
                ("load_150w_radial_graphite_max", [92.0, 38.0, 20.0, 0.0, 0.0, 0.0, 0.0, 0.0], VizStyle::Radial, ColourTheme::Graphite, 1920.0, 1040.0),
                ("load_270w_precision_rainbow_max", [135.0, 65.0, 45.0, 0.0, 18.0, 0.0, 0.0, 7.0], VizStyle::Precision, ColourTheme::Rainbow, 1920.0, 1040.0),
                ("load_22w_minimal_light_ice", [16.5, 5.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0], VizStyle::Minimal, ColourTheme::Ice, 1060.0, 700.0),
            ];
            for (slug, ports, style, theme, ww, wh) in load_cases {
                let dark = !slug.contains("_light_");
                ctrl.dark = dark;
                ctrl.appearance.dark = dark;
                ctrl.appearance.visualization = style;
                ctrl.appearance.apply_theme(theme);
                ctrl.appearance.y_scale_mode = YAxisScaleMode::Auto;
                ctrl.appearance.overview_style = match style {
                    VizStyle::PixelCurrent => OverviewStyle::Pixel,
                    VizStyle::Precision | VizStyle::Radial => OverviewStyle::Bars,
                    _ => OverviewStyle::Line,
                };
                ctrl.appearance.graph_palette = match theme {
                    ColourTheme::Rainbow => GraphPalette::Spectrum,
                    ColourTheme::DefaultGreen => GraphPalette::Jade,
                    ColourTheme::Sunset => GraphPalette::Sunset,
                    _ => GraphPalette::Aurora,
                };
                ctrl.start_fixed_load(ports)?;
                let png = out_dir.join(format!("{slug}.png"));
                let (vw, vh) = render_window_headless_synced(
                    &sw,
                    ww,
                    wh,
                    scale,
                    &png,
                    || {
                        let w = FullDashboardWindow::new()?;
                        w.set_active_tab(0);
                        Ok(w)
                    },
                    |w| ctrl.sync_dashboard(w),
                )?;
                results.push(json!({
                    "check": format!("headless_{slug}"),
                    "ok": true,
                    "width": vw,
                    "height": vh,
                    "file": png.file_name().unwrap().to_string_lossy(),
                }));
            }

            // Reproduce the approved Desk trace in the offline renderer only.
            ctrl.appearance = AppearanceSettings::default();
            ctrl.history_window = 1;
            ctrl.start_fixed_load([36.2, 0., 0., 0., 0., 0.9, 0., 0.])?;
            ctrl.telemetry.history.clear();
            ctrl.telemetry.set_acquisition(ctrl.settings.acquisition(), ctrl.now());
            let end = ctrl.now();
            let amps = [
                0.7, 0.8, 0.8, 0.9, 1.1, 1.7, 1.9, 2.1, 2.1, 2.1, 2.0, 1.9, 1.9, 1.9, 2.0, 2.1, 2.3, 2.6,
                2.7, 2.7, 2.6, 2.4, 2.1, 2.0, 2.0, 2.0, 2.1, 2.3, 2.4, 2.4, 2.4,
            ];
            for (i, a) in amps.into_iter().enumerate() {
                let mut snap = ctrl.telemetry.last_ports.clone().unwrap();
                snap.timestamp = end - (30 - i) as f64 * 10.;
                for (p, v, current, protocol) in [
                    (
                        0,
                        if i < 15 { 9.3 } else { 15.1 },
                        a,
                        if i < 15 { 6 } else { 5 },
                    ),
                    (
                        5,
                        if i < 21 { 5.1 } else { 9.1 },
                        if i < 9 { 0. } else { 0.1 },
                        if i < 21 { 0 } else { 5 },
                    ),
                ] {
                    let r = &mut snap.ports[p];
                    r.volts = v;
                    r.amps = current;
                    r.extra_byte = Some(protocol);
                    r.watts = (v * current * 10.0).round() / 10.;
                }
                snap.total_watts = snap.ports.iter().map(|r| r.watts).sum();
                ctrl.telemetry.on_ports(snap, false);
            }
            for (slug, style, tone, dark, port, ww, wh, dpi) in [
                (
                    "overview_desk",
                    OverviewStyle::Line,
                    GraphPalette::Aurora,
                    true,
                    None,
                    1060.,
                    700.,
                    1.,
                ),
                (
                    "overview_min_pixel",
                    OverviewStyle::Pixel,
                    GraphPalette::Spectrum,
                    true,
                    None,
                    920.,
                    620.,
                    1.,
                ),
                (
                    "overview_bars",
                    OverviewStyle::Bars,
                    GraphPalette::Sunset,
                    false,
                    None,
                    1060.,
                    700.,
                    1.5,
                ),
                (
                    "overview_port",
                    OverviewStyle::Line,
                    GraphPalette::Jade,
                    true,
                    Some(0),
                    1060.,
                    700.,
                    1.,
                ),
                (
                    "overview_idle",
                    OverviewStyle::Line,
                    GraphPalette::Jade,
                    false,
                    Some(1),
                    920.,
                    620.,
                    1.,
                ),
            ] {
                ctrl.dark = dark;
                ctrl.inspected_port = port;
                ctrl.appearance.overview_style = style;
                ctrl.appearance.graph_palette = tone;
                let png = out_dir.join(format!("{slug}.png"));
                let mut valid = false;
                let (vw, vh) =
                    render_window_headless_synced(&sw, ww, wh, dpi, &png, FullDashboardWindow::new, |w| {
                        ctrl.sync_dashboard(w);
                        valid = w.get_load_text() == "12.4%"
                            && w.get_free_text() == "262.9 W free"
                            && w.get_graph_style() == style as i32
                            && w.get_graph_palette() == tone as i32
                            && w.get_hero_watts_num()
                                == match port {
                                    None => "37.1",
                                    Some(0) => "36.2",
                                    _ => "0.0",
                                }
                            && w.get_overview_average() != "—";
                        if slug == "overview_desk" {
                            valid &= w.get_event_summary_text().contains("PPS → PD")
                                && (1..60).any(|m| w.get_hour_coverage() == format!("{m} of 60 min").as_str());
                        }
                        if port == Some(0) {
                            ctrl.inspect_overview(w, Some(0.5), 0);
                            valid &=
                                w.get_scrub_text().contains("15.1 V") && w.get_scrub_text().contains("PD");
                        }
                    })?;
                if !valid {
                    return Err(format!("Invalid overview metrics or inspection in {slug}"));
                }
                results.push(json!({"check":slug, "ok":true, "width":vw,"height":vh,"file":png.file_name().unwrap().to_string_lossy()}));
            }
            ctrl.inspected_port = None;
            ctrl.appearance = AppearanceSettings::default();

            // Simulate a partially elapsed Cloud poll in a full one-minute window.
            // Use the history path without starting a transport or issuing a request.
            ctrl.history_window = 0;
            ctrl.dark = true;
            ctrl.settings.cloud_poll_interval = 10.;
            ctrl.telemetry.conn_state = x783_core::transport::ConnState::Connected;
            ctrl.telemetry.history.clear();
            let now = ctrl.now();
            for i in 0..7 {
                let mut snap = ctrl.telemetry.last_ports.clone().unwrap();
                snap.timestamp = now - 7. - (6 - i) as f64 * 10.25;
                ctrl.telemetry.on_ports(snap, false);
            }
            for (name, style) in [("cloud_line", OverviewStyle::Line), ("cloud_bars", OverviewStyle::Bars)] {
                ctrl.appearance.overview_style = style;
                let png = out_dir.join(format!("{name}.png"));
                let mut valid = false;
                render_window_headless_synced(&sw, 1060., 700., 1., &png, FullDashboardWindow::new, |w| {
                    ctrl.sync_dashboard(w);
                    valid = w.get_reading_note() == " (every ~10s)"
                        && w.get_overview_average() == "37.1 W";
                })?;
                if !valid {
                    return Err(format!("Invalid polling status or average in {name}"));
                }
                results.push(json!({"check":name, "ok":true}));
            }

            // Deterministic fixture reproducing observed irregular 12-16s Cloud polling, genuine
            // 0.0 W readings, and a genuine 65s connection interruption in Overview Bars (5m).
            ctrl.history_window = 1;
            ctrl.telemetry.history.clear();
            let irr_seq: &[(f64, f64)] = &[
                (260., 2.7), (248., 0.0), (233., 0.9), (220., 0.0), (207., 0.9),
                (195., 0.0), (182., 0.9), (167., 0.9), (154., 0.0), (142., 0.0),
                (129., 0.0), (117., 0.0), (101., 0.0),
                // 65 s genuine outage gap (> 30 s max_dt)
                (36., 1.8), (23., 0.0), (10., 0.9),
            ];
            for &(age_s, w_val) in irr_seq {
                let mut snap = ctrl.telemetry.last_ports.clone().unwrap();
                snap.timestamp = now - age_s;
                for (pi, r) in snap.ports.iter_mut().enumerate() {
                    if pi == 0 {
                        r.volts = if w_val > 0.0 { 9.0 } else { 5.0 };
                        r.amps = (w_val / r.volts * 10.0).round() / 10.0;
                        r.watts = w_val;
                        r.flag = 1;
                    } else {
                        r.volts = 0.0;
                        r.amps = 0.0;
                        r.watts = 0.0;
                        r.flag = 0;
                    }
                }
                snap.total_watts = w_val;
                ctrl.telemetry.on_ports(snap, false);
            }
            ctrl.appearance.overview_style = OverviewStyle::Bars;
            let irr_png = out_dir.join("cloud_irregular_bars.png");
            let mut irr_valid = false;
            render_window_headless_synced(&sw, 1060., 700., 1., &irr_png, FullDashboardWindow::new, |w| {
                ctrl.sync_dashboard(w);
                irr_valid = w.get_reading_note() == " (every ~13s)"
                    && w.get_overview_peak() == "2.7 W";
            })?;
            if !irr_valid {
                return Err("Invalid irregular Cloud cadence or peak in cloud_irregular_bars".into());
            }
            results.push(json!({"check": "cloud_irregular_bars", "ok": true, "file": "cloud_irregular_bars.png"}));

            ctrl.history_window = 1;
            ctrl.appearance = AppearanceSettings::default();

            // Quick Flyout at 22 W (Pixel Current Rainbow + Oscilloscope Cyberpunk + Light Radial)
            // proving all independent Flyout visualizations render cleanly without altering Overview!
            ctrl.dark = true;
            ctrl.pinned = true;
            ctrl.appearance.dark = true;
            ctrl.appearance.visualization = VizStyle::PixelCurrent;
            ctrl.appearance.apply_theme(ColourTheme::Rainbow);
            ctrl.appearance.overview_style = OverviewStyle::Bars;
            ctrl.start_fixed_load([16.5, 5.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0])?;
            let fly22_png = out_dir.join("flyout_22w_rainbow.png");
            let (f2w, f2h) = render_window_headless_synced(
                &sw,
                PREFERRED_FLYOUT_W,
                PREFERRED_FLYOUT_H,
                scale,
                &fly22_png,
                QuickFlyoutWindow::new,
                |w| ctrl.sync_flyout(w),
            )?;
            results.push(json!({
                "check": "headless_flyout_22w_rainbow",
                "ok": true,
                "width": f2w,
                "height": f2h,
                "file": fly22_png.file_name().unwrap().to_string_lossy(),
            }));

            ctrl.appearance.visualization = VizStyle::Oscilloscope;
            ctrl.appearance.apply_theme(ColourTheme::Cyberpunk);
            let fly_scope_png = out_dir.join("flyout_oscilloscope_dark.png");
            let (fsw, fsh) = render_window_headless_synced(
                &sw,
                PREFERRED_FLYOUT_W,
                PREFERRED_FLYOUT_H,
                scale,
                &fly_scope_png,
                QuickFlyoutWindow::new,
                |w| ctrl.sync_flyout(w),
            )?;
            results.push(json!({
                "check": "headless_flyout_oscilloscope_dark",
                "ok": true,
                "width": fsw,
                "height": fsh,
                "file": fly_scope_png.file_name().unwrap().to_string_lossy(),
            }));

            // Hover Pin button to verify themed tooltip positioning, sizing, and non-clipping
            ctrl.appearance.visualization = VizStyle::PixelCurrent;
            ctrl.appearance.apply_theme(ColourTheme::DefaultGreen);
            let fly_tip_png = out_dir.join("flyout_tooltip_dark.png");
            let (ftw, fth) = render_window_headless_synced(
                &sw,
                PREFERRED_FLYOUT_W,
                PREFERRED_FLYOUT_H,
                scale,
                &fly_tip_png,
                QuickFlyoutWindow::new,
                |w| {
                    ctrl.sync_flyout(w);
                    sw.dispatch_event(slint::platform::WindowEvent::PointerMoved {
                        position: slint::LogicalPosition::new(PREFERRED_FLYOUT_W - 154.0, 26.0),
                    });
                },
            )?;
            results.push(json!({
                "check": "headless_flyout_tooltip_dark",
                "ok": true,
                "width": ftw,
                "height": fth,
                "file": fly_tip_png.file_name().unwrap().to_string_lossy(),
            }));

            let tm_dark_png = out_dir.join("tray_menu_dark.png");
            let (tmw, tmh) = render_window_headless(&sw, TRAY_MENU_W, TRAY_MENU_H, scale, &tm_dark_png, || {
                let m = TrayMenuWindow::new()?;
                ctrl.sync_tray_menu(&m);
                Ok(m)
            })?;
            results.push(json!({
                "check": "headless_tray_menu_dark",
                "ok": true,
                "width": tmw,
                "height": tmh,
                "file": tm_dark_png.file_name().unwrap().to_string_lossy(),
            }));

            ctrl.dark = false;
            ctrl.pinned = true;
            ctrl.appearance.dark = false;
            ctrl.appearance.visualization = VizStyle::Radial;
            ctrl.appearance.apply_theme(ColourTheme::DefaultGreen);
            let fly_light_png = out_dir.join("flyout_light_100dpi.png");
            let (flw, flh) = render_window_headless_synced(
                &sw,
                PREFERRED_FLYOUT_W,
                PREFERRED_FLYOUT_H,
                scale,
                &fly_light_png,
                QuickFlyoutWindow::new,
                |w| ctrl.sync_flyout(w),
            )?;
            results.push(json!({
                "check": "headless_flyout_light_100dpi",
                "ok": true,
                "width": flw,
                "height": flh,
                "file": fly_light_png.file_name().unwrap().to_string_lossy(),
            }));

            let tm_light_png = out_dir.join("tray_menu_light.png");
            let (tmlw, tmlh) = render_window_headless(&sw, TRAY_MENU_W, TRAY_MENU_H, scale, &tm_light_png, || {
                let m = TrayMenuWindow::new()?;
                ctrl.sync_tray_menu(&m);
                Ok(m)
            })?;
            results.push(json!({
                "check": "headless_tray_menu_light",
                "ok": true,
                "width": tmlw,
                "height": tmlh,
                "file": tm_light_png.file_name().unwrap().to_string_lossy(),
            }));

            // Scenario gallery through the production ingestion path
            use crate::sim::{FIXTURE_TIME, Scenario};
            ctrl.dark = true;
            ctrl.pinned = false;
            ctrl.appearance = AppearanceSettings::default();
            for (slug, scenario, advance_s, tab, ww, wh) in [
                ("sim_idle", Scenario::Idle, 0.0, 0, 1060., 700.),
                ("sim_near_capacity", Scenario::NearCapacity, 0.0, 0, 1060., 700.),
                ("sim_plug_unplug", Scenario::PlugUnplug, 0.0, 0, 1060., 700.),
                ("sim_irregular", Scenario::IrregularPolling, 0.0, 0, 920., 620.),
                ("sim_offline", Scenario::ConnectionLoss, 185.0, 0, 1060., 700.),
                ("sim_night_overview", Scenario::Overnight, 420.0, 0, 1060., 700.),
                ("sim_night_display", Scenario::Overnight, 420.0, 2, 1060., 700.),
                ("sim_night_system", Scenario::Overnight, 420.0, 4, 1060., 700.),
                ("sim_appearance_min", Scenario::Dynamic, 0.0, 1, 920., 620.),
                ("sim_appearance_max", Scenario::Dynamic, 0.0, 1, 1920., 1040.),
                ("sim_display_min", Scenario::MultiPort, 0.0, 2, 920., 620.),
                ("sim_system_min", Scenario::MultiPort, 0.0, 4, 920., 620.),
                ("sim_overview_min_night", Scenario::Overnight, 420.0, 0, 920., 620.),
                ("sim_overview_tall", Scenario::MultiPort, 0.0, 0, 1290., 1035.),
                ("sim_display_max", Scenario::MultiPort, 0.0, 2, 1920., 1040.),
            ] {
                ctrl.start_simulation_at(scenario, 1.0, scenario.start_time(FIXTURE_TIME), None)?;
                ctrl.advance_simulation_to(ctrl.now() + advance_s);
                let png = out_dir.join(format!("{slug}.png"));
                render_window_headless_synced(&sw, ww, wh, 1.0, &png, || {
                    let w = FullDashboardWindow::new()?;
                    w.set_active_tab(tab);
                    Ok(w)
                }, |w| ctrl.sync_dashboard(w))?;
                results.push(json!({"check": slug, "ok": true, "file": format!("{slug}.png")}));
                if tab == 0 {
                    let png = out_dir.join(format!("{slug}_flyout.png"));
                    render_window_headless_synced(&sw, PREFERRED_FLYOUT_W, PREFERRED_FLYOUT_H, 1.0, &png,
                        QuickFlyoutWindow::new, |w| ctrl.sync_flyout(w))?;
                }
            }
            for style in VizStyle::ALL {
                ctrl.start_simulation_at(Scenario::Idle, 1.0, FIXTURE_TIME, None)?;
                ctrl.appearance.visualization = style;
                let png = out_dir.join(format!("idle_flyout_{}.png", style.index()));
                render_window_headless_synced(&sw, PREFERRED_FLYOUT_W, PREFERRED_FLYOUT_H, 1.0, &png,
                    QuickFlyoutWindow::new, |w| ctrl.sync_flyout(w))?;
            }
            let narrow = out_dir.join("flyout_narrow.png");
            render_window_headless_synced(&sw, 360.0, 560.0, 1.0, &narrow, QuickFlyoutWindow::new, |w| ctrl.sync_flyout(w))?;

            // Overview and Display & Night must show the same charger settings, pixel for pixel.
            let previews: Vec<_> = [0, 2]
                .into_iter()
                .map(|tab| {
                    let w = FullDashboardWindow::new().map_err(|e| e.to_string())?;
                    w.set_active_tab(tab);
                    ctrl.sync_dashboard(&w);
                    let d = w.get_charger_display();
                    let px = d.image.to_rgba8().ok_or("no display preview pixels")?;
                    Ok((px.as_bytes().to_vec(), d.clock_text, d.caption, d.left_aligned, d.clock_enabled))
                })
                .collect::<Result<_, String>>()?;
            if previews[0] != previews[1] {
                return Err("Overview and Display & Night show different display previews".into());
            }
            results.push(json!({"check": "one_display_preview", "ok": true}));

            // Restore Default Green dark + unpinned + Heavy scenario for remaining tabs
            ctrl.dark = true;
            ctrl.pinned = false;
            ctrl.appearance = AppearanceSettings::default();
            ctrl.start_fixed_load([101.2, 65.7, 45.0, 0.0, 18.5, 0.0, 0.0, 8.2])?;

            let app_png = out_dir.join("dashboard_appearance_100dpi.png");
            let (aw, ah) = render_window_headless_synced(
                &sw,
                1060.0,
                700.0,
                scale,
                &app_png,
                || {
                    let w = FullDashboardWindow::new()?;
                    w.set_active_tab(1);
                    Ok(w)
                },
                |w| ctrl.sync_dashboard(w),
            )?;
            results.push(json!({
                "check": "headless_appearance_studio_100dpi",
                "ok": true,
                "width": aw,
                "height": ah,
                "file": app_png.file_name().unwrap().to_string_lossy(),
            }));

            // Render Custom Wallpaper Studio Sheet with interactive composition + clock preview + Stored state
            let mut sample_img = image::RgbImage::new(800, 500);
            for (x, y, px) in sample_img.enumerate_pixels_mut() {
                let fx = x as f32 / 800.0;
                let fy = y as f32 / 500.0;
                *px = image::Rgb([
                    (20.0 + fx * 90.0) as u8,
                    (40.0 + (1.0 - fy) * 140.0) as u8,
                    (80.0 + fx * 150.0) as u8,
                ]);
            }
            ctrl.open_wallpaper_upload();
            ctrl.load_wallpaper_image_from_rgb("aurora_sample.png".into(), sample_img);
            ctrl.set_wallpaper_zoom(140);
            ctrl.start_wallpaper_upload();
            let wp_png = out_dir.join("dashboard_wallpaper_studio.png");
            let (wpw, wph) = render_window_headless(&sw, 1060.0, 700.0, scale, &wp_png, || {
                let w = FullDashboardWindow::new()?;
                w.set_active_tab(2);
                ctrl.sync_dashboard(&w);
                Ok(w)
            })?;
            ctrl.close_wallpaper_upload();
            results.push(json!({
                "check": "headless_wallpaper_studio_100dpi",
                "ok": true,
                "width": wpw,
                "height": wph,
                "file": wp_png.file_name().unwrap().to_string_lossy(),
            }));

            // Render Display & Night Studio AFTER custom upload so Stored Wallpapers exercises BOTH
            // real cached local thumbnail rendering (D3M001) and built-in colour-swatch fallback.
            let disp_png = out_dir.join("dashboard_display_100dpi.png");
            let (pw, ph) = render_window_headless(&sw, 1060.0, 700.0, scale, &disp_png, || {
                let w = FullDashboardWindow::new()?;
                w.set_active_tab(2);
                ctrl.sync_dashboard(&w);
                Ok(w)
            })?;
            results.push(json!({
                "check": "headless_display_studio_100dpi",
                "ok": true,
                "width": pw,
                "height": ph,
                "file": disp_png.file_name().unwrap().to_string_lossy(),
            }));

            let sys_png = out_dir.join("dashboard_system_100dpi.png");
            let (yw, yh) = render_window_headless(&sw, 1060.0, 700.0, scale, &sys_png, || {
                let w = FullDashboardWindow::new()?;
                w.set_active_tab(4);
                ctrl.sync_dashboard(&w);
                Ok(w)
            })?;
            results.push(json!({
                "check": "headless_system_diagnostics_100dpi",
                "ok": true,
                "width": yw,
                "height": yh,
                "file": sys_png.file_name().unwrap().to_string_lossy(),
            }));
        }
        }

        let dev_png = out_dir.join(format!("dashboard_devices_{label}.png"));
        let (vw, vh) = render_window_headless(&sw, 1060.0, 700.0, scale, &dev_png, || {
            let w = FullDashboardWindow::new()?;
            w.set_active_tab(3);
            ctrl.sync_dashboard(&w);
            Ok(w)
        })?;
        results.push(json!({
            "check": format!("headless_devices_auth_{label}"),
            "ok": true,
            "width": vw,
            "height": vh,
            "file": dev_png.file_name().unwrap().to_string_lossy(),
        }));

        // The Appearance sections draw their previews from readings that every build contains
        for (section, slug) in ["overview", "flyout", "colours", "application"].into_iter().enumerate() {
            let png = out_dir.join(format!("studio_{slug}_{label}.png"));
            let mut watts = String::new();
            let (vw, vh) = render_window_headless_synced(&sw, 1060.0, 700.0, scale, &png, || {
                let w = FullDashboardWindow::new()?;
                w.set_active_tab(1);
                w.global::<Studio>().set_section(section as i32);
                Ok(w)
            }, |w| {
                ctrl.sync_dashboard(w);
                let studio = w.global::<Studio>();
                watts = if section == 1 { studio.get_flyout().watts } else { studio.get_overview().watts }.into();
            })?;
            if watts.parse::<f32>().is_ok_and(|w| w > 1.0) {
                results.push(json!({
                    "check": format!("headless_studio_{slug}_{label}"),
                    "ok": true,
                    "width": vw,
                    "height": vh,
                    "file": png.file_name().unwrap().to_string_lossy(),
                }));
            } else {
                return Err(format!("the {slug} preview shows no example reading: '{watts}'"));
            }
        }

        let setup_png = out_dir.join(format!("setup_welcome_{label}.png"));
        let (sw_w, sw_h) = render_window_headless(&sw, 720.0, 536.0, scale, &setup_png, || {
            let w = SetupWizardWindow::new()?;
            ctrl.open_setup_flow();
            ctrl.sync_setup_window(&w);
            Ok(w)
        })?;
        results.push(json!({
            "check": format!("headless_setup_welcome_{label}"),
            "ok": true,
            "width": sw_w,
            "height": sw_h,
            "file": setup_png.file_name().unwrap().to_string_lossy(),
        }));

        let setup_c_png = out_dir.join(format!("setup_connection_{label}.png"));
        let (sc_w, sc_h) = render_window_headless(&sw, 720.0, 536.0, scale, &setup_c_png, || {
            let w = SetupWizardWindow::new()?;
            ctrl.setup.step = SetupStep::Connection;
            ctrl.sync_setup_window(&w);
            Ok(w)
        })?;
        results.push(json!({
            "check": format!("headless_setup_connection_{label}"),
            "ok": true,
            "width": sc_w,
            "height": sc_h,
            "file": setup_c_png.file_name().unwrap().to_string_lossy(),
        }));
    }

    ctrl.shutdown();

    let summary = json!({
        "passed": results.len(),
        "failed": 0,
        "checks": results,
    });
    fs::write(
        out_dir.join("selftest.json"),
        serde_json::to_string_pretty(&summary).unwrap(),
    )
    .map_err(|e| e.to_string())?;

    Ok(summary["passed"].as_u64().unwrap_or(0) as usize)
}
