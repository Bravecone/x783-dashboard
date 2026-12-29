//! Safety and behaviour of the development telemetry simulator.
#![cfg(simulator)]

use tempfile::TempDir;
use x783_app::buildinfo::{BuildKind, RuntimePaths};
use x783_app::graphics::UiHealth;
use x783_app::sim::{SIM_ADDRESS, Scenario};
use x783_app::state::{ActiveTransport, AppController, Surface, now_epoch_s};
use x783_core::config::{self, Settings};
use x783_core::netpolicy;
use x783_core::night;
use x783_core::transport::ConnState;

const REAL: &str = "C0:FF:EE:12:34:56";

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

/// A configured real charger with CSV logging on, as the simulator would find it.
fn real(tmp: &TempDir) -> AppController {
    let p = paths(tmp);
    std::fs::create_dir_all(&p.settings_dir).unwrap();
    let mut s = Settings::default();
    let prof = s.new_profile(REAL, "Desk", None);
    s.add_profile(prof, true);
    s.transport = "cloud".into();
    s.csv_enabled = true;
    s.csv_dir = tmp.path().join("csv").to_string_lossy().into_owned();
    s.active_data.night_mode = night::MODE_DARK.into();
    s.store_active();
    config::save(&s, &p.settings_dir).unwrap();
    AppController::new(p, Some(true))
}

fn files(tmp: &TempDir) -> Vec<(String, Vec<u8>)> {
    fn walk(dir: &std::path::Path, out: &mut Vec<(String, Vec<u8>)>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_none_or(|x| x != "log") {
                out.push((p.to_string_lossy().into_owned(), std::fs::read(&p).unwrap()));
            }
        }
    }
    let mut out = Vec::new();
    walk(tmp.path(), &mut out);
    out.sort();
    out
}

#[test]
fn simulation_replaces_the_hardware_engine_and_leaves_no_trace() {
    let tmp = TempDir::new().unwrap();
    let mut ctrl = real(&tmp);
    let now = now_epoch_s();
    ctrl.telemetry.history.add(now - 5.0, 12.5, &[12.5]);
    let (len, settings) = (ctrl.telemetry.history.len(), ctrl.settings.clone());
    ctrl.save_settings();
    let before = files(&tmp);

    ctrl.start_simulation(Scenario::MultiPort, 60.0).unwrap();
    assert!(ctrl.simulated() && matches!(ctrl.transport, ActiveTransport::Simulated(_)));
    assert!(!netpolicy::cloud_allowed(), "no network while simulating");
    assert_eq!(ctrl.settings.active_data.address, SIM_ADDRESS);
    assert!(ctrl.telemetry.csv.is_none() && ctrl.telemetry.history.len() > 50);

    // Every kind of write, preference change and transport switch.
    ctrl.set_brightness(40);
    ctrl.set_sleep_timer(10);
    ctrl.select_wallpaper("1D451E");
    ctrl.set_night_mode("clock");
    ctrl.set_night_policy(night::BLE_CONTINUOUS);
    ctrl.toggle_pref("clock_enabled");
    ctrl.toggle_pref("schedule");
    ctrl.request_mode(1, Surface::Flyout);
    ctrl.confirm_mode_apply();
    ctrl.sync_clock_now();
    ctrl.select_transport(1);
    assert!(ctrl.simulated(), "switching the provider stays inside the simulation");
    ctrl.advance_simulation_to(ctrl.now() + 120.0);
    ctrl.save_settings();
    assert_eq!(files(&tmp), before, "nothing on disk changed");

    ctrl.stop_simulation();
    assert!(!ctrl.simulated() && matches!(ctrl.transport, ActiveTransport::Cloud(_)));
    assert_eq!(ctrl.settings, settings);
    assert_eq!(ctrl.telemetry.history.len(), len);
    assert!(ctrl.telemetry.csv.is_some());
    assert!(!ctrl.activity.view_text().contains("RX AA"), "simulated activity is gone");
    assert_eq!(ctrl.display.night.mode, night::MODE_DARK);
}

#[test]
fn production_profile_refuses_to_simulate() {
    let tmp = TempDir::new().unwrap();
    let mut p = paths(&tmp);
    p.use_production = true;
    let mut ctrl = AppController::new(p, Some(true));
    assert!(ctrl.start_simulation(Scenario::Idle, 1.0).is_err());
    assert!(!ctrl.simulated());
}

#[test]
fn scenarios_are_repeatable_and_electrically_plausible() {
    for scenario in Scenario::ALL {
        let run = || {
            let tmp = TempDir::new().unwrap();
            let mut ctrl = AppController::new(paths(&tmp), Some(true));
            let start = scenario.start_time(1_781_512_200.0); // Overnight begins before the night of this PC's time zone
            ctrl.start_simulation_at(scenario, 1.0, start, None).unwrap();
            ctrl.advance_simulation_to(start + 300.0);
            let w = ctrl.telemetry.history.window(3600.0, ctrl.now());
            (w.timestamps, w.total, w.ports)
        };
        let a = run();
        assert_eq!(a, run(), "{scenario:?} is not deterministic");
        assert!(a.0.len() > 20, "{scenario:?}");
        let peak = a.1.iter().copied().fold(0.0, f64::max);
        assert!(peak <= 300.0, "{scenario:?}: {peak} W");
        match scenario {
            Scenario::Idle => assert_eq!(peak, 0.0),
            Scenario::NearCapacity => assert!(peak > 270.0, "{peak}"),
            Scenario::Trickle => assert!(peak > 0.0 && peak <= 1.0, "{peak}"),
            _ => assert!(peak > 5.0, "{scenario:?}: {peak}"),
        }
        if scenario == Scenario::ExtendedHistory {
            assert!(a.0.last().unwrap() - a.0[0] > 3500.0);
        }
    }
}

#[test]
fn overnight_runs_the_real_schedule_and_measures_nothing_in_the_dark() {
    let tmp = TempDir::new().unwrap();
    let mut ctrl = AppController::new(paths(&tmp), Some(true));
    ctrl.start_simulation(Scenario::Overnight, 60.0).unwrap();
    let t0 = ctrl.now(); // 22:25
    assert_eq!(ctrl.ui_health(), UiHealth::Live);
    ctrl.advance_simulation_to(t0 + 8.0 * 60.0);
    assert!(ctrl.readings_suspended(), "{}", ctrl.monitoring.reason);
    let (requests, readings) = (ctrl.simulation().unwrap().charger_requests, ctrl.telemetry.history.len());
    ctrl.advance_simulation_to(t0 + 60.0 * 60.0);
    let sim = ctrl.simulation().unwrap();
    assert_eq!(sim.charger_requests, requests, "no request reaches the charger while dark");
    assert!(!sim.screen_lit());
    assert_eq!(ctrl.ui_health(), UiHealth::Paused);
    assert!(ctrl.telemetry.history.len() <= readings);
    let s = ctrl.telemetry.port_states.get(0).unwrap().session.clone().unwrap();
    let measured = s.energy_wh;

    // 06:30: readings resume, daytime settings return, the night adds no energy.
    ctrl.advance_simulation_to(t0 + 8.0 * 3600.0 + 7.0 * 60.0);
    assert_eq!(ctrl.ui_health(), UiHealth::Live);
    assert_eq!((ctrl.sleep_timer_min, ctrl.clock_enabled), (5, true));
    let s = ctrl.telemetry.port_states.get(0).unwrap().session.clone().unwrap();
    assert!(s.incomplete() && s.unobserved_s > 7.8 * 3600.0);
    assert!(s.energy_wh - measured < 8.0, "{} Wh appeared overnight", s.energy_wh - measured);
}

#[test]
fn connection_loss_goes_stale_then_offline_then_recovers() {
    let tmp = TempDir::new().unwrap();
    let mut ctrl = AppController::new(paths(&tmp), Some(true));
    ctrl.start_simulation(Scenario::ConnectionLoss, 1.0).unwrap();
    let mut seen = Vec::new();
    let t0 = ctrl.now();
    for i in 0..60 {
        ctrl.advance_simulation_to(t0 + f64::from(i) * 5.0);
        let h = ctrl.ui_health();
        if seen.last() != Some(&h) {
            seen.push(h);
        }
    }
    for h in [UiHealth::Live, UiHealth::Stale, UiHealth::Connecting] {
        assert!(seen.contains(&h), "{h:?} missing in {seen:?}");
    }
}

#[test]
fn provider_switch_alternates_and_keeps_history() {
    let tmp = TempDir::new().unwrap();
    let mut ctrl = AppController::new(paths(&tmp), Some(true));
    ctrl.start_simulation(Scenario::ProviderSwitch, 1.0).unwrap();
    let t0 = ctrl.now();
    let mut kinds = std::collections::BTreeSet::new();
    let mut last = 0.0;
    for i in 1..=80 {
        ctrl.advance_simulation_to(t0 + f64::from(i) * 5.0);
        kinds.insert(ctrl.is_cloud_mode());
        let latest = ctrl.telemetry.last_ports.as_ref().unwrap().timestamp;
        assert!(latest >= last);
        last = latest;
    }
    assert_eq!(kinds.len(), 2);
    assert_eq!(ctrl.telemetry.conn_state, ConnState::Connected);
}

#[test]
fn a_closed_window_takes_its_unanswered_question_with_it() {
    let tmp = TempDir::new().unwrap();
    let mut ctrl = AppController::new(paths(&tmp), Some(true));
    ctrl.start_simulation(Scenario::MultiPort, 1.0).unwrap();
    let play = |c: &mut AppController, s: f64| {
        let to = c.now() + s;
        c.advance_simulation_to(to);
    };
    play(&mut ctrl, 5.0);
    let before = ctrl.active_mode;
    assert_ne!(before, 1);

    // Closing the other window leaves the question alone, closing its own window withdraws it
    ctrl.request_mode(1, Surface::Flyout);
    ctrl.cancel_mode_question_of(Surface::Dashboard);
    assert_eq!(ctrl.confirm_mode, 1);
    ctrl.cancel_mode_question_of(Surface::Flyout);
    assert_eq!(ctrl.confirm_mode, -1);
    ctrl.confirm_mode_apply();
    play(&mut ctrl, 30.0);
    assert_eq!(ctrl.active_mode, before, "a withdrawn question cannot be confirmed");

    // A submitted change is no question any more: it completes and is read back
    ctrl.request_mode(1, Surface::Flyout);
    ctrl.confirm_mode_apply();
    ctrl.cancel_mode_question_of(Surface::Flyout);
    play(&mut ctrl, 30.0);
    assert_eq!(ctrl.active_mode, 1);
}

#[test]
fn connecting_without_an_account_or_charger_points_to_the_devices_page() {
    let tmp = TempDir::new().unwrap();
    let mut ctrl = AppController::new(paths(&tmp), Some(true));
    for transport in [0, 1] {
        ctrl.select_transport(transport);
        ctrl.account_feedback.clear();
        assert!(ctrl.toggle_connect(), "transport {transport}");
        assert!(!ctrl.account_feedback.is_empty(), "the page says what to do");
    }
}

#[test]
fn simulated_readings_are_never_recorded() {
    let tmp = TempDir::new().unwrap();
    let mut ctrl = AppController::new(paths(&tmp), Some(true));
    ctrl.start_simulation(Scenario::MultiPort, 1.0).unwrap();
    ctrl.settings.csv_dir = tmp.path().join("csv-real").to_string_lossy().into_owned();
    ctrl.toggle_pref("csv");
    assert!(!ctrl.settings.csv_enabled && ctrl.simulation_notice.contains("never written"));
    let to = ctrl.now() + 60.0;
    ctrl.advance_simulation_to(to);
    assert!(!tmp.path().join("csv-real").exists());
}
