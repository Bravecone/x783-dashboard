//! Changes made by hand: what is refused, what the owner is told about each outcome, and that nothing which was
//! refused, lost or given up reaches the charger later. Driven through the real controller and the simulator.
#![cfg(simulator)]

use tempfile::TempDir;
use x783_app::buildinfo::{BuildKind, RuntimePaths};
use x783_app::sim::{Scenario, WriteFault};
use x783_app::state::{AppController, WallpaperUploadState};
use x783_core::app_core::ChangeStage;
use x783_core::night;
use x783_core::transport::ConnState;

fn controller(tmp: &TempDir, scenario: Scenario) -> AppController {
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
    ctrl.start_simulation(scenario, 1.0).unwrap();
    wait(&mut ctrl, 10.0);
    assert_eq!(ctrl.telemetry.conn_state, ConnState::Connected);
    ctrl
}

fn wait(ctrl: &mut AppController, seconds: f64) {
    let t = ctrl.now();
    ctrl.advance_simulation_to(t + seconds);
}

/// Stage and text of the message on the page.
fn message(ctrl: &AppController) -> (ChangeStage, String) {
    let c = ctrl.display.last_change(ctrl.now()).expect("a message");
    (c.stage, c.text.clone())
}

fn reported(ctrl: &AppController) -> (u8, u8, bool) {
    let st = ctrl.telemetry.last_state.as_ref().unwrap();
    (st.brightness.unwrap(), st.sleep_time.unwrap(), st.screensaver.as_ref().unwrap().enabled)
}

#[test]
fn a_confirmed_change_is_reported_as_sending_and_then_confirmed() {
    let tmp = TempDir::new().unwrap();
    let mut ctrl = controller(&tmp, Scenario::MultiPort);
    ctrl.set_brightness(40);
    assert_eq!(message(&ctrl).0, ChangeStage::Sending);
    assert_eq!(ctrl.brightness_pct, 40, "shown as requested while it is on its way");
    wait(&mut ctrl, 5.0);
    assert_eq!(message(&ctrl), (ChangeStage::Confirmed, "Charger confirmed: brightness 40%.".into()));
    assert_eq!(reported(&ctrl).0, 40);
    // The message goes away by itself
    wait(&mut ctrl, 90.0);
    assert!(ctrl.display.last_change(ctrl.now()).is_none());

    ctrl.sync_clock_now();
    assert_eq!(message(&ctrl).0, ChangeStage::Sending);
    wait(&mut ctrl, 5.0);
    assert_eq!(message(&ctrl).0, ChangeStage::Confirmed);
}

#[test]
fn every_failure_has_its_own_message_and_the_controls_return_to_the_charger() {
    use ChangeStage::{Failed, Refused, TimedOut, Unverified};
    let cases = [
        (WriteFault::Refused, Refused, "Refused by the charger"),
        (WriteFault::NotTaken, Failed, "Not applied"),
        (WriteFault::Lost, TimedOut, "No answer from the charger"),
        (WriteFault::NoReadback, Unverified, "Unable to verify"),
    ];
    for (fault, stage, words) in cases {
        for what in ["brightness", "timeout", "clock on or off", "clock"] {
            let tmp = TempDir::new().unwrap();
            let mut ctrl = controller(&tmp, Scenario::MultiPort);
            let before = reported(&ctrl);
            ctrl.set_write_fault(Some(fault));
            match what {
                "brightness" => ctrl.set_brightness(40),
                "timeout" => ctrl.set_sleep_timer(30),
                "clock on or off" => ctrl.toggle_pref("clock_enabled"),
                _ => ctrl.sync_clock_now(),
            }
            wait(&mut ctrl, 4.0);
            let (got, text) = message(&ctrl);
            if what == "clock" {
                // The clock has no read-back: a mismatch cannot be told, and the engine's own words are shown
                assert_eq!(got, if matches!(stage, Refused | Failed) { Failed } else { Unverified }, "{text}");
                continue;
            }
            assert_eq!(got, stage, "{fault:?} {what}: {text}");
            assert!(text.starts_with(words), "{fault:?} {what}: {text}");

            // The next reading decides what the page shows, whatever happened
            ctrl.set_write_fault(None);
            let mut last = got;
            for _ in 0..18 {
                wait(&mut ctrl, 5.0);
                last = ctrl.display.last_change(ctrl.now()).map_or(last, |c| c.stage);
            }
            let carried_out = fault == WriteFault::NoReadback;
            assert_eq!(reported(&ctrl) != before, carried_out, "{fault:?} {what}: sent again, or lost");
            let shown = (ctrl.brightness_pct, ctrl.sleep_timer_min, ctrl.clock_enabled);
            assert_eq!(shown, reported(&ctrl), "{fault:?} {what}");
            if stage == TimedOut {
                assert_eq!(last, Failed, "{what}: a later reading settles it");
            } else if stage == Unverified {
                assert_eq!(last, ChangeStage::Confirmed, "{what}: a later reading settles it");
            }
        }
    }
}

#[test]
fn a_connection_that_never_answers_ends_in_a_time_limit() {
    for (change, back) in [("brightness", (80u8, 5u8, true)), ("timeout", (80, 5, true))] {
        let tmp = TempDir::new().unwrap();
        let mut ctrl = controller(&tmp, Scenario::MultiPort);
        assert_eq!(reported(&ctrl), back);
        ctrl.set_write_fault(Some(WriteFault::Silent));
        if change == "brightness" { ctrl.set_brightness(20) } else { ctrl.set_sleep_timer(1) }
        wait(&mut ctrl, 10.0);
        assert_eq!(message(&ctrl).0, ChangeStage::Sending);
        let mut seen = Vec::new();
        for _ in 0..40 {
            wait(&mut ctrl, 5.0);
            seen.push(message(&ctrl).0);
        }
        assert!(seen.contains(&ChangeStage::TimedOut) || seen.contains(&ChangeStage::Failed), "{change}: {seen:?}");
        assert_ne!(seen.last(), Some(&ChangeStage::Sending), "{change}");
        ctrl.set_write_fault(None);
        wait(&mut ctrl, 120.0);
        assert_eq!(reported(&ctrl), back, "{change} is not sent again");
        assert_eq!(ctrl.brightness_pct, 80);
    }
}

#[test]
fn nothing_requested_before_or_during_a_connection_loss_is_sent_after_it() {
    let tmp = TempDir::new().unwrap();
    let mut ctrl = controller(&tmp, Scenario::MultiPort);
    let before = reported(&ctrl);
    // On its way when the link goes
    ctrl.set_write_fault(Some(WriteFault::LinkLost));
    ctrl.set_brightness(40);
    wait(&mut ctrl, 5.0);
    ctrl.set_write_fault(None);
    assert_ne!(ctrl.telemetry.conn_state, ConnState::Connected);
    let (stage, text) = message(&ctrl);
    assert!(matches!(stage, ChangeStage::NotSent | ChangeStage::Unverified), "{text}");
    assert!(ctrl.display.brightness.pending_manual().is_none());

    // Asked for without a connection: refused with the reason, and the page keeps the last known values
    assert!(ctrl.controls_blocked().is_some());
    let requests: [fn(&mut AppController); 7] = [
        |c| c.set_brightness(20),
        |c| c.set_sleep_timer(1),
        |c| c.toggle_pref("clock_enabled"),
        |c| c.toggle_pref("clock_24h"),
        |c| c.set_clock_style(1),
        |c| c.select_wallpaper("1D451E"),
        AppController::sync_clock_now,
    ];
    for request in requests {
        request(&mut ctrl);
        let (stage, text) = message(&ctrl);
        assert_eq!(stage, ChangeStage::NotSent, "{text}");
        assert!(text.starts_with("Not sent: ") && text.contains("connect"), "{text}");
    }
    assert_eq!((ctrl.brightness_pct, ctrl.sleep_timer_min, ctrl.clock_enabled), before);
    // The schedule is a setting of this PC and can be changed at any time
    ctrl.set_night_mode(night::MODE_CLOCK);
    assert_eq!(ctrl.settings.active_data.night_mode, night::MODE_CLOCK);
    ctrl.set_night_mode(night::MODE_OFF);

    wait(&mut ctrl, 120.0);
    assert_eq!(ctrl.telemetry.conn_state, ConnState::Connected);
    assert!(ctrl.controls_blocked().is_none());
    assert_eq!(reported(&ctrl), before, "nothing was sent after reconnecting");
    assert_eq!(ctrl.active_wallpaper_id, "FCA4BD");
}

#[test]
fn a_refused_change_does_not_alter_what_the_morning_restores() {
    let tmp = TempDir::new().unwrap();
    let mut ctrl = controller(&tmp, Scenario::Overnight);
    let own = reported(&ctrl);
    wait(&mut ctrl, 600.0);
    let backup = ctrl.display.night.backup.clone().expect("the settings for the morning");
    assert_eq!(backup.timer, own.1);
    ctrl.set_write_fault(Some(WriteFault::Refused));
    ctrl.set_sleep_timer(30);
    assert!(ctrl.display.night.hold_until.is_some());
    wait(&mut ctrl, 10.0);
    assert_eq!(message(&ctrl).0, ChangeStage::Refused);
    assert_eq!(ctrl.display.night.backup.as_ref().map(|b| b.timer), Some(own.1), "the refused 30 min is not restored");
    assert!(ctrl.display.night.hold_until.is_none(), "and does not hold tonight's schedule");
}

#[test]
fn a_replacement_is_asked_for_and_active_means_confirmed() {
    let tmp = TempDir::new().unwrap();
    let mut ctrl = controller(&tmp, Scenario::MultiPort);
    ctrl.wp_panel_open = true;
    let picture = |c: u8| image::RgbImage::from_fn(560, 170, |x, _| image::Rgb([c, (x / 3) as u8, 90]));

    // No custom wallpaper on the charger: nothing to ask
    ctrl.load_wallpaper_image_from_rgb("one.png".into(), picture(10));
    ctrl.start_wallpaper_upload();
    assert!(ctrl.wp_replace.is_none());
    assert_eq!(ctrl.wp_upload_state, WallpaperUploadState::Uploaded);
    wait(&mut ctrl, 2.0);
    assert_eq!(ctrl.wp_upload_state, WallpaperUploadState::Stored);
    let first = ctrl.wp_last_uploaded_id.clone();

    // Refused activation: never called active
    ctrl.set_write_fault(Some(WriteFault::Refused));
    ctrl.apply_uploaded_wallpaper();
    assert_eq!(ctrl.wp_upload_state, WallpaperUploadState::Requested);
    wait(&mut ctrl, 5.0);
    assert_eq!(ctrl.wp_upload_state, WallpaperUploadState::Stored);
    assert!(ctrl.wp_error_text.starts_with("Refused by the charger: wallpaper"), "{}", ctrl.wp_error_text);
    assert_eq!(ctrl.active_wallpaper_id, "FCA4BD");
    ctrl.set_write_fault(None);
    ctrl.apply_uploaded_wallpaper();
    assert_eq!(ctrl.wp_upload_state, WallpaperUploadState::Requested);
    wait(&mut ctrl, 10.0);
    assert_eq!(ctrl.wp_upload_state, WallpaperUploadState::Applied);

    // A second picture replaces the first: asked, and nothing happens before the answer
    ctrl.load_wallpaper_image_from_rgb("two.png".into(), picture(200));
    ctrl.start_wallpaper_upload();
    let q = ctrl.wp_replace.clone().expect("a question");
    assert_eq!((q.ids.as_slice(), q.active), ([first.clone()].as_slice(), Some(true)));
    wait(&mut ctrl, 5.0);
    assert_eq!(ctrl.wp_upload_state, WallpaperUploadState::Ready);
    assert!(ctrl.stored_wallpapers.contains(&first));
    ctrl.cancel_wallpaper_replace();
    assert!(ctrl.wp_replace.is_none());
    ctrl.confirm_wallpaper_replace();
    assert_eq!(ctrl.wp_upload_state, WallpaperUploadState::Ready, "no answer without a question");

    // Another picture takes the question away
    ctrl.start_wallpaper_upload();
    ctrl.set_wallpaper_zoom(150);
    assert!(ctrl.wp_replace.is_none());

    ctrl.start_wallpaper_upload();
    ctrl.confirm_wallpaper_replace();
    wait(&mut ctrl, 5.0);
    let second = ctrl.wp_last_uploaded_id.clone();
    assert_ne!(first, second);
    assert!(ctrl.stored_wallpapers.contains(&second) && !ctrl.stored_wallpapers.contains(&first));
    // The first one was in use, so the charger shows the second at once, and says so
    assert_eq!(ctrl.wp_upload_state, WallpaperUploadState::Applied);
}

#[test]
fn an_upload_without_a_known_list_is_asked_for_and_without_a_connection_refused() {
    let tmp = TempDir::new().unwrap();
    let mut ctrl = controller(&tmp, Scenario::MultiPort);
    ctrl.wp_panel_open = true;
    ctrl.load_wallpaper_image_from_rgb("one.png".into(), image::RgbImage::new(560, 170));
    ctrl.telemetry.last_state.as_mut().unwrap().screensaver.as_mut().unwrap().stored.clear();
    ctrl.start_wallpaper_upload();
    let q = ctrl.wp_replace.clone().expect("a question");
    assert!(q.ids.is_empty() && q.active.is_none());
    ctrl.cancel_wallpaper_replace();

    ctrl.set_write_fault(Some(WriteFault::LinkLost));
    ctrl.set_brightness(40);
    wait(&mut ctrl, 5.0);
    ctrl.start_wallpaper_upload();
    assert!(ctrl.wp_replace.is_none());
    assert_eq!(ctrl.wp_upload_state, WallpaperUploadState::Ready);
    assert!(ctrl.wp_error_text.starts_with("Not uploaded: "), "{}", ctrl.wp_error_text);
}
