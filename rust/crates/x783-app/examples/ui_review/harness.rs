//! Offscreen rendering, settling, interaction and the automatic layout checks.

use std::cell::{Cell, RefCell};
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, PhysicalSize, PlatformError, Rgb8Pixel};
use tempfile::TempDir;
use x783_app::brand_icons::render_tray_pixmap;
use x783_app::appearance::AppIconChoice;
use x783_app::buildinfo::{APP_VERSION, BuildKind, RuntimePaths, SOURCE_DIGEST};
use x783_app::graphics::UiHealth;
use x783_app::sim::{FIXTURE_TIME, SIM_ADDRESS, SimEngine};
use x783_app::state::AppController;
use x783_app::{DisplayNight, FullDashboardWindow, QuickFlyoutWindow, SetupWizardWindow, TrayMenuWindow};
use x783_core::{config, netpolicy};

use crate::catalog::{Act, Scene, Shot, Surface};

/// Shown instead of the temporary profile folder, which contains the Windows user name.
const PROFILE_PLACEHOLDER: &str = r"%APPDATA%\UGREEN X783 Dashboard\dev";

struct Headless {
    last: Rc<RefCell<Option<Rc<MinimalSoftwareWindow>>>>,
    clock: Rc<Cell<Duration>>,
}

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        let w = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        *self.last.borrow_mut() = Some(w.clone());
        Ok(w)
    }
    /// Animations, tooltips delays and caret blinking follow this clock, so frames are repeatable.
    fn duration_since_start(&self) -> Duration {
        self.clock.get()
    }
}

#[derive(Clone, PartialEq)]
struct Frame {
    w: usize,
    h: usize,
    px: Vec<Rgb8Pixel>,
}

impl Frame {
    fn at(&self, x: usize, y: usize) -> Rgb8Pixel {
        self.px[y * self.w + x]
    }

    /// Share of pixels that differ, 1.0 for different sizes.
    fn difference(&self, other: &Self) -> f64 {
        if (self.w, self.h) != (other.w, other.h) {
            return 1.0;
        }
        self.px.iter().zip(&other.px).filter(|(a, b)| a != b).count() as f64 / self.px.len() as f64
    }

    fn save(&self, path: &Path) -> Result<String, String> {
        let bytes: Vec<u8> = self.px.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
        let digest = hex::encode(Sha256::digest(&bytes));
        let img = image::RgbImage::from_raw(self.w as u32, self.h as u32, bytes).ok_or("invalid frame")?;
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        img.save(path).map_err(|e| e.to_string())?;
        Ok(digest)
    }
}

/// One shown component with everything needed to redraw it.
struct Stage<'a, C: ComponentHandle> {
    comp: C,
    win: Rc<MinimalSoftwareWindow>,
    sync: Box<dyn FnMut(&C) + 'a>,
    clock: Rc<Cell<Duration>>,
    scale: f32,
    size: (f32, f32),
}

impl<'a, C: ComponentHandle> Stage<'a, C> {
    fn new(
        env: &Headless,
        make: impl FnOnce() -> Result<C, PlatformError>,
        size: (f32, f32),
        scale: f32,
        mut sync: Box<dyn FnMut(&C) + 'a>,
    ) -> Result<Self, String> {
        let comp = make().map_err(|e| e.to_string())?;
        let _ = comp.window();
        let win = env.last.borrow().clone().ok_or("no window was created")?;
        // The scale factor first: the size below is converted with it.
        win.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: scale });
        let mut stage = Self { win, clock: env.clock.clone(), scale, size, sync: Box::new(|_| {}), comp };
        stage.resize(size);
        sync(&stage.comp);
        stage.sync = sync;
        stage.comp.show().map_err(|e| e.to_string())?;
        Ok(stage)
    }

    fn resize(&mut self, size: (f32, f32)) {
        self.size = size;
        let px = |v: f32| (v * self.scale).round() as u32;
        self.win.set_size(PhysicalSize::new(px(size.0), px(size.1)));
    }

    fn advance(&self, ms: u64) {
        self.clock.set(self.clock.get() + Duration::from_millis(ms));
        slint::platform::update_timers_and_animations();
    }

    fn draw(&self) -> Frame {
        let size = self.win.size();
        let (w, h) = (size.width as usize, size.height as usize);
        let mut px = vec![Rgb8Pixel::new(0, 0, 0); w * h];
        self.win.request_redraw();
        self.win.draw_if_needed(|r| {
            r.render(&mut px, w);
        });
        Frame { w, h, px }
    }

    /// Redraw with fresh data until four frames in a row are identical: the graphs take their size
    /// from the previous layout, the automatic scale eases, and transitions need time to end.
    fn settle(&mut self) -> (Frame, bool, usize) {
        let mut last = self.draw();
        let mut same = 0;
        for i in 1..=60 {
            self.advance(120);
            (self.sync)(&self.comp);
            let next = self.draw();
            same = if next == last { same + 1 } else { 0 };
            last = next;
            if same >= 3 {
                return (last, true, i);
            }
        }
        (last, false, 60)
    }

    fn pointer(&self, (x, y): (f32, f32), click: bool) {
        let position = LogicalPosition::new(x, y);
        self.win.dispatch_event(WindowEvent::PointerMoved { position });
        self.advance(50);
        if click {
            let button = PointerEventButton::Left;
            self.win.dispatch_event(WindowEvent::PointerPressed { position, button });
            self.advance(50);
            self.win.dispatch_event(WindowEvent::PointerReleased { position, button });
        }
        // Past the tooltip delay
        for _ in 0..10 {
            self.advance(60);
        }
    }

    fn scroll(&self, (x, y): (f32, f32), delta_y: f32) {
        let position = LogicalPosition::new(x, y);
        self.win.dispatch_event(WindowEvent::PointerScrolled { position, delta_x: 0.0, delta_y });
        // No hover highlight on whatever ends up under the pointer
        self.win.dispatch_event(WindowEvent::PointerExited);
        for _ in 0..12 {
            self.advance(100);
        }
    }

    /// Logical pixels hidden below the visible part of the scrollable area at `at`, and its end.
    fn overflow(&self, at: (f32, f32)) -> Option<(f32, Frame)> {
        const FAR: f32 = 20_000.0;
        self.scroll(at, FAR);
        let top = self.draw();
        self.scroll(at, -FAR);
        let end = self.draw();
        if end == top {
            return None;
        }
        let (mut lo, mut hi) = (0.0f32, 4096.0f32);
        while hi - lo > 1.0 {
            let mid = ((lo + hi) / 2.0).floor();
            self.scroll(at, FAR);
            self.scroll(at, -mid);
            if self.draw() == end { hi = mid } else { lo = mid }
        }
        self.scroll(at, FAR);
        // One pixel is rounding, not hidden content
        (hi > 1.0).then_some((hi, end))
    }
}

/// Layout facts read from the pixels of a Dashboard page. `mark`: the page has scroll marks, which stand in the right margin.
fn margin_checks(f: &Frame, scale: f32, mark: bool) -> (Value, Vec<String>) {
    let s = |v: f32| (v * scale).round() as usize;
    let bg = f.at(s(3.0), f.h - s(3.0));
    // The page keeps 18 px free on both sides and at the bottom; anything drawn there has overflowed.
    let clear = |xs: std::ops::Range<usize>, ys: std::ops::Range<usize>| {
        ys.clone().all(|y| xs.clone().all(|x| f.at(x, y) == bg))
    };
    let bottom = clear(0..f.w, f.h - s(16.0)..f.h);
    let right = if mark {
        clear(f.w - s(16.0)..f.w - s(15.0), s(60.0)..f.h) && clear(f.w - s(9.0)..f.w, s(60.0)..f.h)
    } else {
        clear(f.w - s(16.0)..f.w, s(60.0)..f.h)
    };
    // Empty height under the lowest element, in twelve columns across the page.
    let floor = f.h - s(18.0);
    let (x0, span) = (s(18.0), f.w - 2 * s(18.0));
    let blank: Vec<i64> = (0..12)
        .map(|c| {
            let (a, b) = (x0 + span * c / 12 + s(12.0), x0 + span * (c + 1) / 12 - s(12.0));
            let rows = (s(61.0)..floor).rev().take_while(|&y| (a..b).all(|x| f.at(x, y) == bg)).count();
            (rows as f32 / scale).round() as i64
        })
        .collect();
    let mut issues = Vec::new();
    if !bottom {
        issues.push("Content runs into the bottom margin: the page is taller than the window.".into());
    }
    if !right {
        issues.push("Content runs into the right margin: the page is wider than the window.".into());
    }
    (
        json!({ "bottom_margin_clear": bottom, "right_margin_clear": right, "empty_height_below_by_column": blank }),
        issues,
    )
}

fn sandbox_paths(dir: &Path) -> RuntimePaths {
    RuntimePaths {
        build_kind: BuildKind::DevBuild,
        use_production: false,
        settings_dir: dir.join("settings"),
        local_dir: dir.join("local"),
        shared_lock_dir: dir.join("lock"),
        csv_default_dir: dir.join("csv"),
        provisioning_dir: dir.join("prov"),
        custom_settings_dir: true,
        instance_badge: String::new(),
        app_user_model_id: "X783Dashboard.App.Dev",
    }
}

fn controller(shot: &Shot, dir: &Path) -> Result<AppController, String> {
    let paths = sandbox_paths(dir);
    if let Scene::Configured(scenario) = shot.scene {
        // A charger is set up but nothing is connected. Nothing here ever calls connect().
        fs::create_dir_all(&paths.settings_dir).map_err(|e| e.to_string())?;
        let mut s = SimEngine::settings(scenario);
        s.auto_connect = false;
        s.store_active();
        config::save(&s, &paths.settings_dir).map_err(|e| e.to_string())?;
    }
    let mut c = AppController::new(paths, Some(shot.dark));
    netpolicy::set_cloud_allowed(false);
    let a = &mut c.appearance;
    a.overview_style = shot.graph;
    a.graph_palette = shot.palette;
    a.visualization = shot.viz;
    a.apply_theme(shot.theme);
    if let Some(m) = shot.mapping {
        a.mapping = m;
    }
    c.history_window = shot.history;
    if let Scene::Sim(scenario, advance_s) = shot.scene {
        c.start_simulation_at(scenario, 1.0, scenario.start_time(FIXTURE_TIME), None)?;
        c.advance_simulation_to(c.now() + advance_s);
    }
    (c.dashboard_open, c.flyout_open) =
        (matches!(shot.surface, Surface::Dashboard(_)), shot.surface == Surface::Flyout);
    if let Some(prepare) = shot.prepare {
        prepare(&mut c);
    }
    if !matches!(shot.scene, Scene::Sim(..)) && netpolicy::cloud_allowed() {
        return Err("Cloud access became allowed during preparation".into());
    }
    Ok(c)
}

/// Replace what changes on every run or belongs to this computer.
fn neutral_diagnostics(text: &str) -> String {
    text.lines()
        .map(|l| match l.trim_start().split("  ").next() {
            Some("Uptime") => format!("  {:<19}{}", "Uptime", "15 min"),
            Some("Memory") => format!("  {:<19}{}", "Memory", "14.0 MiB private, 260 handles"),
            _ => l.to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Identifiers that must not appear in an image. Only synthetic `02:00:00:…` addresses are allowed.
fn private_text(text: &str, sandbox: &Path) -> Option<&'static str> {
    let lower = text.to_lowercase();
    if lower.contains(&sandbox.to_string_lossy().to_lowercase()) || lower.contains(r"\users\") {
        return Some("a personal file path");
    }
    for key in ["USERNAME", "COMPUTERNAME", "USERDNSDOMAIN"] {
        // Shorter names would match ordinary words
        if std::env::var(key).is_ok_and(|v| v.len() >= 4 && lower.contains(&v.to_lowercase())) {
            return Some("the user or computer name");
        }
    }
    let b = text.as_bytes();
    let mac = b.windows(17).any(|w| {
        let ok = w.iter().enumerate().all(|(i, c)| if i % 3 == 2 { *c == b':' } else { c.is_ascii_hexdigit() });
        ok && !w.starts_with(b"02:00:00:")
    });
    if mac {
        return Some("a hardware address");
    }
    let mail = text.split_whitespace().any(|w| w.contains('@') && !w.contains("example.com"));
    if mail {
        return Some("an e-mail address");
    }
    let ip = text.split(|c: char| !(c.is_ascii_digit() || c == '.')).any(|w| {
        let parts: Vec<_> = w.split('.').collect();
        parts.len() == 4 && parts.iter().all(|p| p.parse::<u8>().is_ok())
    });
    ip.then_some("an IP address")
}

fn check_dashboard_privacy(w: &FullDashboardWindow, sandbox: &Path) -> Result<(), String> {
    use slint::Model;
    let mut texts: Vec<String> = [
        w.get_window_title(),
        w.get_build_profile_text(),
        w.get_csv_dir_text(),
        w.get_logs_dir_text(),
        w.get_configured_charger_name(),
        w.get_configured_charger_meta(),
        w.get_account_headline_text(),
        w.get_account_detail_text(),
        w.get_account_email_input(),
        w.get_account_feedback_text(),
        w.get_gateway_status_text(),
        w.get_inventory_error_text(),
        w.get_diagnostics_text(),
        w.get_frame_log_text(),
        w.get_setup_material_text(),
        w.get_wp_source_name(),
        w.get_wp_diag_text(),
        w.get_wp_error_text(),
        w.get_ble_probe_result(),
        w.get_outage_banner_text(),
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    texts.extend(w.get_account_devices().iter().map(|d| format!("{} {} {}", d.name, d.serial, d.address)));
    match texts.iter().find_map(|t| private_text(t, sandbox)) {
        Some(what) => Err(format!("not saved: the page contains {what}")),
        None => Ok(()),
    }
}

struct Taken {
    frame: Frame,
    settled: bool,
    passes: usize,
    checks: serde_json::Map<String, Value>,
    issues: Vec<String>,
    /// Label and image of scrolled views
    extra: Vec<(String, Frame)>,
}

fn take<C: ComponentHandle>(shot: &Shot, mut stage: Stage<'_, C>) -> Result<Taken, String> {
    let (mut frame, mut settled, mut passes) = stage.settle();
    for act in shot.acts {
        let before = frame;
        let at = |p: fn(f32, f32) -> (f32, f32)| p(shot.size.0, shot.size.1);
        match act {
            Act::Click(p) => stage.pointer(at(*p), true),
            Act::Hover(p) => stage.pointer(at(*p), false),
        }
        (frame, settled, passes) = stage.settle();
        // Text and hover fills change at least this much; less means the pointer missed its target.
        if frame.difference(&before) < 0.0002 {
            return Err(format!("the interaction at {:?} changed nothing", act.position(shot.size)));
        }
    }
    let (mut checks, mut issues, mut extra) = (serde_json::Map::new(), Vec::new(), Vec::new());
    if matches!(shot.surface, Surface::Dashboard(_)) && !shot.overlay {
        let (v, found) = margin_checks(&frame, shot.scale, shot.has_scroll_marks());
        checks.insert("margins".into(), v);
        issues.extend(found);
    }
    for (label, p) in shot.scroll_areas() {
        let hidden = stage.overflow(p(shot.size.0, shot.size.1));
        checks.insert(format!("hidden_height_{label}"), json!(hidden.as_ref().map_or(0.0, |(n, _)| *n)));
        if let Some((n, end)) = hidden {
            if !shot.has_scroll_marks() {
                issues.push(format!("{n:.0} px of the {label} are below the visible part, with no scrollbar to show it."));
            }
            extra.push((format!("{label} scrolled to the end"), end));
        }
    }
    if shot.resize_check {
        for size in [(920.0, 620.0), (1920.0, 1000.0), (1100.0, 640.0), shot.size] {
            stage.resize(size);
            stage.settle();
        }
        let changed = stage.settle().0.difference(&frame);
        checks.insert("resize_round_trip_difference".into(), json!(changed));
        if changed > 0.0 {
            issues.push(format!(
                "{:.2} % of the pixels differ after resizing away and back.",
                changed * 100.0
            ));
        }
    }
    if !settled {
        issues.push("The picture never stopped changing.".into());
    }
    let _ = stage.comp.hide();
    Ok(Taken { frame, settled, passes, checks, issues, extra })
}

/// Tray icons as Windows shows them, enlarged without smoothing: one row per icon and taskbar colour,
/// one column per state.
const TRAY_STATES: [(&str, f32, UiHealth); 10] = [
    ("Idle", 0.0, UiHealth::Live),
    ("5 W", 5.0, UiHealth::Live),
    ("45 W", 45.0, UiHealth::Live),
    ("150 W", 150.0, UiHealth::Live),
    ("280 W", 280.0, UiHealth::Live),
    ("Stale", 45.0, UiHealth::Stale),
    ("Suspended", 0.0, UiHealth::Paused),
    ("Offline", 0.0, UiHealth::Unavailable),
    ("Connecting", 0.0, UiHealth::Connecting),
    ("Disconnected", 0.0, UiHealth::Disconnected),
];

fn tray_sheet(icon_px: u32) -> Frame {
    let zoom = 128 / icon_px;
    let (cell, pad) = ((icon_px * zoom) as usize, 16usize);
    let step = cell + pad;
    let (w, h) = (pad + step * TRAY_STATES.len(), pad + step * AppIconChoice::ALL.len() * 2);
    let mut f = Frame { w, h, px: vec![Rgb8Pixel::new(0x1c, 0x1c, 0x1c); w * h] };
    for (row, (choice, light)) in
        [false, true].into_iter().flat_map(|l| AppIconChoice::ALL.into_iter().map(move |c| (c, l))).enumerate()
    {
        let bg = if light { 0xee } else { 0x1c };
        let y0 = row * step;
        for y in y0..(y0 + step + pad).min(h) {
            f.px[y * w..(y + 1) * w].fill(Rgb8Pixel::new(bg, bg, bg));
        }
        for (col, (_, watts, health)) in TRAY_STATES.into_iter().enumerate() {
            let pm = render_tray_pixmap(choice, icon_px, watts, health);
            for y in 0..cell {
                for x in 0..cell {
                    let p = pm.pixel(x as u32 / zoom, y as u32 / zoom).unwrap();
                    let mix = |c: u8| (u32::from(c) + bg as u32 * (255 - u32::from(p.alpha())) / 255).min(255) as u8;
                    f.px[(pad + y0 + y) * w + pad + col * step + x] =
                        Rgb8Pixel::new(mix(p.red()), mix(p.green()), mix(p.blue()));
                }
            }
        }
    }
    f
}

fn capture(env: &Headless, shot: &Shot) -> Result<(Taken, Value), String> {
    if let Surface::TrayIcons(px) = shot.surface {
        let states: Vec<&str> = TRAY_STATES.iter().map(|s| s.0).collect();
        let icons: Vec<&str> = AppIconChoice::ALL.iter().map(|c| c.name()).collect();
        let frame = tray_sheet(px);
        let mut checks = serde_json::Map::new();
        checks.insert("columns".into(), json!(states));
        checks.insert("rows".into(), json!({ "icons": icons, "taskbar": ["dark", "light"] }));
        return Ok((
            Taken { frame, settled: true, passes: 1, checks, issues: Vec::new(), extra: Vec::new() },
            Value::Null,
        ));
    }

    let sandbox = TempDir::new().map_err(|e| e.to_string())?;
    let ctrl = RefCell::new(controller(shot, sandbox.path())?);
    let facts = {
        let c = ctrl.borrow();
        let health = c.ui_health();
        if shot.health.is_some_and(|h| h != health) {
            return Err(format!("expected the state {:?}, got {health:?}", shot.health.unwrap()));
        }
        json!({
            "health": format!("{health:?}"),
            "provider": if c.is_cloud_mode() { "UGREEN Cloud" } else { "Bluetooth" },
            "simulated": c.simulated(),
            "data_time_utc": if c.simulated() { json!(c.now()) } else { Value::Null },
            "total_watts": c.telemetry.last_ports.as_ref().map(|p| p.total_watts),
        })
    };
    let taken = match shot.surface {
        Surface::Dashboard(tab) => {
            let stage = Stage::new(
                env,
                || {
                    let w = FullDashboardWindow::new()?;
                    w.set_active_tab(tab);
                    let page = w.global::<DisplayNight>();
                    page.set_section(shot.place.0);
                    page.set_details(shot.place.1);
                    Ok(w)
                },
                shot.size,
                shot.scale,
                Box::new(|w: &FullDashboardWindow| {
                    let mut c = ctrl.borrow_mut();
                    c.sync_dashboard(w);
                    if let Some(nx) = shot.scrub {
                        c.inspect_overview(w, Some(nx), 0);
                    }
                    if let Some(nx) = shot.strip {
                        c.inspect_transport(w, nx);
                    }
                    let folder = sandbox.path().join("settings").display().to_string();
                    w.set_build_profile_text(
                        w.get_build_profile_text().replace(&folder, PROFILE_PLACEHOLDER).into(),
                    );
                    w.set_csv_dir_text(PROFILE_PLACEHOLDER.into());
                    w.set_logs_dir_text(PROFILE_PLACEHOLDER.into());
                    w.set_diagnostics_text(neutral_diagnostics(&w.get_diagnostics_text()).into());
                    if let Some(f) = shot.dash {
                        f(w);
                    }
                }),
            )?;
            check_dashboard_privacy(&stage.comp, sandbox.path())?;
            take(shot, stage)
        }
        Surface::Flyout => take(
            shot,
            Stage::new(
                env,
                QuickFlyoutWindow::new,
                shot.size,
                shot.scale,
                Box::new(|w: &QuickFlyoutWindow| ctrl.borrow_mut().sync_flyout(w)),
            )?,
        ),
        Surface::TrayMenu => take(
            shot,
            Stage::new(
                env,
                TrayMenuWindow::new,
                shot.size,
                shot.scale,
                Box::new(|w: &TrayMenuWindow| ctrl.borrow_mut().sync_tray_menu(w)),
            )?,
        ),
        Surface::Setup => take(
            shot,
            Stage::new(
                env,
                SetupWizardWindow::new,
                shot.size,
                shot.scale,
                Box::new(|w: &SetupWizardWindow| {
                    ctrl.borrow_mut().sync_setup_window(w);
                    if let Some(f) = shot.setup {
                        f(w);
                    }
                }),
            )?,
        ),
        Surface::TrayIcons(_) => unreachable!(),
    };
    ctrl.borrow_mut().shutdown();
    Ok((taken?, facts))
}

fn describe(shot: &Shot, scale: f32) -> serde_json::Map<String, Value> {
    let v = json!({
        "id": shot.id,
        "workspace": shot.workspace,
        "subpage": shot.subpage,
        "title": shot.title,
        "quick": shot.quick,
        "theme": if shot.dark { "dark" } else { "light" },
        "scenario": shot.scene.slug(),
        "visualization": shot.visualization(),
        "window": {
            "size_name": shot.size_name,
            "logical": [shot.size.0, shot.size.1],
            "physical": [(shot.size.0 * scale).round(), (shot.size.1 * scale).round()],
            "scale": scale,
            "dpi": (96.0 * scale).round(),
        },
        "synthetic_state": shot.synthetic,
    });
    let Value::Object(m) = v else { unreachable!() };
    m
}

pub fn capture_all(shots: &[Shot], out: &Path) -> Result<usize, String> {
    fs::create_dir_all(out).map_err(|e| e.to_string())?;
    let env = Rc::new(Headless { last: Rc::default(), clock: Rc::new(Cell::new(Duration::from_secs(1))) });
    slint::platform::set_platform(Box::new(Headless { last: env.last.clone(), clock: env.clock.clone() }))
        .map_err(|e| e.to_string())?;

    let mut records = Vec::new();
    let mut failed = 0usize;
    for (i, shot) in shots.iter().enumerate() {
        env.clock.set(Duration::from_secs(1));
        let result = catch_unwind(AssertUnwindSafe(|| capture(&env, shot))).unwrap_or_else(|p| {
            let why = p.downcast_ref::<String>().cloned();
            Err(format!("panic: {}", why.or(p.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default()))
        });
        let mut rec = describe(shot, shot.scale);
        let saved = result.and_then(|(t, facts)| {
            let file = format!("{}.png", shot.id);
            let digest = t.frame.save(&out.join(&file))?;
            rec.insert("window".into(), {
                let mut w = rec["window"].clone();
                w["physical"] = json!([t.frame.w, t.frame.h]);
                w
            });
            rec.insert("state".into(), facts);
            rec.insert("file".into(), json!(file));
            rec.insert("pixels_sha256".into(), json!(digest));
            rec.insert("settled".into(), json!(t.settled));
            rec.insert("settle_passes".into(), json!(t.passes));
            rec.insert("checks".into(), Value::Object(t.checks));
            rec.insert("issues".into(), json!(t.issues));
            Ok(t.extra)
        });
        match saved {
            Ok(extra) => {
                println!("[{}/{}] ok   {}", i + 1, shots.len(), shot.id);
                rec.insert("ok".into(), json!(true));
                records.push(Value::Object(rec.clone()));
                for (label, frame) in extra {
                    let mut e = rec.clone();
                    let id = format!("{}--{}", shot.id, label.replace(' ', "-"));
                    let digest = frame.save(&out.join(format!("{id}.png")))?;
                    e.insert("title".into(), json!(format!("{}, {label}", shot.title)));
                    e.insert("file".into(), json!(format!("{id}.png")));
                    e.insert("id".into(), json!(id));
                    e.insert("pixels_sha256".into(), json!(digest));
                    e.insert("scrolled_view_of".into(), json!(shot.id));
                    e.insert("checks".into(), json!({}));
                    e.insert("issues".into(), json!([]));
                    records.push(Value::Object(e));
                }
            }
            Err(e) => {
                failed += 1;
                println!("[{}/{}] FAIL {}: {e}", i + 1, shots.len(), shot.id);
                rec.insert("ok".into(), json!(false));
                rec.insert("error".into(), json!(e));
                records.push(Value::Object(rec));
            }
        }
    }
    let doc = json!({
        "app_version": APP_VERSION,
        "source_digest": SOURCE_DIGEST,
        "renderer": "Slint software renderer, offscreen",
        "simulated_charger_address": SIM_ADDRESS,
        "captures": records,
    });
    fs::write(out.join("captures.json"), serde_json::to_string_pretty(&doc).unwrap()).map_err(|e| e.to_string())?;
    Ok(failed)
}
