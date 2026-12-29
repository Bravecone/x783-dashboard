//! What the user is told when something fails, and that every operation ends. `docs/publication/9-FAILURE-FEEDBACK.md`.
#![cfg(simulator)]

use tempfile::TempDir;
use x783_app::buildinfo::{BuildKind, RuntimePaths};
use x783_app::sim::{Scenario, WriteFault};
use x783_app::graphics::UiHealth;
use x783_app::state::{AppController, Surface};
use x783_core::app_core::ChangeStage;
use x783_core::transport::{ConnState, TransportKind};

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
        app_user_model_id: "X783Dashboard.App.Test",
    }
}

fn simulated(tmp: &TempDir) -> AppController {
    let mut ctrl = AppController::new(paths(tmp), Some(true));
    ctrl.start_simulation(Scenario::MultiPort, 1.0).unwrap();
    wait(&mut ctrl, 10.0);
    assert_eq!(ctrl.telemetry.conn_state, ConnState::Connected);
    for key in ["mode_cloud", "mode_ble"] {
        let on = if key == "mode_cloud" { ctrl.settings.cloud_mode_control_enabled } else { ctrl.settings.mode_control_enabled };
        if !on {
            ctrl.toggle_pref(key);
        }
    }
    ctrl
}

fn wait(ctrl: &mut AppController, seconds: f64) {
    let t = ctrl.now();
    ctrl.advance_simulation_to(t + seconds);
}

const NAMES: [&str; 4] = ["Adaptive", "Thermal-Safe", "Priority C1", "Priority C1+C3"];

/// The name of the mode the charger last reported.
fn active(ctrl: &AppController) -> &'static str {
    NAMES[ctrl.active_mode as usize]
}

/// Another mode than the present one, confirmed by the user. Returns the names of the present and the new one.
fn change_mode(ctrl: &mut AppController) -> (String, String) {
    let to = if ctrl.active_mode == 2 { 0 } else { 2 };
    let from = active(ctrl).to_string();
    ctrl.request_mode(to, Surface::Dashboard);
    ctrl.confirm_mode_apply();
    assert!(ctrl.mode_busy);
    (from, NAMES[to as usize].into())
}

fn result(ctrl: &AppController) -> (ChangeStage, String) {
    let c = ctrl.mode_result().expect("a result of the mode change");
    (c.stage, c.text.clone())
}

#[test]
fn each_result_of_a_mode_change_has_its_sentence_and_survives_the_next_reading() {
    use ChangeStage::{Failed, Refused, TimedOut};
    for (fault, stage) in [
        (WriteFault::Refused, Refused),
        (WriteFault::NotTaken, Failed),
        (WriteFault::Lost, TimedOut),
    ] {
        let tmp = TempDir::new().unwrap();
        let mut ctrl = simulated(&tmp);
        ctrl.set_write_fault(Some(fault));
        let (from, to) = change_mode(&mut ctrl);
        assert!(ctrl.mode_result().is_none(), "nothing to report while it is on its way");
        wait(&mut ctrl, 3.0);
        assert!(!ctrl.mode_busy);
        let (got, text) = result(&ctrl);
        assert_eq!(got, stage, "{fault:?}: {text}");
        assert!(text.contains(&to), "{text}");
        ctrl.set_write_fault(None);
        wait(&mut ctrl, 100.0);
        let (later, text) = result(&ctrl);
        match stage {
            // The charger did not change, and the failure is still told although the mode was read again
            Refused | Failed => {
                assert_eq!(later, stage);
                assert!(text.contains(&from), "names what is active: {text}");
            }
            TimedOut => assert_eq!((later, text), (Failed, format!("Not applied: {to}. The charger still reports {from}."))),
            _ => unreachable!(),
        }
        assert_eq!(ctrl.displayed_mode_status(UiHealth::Live), format!("{from} (verified)"));
        ctrl.dismiss_mode_result();
        assert!(ctrl.mode_result().is_none());
    }
}

#[test]
fn a_reading_settles_a_mode_change_that_was_not_confirmed() {
    let tmp = TempDir::new().unwrap();
    let mut ctrl = simulated(&tmp);
    ctrl.set_write_fault(Some(WriteFault::NoReadback));
    let (_, to) = change_mode(&mut ctrl);
    let mut seen = Vec::new();
    for _ in 0..90 {
        wait(&mut ctrl, 1.0);
        if let Some(c) = ctrl.mode_result()
            && seen.last() != Some(&(c.stage, c.text.clone()))
        {
            seen.push((c.stage, c.text.clone()));
        }
    }
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert_eq!(seen[0].0, ChangeStage::Unverified);
    assert!(seen[0].1.starts_with(&format!("Not confirmed: {to}. It may have been applied")), "{seen:?}");
    assert_eq!(seen[1], (ChangeStage::Confirmed, format!("The charger now reports {to}.")));
    wait(&mut ctrl, 90.0);
    assert!(ctrl.mode_result().is_none(), "a good result goes away by itself");
}

#[test]
fn a_mode_change_without_any_answer_ends() {
    let tmp = TempDir::new().unwrap();
    let mut ctrl = simulated(&tmp);
    ctrl.set_write_fault(Some(WriteFault::Silent));
    let (from, _) = change_mode(&mut ctrl);
    wait(&mut ctrl, 10.0);
    assert!(ctrl.mode_busy, "there is time for an answer");
    assert!(ctrl.busy_reason().is_some());
    wait(&mut ctrl, 180.0);
    assert!(!ctrl.mode_busy);
    assert!(ctrl.busy_reason().is_none(), "the app can be closed again");
    assert!(ctrl.mode_result().is_some());
    // And nothing was sent again
    ctrl.set_write_fault(None);
    wait(&mut ctrl, 120.0);
    assert_eq!(active(&ctrl), from);
    // The next change works
    let (_, to) = change_mode(&mut ctrl);
    wait(&mut ctrl, 5.0);
    assert_eq!(active(&ctrl), to);
    assert!(ctrl.mode_result().is_none(), "a confirmed change needs no line: the mode itself says it");
}

#[test]
fn a_mode_change_during_a_lost_connection_was_not_sent() {
    let tmp = TempDir::new().unwrap();
    let mut ctrl = simulated(&tmp);
    ctrl.set_write_fault(Some(WriteFault::LinkLost));
    let (from, to) = change_mode(&mut ctrl);
    wait(&mut ctrl, 5.0);
    let (stage, text) = result(&ctrl);
    assert_eq!(stage, ChangeStage::NotSent);
    assert_eq!(text, format!("Not sent: {to}. The connection was interrupted. Try again when it is connected."));
    ctrl.set_write_fault(None);
    wait(&mut ctrl, 120.0);
    assert_eq!(active(&ctrl), from);
}

/// Changing the connection throws the engine away, and with it answers nobody had read.
#[test]
fn changing_the_connection_ends_a_mode_change() {
    let tmp = TempDir::new().unwrap();
    let mut ctrl = AppController::new(paths(&tmp), Some(true));
    ctrl.mode_change_started(2);
    assert!(ctrl.mode_busy);
    let other = if ctrl.is_cloud_mode() { 1 } else { 0 };
    ctrl.select_transport(other);
    assert!(!ctrl.mode_busy, "all four modes would stay locked");
    let (stage, text) = result(&ctrl);
    assert_eq!(stage, ChangeStage::Unverified);
    assert!(text.starts_with("Not confirmed: Priority C1."), "{text}");
}

// ----------------------------------------------------------------------------- settings, recording, start

use x783_app::control::{InstanceLock, LockError};
use x783_app::state::{NoticeKind, NoticeRequest};
use x783_core::config;

fn kind(ctrl: &AppController) -> Option<NoticeKind> {
    ctrl.notice().map(|n| n.kind)
}

/// A folder in the place of the temporary file: every attempt to save fails until it is gone.
fn block_saving(tmp: &TempDir) -> std::path::PathBuf {
    let p = tmp.path().join("settings").join("settings.json.tmp");
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// F1
#[test]
fn settings_that_cannot_be_saved_are_told_and_kept_until_they_can() {
    let tmp = TempDir::new().unwrap();
    let mut ctrl = AppController::new(paths(&tmp), Some(true));
    let blocker = block_saving(&tmp);
    let before = ctrl.settings.close_to_tray;
    ctrl.toggle_pref("close_to_tray");
    assert_eq!(kind(&ctrl), None, "the first failure may be a file that is held for a moment");
    ctrl.save_again();
    let n = ctrl.notice().expect("a notice").clone();
    assert_eq!(n.kind, NoticeKind::NotSaved);
    assert!(n.text.starts_with("Settings could not be saved: Windows did not allow it."), "{}", n.text);
    assert!(!n.text.contains(tmp.path().to_str().unwrap()));
    assert_eq!(ctrl.failure_in_short(), Some("Settings are not being saved"));
    assert_ne!(ctrl.settings.close_to_tray, before, "the change works meanwhile");

    // Dismissed: it stays away while it is the same failure
    ctrl.dismiss_notice();
    ctrl.save_again();
    ctrl.toggle_pref("auto_connect");
    assert_eq!(kind(&ctrl), None);

    std::fs::remove_dir(&blocker).unwrap();
    ctrl.save_again();
    assert_eq!((kind(&ctrl), ctrl.failure_in_short()), (None, None));
    assert_eq!(config::load(&tmp.path().join("settings")).close_to_tray, !before, "nothing was lost");

    // A new failure is told again, and the button of the notice tries again
    block_saving(&tmp);
    ctrl.toggle_pref("close_to_tray");
    ctrl.save_again();
    assert_eq!(kind(&ctrl), Some(NoticeKind::NotSaved));
    std::fs::remove_dir(&blocker).unwrap();
    assert_eq!(ctrl.act_on_notice(0), NoticeRequest::Done);
    assert_eq!(kind(&ctrl), None);
}

/// F12
#[test]
fn damaged_settings_are_told_and_do_not_look_like_a_new_installation() {
    for (content, lost) in [(None, false), (Some("{ damaged"), true), (Some(""), true), (Some("[1]"), true), (Some("{}"), false)] {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("settings");
        std::fs::create_dir_all(&dir).unwrap();
        if let Some(c) = content {
            std::fs::write(dir.join("settings.json"), c).unwrap();
        }
        let mut ctrl = AppController::new(paths(&tmp), Some(true));
        assert_eq!(ctrl.settings_were_lost(), lost, "{content:?}");
        if !lost {
            assert_eq!(kind(&ctrl), None, "{content:?}");
            continue;
        }
        let text = ctrl.notice().unwrap().text.clone();
        assert!(text.contains("A copy was kept") && text.contains("do not reset it"), "{text}");
        assert!(config::unreadable_copy_exists(&dir));
        assert_eq!(ctrl.act_on_notice(0), NoticeRequest::OpenDevices);
        assert_eq!(ctrl.act_on_notice(1), NoticeRequest::OpenFolder(dir.clone()));
        // The factory settings are saved now. The next start must not open setup either
        ctrl.save_settings();
        drop(ctrl);
        assert!(AppController::new(paths(&tmp), Some(true)).settings_were_lost());
    }
}

/// F12: what cannot be read is not overwritten either.
#[cfg(windows)]
#[test]
fn settings_held_by_another_program_are_not_overwritten() {
    use std::os::windows::fs::OpenOptionsExt;
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("settings").join("settings.json");
    AppController::new(paths(&tmp), Some(true)).save_settings();
    let before = std::fs::read(&file).unwrap();
    let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(&file).unwrap();
    let mut ctrl = AppController::new(paths(&tmp), Some(true));
    assert!(ctrl.settings_were_lost());
    assert!(ctrl.notice().unwrap().text.contains("Nothing is saved now"));
    drop(held);
    ctrl.toggle_pref("close_to_tray");
    ctrl.shutdown();
    assert_eq!(std::fs::read(&file).unwrap(), before);
}

/// F2
#[test]
fn a_recording_that_cannot_be_written_is_told_at_the_switch_and_after_three_readings() {
    let tmp = TempDir::new().unwrap();
    let mut ctrl = AppController::new(paths(&tmp), Some(true));
    // A file where the folder should be
    let folder = tmp.path().join("csv");
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::write(&folder, "x").unwrap();
    if ctrl.settings.csv_enabled {
        ctrl.toggle_pref("csv");
    }
    ctrl.toggle_pref("csv");
    assert!(ctrl.settings.csv_enabled, "the switch stays as the user set it");
    assert!(ctrl.csv_note().starts_with("On, but not recording: "), "{}", ctrl.csv_note());
    assert_eq!(kind(&ctrl), None);

    let start = ctrl.now();
    for i in 0..3 {
        assert_eq!(kind(&ctrl), None, "{i} failed readings");
        ctrl.record_reading(reading(start + f64::from(i) * 10.0));
    }
    assert_eq!(kind(&ctrl), Some(NoticeKind::CsvStopped));
    assert!(ctrl.notice().unwrap().text.starts_with("CSV recording stopped at "));
    assert_eq!(ctrl.act_on_notice(0), NoticeRequest::OpenFolder(folder.clone()));

    std::fs::remove_file(&folder).unwrap();
    ctrl.record_reading(reading(start + 30.0));
    let n = ctrl.notice().unwrap();
    assert_eq!((n.kind, n.tone), (NoticeKind::CsvAgain, 0));
    assert!(n.text.contains("are missing"), "{}", n.text);
    assert!(ctrl.csv_note().is_empty());
    // One hiccup is no notice
    ctrl.dismiss_notice();
    assert_eq!(kind(&ctrl), None);
    ctrl.record_reading(reading(start + 40.0));
    assert_eq!(kind(&ctrl), None);
    ctrl.toggle_pref("csv");
}

fn reading(at: f64) -> x783_protocol::PortSnapshot {
    let frame = x783_protocol::build_frame(x783_protocol::SOF_QUERY, 0x06, &[0u8; 63]).unwrap();
    x783_protocol::parse_port_frame(&x783_protocol::parse_frame(&frame).unwrap(), at).unwrap()
}

/// F4: a folder that cannot be written is not another running copy.
#[test]
fn a_lock_that_cannot_be_created_is_not_a_running_copy() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("lock");
    let first = InstanceLock::acquire(&[&dir]).unwrap_or_else(|_| panic!("free"));
    drop(first);
    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::write(&dir, "a file").unwrap();
    let Err(LockError::Unusable(e)) = InstanceLock::acquire(&[&dir]) else { panic!("told as a running copy") };
    let text = x783_app::startup::message(&x783_app::startup::cannot_lock(&e));
    assert!(text.contains("cannot be written") && !text.contains(tmp.path().to_str().unwrap()), "{text}");
    let unknown = std::io::Error::other("tokio: C:\\private");
    let text = x783_app::startup::message(&unknown);
    assert!(text.starts_with("The reason is not known") && !text.contains("private"), "{text}");
}

/// F4: a report is told once.
#[test]
fn the_report_of_a_failed_run_is_told_once() {
    let tmp = TempDir::new().unwrap();
    assert!(!x783_app::startup::take_report(tmp.path()));
    std::fs::write(tmp.path().join("last-failure.txt"), "x").unwrap();
    assert!(x783_app::startup::take_report(tmp.path()));
    assert!(!x783_app::startup::take_report(tmp.path()));
}

/// F14
#[test]
fn a_refused_change_of_the_connection_says_why() {
    let tmp = TempDir::new().unwrap();
    let mut ctrl = AppController::new(paths(&tmp), Some(true));
    ctrl.select_transport(0);
    ctrl.unreleased_ble_reason = "The Bluetooth connection did not stop in time.".into();
    ctrl.select_transport(1);
    assert!(ctrl.is_cloud_mode());
    assert_eq!(kind(&ctrl), Some(NoticeKind::Connection));
    assert!(ctrl.notice().unwrap().text.contains("Close the app and start it again"));
    ctrl.unreleased_ble_reason.clear();
    ctrl.select_transport(1);
    assert_eq!((ctrl.is_cloud_mode(), kind(&ctrl)), (false, None));
}

/// F8: every kind of error is a sentence with a next step, without words of the program.
#[test]
fn errors_of_the_cloud_are_sentences() {
    use x783_cloud::CloudError as E;
    let s = |t: &str| t.to_string();
    let all = [
        E::Auth(s("invalid email or password")),
        E::Auth(s("sign-in refused (code 7)")),
        E::SessionExpired { code: 401, detail: s("secret") },
        E::SignInRequired { reason: s("x"), detail: s("secret") },
        E::RateLimited { code: 429 },
        E::Service { status: 503, code: 9, detail: s("secret") },
        E::Network { kind: s("ConnectError") },
        E::Network { kind: s("Timeout") },
        E::Offline,
        E::Cancelled,
        E::Identity(s("secret")),
        E::Permission(s("secret")),
        E::Busy(s("secret")),
        E::Image(s("too large")),
        E::Protocol { code: 0, detail: s("secret") },
        E::Protocol { code: 5021, detail: s("secret") },
    ];
    for e in all {
        let text = e.explain();
        assert!(text.chars().next().unwrap().is_uppercase() && text.ends_with('.') && text.contains(". "), "{text}");
        let low = text.to_lowercase();
        for word in ["preflight", "protocol", "gateway", "unbind", "secret", "connecterror", "session", "http", "failed:", "see log"] {
            assert!(!low.contains(word), "{word}: {text}");
        }
        assert!(!e.technical().contains("secret"), "{}", e.technical());
    }
}

// ------------------------------------------------------------------------------------------- on the screen

mod drawn {
    use super::*;
    use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
    use slint::platform::{self, WindowAdapter};
    use slint::{ComponentHandle, PhysicalSize, Rgb8Pixel};
    use std::rc::Rc;
    use x783_app::{FullDashboardWindow, QuickFlyoutWindow};

    struct Headless(Rc<MinimalSoftwareWindow>);
    impl platform::Platform for Headless {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
            Ok(self.0.clone())
        }
    }

    /// Draw the window; with `X783_SHOTS` set to a folder, keep the picture there.
    fn draw(sw: &MinimalSoftwareWindow, (w, h): (u32, u32), name: &str) -> Vec<Rgb8Pixel> {
        sw.set_size(PhysicalSize::new(w, h));
        let mut px = vec![Rgb8Pixel::new(0, 0, 0); (w * h) as usize];
        for _ in 0..3 {
            platform::update_timers_and_animations();
            sw.request_redraw();
            sw.draw_if_needed(|r| {
                r.render(&mut px, w as usize);
            });
        }
        if let Some(dir) = std::env::var_os("X783_SHOTS") {
            let raw = px.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
            image::RgbImage::from_raw(w, h, raw).unwrap().save(std::path::Path::new(&dir).join(format!("{name}.png"))).unwrap();
        }
        px
    }

    fn failing(tmp: &TempDir, fault: WriteFault) -> AppController {
        let mut ctrl = simulated(tmp);
        ctrl.set_write_fault(Some(fault));
        change_mode(&mut ctrl);
        wait(&mut ctrl, 3.0);
        ctrl
    }

    #[test]
    fn the_dashboard_shows_what_failed_and_nothing_when_all_is_well() {
        let sw = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        platform::set_platform(Box::new(Headless(sw.clone()))).unwrap();
        let tmp = TempDir::new().unwrap();
        let mut ctrl = failing(&tmp, WriteFault::Refused);
        let win = FullDashboardWindow::new().unwrap();
        win.show().unwrap();
        for (dark, size) in [(true, (1060, 700)), (false, (1600, 900))] {
            if ctrl.dark != dark {
                ctrl.toggle_dark();
            }
            ctrl.raise_notice(
                NoticeKind::NotSaved,
                "Settings could not be saved: the disk is full. Changes are lost when the app is closed.".into(),
                None,
            );
            ctrl.sync_dashboard(&win);
            assert!(win.get_mode_result_text().starts_with("Refused by the charger"));
            assert_eq!((win.get_mode_result_tone(), win.get_notice_action().as_str()), (2, "Try again"));
            let with = draw(&sw, size, &format!("dashboard-{dark}"));
            ctrl.dismiss_notice();
            ctrl.sync_dashboard(&win);
            assert!(win.get_notice_text().is_empty());
            assert!(draw(&sw, size, "dashboard-one") != with);
        }
        ctrl.dismiss_mode_result();
        ctrl.sync_dashboard(&win);
        assert!(win.get_mode_result_text().is_empty() && win.get_notice_text().is_empty());
        draw(&sw, (1060, 700), "dashboard-none");
    }

    #[test]
    fn the_flyout_shows_it_below_the_modes_and_everything_still_fits() {
        let sw = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        platform::set_platform(Box::new(Headless(sw.clone()))).unwrap();
        let tmp = TempDir::new().unwrap();
        let mut ctrl = failing(&tmp, WriteFault::Lost);
        let win = QuickFlyoutWindow::new().unwrap();
        win.show().unwrap();
        for dark in [true, false] {
            if ctrl.dark != dark {
                ctrl.toggle_dark();
            }
            ctrl.sync_flyout(&win);
            assert_eq!(win.get_mode_result_tone(), 1, "open, not failed");
            draw(&sw, (420, 608), &format!("flyout-{dark}"));
        }
        ctrl.raise_notice(NoticeKind::CsvStopped, "CSV recording stopped at 14:05: the drive is not connected. It goes on by itself when that is over.".into(), None);
        ctrl.sync_flyout(&win);
        assert_eq!(win.get_notice_action(), "Open folder");
        draw(&sw, (420, 608), "flyout-both");
    }

    #[test]
    fn lost_settings_and_the_recording_on_their_pages() {
        let sw = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        platform::set_platform(Box::new(Headless(sw.clone()))).unwrap();
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("settings")).unwrap();
        std::fs::write(tmp.path().join("settings").join("settings.json"), "damaged").unwrap();
        std::fs::write(tmp.path().join("csv"), "a file").unwrap();
        let mut ctrl = AppController::new(paths(&tmp), Some(true));
        let win = FullDashboardWindow::new().unwrap();
        win.show().unwrap();
        ctrl.sync_dashboard(&win);
        assert_eq!(win.get_notice_second(), "Open folder");
        draw(&sw, (1060, 700), "lost-settings");
        win.set_active_tab(4);
        ctrl.toggle_pref("csv");
        ctrl.sync_dashboard(&win);
        assert!(!win.get_csv_note().is_empty());
        draw(&sw, (1060, 700), "csv-switch");
    }
}

/// C10: right after a change of the connection the last reading still comes from the old one.
#[test]
fn a_new_connection_is_not_called_healthy_before_its_first_reading() {
    let tmp = TempDir::new().unwrap();
    let mut ctrl = simulated(&tmp);
    assert_eq!(ctrl.ui_health(), UiHealth::Live);
    // The real engines report the connection some seconds before the first reading; the simulated ones do both at once
    let other = if ctrl.is_cloud_mode() { TransportKind::Bluetooth } else { TransportKind::Cloud };
    let now = ctrl.now();
    ctrl.telemetry.connection.request(other, now);
    assert_eq!(ctrl.telemetry.conn_state, ConnState::Connected);
    assert_eq!(ctrl.ui_health(), UiHealth::Connecting, "the fresh reading is one of the old connection");
    ctrl.telemetry.connection.on_reading(other, now + 2.0);
    assert_eq!(ctrl.ui_health(), UiHealth::Live);
}

/// C8: two pictures that every upload leaves alone are not announced as being replaced.
#[test]
fn only_the_own_picture_is_announced_as_being_replaced() {
    let tmp = TempDir::new().unwrap();
    let mut ctrl = simulated(&tmp);
    let mut st = ctrl.telemetry.last_state.clone().unwrap();
    let ss = st.screensaver.as_mut().unwrap();
    ss.stored = ["1BED23", "B16A55", "49B661", "C41073", "1D451E", "31F207", "FCA4BD"].map(String::from).to_vec();
    ss.wallpaper = "1BED23".into();
    ctrl.telemetry.last_state = Some(st);
    ctrl.open_wallpaper_upload();
    ctrl.load_wallpaper_image_from_rgb("new".into(), image::RgbImage::from_pixel(560, 170, image::Rgb([9, 90, 200])));
    ctrl.start_wallpaper_upload();
    let q = ctrl.wp_replace.clone().expect("a question");
    assert_eq!((q.ids, q.active), (vec!["1BED23".to_string()], Some(true)));
}

/// C3: after a wrong Wi-Fi password UGREEN keeps an entry without a Cloud identifier. It blocks the next registration,
/// so the owner has to see it and be able to remove it here.
#[test]
fn an_unfinished_registration_is_listed_for_removal_but_not_for_monitoring() {
    let whole = serde_json::json!({"productSerialNo": "030002", "deviceMac": "AA:BB:CC:DD:EE:01", "deviceName": "Desk",
        "deviceUniqueCode": "SN-WHOLE", "iotId": "iot-1", "onlineStatus": 1});
    let half = serde_json::json!({"productSerialNo": "030002", "deviceMac": "AA:BB:CC:DD:EE:02", "deviceName": "Half",
        "deviceUniqueCode": "SN-HALF", "bindTime": 1});
    let other = serde_json::json!({"productSerialNo": "030007", "deviceUniqueCode": "SN-OTHER"});
    let raw = [whole, half, other];
    assert_eq!(x783_cloud::account_chargers(&raw).len(), 1, "monitoring sees the finished one only");
    let listed = x783_cloud::listed_chargers(&raw);
    assert_eq!(listed.iter().map(|c| (c.device_code.as_str(), c.is_finished())).collect::<Vec<_>>(), [("SN-WHOLE", true), ("SN-HALF", false)]);

    let tmp = TempDir::new().unwrap();
    let mut ctrl = AppController::new(paths(&tmp), Some(true));
    ctrl.settings.active_data.address = "AA:BB:CC:DD:EE:02".into();
    let rows = ctrl.map_account_devices(&listed);
    assert_eq!((rows[0].unfinished, rows[1].unfinished), (false, true));
    assert!(rows[1].online_text.contains("Setup not finished") && !rows[1].is_online && !rows[1].is_configured);
    assert_eq!(rows[1].serial, "SN-HALF", "which the removal needs");
}
