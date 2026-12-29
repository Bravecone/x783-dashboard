//! Native Windows Rust + Slint (`software-only`) Concept D launcher for UGREEN Nexode Pro 300W (X783).
//!
//! Features:
//! - Lazy instantiation + deferred drop for BOTH `QuickFlyoutWindow` and `FullDashboardWindow`
//!   so tray-resident Private Commit stays minimal (`<12 MiB` target).
//! - Multi-DPI, multi-monitor, 4-edge-taskbar flyout placement solver (`GetDpiForMonitor`)
//!   preventing clipping at 100%, 125%, 150%, 175%, and 200% Windows scaling.
//! - DWM dark/light titlebar sync, `WM_POWERBROADCAST` sleep/resume watcher, per-user HKCU Run
//!   autostart (production-only), Win32 named-pipe control channel (`install_dashboard.ps1` parity),
//!   and sandboxed `--self-test <OUT_DIR>` / `--bench-live` verification modes.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use slint::{
    CloseRequestResponse, ComponentHandle, LogicalSize, PhysicalPosition, Timer, TimerMode,
};
use x783_app::appearance::{TransportDisplay, format_hex};
use x783_app::state::load_picture;
use x783_app::autostart::sync_autostart;
use x783_app::brand_icons::{pixmap_to_straight_rgba, render_icon_pixmap};
use x783_app::buildinfo::{APP_NAME, APP_VERSION, SOURCE_DIGEST, resolve_runtime_paths};
use x783_app::control::{
    ControlHandler, ControlServer, InstanceLock, LockError, control_pipe_name, send_control_request,
};
use x783_app::selftest::run_self_test;
use x783_app::setup::wire_setup;
#[cfg(simulator)]
use x783_app::sim::Scenario;
use x783_app::startup;
use x783_app::state::{AppController, NoticeKind, NoticeRequest, PendingAuthAction, Surface, now_epoch_s};
use x783_app::win_platform::{
    PowerResumeWatcher, TRAY_MENU_H, TRAY_MENU_W, TRAY_WINDOW_CLASS, TrayEvent, TraySubclass,
    WindowIconGuard, allow_set_foreground, any_process_window_visible_unminimized, bring_to_front,
    compute_tray_menu_placement, current_process_metrics, cursor_position, double_click_time_ms,
    flyout_placement_at, foreground_window, is_mouse_down_outside_window, licences_file, mib,
    open_folder_in_explorer, open_text_file, outside_click_triggered, own_window_of_class, pick_color, pick_file, popup_foreground_closes,
    prime_mouse_button_state, restore_and_bring_to_front, set_app_user_model_id, set_window_dark_titlebar,
    set_window_rounded_corners, subclass_tray_window, sync_process_dwm_titlebar,
    tray_single_click_delay_ms_from, work_area_at_point,
};
use x783_app::{
    AppTrayIcon, FullDashboardWindow, QuickFlyoutWindow, SetupWizardWindow, Studio, TrayMenuWindow,
};

const FLYOUT_TITLE: &str = "UGREEN X783 Quick Flyout";
const TRAY_MENU_TITLE: &str = "UGREEN X783 Tray Menu";

#[cfg(windows)]
fn window_handle(w: &slint::Window) -> Option<isize> {
    use slint::winit_030::WinitWindowAccessor;
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    w.with_winit_window(|ww| match ww.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    })
    .flatten()
}

/// Run a dialog of Windows on its own thread, modal to `window`, and hand its result to `done` on the event loop.
/// The one way to open such a dialog: only one at a time, and nothing happens if the application ends meanwhile.
fn run_native_dialog<T: Send + 'static>(
    window: &slint::Window,
    dialog: impl FnOnce(isize) -> Option<T> + Send + 'static,
    done: impl FnOnce(T) + 'static,
) -> bool {
    static OPEN: AtomicBool = AtomicBool::new(false);
    if OPEN.swap(true, Ordering::AcqRel) {
        return false;
    }
    let owner = window_handle(window).unwrap_or(0);
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let result = dialog(owner);
        OPEN.store(false, Ordering::Release);
        let _ = tx.send(result);
    });
    let _ = slint::spawn_local(async move {
        if let Ok(Some(result)) = rx.await {
            done(result);
        }
    });
    true
}

const APK_DIALOG: (&str, &[(&str, &str)]) = (
    "Select Reviewed UGREEN CONNECT APK",
    &[("Android Package (*.apk)", "*.apk"), ("All Files (*.*)", "*.*")],
);

#[cfg(not(windows))]
fn window_handle(_w: &slint::Window) -> Option<isize> {
    None
}

fn position_tray_menu(menu: &TrayMenuWindow, cursor_x: i32, cursor_y: i32) {
    if let Some((work, scale)) = work_area_at_point(cursor_x, cursor_y) {
        let (x, y, lw, lh) =
            compute_tray_menu_placement(work, cursor_x, cursor_y, TRAY_MENU_W, TRAY_MENU_H, scale);
        menu.window().set_size(LogicalSize::new(lw, lh));
        menu.window().set_position(PhysicalPosition::new(x, y));
    }
}

/// Close a popup when the user turns to another window: by a foreground change, or by a click outside
/// when Windows refused the popup the focus. Each poll starts from the actual window, so one that gets
/// its handle or its focus late is watched as well. `ready` runs once, when the window exists.
fn watch_popup(
    timer: &Timer,
    handle: impl Fn() -> Option<isize> + 'static,
    ready: impl Fn(isize) + 'static,
    pinned: impl Fn() -> bool + 'static,
    dismiss: impl Fn() + 'static,
) {
    let last_foreground = Cell::new(None);
    let was_down = Cell::new(false);
    timer.start(TimerMode::Repeated, Duration::from_millis(20), move || {
        let Some(hwnd) = handle() else { return };
        if last_foreground.get().is_none() {
            ready(hwnd);
            prime_mouse_button_state();
            last_foreground.set(Some(foreground_window()));
            return;
        }
        let foreground = foreground_window();
        let changed = last_foreground.replace(Some(foreground)) != Some(foreground);
        let clicked = outside_click_triggered(is_mouse_down_outside_window(hwnd), &was_down, pinned());
        let left = changed && {
            let tray = own_window_of_class(TRAY_WINDOW_CLASS).unwrap_or(0);
            popup_foreground_closes(foreground, &[hwnd, tray], pinned())
        };
        if clicked || left {
            dismiss();
        }
    });
}

fn tray_single_click_delay_ms() -> u64 {
    tray_single_click_delay_ms_from(double_click_time_ms())
}

struct ControlBridge {
    busy: Mutex<Option<String>>,
    wake_status: Mutex<String>,
    pending_show: AtomicBool,
    pending_exit: AtomicBool,
    pending_cmd: Mutex<Option<String>>,
}

impl ControlBridge {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            busy: Mutex::new(None),
            wake_status: Mutex::new(
                "ok trace=off file=- transport=cloud state=Disconnected pause_left=0 quiet=- burst=0".into(),
            ),
            pending_show: AtomicBool::new(false),
            pending_exit: AtomicBool::new(false),
            pending_cmd: Mutex::new(None),
        })
    }
}

impl ControlHandler for ControlBridge {
    fn busy_reason(&self) -> Option<String> {
        self.busy.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn request_exit(&self) {
        self.pending_exit.store(true, Ordering::SeqCst);
    }

    fn request_show(&self) {
        self.pending_show.store(true, Ordering::SeqCst);
    }

    fn handle_wake_command(&self, cmd: &str) -> Option<String> {
        if cmd == "wake status" {
            return Some(
                self.wake_status
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
            );
        }
        if cmd.starts_with("trace ")
            || cmd.starts_with("night-test ")
            || cmd.starts_with("clock-hold ")
            || cmd == "pause"
            || cmd == "resume"
        {
            *self.pending_cmd.lock().unwrap_or_else(|e| e.into_inner()) = Some(cmd.to_string());
            return Some(format!("ok queued {cmd}"));
        }
        None
    }
}

fn position_flyout(flyout: &QuickFlyoutWindow, point: (i32, i32)) {
    let p = flyout_placement_at(point);
    flyout
        .window()
        .set_size(LogicalSize::new(p.logical_w, p.logical_h));
    flyout
        .window()
        .set_position(PhysicalPosition::new(p.phys_x, p.phys_y));
}

fn wire_flyout_callbacks(
    flyout: &QuickFlyoutWindow,
    ctrl: Rc<RefCell<AppController>>,
    hide_flyout: Rc<dyn Fn()>,
    open_dashboard: Rc<dyn Fn(Option<i32>)>,
    refresh_all: Rc<dyn Fn()>,
) {
    {
        let hf = hide_flyout.clone();
        flyout.window().on_close_requested(move || {
            hf();
            CloseRequestResponse::HideWindow
        });
    }
    {
        let hf = hide_flyout.clone();
        flyout.on_hide_flyout(move || hf());
    }
    {
        let od = open_dashboard.clone();
        flyout.on_open_dashboard(move |tab| od(Some(tab)));
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        flyout.on_toggle_pin(move || {
            let mut st = c.borrow_mut();
            st.pinned = !st.pinned;
            drop(st);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        flyout.on_select_port(move |idx| {
            c.borrow_mut().toggle_port_isolation(idx);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        flyout.on_set_viz_style(move |idx| {
            c.borrow_mut().set_viz_style(idx);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        flyout.on_set_colour_theme(move |idx| {
            c.borrow_mut().set_colour_theme(idx);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        flyout.on_set_history_window(move |win| {
            let mut st = c.borrow_mut();
            st.history_window = win.clamp(0, 3);
            st.settings.graph_window_s = match st.history_window {
                0 => 60,
                1 => 300,
                2 => 900,
                _ => 3600,
            };
            st.save_settings();
            drop(st);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        flyout.on_set_y_scale_mode(move |m| {
            c.borrow_mut().set_y_scale_mode(m);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let fw = flyout.as_weak();
        flyout.on_viz_viewport_changed(move || {
            if let Some(f) = fw.upgrade()
                && let Ok(mut st) = c.try_borrow_mut()
            {
                st.sync_viz_only(Some(&f));
            }
        });
    }
    {
        let c = ctrl.clone();
        let fw = flyout.as_weak();
        flyout.on_inspect_transport(move || {
            if let Some(f) = fw.upgrade()
                && let Ok(st) = c.try_borrow()
            {
                st.inspect_flyout_transport(&f);
            }
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        flyout.on_request_mode(move |m| {
            c.borrow_mut().request_mode(m, Surface::Flyout);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        flyout.on_confirm_mode_apply(move || {
            c.borrow_mut().confirm_mode_apply();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        flyout.on_cancel_mode_apply(move || {
            c.borrow_mut().cancel_mode_apply();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        let od = open_dashboard.clone();
        flyout.on_toggle_connect(move || {
            let needs_devices = c.borrow_mut().toggle_connect();
            rf();
            if needs_devices {
                od(Some(3));
            }
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        flyout.on_toggle_theme(move || {
            let dark = c.borrow_mut().toggle_dark();
            sync_process_dwm_titlebar(dark);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        flyout.on_run_ble_probe(move || {
            let _ = c.borrow_mut().run_ble_probe();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        flyout.on_dismiss_ble_check(move || {
            c.borrow_mut().dismiss_ble_check();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        flyout.on_dismiss_mode_result(move || {
            c.borrow_mut().dismiss_mode_result();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        flyout.on_dismiss_notice(move || {
            c.borrow_mut().dismiss_notice();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        let od = open_dashboard.clone();
        flyout.on_act_on_notice(move |button| {
            let wanted = c.borrow_mut().act_on_notice(button as usize);
            match wanted {
                NoticeRequest::Done => {}
                NoticeRequest::OpenFolder(p) => {
                    if !open_folder_in_explorer(&p) {
                        c.borrow_mut().folder_did_not_open();
                    }
                }
                NoticeRequest::OpenDevices => od(Some(3)),
            }
            rf();
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn wire_dashboard_callbacks(
    dash: &FullDashboardWindow,
    ctrl: Rc<RefCell<AppController>>,
    dash_slot: Rc<RefCell<Option<FullDashboardWindow>>>,
    toggle_flyout: Rc<dyn Fn()>,
    open_setup: Rc<dyn Fn()>,
    apply_window_icon: Rc<dyn Fn()>,
    quit_clean: Rc<dyn Fn()>,
    refresh_all: Rc<dyn Fn()>,
) {
    // Respect `close_to_tray` truthfully: hide+drop to tray when enabled (or busy),
    // otherwise exit cleanly so Settings never contradicts window behavior.
    {
        let c = ctrl.clone();
        let ds = dash_slot.clone();
        let rf = refresh_all.clone();
        let qc = quit_clean.clone();
        let dw = dash.as_weak();
        dash.window().on_close_requested(move || {
            if let Some(d) = dw.upgrade() {
                c.borrow_mut().last_dashboard_tab = d.get_active_tab();
            }
            let keep_in_tray = {
                let st = c.borrow();
                st.settings.close_to_tray || st.busy_reason().is_some()
            };
            if !keep_in_tray {
                let qc2 = qc.clone();
                Timer::single_shot(Duration::ZERO, move || qc2());
                return CloseRequestResponse::HideWindow;
            }
            {
                let mut st = c.borrow_mut();
                st.dashboard_open = false;
                st.clear_inspector();
                st.cancel_mode_question_of(Surface::Dashboard);
            }
            let old_dash = ds.borrow_mut().take();
            let rf2 = rf.clone();
            Timer::single_shot(Duration::ZERO, move || {
                drop(old_dash);
                rf2();
            });
            CloseRequestResponse::HideWindow
        });
    }

    {
        let tf = toggle_flyout.clone();
        dash.on_toggle_flyout(move || tf());
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_toggle_theme(move || {
            let dark = c.borrow_mut().toggle_dark();
            sync_process_dwm_titlebar(dark);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        let dw = dash.as_weak();
        dash.on_toggle_connect(move || {
            let needs_devices = c.borrow_mut().toggle_connect();
            if needs_devices && let Some(d) = dw.upgrade() {
                d.set_active_tab(3);
            }
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_select_port(move |idx| {
            c.borrow_mut().toggle_port_isolation(idx);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_set_graph_style(move |idx| {
            use x783_app::appearance::OverviewStyle;
            let mut st = c.borrow_mut();
            st.appearance.overview_style = match idx {
                1 => OverviewStyle::Pixel,
                2 => OverviewStyle::Bars,
                _ => OverviewStyle::Line,
            };
            st.save_appearance();
            drop(st);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_set_graph_palette(move |idx| {
            use x783_app::appearance::GraphPalette;
            let mut st = c.borrow_mut();
            st.appearance.graph_palette = match idx {
                1 => GraphPalette::Jade,
                2 => GraphPalette::Sunset,
                3 => GraphPalette::Spectrum,
                _ => GraphPalette::Aurora,
            };
            st.save_appearance();
            drop(st);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_set_viz_style(move |idx| {
            c.borrow_mut().set_viz_style(idx);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_cycle_viz(move || {
            c.borrow_mut().cycle_viz();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_set_colour_theme(move |idx| {
            c.borrow_mut().set_colour_theme(idx);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_set_colour_mapping(move |idx| {
            c.borrow_mut().set_colour_mapping(idx);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_set_y_scale_mode(move |m| {
            c.borrow_mut().set_y_scale_mode(m);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_tab_changed(move |tab| {
            if tab == 3 {
                c.borrow_mut().on_devices_tab_opened();
                rf();
            }
        });
    }
    {
        let c = ctrl.clone();
        let dw = dash.as_weak();
        dash.on_viz_viewport_changed(move || {
            if let Some(d) = dw.upgrade()
                && let Ok(mut st) = c.try_borrow_mut()
            {
                st.sync_dashboard(&d);
            }
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_set_pixel_pitch(move |p| {
            c.borrow_mut().set_pixel_pitch(p);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_toggle_reduced_motion(move || {
            c.borrow_mut().toggle_reduced_motion();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_select_colour_slot(move |slot| {
            c.borrow_mut().select_colour_slot(slot);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        let dw = dash.as_weak();
        dash.on_pick_colour_slot(move |slot| {
            let Some(d) = dw.upgrade() else { return };
            let (initial, swatches) = c.borrow_mut().begin_colour_pick(slot);
            rf();
            let dw = dw.clone();
            run_native_dialog(
                d.window(),
                move |owner| pick_color(owner, initial, &swatches),
                // Saved like a typed value. Nothing happens if the Dashboard was closed in the meantime
                move |rgb| {
                    if let Some(d) = dw.upgrade() {
                        d.invoke_apply_colour_hex(slot, format_hex(rgb).into());
                    }
                },
            );
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_apply_colour_hex(move |slot, hex| {
            c.borrow_mut().apply_colour_hex(slot, hex.as_str());
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let ai = apply_window_icon.clone();
        let rf = refresh_all.clone();
        dash.on_reset_appearance(move |part| {
            let icon_changed = c.borrow_mut().reset_appearance(part);
            if icon_changed {
                ai();
            }
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let dw = dash.as_weak();
        dash.global::<Studio>().on_refresh(move || {
            if let Some(d) = dw.upgrade()
                && let Ok(mut st) = c.try_borrow_mut()
            {
                st.sync_studio(&d);
            }
        });
    }
    {
        let c = ctrl.clone();
        let ai = apply_window_icon;
        let rf = refresh_all.clone();
        dash.on_set_icon_choice(move |idx| {
            c.borrow_mut().set_icon_choice(idx);
            ai();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_set_history_window(move |win| {
            let mut st = c.borrow_mut();
            st.history_window = win.clamp(0, 3);
            st.settings.graph_window_s = match st.history_window {
                0 => 60,
                1 => 300,
                2 => 900,
                _ => 3600,
            };
            st.save_settings();
            drop(st);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let dw = dash.as_weak();
        dash.on_hover_chart(move |nx| {
            if let Some(d) = dw.upgrade() && let Ok(mut st) = c.try_borrow_mut() {
                st.inspect_overview(&d, Some(nx), 0);
            }
        });
    }
    {
        let c = ctrl.clone();
        let dw = dash.as_weak();
        dash.on_inspect_transport(move |nx| {
            if let Some(d) = dw.upgrade() && let Ok(mut st) = c.try_borrow_mut() {
                st.inspect_transport(&d, nx);
            }
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_set_overview_history(move |i| {
            c.borrow_mut().set_overview_history(TransportDisplay::from_index(i));
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_set_flyout_history(move |i| {
            c.borrow_mut().set_flyout_history(TransportDisplay::from_index(i));
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let dw = dash.as_weak();
        dash.on_step_chart(move |delta| {
            if let Some(d) = dw.upgrade() && let Ok(mut st) = c.try_borrow_mut() {
                st.inspect_overview(&d, None, delta);
            }
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_request_mode(move |m| {
            c.borrow_mut().request_mode(m, Surface::Dashboard);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_confirm_mode_apply(move || {
            c.borrow_mut().confirm_mode_apply();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_cancel_mode_apply(move || {
            c.borrow_mut().cancel_mode_apply();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_set_brightness(move |lvl| {
            c.borrow_mut().set_brightness(lvl);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_resume_brightness_schedule(move || {
            c.borrow_mut().resume_brightness_schedule();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_set_sleep_timer(move |m| {
            c.borrow_mut().set_sleep_timer(m);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_set_clock_style(move |st| {
            c.borrow_mut().set_clock_style(st);
            rf();
        });
    }
    x783_app::state::wire_display_night(dash, &ctrl, &refresh_all);
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_set_night_policy(move |p| {
            c.borrow_mut().set_night_policy(p.as_str());
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_set_night_sample_min(move |m| {
            c.borrow_mut().set_night_sample_min(m);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_resume_night_schedule(move || {
            c.borrow_mut().resume_night_schedule();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_select_wallpaper(move |wid| {
            c.borrow_mut().select_wallpaper(wid.as_str());
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_sync_clock(move || {
            c.borrow_mut().sync_clock_now();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_select_transport(move |idx| {
            c.borrow_mut().select_transport(idx);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_run_ble_probe(move || {
            let _ = c.borrow_mut().run_ble_probe();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_dismiss_ble_check(move || {
            c.borrow_mut().dismiss_ble_check();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_dismiss_mode_result(move || {
            c.borrow_mut().dismiss_mode_result();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_dismiss_notice(move || {
            c.borrow_mut().dismiss_notice();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        let w = dash.as_weak();
        dash.on_act_on_notice(move |button| {
            let wanted = c.borrow_mut().act_on_notice(button as usize);
            match wanted {
                NoticeRequest::Done => {}
                NoticeRequest::OpenFolder(p) => {
                    if !open_folder_in_explorer(&p) {
                        c.borrow_mut().folder_did_not_open();
                    }
                }
                NoticeRequest::OpenDevices => {
                    if let Some(w) = w.upgrade() {
                        w.set_active_tab(3);
                    }
                }
            }
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_toggle_pref(move |k| {
            c.borrow_mut().toggle_pref(k.as_str());
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_open_csv_folder(move || {
            let p = PathBuf::from(&c.borrow().settings.csv_dir);
            if !open_folder_in_explorer(&p) {
                c.borrow_mut().folder_did_not_open();
                rf();
            }
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_open_logs_folder(move || {
            let p = c.borrow().paths.log_dir();
            if !open_folder_in_explorer(&p) {
                c.borrow_mut().folder_did_not_open();
                rf();
            }
        });
    }
    {
        let os = open_setup.clone();
        dash.on_open_setup(move || os());
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.set_licences_available(licences_file().is_some());
        dash.on_open_licences(move || {
            if !licences_file().is_some_and(|f| open_text_file(&f)) {
                c.borrow_mut().licences_did_not_open();
                rf();
            }
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_open_sign_in_sheet(move || {
            c.borrow_mut()
                .open_sign_in_sheet_for(PendingAuthAction::None, None);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_close_sign_in_sheet(move || {
            c.borrow_mut().close_sign_in_sheet();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_account_sign_in(move |reg, email, pass| {
            c.borrow_mut()
                .account_sign_in(reg.into(), email.into(), pass.into());
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_account_sign_out(move |forget| {
            c.borrow_mut().account_sign_out(forget);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_request_forget_account(move || {
            c.borrow_mut().request_forget_account();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_cancel_forget_account(move || {
            c.borrow_mut().cancel_forget_account();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_account_refresh_devices(move || {
            c.borrow_mut().account_refresh_devices();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_reconnect_cloud(move || {
            c.borrow_mut().reconnect_cloud();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_select_account_charger(move |addr, name| {
            c.borrow_mut()
                .select_account_charger(addr.into(), name.into());
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_request_unbind_device(move |serial, name| {
            c.borrow_mut()
                .request_unbind_device(serial.into(), name.into());
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_confirm_unbind_device(move || {
            c.borrow_mut().confirm_unbind_device();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_cancel_unbind_device(move || {
            c.borrow_mut().cancel_unbind_device();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_request_remove_local_charger(move || {
            c.borrow_mut().request_remove_local_charger();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_confirm_remove_local_charger(move || {
            c.borrow_mut().confirm_remove_local_charger();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_cancel_remove_local_charger(move || {
            c.borrow_mut().cancel_remove_local_charger();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_verify_pending_journal(move || {
            c.borrow_mut().verify_pending_journal();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_download_setup_material(move || {
            c.borrow_mut().download_setup_material();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        let dw = dash.as_weak();
        dash.on_import_setup_material_apk(move || {
            let Some(d) = dw.upgrade() else { return };
            let (c, rf) = (c.clone(), rf.clone());
            run_native_dialog(
                d.window(),
                |owner| pick_file(owner, APK_DIALOG.0, APK_DIALOG.1),
                move |path| {
                    c.borrow_mut().import_setup_material_apk(&path);
                    rf();
                },
            );
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_reset_unreadable_setup_material(move || {
            c.borrow_mut().replace_unreadable_setup_material();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_open_wallpaper_upload(move || {
            c.borrow_mut().open_wallpaper_upload();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_close_wallpaper_upload(move || {
            c.borrow_mut().close_wallpaper_upload();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        let dw = dash.as_weak();
        dash.on_choose_wallpaper_image(move || {
            let Some(d) = dw.upgrade() else { return };
            let (c, rf) = (c.clone(), rf.clone());
            run_native_dialog(
                d.window(),
                |owner| {
                    let path = pick_file(
                        owner,
                        "Choose Custom Wallpaper Image",
                        &[
                            (
                                "Images (*.png;*.jpg;*.jpeg;*.webp;*.bmp;*.gif)",
                                "*.png;*.jpg;*.jpeg;*.webp;*.bmp;*.gif",
                            ),
                            ("All Files (*.*)", "*.*"),
                        ],
                    )?;
                    let picture = load_picture(&path);
                    Some((path, picture))
                },
                move |(path, picture)| {
                    c.borrow_mut().wallpaper_file_chosen(path, picture);
                    rf();
                },
            );
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_confirm_wallpaper_replace(move || {
            c.borrow_mut().confirm_wallpaper_replace();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_cancel_wallpaper_replace(move || {
            c.borrow_mut().cancel_wallpaper_replace();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_toggle_wallpaper_64k(move || {
            c.borrow_mut().toggle_wallpaper_64k();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_set_wallpaper_fit_mode(move |mode| {
            c.borrow_mut().set_wallpaper_fit_mode(mode);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_set_wallpaper_zoom(move |pct| {
            c.borrow_mut().set_wallpaper_zoom(pct);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_zoom_wallpaper_by(move |steps| {
            c.borrow_mut().zoom_wallpaper_by(steps);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_pan_wallpaper(move |dx, dy, fw| {
            c.borrow_mut().pan_wallpaper(dx, dy, fw);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_reset_wallpaper_crop(move || {
            c.borrow_mut().reset_wallpaper_crop();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_toggle_wallpaper_clock_preview(move || {
            c.borrow_mut().toggle_wallpaper_clock_preview();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_start_wallpaper_upload(move || {
            c.borrow_mut().start_wallpaper_upload();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_apply_uploaded_wallpaper(move || {
            c.borrow_mut().apply_uploaded_wallpaper();
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_start_wake_trace(move |secs| {
            let mut st = c.borrow_mut();
            let mut ctx_map = serde_json::Map::new();
            ctx_map.insert("transport".into(), serde_json::Value::String(st.settings.transport.clone()));
            let _ = st.trace.start(secs as f64, ctx_map, now_epoch_s());
            drop(st);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_stop_wake_trace(move || {
            c.borrow_mut().trace.stop("user stopped", now_epoch_s());
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_mark_wake_event(move |ev| {
            let mut st = c.borrow_mut();
            st.trace.mark(ev.as_str(), serde_json::Map::new(), now_epoch_s());
            drop(st);
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_clear_frame_log(move || {
            c.borrow_mut().activity.clear();
            rf();
        });
    }
    #[cfg(simulator)]
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_start_simulation(move |i| {
            let scenario = Scenario::ALL[(i.max(0) as usize).min(Scenario::ALL.len() - 1)];
            let mut st = c.borrow_mut();
            let speed = st.simulation().map_or(1.0, |e| e.speed);
            if let Err(why) = st.start_simulation(scenario, speed) {
                st.simulation_notice = why;
            }
            drop(st);
            rf();
        });
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_stop_simulation(move || {
            c.borrow_mut().stop_simulation();
            rf();
        });
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        dash.on_set_simulation_speed(move |x| {
            c.borrow_mut().set_simulation_speed(f64::from(x));
            rf();
        });
    }
    {
        let c = ctrl.clone();
        dash.on_public_diagnostics(move || c.borrow_mut().public_diagnostics().into());
    }
}

fn wire_setup_callbacks(
    win: &SetupWizardWindow,
    ctrl: Rc<RefCell<AppController>>,
    setup_slot: Rc<RefCell<Option<SetupWizardWindow>>>,
    open_dashboard: Rc<dyn Fn(Option<i32>)>,
    refresh_all: Rc<dyn Fn()>,
) {
    let close_now: Rc<dyn Fn()> = {
        let c = ctrl.clone();
        let ss = setup_slot.clone();
        let rf = refresh_all.clone();
        Rc::new(move || {
            if !c.borrow_mut().close_setup_flow() {
                return;
            }
            let old_setup = ss.borrow_mut().take();
            if let Some(ref w) = old_setup {
                let _ = w.hide();
            }
            let rf2 = rf.clone();
            Timer::single_shot(Duration::ZERO, move || {
                drop(old_setup);
                rf2();
            });
        })
    };

    {
        let c = ctrl.clone();
        let ss = setup_slot.clone();
        let rf = refresh_all.clone();
        win.window().on_close_requested(move || {
            if !c.borrow_mut().close_setup_flow() {
                return CloseRequestResponse::KeepWindowShown;
            }
            let old_setup = ss.borrow_mut().take();
            let rf2 = rf.clone();
            Timer::single_shot(Duration::ZERO, move || {
                drop(old_setup);
                rf2();
            });
            CloseRequestResponse::HideWindow
        });
    }
    {
        let cn = close_now.clone();
        win.on_close_setup(move || cn());
    }
    {
        let cn = close_now;
        win.on_open_dashboard(move || {
            cn();
            open_dashboard(Some(0));
        });
    }
    {
        let (c, rf, ww) = (ctrl.clone(), refresh_all.clone(), win.as_weak());
        win.on_import_material(move || {
            let Some(w) = ww.upgrade() else { return };
            let (c, rf) = (c.clone(), rf.clone());
            run_native_dialog(
                w.window(),
                |owner| pick_file(owner, APK_DIALOG.0, APK_DIALOG.1),
                move |path| {
                    c.borrow_mut().setup_import_material(&path);
                    rf();
                },
            );
        });
    }
    wire_setup(win, &ctrl, &refresh_all);
}

#[cfg(not(simulator))]
const DEVELOPMENT_OPTIONS: [&str; 5] = ["--demo", "--sim-speed", "--bench-live", "--production-settings", "--quit-after"];

fn main() -> std::process::ExitCode {
    let Err(e) = run() else { return std::process::ExitCode::SUCCESS };
    let known = e.downcast_ref::<startup::StartError>();
    if known.is_some_and(|k| k.silent) {
        eprintln!("{e}");
        return std::process::ExitCode::FAILURE;
    }
    startup::write_report(&format!("could not start: {}", known.map_or("unknown reason", |k| k.text.as_str())));
    // Started with Windows: nobody asked for it just now, so the next start by hand tells it
    if std::env::args().any(|a| a == "--autostart") {
        eprintln!("{e}");
    } else {
        startup::show(&startup::message(e.as_ref()));
    }
    std::process::ExitCode::FAILURE
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let t0 = Instant::now();
    let args: Vec<String> = std::env::args().collect();

    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("{APP_NAME} {APP_VERSION} ({SOURCE_DIGEST})");
        return Ok(());
    }

    // 1. Offline sandboxed self-test mode (runs BEFORE locks, autostart, or network!)
    if let Some(pos) = args.iter().position(|a| a == "--self-test") {
        let out_dir = args
            .get(pos + 1)
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("x783_rust_selftest"));
        match run_self_test(&out_dir) {
            Ok(passed) => {
                println!("SELFTEST OK: {passed} checks passed -> {}", out_dir.display());
                return Ok(());
            }
            Err(err) => {
                eprintln!("SELFTEST FAILED: {err}");
                std::process::exit(1);
            }
        }
    }

    // Options for development. A build without the simulator is for users: it refuses them instead of ignoring them.
    #[cfg(not(simulator))]
    if let Some(option) = args.iter().skip(1).find(|a| DEVELOPMENT_OPTIONS.contains(&a.as_str())) {
        return Err(startup::StartError {
            text: format!("The option {option} belongs to development builds and is not part of this one."),
            silent: true,
        }
        .into());
    }
    let bench_live = cfg!(simulator) && args.iter().any(|a| a == "--bench-live");
    let autostart_flag = args.iter().any(|a| a == "--autostart");
    let minimized_flag = args.iter().any(|a| a == "--minimized");
    let no_autoconnect = args.iter().any(|a| a == "--no-autoconnect");
    let prod_settings_flag = cfg!(simulator) && args.iter().any(|a| a == "--production-settings");
    let dark_override: Option<bool> = args.windows(2).find_map(|w| {
        if w[0] == "--theme" {
            if w[1].eq_ignore_ascii_case("light") {
                Some(false)
            } else if w[1].eq_ignore_ascii_case("dark") {
                Some(true)
            } else {
                None
            }
        } else {
            None
        }
    });
    let settings_override = args
        .windows(2)
        .find(|w| w[0] == "--settings-dir")
        .map(|w| PathBuf::from(&w[1]));
    let quit_after = args
        .windows(2)
        .find(|w| w[0] == "--quit-after")
        .and_then(|w| w[1].parse::<f64>().ok());
    let explicit_view = args
        .windows(2)
        .find(|w| w[0] == "--view")
        .map(|w| w[1].to_ascii_lowercase());
    let initial_dashboard_tab: i32 = args
        .windows(2)
        .find(|w| w[0] == "--tab")
        .map(|w| match w[1].to_ascii_lowercase().as_str() {
            "1" | "appearance" | "style" | "colour" | "color" => 1,
            "2" | "display" | "night" => 2,
            "3" | "devices" | "account" => 3,
            "4" | "system" | "diagnostics" | "diag" => 4,
            _ => 0,
        })
        .unwrap_or(0);
    let start_view = explicit_view.clone().unwrap_or_else(|| {
        if minimized_flag || autostart_flag {
            "tray".into()
        } else {
            "flyout".into()
        }
    });
    // `--demo <scenario>` starts the development simulator; other builds do not contain it.
    #[cfg(not(simulator))]
    let demo_scenario: Option<()> = None;
    #[cfg(simulator)]
    let demo_speed = args
        .windows(2)
        .find(|w| w[0] == "--sim-speed")
        .and_then(|w| w[1].parse::<f64>().ok())
        .unwrap_or(1.0);
    #[cfg(simulator)]
    let demo_scenario = if bench_live {
        Some(Scenario::MultiPort)
    } else if let Some(pos) = args.iter().position(|a| a == "--demo") {
        let next = args.get(pos + 1).map(String::as_str).unwrap_or("heavy");
        Some(Scenario::parse(next).unwrap_or(Scenario::MultiPort))
    } else {
        None
    };

    // Keep --bench-live and --demo strictly isolated in a scratch folder so production is untouched.
    let scratch_dir = if bench_live || (demo_scenario.is_some() && settings_override.is_none()) {
        Some(tempfile::TempDir::new()?)
    } else {
        None
    };
    let effective_override = settings_override
        .as_deref()
        .or_else(|| scratch_dir.as_ref().map(|t| t.path()));

    let paths = resolve_runtime_paths(effective_override, prod_settings_flag, autostart_flag);
    set_app_user_model_id(paths.app_user_model_id);
    startup::report_to(&paths.log_dir());

    // Configure Slint winit + software renderer and keep frameless tray popups off the taskbar
    // (proven PersonalDownloadManager desktop pattern).
    #[cfg(windows)]
    {
        slint::BackendSelector::new()
            .backend_name("winit".into())
            .renderer_name("software".into())
            .with_winit_window_attributes_hook(|attrs| {
                use slint::winit_030::winit::platform::windows::WindowAttributesExtWindows;
                if attrs.title == FLYOUT_TITLE || attrs.title == TRAY_MENU_TITLE {
                    attrs.with_skip_taskbar(true)
                } else {
                    attrs
                }
            })
            .select()?;
    }

    // Acquire single-instance lock (isolated when using custom/bench/demo dir so we never conflict with installed v1.5.13).
    let lock_dirs: Vec<&std::path::Path> = if paths.custom_settings_dir || bench_live || demo_scenario.is_some() {
        vec![paths.settings_dir.as_path()]
    } else {
        vec![paths.shared_lock_dir.as_path(), paths.settings_dir.as_path()]
    };
    let _instance_lock = match InstanceLock::acquire(&lock_dirs) {
        Ok(lock) => lock,
        Err(LockError::Unusable(e)) => return Err(startup::cannot_lock(&e).into()),
        Err(LockError::Held(holder)) => {
            if autostart_flag {
                return Ok(());
            }
            allow_set_foreground(holder.pid);
            if send_control_request(&control_pipe_name(), "show", 2000).is_err() {
                return Err(startup::hangs().into());
            }
            eprintln!(
                "{APP_NAME} is already running (PID {}). Sent 'show' request.",
                holder.pid
            );
            return Ok(());
        }
    };

    let ctrl = Rc::new(RefCell::new(AppController::new(
        paths.clone(),
        dark_override,
    )));
    if !autostart_flag && startup::take_report(&paths.log_dir()) {
        ctrl.borrow_mut().raise_notice(
            NoticeKind::LastRun,
            "The app ended unexpectedly or could not start last time. A short report was kept.".into(),
            None,
        );
    }
    #[cfg(simulator)]
    if let Some(scenario) = demo_scenario {
        ctrl.borrow_mut().start_simulation(scenario, demo_speed)?;
    }

    // Sync HKCU Run on startup only for non-custom-settings production copies
    if !paths.custom_settings_dir && !bench_live && demo_scenario.is_none() {
        let enabled = ctrl.borrow().settings.autostart_enabled;
        let res = sync_autostart(enabled, false);
        ctrl.borrow_mut().autostart_checked(&res);
    }

    // Start Windows Named Pipe control server (unless isolated custom dir without X783_CONTROL_NAME)
    let bridge = ControlBridge::new();
    let control_server = if !bench_live
        && (!paths.custom_settings_dir || std::env::var("X783_CONTROL_NAME").is_ok())
    {
        Some(ControlServer::start(control_pipe_name(), bridge.clone()))
    } else {
        None
    };

    let power_watcher = PowerResumeWatcher::start();

    // Lazy slots for Flyout, Dashboard, Setup, AND Themed Tray Menu -> dropping them frees all framebuffers!
    let flyout_slot: Rc<RefCell<Option<QuickFlyoutWindow>>> = Rc::new(RefCell::new(None));
    let flyout_watch: Rc<Timer> = Rc::new(Timer::default());
    // Where the user clicked the tray icon; the flyout opens on that screen even if the pointer moved on
    let flyout_point: Rc<Cell<Option<(i32, i32)>>> = Rc::new(Cell::new(None));
    let flyout_lost_focus: Rc<RefCell<Option<Instant>>> = Rc::new(RefCell::new(None));
    let tray_menu_slot: Rc<RefCell<Option<TrayMenuWindow>>> = Rc::new(RefCell::new(None));
    let tray_menu_watch: Rc<Timer> = Rc::new(Timer::default());
    let tray_subclass: Rc<RefCell<Option<TraySubclass>>> = Rc::new(RefCell::new(None));
    let tray_click_timer: Rc<Timer> = Rc::new(Timer::default());
    let dash_slot: Rc<RefCell<Option<FullDashboardWindow>>> = Rc::new(RefCell::new(None));
    let setup_slot: Rc<RefCell<Option<SetupWizardWindow>>> = Rc::new(RefCell::new(None));
    let icon_guard: Rc<RefCell<WindowIconGuard>> = Rc::new(RefCell::new(WindowIconGuard::default()));
    let tray = AppTrayIcon::new()?;

    let apply_window_icon: Rc<dyn Fn()> = {
        let c = ctrl.clone();
        let ig = icon_guard.clone();
        Rc::new(move || {
            let choice = c.borrow().appearance.icon_choice;
            let big_pm = render_icon_pixmap(choice, 48);
            let small_pm = render_icon_pixmap(choice, 16);
            let big_rgba = pixmap_to_straight_rgba(&big_pm);
            let small_rgba = pixmap_to_straight_rgba(&small_pm);
            ig.borrow_mut().apply_to_process_windows(
                big_rgba.as_raw(),
                48,
                small_rgba.as_raw(),
                16,
            );
        })
    };

    // Frames only while an automatic scale settles; stopped otherwise
    let anim_timer: Rc<Timer> = Rc::new(Timer::default());
    let sync_anim_timer: Rc<dyn Fn()> = {
        let c = ctrl.clone();
        let fs = flyout_slot.clone();
        let at = anim_timer.clone();
        Rc::new(move || {
            let should_run = c.borrow().needs_animation() && any_process_window_visible_unminimized();
            if should_run {
                if !at.running() {
                    let c2 = c.clone();
                    let fs2 = fs.clone();
                    let at2 = at.clone();
                    at.start(TimerMode::Repeated, Duration::from_millis(48), move || {
                        if !c2.borrow().needs_animation()
                            || !any_process_window_visible_unminimized()
                        {
                            at2.stop();
                            return;
                        }
                        let mut st = c2.borrow_mut();
                        st.sync_viz_only(fs2.borrow().as_ref());
                    });
                }
            } else if at.running() {
                at.stop();
            }
        })
    };

    let refresh_all: Rc<dyn Fn()> = {
        let c = ctrl.clone();
        let fs = flyout_slot.clone();
        let ds = dash_slot.clone();
        let ss = setup_slot.clone();
        let tw = tray.as_weak();
        let tms = tray_menu_slot.clone();
        let sat = sync_anim_timer.clone();
        Rc::new(move || {
            {
                let mut st = c.borrow_mut();
                if let Some(f) = fs.borrow().as_ref()
                    && st.flyout_open
                {
                    st.sync_flyout(f);
                }
                // A minimised window shows nothing; the pump syncs it as soon as it is restored
                if let Some(d) = ds.borrow().as_ref()
                    && st.dashboard_open
                    && !d.window().is_minimized()
                {
                    st.sync_dashboard(d);
                }
                if let Some(s) = ss.borrow().as_ref()
                    && st.setup.open
                {
                    st.sync_setup_window(s);
                }
                if let Some(t) = tw.upgrade() {
                    st.sync_tray(&t);
                }
                if let Some(m) = tms.borrow().as_ref() {
                    st.sync_tray_menu(m);
                }
            }
            sat();
        })
    };

    // The slot owns the only menu. Hiding takes it out of the slot at once, so a menu opened next can
    // neither be closed nor lost by an older one. The window is dropped after its callbacks returned.
    let hide_tray_menu: Rc<dyn Fn()> = {
        let tms = tray_menu_slot.clone();
        let tmw = tray_menu_watch.clone();
        Rc::new(move || {
            tmw.stop();
            let old_menu = tms.borrow_mut().take();
            if let Some(old_menu) = old_menu {
                let _ = old_menu.hide();
                Timer::single_shot(Duration::ZERO, move || drop(old_menu));
            }
        })
    };

    let hide_flyout: Rc<dyn Fn()> = {
        let c = ctrl.clone();
        let fs = flyout_slot.clone();
        let fw = flyout_watch.clone();
        let rf = refresh_all.clone();
        Rc::new(move || {
            fw.stop();
            let old_flyout = fs.borrow_mut().take();
            let was_open = {
                let mut st = c.borrow_mut();
                st.cancel_mode_question_of(Surface::Flyout);
                std::mem::replace(&mut st.flyout_open, false) || old_flyout.is_some()
            };
            if let Some(old) = old_flyout {
                let _ = old.hide();
                let rf2 = rf.clone();
                // Deferred drop frees Flyout's softbuffer framebuffer without touching `fs`.
                Timer::single_shot(Duration::ZERO, move || {
                    drop(old);
                    rf2();
                });
            } else if was_open {
                rf();
            }
        })
    };

    // Forward-declare recursive-capable open_dashboard, open_setup & toggle_flyout
    type OpenDashboardCell = Rc<RefCell<Option<Rc<dyn Fn(Option<i32>)>>>>;
    type ToggleFlyoutCell = Rc<RefCell<Option<Rc<dyn Fn()>>>>;
    type OpenSetupCell = Rc<RefCell<Option<Rc<dyn Fn()>>>>;
    let open_dashboard_cell: OpenDashboardCell = Rc::new(RefCell::new(None));
    let toggle_flyout_cell: ToggleFlyoutCell = Rc::new(RefCell::new(None));
    let open_setup_cell: OpenSetupCell = Rc::new(RefCell::new(None));

    let quit_clean: Rc<dyn Fn()> = {
        let c = ctrl.clone();
        let fs = flyout_slot.clone();
        let fw = flyout_watch.clone();
        let tms = tray_menu_slot.clone();
        let tmw = tray_menu_watch.clone();
        let tsub = tray_subclass.clone();
        let tct = tray_click_timer.clone();
        let ds = dash_slot.clone();
        let ss = setup_slot.clone();
        let tw = tray.as_weak();
        Rc::new(move || {
            tct.stop();
            fw.stop();
            tmw.stop();
            tsub.borrow_mut().take();
            if let Some(m) = tms.borrow_mut().take() {
                let _ = m.hide();
            }
            if let Some(f) = fs.borrow_mut().take() {
                let _ = f.hide();
            }
            if let Some(d) = ds.borrow_mut().take() {
                let _ = d.hide();
            }
            if let Some(s) = ss.borrow_mut().take() {
                let _ = s.hide();
            }
            if let Some(t) = tw.upgrade() {
                t.set_tray_visible(false);
            }
            c.borrow_mut().shutdown();
            let _ = slint::quit_event_loop();
        })
    };

    let show_flyout: Rc<dyn Fn()> = {
        let c = ctrl.clone();
        let fs = flyout_slot.clone();
        let fw_timer = flyout_watch.clone();
        let fp = flyout_point.clone();
        let flf = flyout_lost_focus.clone();
        let htm = hide_tray_menu.clone();
        let hf = hide_flyout.clone();
        let od_cell = open_dashboard_cell.clone();
        let ai = apply_window_icon.clone();
        let rf = refresh_all.clone();
        Rc::new(move || {
            htm();
            let point = fp.take().unwrap_or_else(cursor_position);
            if !bench_live
                && let Some(tray_hwnd) = own_window_of_class(TRAY_WINDOW_CLASS)
            {
                let _ = bring_to_front(tray_hwnd);
            }
            let is_new = fs.borrow().is_none();
            if is_new && let Ok(f) = QuickFlyoutWindow::new() {
                let od_cb: Rc<dyn Fn(Option<i32>)> = {
                    let cell = od_cell.clone();
                    Rc::new(move |tab| {
                        if let Some(cb) = cell.borrow().as_ref() {
                            cb(tab);
                        }
                    })
                };
                wire_flyout_callbacks(&f, c.clone(), hf.clone(), od_cb, rf.clone());
                *fs.borrow_mut() = Some(f);
            }
            let dark = {
                let mut st = c.borrow_mut();
                st.flyout_open = true;
                if let Some(f) = fs.borrow().as_ref() {
                    st.sync_flyout(f);
                }
                st.dark
            };
            if let Some(f) = fs.borrow().as_ref() {
                position_flyout(f, point);
                let _ = f.show();
                position_flyout(f, point);
                let prepare = move |hwnd: isize| {
                    set_window_dark_titlebar(hwnd, dark);
                    set_window_rounded_corners(hwnd, false);
                    let _ = bring_to_front(hwnd);
                };
                if let Some(hwnd) = window_handle(f.window()) {
                    prepare(hwnd);
                }
                sync_process_dwm_titlebar(dark);
                ai();
                if is_new && !bench_live {
                    let (w_handle, w_pin) = (f.as_weak(), f.as_weak());
                    let (flf2, hf2) = (flf.clone(), hf.clone());
                    watch_popup(
                        &fw_timer,
                        move || w_handle.upgrade().and_then(|f| window_handle(f.window())),
                        prepare,
                        move || w_pin.upgrade().is_some_and(|f| f.get_pinned()),
                        move || {
                            *flf2.borrow_mut() = Some(Instant::now());
                            hf2();
                        },
                    );
                }
                // Re-anchor once after Windows finishes cross-monitor DPI transition
                let fw = f.as_weak();
                let ai2 = ai.clone();
                let c2 = c.clone();
                Timer::single_shot(Duration::from_millis(25), move || {
                    if let Some(f2) = fw.upgrade() {
                        position_flyout(&f2, point);
                        ai2();
                        c2.borrow_mut().sync_viz_only(Some(&f2));
                    }
                });
            }
            rf();
        })
    };

    let toggle_flyout: Rc<dyn Fn()> = {
        let c = ctrl.clone();
        let flf = flyout_lost_focus.clone();
        let sf = show_flyout.clone();
        let hf = hide_flyout.clone();
        Rc::new(move || {
            let lost_just_now = flf
                .borrow()
                .is_some_and(|t| t.elapsed() < Duration::from_millis(350));
            if c.borrow().flyout_open || lost_just_now {
                hf();
            } else {
                sf();
            }
        })
    };
    *toggle_flyout_cell.borrow_mut() = Some(toggle_flyout.clone());

    let open_dashboard: Rc<dyn Fn(Option<i32>)> = {
        let c = ctrl.clone();
        let ds = dash_slot.clone();
        let htm = hide_tray_menu.clone();
        let hf = hide_flyout.clone();
        let tf_cell = toggle_flyout_cell.clone();
        let os_cell = open_setup_cell.clone();
        let ai = apply_window_icon.clone();
        let qc = quit_clean.clone();
        let rf = refresh_all.clone();
        Rc::new(move |tab: Option<i32>| {
            htm();
            let was_open = ds.borrow().is_some();
            {
                let mut slot = ds.borrow_mut();
                if slot.is_none()
                    && let Ok(d) = FullDashboardWindow::new()
                {
                    let tf_cb: Rc<dyn Fn()> = {
                        let cell = tf_cell.clone();
                        Rc::new(move || {
                            if let Some(cb) = cell.borrow().as_ref() {
                                cb();
                            }
                        })
                    };
                    let os_cb: Rc<dyn Fn()> = {
                        let cell = os_cell.clone();
                        Rc::new(move || {
                            if let Some(cb) = cell.borrow().as_ref() {
                                cb();
                            }
                        })
                    };
                    wire_dashboard_callbacks(
                        &d,
                        c.clone(),
                        ds.clone(),
                        tf_cb,
                        os_cb,
                        ai.clone(),
                        qc.clone(),
                        rf.clone(),
                    );
                    *slot = Some(d);
                }
            }
            let should_hide_flyout = {
                let st = c.borrow();
                !st.pinned && st.flyout_open
            };
            if should_hide_flyout {
                hf();
            }
            let dark = {
                let mut st = c.borrow_mut();
                st.dashboard_open = true;
                if let Some(d) = ds.borrow().as_ref() {
                    let target_tab = tab.unwrap_or(if was_open { d.get_active_tab() } else { st.last_dashboard_tab });
                    d.set_active_tab(target_tab);
                    if target_tab == 3 {
                        st.on_devices_tab_opened();
                    }
                    st.sync_dashboard(d);
                }
                st.dark
            };
            if let Some(d) = ds.borrow().as_ref() {
                let _ = d.show();
                if let Some(hwnd) = window_handle(d.window()) {
                    let _ = restore_and_bring_to_front(hwnd);
                }
                sync_process_dwm_titlebar(dark);
                ai();
                let ai2 = ai.clone();
                let dw = d.as_weak();
                let c2 = c.clone();
                Timer::single_shot(Duration::from_millis(30), move || {
                    ai2();
                    if let Some(d2) = dw.upgrade() {
                        if let Some(hwnd) = window_handle(d2.window()) {
                            let _ = restore_and_bring_to_front(hwnd);
                        }
                        c2.borrow_mut().sync_dashboard(&d2);
                    }
                });
            }
            rf();
        })
    };
    *open_dashboard_cell.borrow_mut() = Some(open_dashboard.clone());

    let show_tray_menu: Rc<dyn Fn(i32, i32)> = {
        let c = ctrl.clone();
        let tms = tray_menu_slot.clone();
        let tmw = tray_menu_watch.clone();
        let htm = hide_tray_menu.clone();
        let tf = toggle_flyout.clone();
        let od = open_dashboard.clone();
        let qc = quit_clean.clone();
        let rf = refresh_all.clone();
        Rc::new(move |cursor_x: i32, cursor_y: i32| {
            // Any existing menu goes first, so there is never more than one.
            htm();
            if let Some(tray_hwnd) = own_window_of_class(TRAY_WINDOW_CLASS) {
                let _ = bring_to_front(tray_hwnd);
            }
            let Ok(m) = TrayMenuWindow::new() else { return };
            c.borrow_mut().sync_tray_menu(&m);

            {
                let h = htm.clone();
                m.window().on_close_requested(move || {
                    h();
                    CloseRequestResponse::HideWindow
                });
            }
            {
                let h = htm.clone();
                m.on_dismiss(move || h());
            }
            {
                let h = htm.clone();
                let f = tf.clone();
                m.on_toggle_flyout(move || {
                    h();
                    let f2 = f.clone();
                    Timer::single_shot(Duration::ZERO, move || f2());
                });
            }
            {
                let h = htm.clone();
                let o = od.clone();
                m.on_open_dashboard(move |tab| {
                    h();
                    let o2 = o.clone();
                    Timer::single_shot(Duration::ZERO, move || o2(Some(tab)));
                });
            }
            {
                let h = htm.clone();
                let c2 = c.clone();
                let r2 = rf.clone();
                let o = od.clone();
                m.on_toggle_connect(move || {
                    h();
                    let needs_devices = c2.borrow_mut().toggle_connect();
                    r2();
                    if needs_devices {
                        let o2 = o.clone();
                        Timer::single_shot(Duration::ZERO, move || o2(Some(3)));
                    }
                });
            }
            {
                let h = htm.clone();
                let c2 = c.clone();
                let r2 = rf.clone();
                m.on_set_night_mode(move |mode| {
                    c2.borrow_mut().set_night_mode(mode.as_str());
                    r2();
                    h();
                });
            }
            {
                let h = htm.clone();
                let c2 = c.clone();
                let r2 = rf.clone();
                m.on_toggle_theme(move || {
                    let dark = c2.borrow_mut().toggle_dark();
                    sync_process_dwm_titlebar(dark);
                    r2();
                    h();
                });
            }
            {
                let h = htm.clone();
                let q = qc.clone();
                m.on_exit_app(move || {
                    h();
                    let q2 = q.clone();
                    Timer::single_shot(Duration::ZERO, move || q2());
                });
            }

            let dark = c.borrow().dark;
            let weak = m.as_weak();
            // Owned by the slot before it is shown: whatever happens next can find and close it.
            *tms.borrow_mut() = Some(m);
            let Some(m) = weak.upgrade() else { return };
            position_tray_menu(&m, cursor_x, cursor_y);
            if m.show().is_err() {
                htm();
                return;
            }
            position_tray_menu(&m, cursor_x, cursor_y);
            let prepare = move |hwnd: isize| {
                if let Some(m) = weak.upgrade() {
                    position_tray_menu(&m, cursor_x, cursor_y);
                }
                set_window_dark_titlebar(hwnd, dark);
                set_window_rounded_corners(hwnd, true);
                let _ = bring_to_front(hwnd);
            };
            if let Some(hwnd) = window_handle(m.window()) {
                prepare(hwnd);
            }
            let w_handle = m.as_weak();
            let h = htm.clone();
            watch_popup(
                &tmw,
                move || w_handle.upgrade().and_then(|m| window_handle(m.window())),
                prepare,
                || false,
                move || h(),
            );
        })
    };

    // Subclass Slint's hidden `SlintSystemTrayWindow` once created so single-click toggles Quick
    // Flyout (with double-click debounce preventing flyout flash), double-click focuses Dashboard
    // without touching pinned flyouts, and right-click opens our themed `TrayMenuWindow` in place of
    // an open one.
    let handle_tray_event: Rc<dyn Fn(TrayEvent)> = {
        let c = ctrl.clone();
        let flf = flyout_lost_focus.clone();
        let fp = flyout_point.clone();
        let tct = tray_click_timer.clone();
        let htm = hide_tray_menu.clone();
        let hf = hide_flyout.clone();
        let sf = show_flyout.clone();
        let od = open_dashboard.clone();
        let stm = show_tray_menu.clone();
        Rc::new(move |ev: TrayEvent| match ev {
            TrayEvent::LeftClick => {
                htm();
                let showing = c.borrow().flyout_open;
                let lost_just_now = flf
                    .borrow()
                    .is_some_and(|t| t.elapsed() < Duration::from_millis(350));
                let delay = Duration::from_millis(tray_single_click_delay_ms());
                if showing && c.borrow().pinned {
                    // Closed only when this is not the first half of a double-click, which leaves it open
                    let hf2 = hf.clone();
                    tct.start(TimerMode::SingleShot, delay, move || hf2());
                    return;
                }
                if showing || lost_just_now {
                    tct.stop();
                    *flf.borrow_mut() = None;
                    hf();
                    return;
                }
                if let Some(tray_h) = own_window_of_class(TRAY_WINDOW_CLASS) {
                    let _ = bring_to_front(tray_h);
                }
                fp.set(Some(cursor_position()));
                let sf2 = sf.clone();
                tct.start(TimerMode::SingleShot, delay, move || sf2());
            }
            TrayEvent::LeftDoubleClick => {
                tct.stop();
                htm();
                let pinned = c.borrow().pinned;
                if !pinned && c.borrow().flyout_open {
                    hf();
                }
                if let Some(tray_h) = own_window_of_class(TRAY_WINDOW_CLASS) {
                    let _ = bring_to_front(tray_h);
                }
                od(None);
            }
            TrayEvent::ContextMenu { x, y } => {
                tct.stop();
                if !c.borrow().pinned && c.borrow().flyout_open {
                    hf();
                }
                stm(x, y);
            }
        })
    };

    let ensure_tray_subclass: Rc<dyn Fn()> = {
        let tsub = tray_subclass.clone();
        let hte = handle_tray_event.clone();
        Rc::new(move || {
            if bench_live || tsub.borrow().is_some() {
                return;
            }
            if let Some(hwnd) = own_window_of_class(TRAY_WINDOW_CLASS) {
                let hte2 = hte.clone();
                let sub = subclass_tray_window(hwnd, move |ev| {
                    let hte3 = hte2.clone();
                    Timer::single_shot(Duration::ZERO, move || hte3(ev));
                });
                if sub.is_some() {
                    *tsub.borrow_mut() = sub;
                }
            }
        })
    };

    let tray_attach_timer: Rc<Timer> = Rc::new(Timer::default());
    if !bench_live {
        let tsub = tray_subclass.clone();
        let ets = ensure_tray_subclass.clone();
        let attempts = Rc::new(RefCell::new(0u32));
        let att2 = attempts.clone();
        let tat = tray_attach_timer.clone();
        tray_attach_timer.start(TimerMode::Repeated, Duration::from_millis(25), move || {
            ets();
            if tsub.borrow().is_some() {
                tat.stop();
                return;
            }
            let mut a = att2.borrow_mut();
            *a += 1;
            if *a >= 400 {
                tat.stop();
            }
        });
    }

    let open_setup: Rc<dyn Fn()> = {
        let c = ctrl.clone();
        let ss = setup_slot.clone();
        let hf = hide_flyout.clone();
        let od = open_dashboard.clone();
        let rf = refresh_all.clone();
        Rc::new(move || {
            let was_open = c.borrow().setup.open;
            {
                let mut slot = ss.borrow_mut();
                if slot.is_none()
                    && let Ok(w) = SetupWizardWindow::new()
                {
                    wire_setup_callbacks(&w, c.clone(), ss.clone(), od.clone(), rf.clone());
                    *slot = Some(w);
                }
            }
            if c.borrow().flyout_open && !c.borrow().pinned {
                hf();
            }
            let dark = {
                let mut st = c.borrow_mut();
                if !was_open {
                    st.open_setup_flow();
                }
                if let Some(w) = ss.borrow().as_ref() {
                    st.sync_setup_window(w);
                }
                st.dark
            };
            if let Some(w) = ss.borrow().as_ref() {
                let _ = w.show();
                sync_process_dwm_titlebar(dark);
                apply_window_icon();
                // At the start of the program the window only comes to exist once the event loop runs
                let later = apply_window_icon.clone();
                Timer::single_shot(Duration::from_millis(60), move || {
                    later();
                    sync_process_dwm_titlebar(dark);
                });
            }
            rf();
        })
    };
    *open_setup_cell.borrow_mut() = Some(open_setup.clone());

    // Wire System Tray Icon callbacks
    {
        let tf = toggle_flyout.clone();
        let ets = ensure_tray_subclass.clone();
        tray.on_toggle_flyout(move || {
            ets();
            tf();
        });
    }
    {
        let od = open_dashboard.clone();
        tray.on_open_dashboard(move |tab| od(Some(tab)));
    }
    {
        let os = open_setup.clone();
        tray.on_open_setup(move || os());
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        let od = open_dashboard.clone();
        tray.on_toggle_connect(move || {
            let needs_devices = c.borrow_mut().toggle_connect();
            rf();
            if needs_devices {
                od(Some(3));
            }
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        tray.on_set_night_mode(move |mode| {
            c.borrow_mut().set_night_mode(mode.as_str());
            rf();
        });
    }
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        tray.on_toggle_theme(move || {
            let dark = c.borrow_mut().toggle_dark();
            sync_process_dwm_titlebar(dark);
            rf();
        });
    }
    {
        let q = quit_clean.clone();
        tray.on_exit_app(move || q());
    }

    // Initial tray sync & visibility
    ctrl.borrow_mut().sync_tray(&tray);
    tray.set_tray_visible(true);
    ensure_tray_subclass();

    // Auto-connect if configured (and not disabled or demo/bench)
    if !no_autoconnect && !bench_live && demo_scenario.is_none() {
        let delay_ms = if autostart_flag {
            (ctrl.borrow().settings.connect_delay_s * 1000.0).max(300.0) as u64
        } else {
            300
        };
        let c = ctrl.clone();
        Timer::single_shot(Duration::from_millis(delay_ms), move || {
            c.borrow_mut().try_autoconnect();
        });
    }

    // Periodic 250 ms pump: drains Cloud events, power resume watcher, control pipe actions, and 1 Hz UI tick
    let pump_timer = Timer::default();
    let tick_counter = Rc::new(RefCell::new(0u32));
    {
        let c = ctrl.clone();
        let rf = refresh_all.clone();
        let od = open_dashboard.clone();
        let sf = show_flyout.clone();
        let qc = quit_clean.clone();
        let br = bridge.clone();
        let tc = tick_counter.clone();
        let sat = sync_anim_timer.clone();
        let ds = dash_slot.clone();
        let was_minimised = Cell::new(false);
        pump_timer.start(TimerMode::Repeated, Duration::from_millis(250), move || {
            sat();
            let minimised = ds.borrow().as_ref().is_some_and(|d| d.window().is_minimized());
            if was_minimised.replace(minimised) && !minimised {
                rf();
            }
            // Check WM_POWERBROADCAST resume
            if let Some(reason) = power_watcher.poll_resume() {
                c.borrow_mut().on_system_resume(reason);
                rf();
            }
            // Check control pipe actions
            if br.pending_exit.swap(false, Ordering::SeqCst) {
                qc();
                return;
            }
            if br.pending_show.swap(false, Ordering::SeqCst) {
                if c.borrow().dashboard_open {
                    od(None);
                } else {
                    sf();
                }
            }
            if let Some(cmd) = br.pending_cmd.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let mut st = c.borrow_mut();
                if cmd.starts_with("trace start ")
                    && let Some(secs) = cmd.split_whitespace().nth(2).and_then(|s| s.parse::<f64>().ok())
                {
                    let mut ctx_map = serde_json::Map::new();
                    ctx_map.insert("transport".into(), serde_json::Value::String(st.settings.transport.clone()));
                    let _ = st.trace.start(secs, ctx_map, now_epoch_s());
                } else if cmd == "trace stop" {
                    st.trace.stop("control channel", now_epoch_s());
                } else if cmd == "pause" {
                    st.hold_ble_polling(180.0);
                } else if cmd == "resume" {
                    st.hold_ble_polling(0.0);
                }
            }

            // Responsive 4 Hz setup pump ONLY when SetupWizardWindow is open (0.00 ms tray idle overhead!)
            if c.borrow().setup.open {
                c.borrow_mut().drain_setup_events();
                rf();
            }

            let mut cnt = tc.borrow_mut();
            *cnt = (*cnt + 1) % 4;
            if *cnt == 0 {
                let (busy, wake_line) = {
                    let mut st = c.borrow_mut();
                    st.tick();
                    (st.busy_reason(), st.wake_status_line())
                };
                *br.busy.lock().unwrap_or_else(|e| e.into_inner()) = busy;
                *br.wake_status.lock().unwrap_or_else(|e| e.into_inner()) = wake_line;
                rf();
            }
        });
    }

    if let Some(secs) = quit_after {
        let q = quit_clean.clone();
        Timer::single_shot(Duration::from_secs_f64(secs.max(0.1)), move || q());
    }

    // ---- Live Resource Benchmark Mode (`--bench-live`): measures real integrated x783-app.exe!
    if bench_live {
        show_flyout();
        let c = ctrl.clone();
        let fs = flyout_slot.clone();
        let ds = dash_slot.clone();
        let tw = tray.as_weak();
        let od = open_dashboard.clone();
        let hf = hide_flyout.clone();
        let qc = quit_clean.clone();
        Timer::single_shot(Duration::from_millis(120), move || {
            let startup_ms = (t0.elapsed().as_secs_f64() * 1000.0 - 120.0).max(0.0);
            let fly_m = current_process_metrics();

            // 120 ticks with Flyout open
            let c0 = current_process_metrics().cpu_time_ms;
            let w0 = Instant::now();
            for _ in 0..120 {
                let mut st = c.borrow_mut();
                st.tick();
                if let Some(f) = fs.borrow().as_ref() {
                    st.sync_flyout(f);
                }
                if let Some(t) = tw.upgrade() {
                    st.sync_tray(&t);
                }
            }
            let fly_tick_ms = w0.elapsed().as_secs_f64() * 1000.0 / 120.0;
            let fly_cpu_ms = current_process_metrics().cpu_time_ms - c0;

            // Open Full Dashboard lazily + measure 120 ticks
            od(Some(0));
            let dash_m = current_process_metrics();
            let c1 = current_process_metrics().cpu_time_ms;
            let w1 = Instant::now();
            for _ in 0..120 {
                let mut st = c.borrow_mut();
                st.tick();
                if let Some(d) = ds.borrow().as_ref() {
                    st.sync_dashboard(d);
                }
                if let Some(t) = tw.upgrade() {
                    st.sync_tray(&t);
                }
            }
            let dash_tick_ms = w1.elapsed().as_secs_f64() * 1000.0 / 120.0;
            let dash_cpu_ms = current_process_metrics().cpu_time_ms - c1;

            // Drop BOTH Dashboard AND Flyout cleanly -> measure true Tray-only resident footprint!
            if let Some(d) = ds.borrow_mut().take() {
                let _ = d.hide();
                drop(d);
            }
            hf();
            if let Some(f) = fs.borrow_mut().take() {
                let _ = f.hide();
                drop(f);
            }
            {
                let mut st = c.borrow_mut();
                st.flyout_open = false;
                st.dashboard_open = false;
            }
            let c2 = current_process_metrics().cpu_time_ms;
            let w2 = Instant::now();
            for _ in 0..120 {
                let mut st = c.borrow_mut();
                st.tick();
                if let Some(t) = tw.upgrade() {
                    st.sync_tray(&t);
                }
            }
            let tray_tick_ms = w2.elapsed().as_secs_f64() * 1000.0 / 120.0;
            let tray_cpu_ms = current_process_metrics().cpu_time_ms - c2;
            let tray_m = current_process_metrics();

            println!(
                "BENCH_R2 startup_ms={:.1} flyout_ws_mib={:.2} flyout_priv_mib={:.2} flyout_handles={} fly_tick_ms={:.3} fly_120_cpu_ms={:.2} dash_ws_mib={:.2} dash_priv_mib={:.2} dash_handles={} dash_tick_ms={:.3} dash_120_cpu_ms={:.2} tray_ws_mib={:.2} tray_priv_mib={:.2} tray_handles={} tray_tick_ms={:.4} tray_120_cpu_ms={:.2}",
                startup_ms,
                mib(fly_m.working_set_bytes),
                mib(fly_m.private_commit_bytes),
                fly_m.handle_count,
                fly_tick_ms,
                fly_cpu_ms,
                mib(dash_m.working_set_bytes),
                mib(dash_m.private_commit_bytes),
                dash_m.handle_count,
                dash_tick_ms,
                dash_cpu_ms,
                mib(tray_m.working_set_bytes),
                mib(tray_m.private_commit_bytes),
                tray_m.handle_count,
                tray_tick_ms,
                tray_cpu_ms,
            );
            qc();
        });
        slint::run_event_loop_until_quit()?;
        drop(control_server);
        return Ok(());
    }

    // Seamless migration: existing configured users go straight to normal monitoring;
    // unconfigured interactive first-run opens the dedicated lazy Setup Window automatically.
    let first_run_unconfigured = explicit_view.is_none()
        && !minimized_flag
        && !autostart_flag
        && demo_scenario.is_none()
        && ctrl.borrow().settings.active().is_none()
        && !ctrl.borrow().settings_were_lost()
        && !ctrl.borrow().settings.charger_selection_removed;

    if first_run_unconfigured {
        open_setup();
    } else if explicit_view.is_none() && start_view != "tray" && ctrl.borrow().settings_were_lost() {
        open_dashboard(Some(0));
    } else {
        match start_view.as_str() {
            "dashboard" => open_dashboard(Some(initial_dashboard_tab)),
            "setup" => open_setup(),
            "tray" => {}
            _ => show_flyout(),
        }
    }

    slint::run_event_loop_until_quit()?;
    drop(control_server);
    Ok(())
}
