//! Regression tests for the night display and telemetry-honesty fixes: they drive the real
//! `AppController` with engine events. `DisplayCoordinator` was always correct in isolation; the
//! defect was that the application never told it about the connection.

use tempfile::TempDir;
use tokio::sync::mpsc;
use x783_app::buildinfo::{BuildKind, RuntimePaths};
use x783_app::graphics::UiHealth;
use x783_app::state::{AppController, now_epoch_s};
use x783_cloud::{CloudEvent, WriteOutcomeStage};
use x783_core::config::{self, Settings};
use x783_core::night;
use x783_core::timezone::AppZone;
use x783_core::transport::ConnState;
use x783_protocol::{SOF_QUERY, StateSnapshot, build_frame, parse_frame, parse_port_frame, parse_state_frame};

const ADDR: &str = "C0:FF:EE:12:34:56";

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

fn hhmm(minute: i32) -> String {
    let m = minute.rem_euclid(1440);
    format!("{:02}:{:02}", m / 60, m % 60)
}

/// A controller in Cloud mode whose Screen off window contains the present moment.
fn controller(tmp: &TempDir, edit: impl FnOnce(&mut Settings)) -> (AppController, mpsc::UnboundedSender<CloudEvent>) {
    let p = paths(tmp);
    std::fs::create_dir_all(&p.settings_dir).unwrap();
    let mut s = Settings::default();
    let prof = s.new_profile(ADDR, "Desk", None);
    s.add_profile(prof, true);
    s.transport = "cloud".into();
    let local = AppZone::resolve("").local(now_epoch_s());
    let minute = i32::from(local.hour()) * 60 + i32::from(local.minute());
    s.active_data.night_mode = night::MODE_DARK.into();
    s.active_data.night_start = hhmm(minute - 60);
    s.active_data.night_end = hhmm(minute + 60);
    s.active_data.brightness_schedule_enabled = false;
    edit(&mut s);
    s.store_active();
    config::save(&s, &p.settings_dir).unwrap();
    let mut ctrl = AppController::new(p, Some(true));
    let (tx, rx) = mpsc::unbounded_channel();
    ctrl.cloud_rx = Some(rx);
    (ctrl, tx)
}

fn state(ts: f64, brightness: u8, timer: u8, clock_on: bool) -> StateSnapshot {
    let mut data = vec![0u8; 86];
    data[1] = 0x3A;
    data[2] = brightness;
    data[3] = timer;
    data[40] = u8::from(clock_on);
    data[41] = 1;
    data[43..49].copy_from_slice(b"FCA4BD");
    data[49] = 1;
    data[50..56].copy_from_slice(b"FCA4BD");
    let raw = build_frame(SOF_QUERY, 0x01, &data).unwrap();
    parse_state_frame(&parse_frame(&raw).unwrap(), ts).unwrap()
}

fn ports(ts: f64, watts_x10: u16) -> CloudEvent {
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

fn connected() -> CloudEvent {
    CloudEvent::StateChanged { state: ConnState::Connected, detail: "test".into() }
}

fn confirmed(kind: &str) -> CloudEvent {
    CloudEvent::WriteOutcome {
        kind: kind.into(),
        stage: WriteOutcomeStage::Confirmed,
        detail: "confirmed by read-back".into(),
    }
}

#[test]
fn connection_event_reaches_the_schedules_and_screen_off_is_written() {
    let tmp = TempDir::new().unwrap();
    let (mut ctrl, tx) = controller(&tmp, |_| {});
    assert!(!ctrl.display.night.connected && !ctrl.display.brightness.connected);

    tx.send(connected()).unwrap();
    tx.send(CloudEvent::DeviceState(state(now_epoch_s(), 40, 5, true))).unwrap();
    ctrl.tick();

    assert!(ctrl.display.night.connected && ctrl.display.brightness.connected);
    assert_eq!(ctrl.display.night.in_flight.as_ref().unwrap().0, night::NightWrite::Timer(1));
    // The daytime state is on disk before the first write can take effect.
    let saved = config::load(&ctrl.paths.settings_dir);
    assert!(saved.active_data.night_backup.is_some());

    // Losing the link clears the in-flight write; nothing is replayed while disconnected.
    tx.send(CloudEvent::StateChanged { state: ConnState::Reconnecting, detail: "lost".into() }).unwrap();
    ctrl.tick();
    assert!(!ctrl.display.night.connected && ctrl.display.night.in_flight.is_none());
}

#[test]
fn stay_dark_suspends_readings_and_explains_when_they_resume() {
    let tmp = TempDir::new().unwrap();
    let (mut ctrl, tx) = controller(&tmp, |_| {});
    tx.send(connected()).unwrap();
    tx.send(CloudEvent::DeviceState(state(now_epoch_s(), 40, 1, false))).unwrap();
    ctrl.tick();

    assert!(ctrl.readings_suspended());
    assert_eq!(ctrl.ui_health(), UiHealth::Paused);
    assert!(ctrl.monitoring.suspended);
    assert!(ctrl.monitoring.resume_at.unwrap() > now_epoch_s());
    assert!(ctrl.monitoring.reason.contains(&ctrl.settings.active_data.night_end));
    assert!(ctrl.evidence.physical.contains("not observed"));
    assert_eq!(ctrl.telemetry.connection.suspensions().count(), 1);

    // An outage during the night is an outage, not a planned pause.
    tx.send(CloudEvent::StateChanged { state: ConnState::Reconnecting, detail: "lost".into() }).unwrap();
    ctrl.tick();
    assert_ne!(ctrl.ui_health(), UiHealth::Paused);
}

/// Port of Python `test_windows_sleep_resume_keeps_the_pause`.
#[test]
fn windows_sleep_and_resume_keep_the_pause() {
    let tmp = TempDir::new().unwrap();
    let (mut ctrl, tx) = controller(&tmp, |_| {});
    tx.send(connected()).unwrap();
    tx.send(CloudEvent::DeviceState(state(now_epoch_s(), 40, 1, false))).unwrap();
    ctrl.tick();
    assert!(ctrl.readings_suspended());
    ctrl.on_system_resume("test");
    // The read-back is forgotten, the last known configuration is not: no poll-and-pause cycle.
    assert!(ctrl.display.night.device_at.is_none());
    ctrl.tick();
    assert!(ctrl.readings_suspended());
    assert!(ctrl.display.night.in_flight.is_none(), "nothing is sent on resume");
    assert_eq!(ctrl.telemetry.connection.suspensions().count(), 1);
}

#[test]
fn a_night_that_ended_while_the_app_was_closed_is_restored_on_the_next_start() {
    let tmp = TempDir::new().unwrap();
    let daytime = night::DisplayState::from_snapshot(&state(0.0, 40, 5, true)).unwrap();
    let (mut ctrl, tx) = controller(&tmp, |s| {
        let local = AppZone::resolve("").local(now_epoch_s());
        let minute = i32::from(local.hour()) * 60 + i32::from(local.minute());
        s.active_data.night_start = hhmm(minute - 60);
        s.active_data.night_end = hhmm(minute - 10);
        s.active_data.night_backup = Some(daytime.to_json_map());
    });
    tx.send(connected()).unwrap();
    tx.send(CloudEvent::DeviceState(state(now_epoch_s(), 40, 1, false))).unwrap();
    ctrl.tick();
    assert!(!ctrl.readings_suspended());
    assert!(ctrl.display.night.in_flight.is_some(), "the daytime display is written back once");

    tx.send(CloudEvent::DeviceState(state(now_epoch_s(), 40, 5, true))).unwrap();
    ctrl.tick();
    assert!(ctrl.display.night.backup.is_none(), "cleared only after the read-back matches");
}

/// The engine is new after a simulation, so it must be told about the pause again.
#[cfg(simulator)]
#[test]
fn stopping_the_simulator_at_night_suspends_readings_again() {
    let tmp = TempDir::new().unwrap();
    let (mut ctrl, tx) = controller(&tmp, |_| {});
    tx.send(connected()).unwrap();
    tx.send(CloudEvent::DeviceState(state(now_epoch_s(), 40, 1, false))).unwrap();
    ctrl.tick();
    assert!(ctrl.readings_suspended());

    ctrl.start_simulation(x783_app::sim::Scenario::MultiPort, 60.0).unwrap();
    ctrl.stop_simulation();
    assert!(!ctrl.readings_suspended(), "unknown until the charger has been read once");

    let (tx, rx) = mpsc::unbounded_channel();
    ctrl.cloud_rx = Some(rx);
    tx.send(connected()).unwrap();
    tx.send(CloudEvent::DeviceState(state(now_epoch_s(), 40, 1, false))).unwrap();
    ctrl.tick();
    assert!(ctrl.readings_suspended());
    assert!(ctrl.display.night.in_flight.is_none());
}

#[test]
fn periodic_sampling_marks_gaps_as_planned_and_is_not_reported_as_delayed() {
    let tmp = TempDir::new().unwrap();
    let (mut ctrl, tx) = controller(&tmp, |s| s.active_data.night_ble_policy = night::BLE_SAMPLE.into());
    let now = now_epoch_s();
    tx.send(connected()).unwrap();
    tx.send(CloudEvent::DeviceState(state(now, 40, 1, false))).unwrap();
    tx.send(ports(now - 700.0, 400)).unwrap();
    ctrl.tick();
    assert_eq!(ctrl.display.quiet_mode.as_deref(), Some(night::BLE_SAMPLE));
    // 700 s later the next sample arrives: same session, nothing integrated across the pause.
    tx.send(ports(now, 400)).unwrap();
    ctrl.tick();
    let s = ctrl.telemetry.port_states.get(0).unwrap().session.clone().unwrap();
    assert_eq!(s.start, now - 700.0);
    assert_eq!(s.energy_wh, 0.0);
    assert!(s.incomplete());
    assert_eq!(ctrl.ui_health(), UiHealth::Paused);
}

#[test]
fn continuous_policy_never_suspends_and_survives_a_restart() {
    let tmp = TempDir::new().unwrap();
    let (mut ctrl, tx) = controller(&tmp, |s| s.active_data.night_ble_policy = night::BLE_CONTINUOUS.into());
    assert_eq!(ctrl.settings.active_data.night_ble_policy, night::BLE_CONTINUOUS);
    tx.send(connected()).unwrap();
    tx.send(CloudEvent::DeviceState(state(now_epoch_s(), 40, 1, false))).unwrap();
    ctrl.tick();
    assert!(!ctrl.readings_suspended());
    assert!(!ctrl.monitoring.suspended);
    assert!(ctrl.monitoring.reason.contains("may stay lit"));
    // Switching policy takes effect at once.
    ctrl.set_night_policy(night::BLE_STAY_DARK);
    assert!(ctrl.readings_suspended());
}

#[test]
fn manual_change_holds_the_night_schedule_until_resumed() {
    let tmp = TempDir::new().unwrap();
    let (mut ctrl, tx) = controller(&tmp, |_| {});
    tx.send(connected()).unwrap();
    tx.send(CloudEvent::DeviceState(state(now_epoch_s(), 40, 1, false))).unwrap();
    ctrl.tick();
    ctrl.set_sleep_timer(5);
    assert!(ctrl.display.night.hold_until.is_some());
    tx.send(CloudEvent::DeviceState(state(now_epoch_s(), 40, 5, false))).unwrap();
    tx.send(confirmed("timer")).unwrap();
    ctrl.tick();
    assert!(!ctrl.readings_suspended(), "a 5 min timeout is not Screen off");
    assert!(ctrl.monitoring.reason.contains("on hold"));

    ctrl.resume_night_schedule();
    assert!(ctrl.display.night.hold_until.is_none());
    assert!(matches!(ctrl.display.night.in_flight, Some((night::NightWrite::Timer(1), _))));
}

#[test]
fn manual_brightness_is_sent_once_and_not_mistaken_for_an_external_change() {
    let tmp = TempDir::new().unwrap();
    let (mut ctrl, tx) = controller(&tmp, |s| {
        s.active_data.night_mode = night::MODE_OFF.into();
        s.active_data.brightness_schedule_enabled = true;
        // One level all day, so the hour of the test run does not matter
        s.active_data.brightness_schedule =
            x783_core::brightness::entries_to_settings(&[x783_core::brightness::Entry { minute: 0, level: 80 }]);
    });
    tx.send(connected()).unwrap();
    tx.send(CloudEvent::DeviceState(state(now_epoch_s(), 40, 5, true))).unwrap();
    // Refused before the connection is known, and not kept for it
    ctrl.set_brightness(60);
    assert!(ctrl.display.brightness.pending_manual().is_none() && ctrl.display.brightness.in_flight.is_none());
    ctrl.tick();
    assert_ne!(ctrl.display.brightness.in_flight.map(|f| f.0), Some(60));
    if let Some((level, _)) = ctrl.display.brightness.in_flight {
        tx.send(CloudEvent::DeviceState(state(now_epoch_s(), level, 5, true))).unwrap();
        tx.send(confirmed("brightness")).unwrap();
        ctrl.tick();
    }
    ctrl.set_brightness(60);
    assert_eq!(ctrl.display.brightness.in_flight.map(|f| f.0), Some(60));
    assert_eq!(ctrl.display.brightness.decide(now_epoch_s()), None, "one write only");

    tx.send(CloudEvent::DeviceState(state(now_epoch_s(), 60, 5, true))).unwrap();
    tx.send(confirmed("brightness")).unwrap();
    ctrl.tick();
    assert!(ctrl.display.brightness.last_result.starts_with("60 %"));
    assert_eq!(ctrl.display.brightness.override_state.as_ref().unwrap().source, "manual");
}

#[test]
fn missing_telemetry_is_not_zero_and_csv_logging_survives_a_restart() {
    let tmp = TempDir::new().unwrap();
    let csv = tmp.path().join("csv");
    let (mut ctrl, tx) = controller(&tmp, |s| {
        s.active_data.night_mode = night::MODE_OFF.into();
        s.csv_enabled = true;
        s.csv_dir = csv.to_string_lossy().into_owned();
    });
    assert!(ctrl.telemetry.csv.is_some(), "enabled preference must start the writer");
    assert_eq!(ctrl.peak_and_session(), ("No readings in the last hour".to_string(), "No open session".to_string()));
    tx.send(connected()).unwrap();
    tx.send(ports(now_epoch_s(), 0)).unwrap();
    ctrl.tick();
    let (peak, session) = ctrl.peak_and_session();
    assert_eq!((peak.as_str(), session.as_str()), ("Peak 0.0 W in the last hour", "No open session"));
}

#[test]
fn diagnostics_are_complete_before_any_connection() {
    let tmp = TempDir::new().unwrap();
    let mut ctrl = AppController::new(paths(&tmp), Some(true));
    let text = ctrl.diagnostics_text();
    for section in ["Application", "Connection", "Polling", "Telemetry", "Night monitoring", "Schedules", "History", "Recent errors"] {
        assert!(text.contains(section), "missing {section} in:\n{text}");
    }
    assert!(text.contains("Disconnected") && text.contains("none this session"));
    assert!(text.lines().any(|l| l.contains("Last total") && l.contains("unknown")), "no reading is not 0 W");
    assert!(ctrl.activity.view_text().contains("started"));
}

#[test]
fn public_diagnostics_contain_no_identifying_data() {
    let tmp = TempDir::new().unwrap();
    let (mut ctrl, tx) = controller(&tmp, |s| {
        s.profiles[0].name = "Jane's desk charger".into();
    });
    tx.send(connected()).unwrap();
    tx.send(CloudEvent::Diagnostic(format!(
        "retry {ADDR} C0FFEE123456 owner@example.com 192.168.1.44 fe80::1c2b:3a4d:5e6f:7a8b \
         4f9c2d1e-0b3a-4c5d-8e7f-0123456789ab Bearer abc.def-123 iotQ7xZ2pLm9Rt4Vb8Nk"
    )))
    .unwrap();
    tx.send(CloudEvent::Diagnostic("error opening C:\\Users\\Jane Sample\\AppData\\x.bin".into())).unwrap();
    tx.send(CloudEvent::Diagnostic("error near Jane's desk charger".into())).unwrap();
    ctrl.tick();
    let text = ctrl.public_diagnostics();
    for secret in [
        ADDR, "C0FFEE123456", "owner@", "192.168", "fe80", "4f9c2d1e", "abc.def", "iotQ7x", "Users", "Jane", "Sample",
        &tmp.path().to_string_lossy(),
    ] {
        assert!(!text.contains(secret), "{secret} leaked in:\n{text}");
    }
    // Useful content survives: version, times of day and counters.
    assert!(text.contains(x783_app::buildinfo::APP_VERSION) && text.contains("Night monitoring"));
    assert!(text.contains(&ctrl.settings.active_data.night_end));
}

#[test]
fn isolated_instances_keep_their_log_out_of_the_shared_folder() {
    let tmp = TempDir::new().unwrap();
    let p = paths(&tmp);
    let _ctrl = AppController::new(p.clone(), Some(true));
    assert!(p.settings_dir.join("logs").join(x783_app::activity::FILE_NAME).is_file());
    assert!(!p.local_dir.join("logs").join(x783_app::activity::FILE_NAME).exists());
}
