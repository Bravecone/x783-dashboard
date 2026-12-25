//! Comprehensive behavioural regression tests for `x783-core` coordinators, presenters,
//! persistence (`settings.json`, DPAPI, SQLite management journal, CSV), and safety invariants.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use serde_json::{Map, Value, json};
use tempfile::TempDir;
use x783_core::app_core::presenters::{UploadPreflightView, UploadResultView};
use x783_core::app_core::{
    AppearancePresenter, ConnectionCoordinator, DeviceManagementCoordinator, DisplayCoordinator,
    DisplayEffect, DisplayTickContext, PairingPresenter, StepState, TelemetryStore, UploadPresenter,
    WakeCommandEffect, WakeControlHandler,
};
use x783_core::brightness::{self, BrightnessController, Entry};
use x783_core::clock_init::{ClockHold, ClockInit, OK, REASON_CONNECTED, REASON_MANUAL, RecentClockWrites};
use x783_core::config::{self, Settings};
use x783_core::csvlog::CsvTelemetryLogger;
use x783_core::display_trace::DisplayTrace;
use x783_core::dpapi::{AccountLoadOutcome, AccountSessionStore, CloudSessionStore, FactorStore};
use x783_core::journal::{ManagementJournal, Target, account_key, enabled_reset_paths};
use x783_core::logsafe::{LogRedactor, MAX_PER_ROTATING_LABEL};
use x783_core::netpolicy;
use x783_core::night::{self, NightController, NightWrite};
use x783_core::setting_ops::{OpState, SettingOps, SettingValue};
use x783_core::timezone::AppZone;
use x783_core::transport::{
    BLUETOOTH_CAPABILITIES, CLOUD_CAPABILITIES, ConnState, DisplayWriteRequest, QuietMode,
    QuietStatus, StopReport, TransportBackend, TransportCapabilities, TransportEngine,
    TransportKind,
};
use x783_protocol::{
    PortSnapshot, SOF_QUERY, ScreensaverConfig, StateSnapshot, build_frame, parse_frame,
    parse_port_frame, parse_state_frame,
};

const SYNTH_ADDR: &str = "C0:FF:EE:12:34:56";
const SYNTH_ADDR_2: &str = "C0:FF:EE:65:43:21";

fn make_state(ts: f64, brightness: u8, timer: u8, clock_on: bool, wp: &str) -> StateSnapshot {
    let mut data = vec![0u8; 86];
    data[0] = 0x00;
    data[1] = 0x3A; // MCU 58
    data[2] = brightness;
    data[3] = timer;
    data[4] = 0x00; // Adaptive
    data[40] = u8::from(clock_on);
    data[41] = 1; // 24h
    data[42] = 0; // Centered
    data[43..49].copy_from_slice(wp.as_bytes());
    data[49] = 2;
    data[50..56].copy_from_slice(b"FCA4BD");
    data[56..62].copy_from_slice(b"1D451E");
    let raw = build_frame(SOF_QUERY, 0x01, &data).unwrap();
    parse_state_frame(&parse_frame(&raw).unwrap(), ts).unwrap()
}

fn make_ports(ts: f64, c1_v: u16, c1_a: u16, c1_w: u16, flag: u8) -> PortSnapshot {
    let mut data = vec![0u8; 63];
    data[0..2].copy_from_slice(&c1_v.to_be_bytes());
    data[2..4].copy_from_slice(&c1_a.to_be_bytes());
    data[4..6].copy_from_slice(&c1_w.to_be_bytes());
    data[6] = flag;
    data[56] = 0x05; // PD
    let raw = build_frame(SOF_QUERY, 0x06, &data).unwrap();
    parse_port_frame(&parse_frame(&raw).unwrap(), ts).unwrap()
}

// ----------------------------------------------------------------------------- Brightness & Night
#[test]
fn brightness_controller_sync_override_external_and_backoff() {
    let z = AppZone::fixed(540, "UTC+09:00");
    let mut bc = BrightnessController::new(z.clone());
    bc.configure(
        vec![
            Entry { minute: 6 * 60 + 30, level: 20 },
            Entry { minute: 9 * 60, level: 60 },
            Entry { minute: 12 * 60, level: 100 },
        ],
        true,
        z.clone(),
    );
    let t = z.instant("2026-06-20".parse().unwrap(), 10 * 60); // 10:00 -> target 60%

    // Never writes while disconnected or without fresh readback
    assert_eq!(bc.decide(t), None);
    bc.on_connection(true);
    assert_eq!(bc.decide(t), None);

    // First post-connect readback of 80% is NOT an external override; triggers write of 60%
    bc.on_device_level(Some(80), t);
    assert_eq!(bc.decide(t), Some(60));
    // One in-flight at a time
    assert_eq!(bc.decide(t + 1.0), None);

    // Failure triggers backoff (60s) and caps at MAX_ATTEMPTS=3
    bc.on_result(60, "failed", "timeout", t + 2.0);
    assert_eq!(bc.decide(t + 30.0), None);
    bc.on_device_level(Some(80), t + 65.0);
    assert_eq!(bc.decide(t + 65.0), Some(60));
    bc.on_result(60, "failed", "timeout", t + 66.0);
    bc.on_device_level(Some(80), t + 370.0);
    assert_eq!(bc.decide(t + 370.0), Some(60));
    bc.on_result(60, "failed", "timeout", t + 371.0);
    // 4th attempt blocked until next transition
    bc.on_device_level(Some(80), t + 1400.0);
    assert_eq!(bc.decide(t + 1400.0), None);

    // Next transition (12:00 -> 100%) resets attempts
    let t12 = z.instant("2026-06-20".parse().unwrap(), 12 * 60);
    bc.on_device_level(Some(80), t12);
    assert_eq!(bc.decide(t12), Some(100));
    bc.on_result(100, "confirmed", "ok", t12 + 1.0);
    bc.on_device_level(Some(100), t12 + 2.0);

    // External change on charger (100 -> 40) becomes external override until next transition
    bc.on_device_level(Some(40), t12 + 10.0);
    assert_eq!(bc.override_state.as_ref().unwrap().source, brightness::SOURCE_EXTERNAL);
    assert_eq!(bc.override_state.as_ref().unwrap().level, 40);
    assert_eq!(bc.decide(t12 + 20.0), None);
}

#[test]
fn night_controller_dark_backup_restore_and_appearance_preservation() {
    let z = AppZone::fixed(540, "UTC+09:00");
    let mut nc = NightController::new(z.clone());
    nc.configure(night::MODE_DARK, 22 * 60 + 30, 6 * 60 + 30, z.clone());
    nc.on_connection(true);

    let t_night = z.instant("2026-06-20".parse().unwrap(), 23 * 60);
    let st_day = make_state(t_night, 20, 5, true, "FCA4BD");
    nc.on_state(&st_day, t_night);

    // Step 1: backup saved before first write; timer=1 written first
    assert_eq!(nc.decide(t_night), Some(NightWrite::Timer(1)));
    assert_eq!(nc.backup.as_ref().unwrap().key(), (5, true));
    nc.on_result(night::KIND_TIMER, "confirmed", "ok", t_night + 1.0);

    // Step 2: charger reports timer=1, clock still on -> writes clock=false
    let st_mid = make_state(t_night + 5.0, 20, 1, true, "FCA4BD");
    nc.on_state(&st_mid, t_night + 5.0);
    assert_eq!(nc.decide(t_night + 5.0), Some(NightWrite::Clock(false)));
    nc.on_result(night::KIND_CLOCK, "confirmed", "ok", t_night + 6.0);

    // Step 3: charger reports dark + DIFFERENT wallpaper (changed at night) -> backup kept, in sync
    let st_dark = make_state(t_night + 10.0, 20, 1, false, "1D451E");
    nc.on_state(&st_dark, t_night + 10.0);
    assert_eq!(nc.decide(t_night + 10.0), None);
    assert!(nc.backup.is_some());

    // Step 4: morning -> restores timer=5 then clock=true while preserving "1D451E" wallpaper
    let t_morn = z.instant("2026-06-21".parse().unwrap(), 6 * 60 + 31);
    let st_morn = make_state(t_morn, 20, 1, false, "1D451E");
    nc.on_state(&st_morn, t_morn);
    assert_eq!(nc.target(t_morn).unwrap().block[3..9], *b"1D451E");
    assert_eq!(nc.decide(t_morn), Some(NightWrite::Timer(5)));
    nc.on_result(night::KIND_TIMER, "confirmed", "ok", t_morn + 1.0);
    nc.on_state(&make_state(t_morn + 5.0, 20, 5, false, "1D451E"), t_morn + 5.0);
    assert_eq!(nc.decide(t_morn + 5.0), Some(NightWrite::Clock(true)));
    nc.on_result(night::KIND_CLOCK, "confirmed", "ok", t_morn + 6.0);

    // Verified restore clears backup!
    nc.on_state(&make_state(t_morn + 10.0, 20, 5, true, "1D451E"), t_morn + 10.0);
    assert!(nc.backup.is_none());

    // Daily clock sync stays locked
    nc.clock_sync_enabled = true;
    assert_eq!(nc.decide_clock_sync(t_morn + 100.0), None);
}

// ----------------------------------------------------------------------------- SettingOps & DisplayCoordinator
#[test]
fn setting_ops_verify_never_resend_and_overlay() {
    let mut ops = SettingOps::new();
    let op = ops
        .submit(SettingValue::Clock(false), "Settings", 100.0)
        .unwrap();
    // Duplicate kind blocked while active
    assert!(ops.submit(SettingValue::Clock(true), "Settings", 101.0).is_err());

    let cfg_on = ScreensaverConfig {
        enabled: true,
        time_24h: true,
        clock_style: 0,
        wallpaper: "FCA4BD".into(),
        stored: vec!["FCA4BD".into()],
    };
    assert!(!ops.overlay(Some(&cfg_on)).unwrap().enabled);

    ops.start(op.seq, 102.0);
    let ver = ops.finish(op.seq, "unknown", "link dropped", 110.0).unwrap();
    assert_eq!(ver.state, OpState::Verifying);

    // Stale read (stamp < verify_after) is ignored
    assert!(ops.on_state(Some(&cfg_on), 109.0, Some(5), 111.0).is_empty());
    assert!(ops.busy());

    // Fresh read confirming clock=false resolves to Confirmed without resending
    let mut cfg_off = cfg_on.clone();
    cfg_off.enabled = false;
    let done = ops.on_state(Some(&cfg_off), 115.0, Some(5), 116.0);
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].state, OpState::Confirmed);
    assert!(!ops.busy());
}

#[test]
fn display_coordinator_stay_dark_quiet_gating_and_upload_confirm() {
    let mut settings = Settings::default();
    let prof = settings.new_profile(SYNTH_ADDR, "Desk", None);
    settings.add_profile(prof, true);
    settings.active_data.night_mode = night::MODE_DARK.into();
    settings.active_data.night_start = "22:30".into();
    settings.active_data.night_end = "06:30".into();
    settings.active_data.brightness_timezone = "Asia/Tokyo".into();
    settings.active_data.custom_wallpapers.push(config::CustomWallpaperEntry {
        id: "1D451E".into(),
        uploaded: 100.0,
        size: 12000,
        md5: "abc".into(),
        state: "reported".into(),
    });

    let z = AppZone::resolve("Asia/Tokyo");
    let t_night = z.instant("2026-06-20".parse().unwrap(), 23 * 60);
    let mut disp = DisplayCoordinator::new(&settings, t_night);
    let ctx = DisplayTickContext {
        now: t_night,
        conn_state: ConnState::Connected,
        is_cloud: true,
        ..Default::default()
    };
    disp.on_connection(&ctx, None);

    // State arrives showing Screen off already active (timer=1, clock=false) + stored 1D451E
    let st = make_state(t_night, 20, 1, false, "FCA4BD");
    let st_effects = disp.on_state(&st, &mut settings, t_night);
    assert!(st_effects.contains(&DisplayEffect::SaveSettings));
    assert_eq!(settings.active_data.custom_wallpapers[0].state, "installed");

    // Tick transitions to Stay Dark quiet mode and marks planned gap!
    let effects = disp.tick(&ctx, &mut settings, Some(&st));
    assert!(effects.contains(&DisplayEffect::ExpectQuiet(true)));
    assert!(effects.contains(&DisplayEffect::SetQuiet {
        mode: Some(QuietMode::Dark),
        interval_s: 600.0,
    }));
    assert!(effects.contains(&DisplayEffect::MarkPlannedGap));
    assert!(disp.monitoring_paused());
}

// ----------------------------------------------------------------------------- ClockInit & Hold
#[test]
fn clock_init_dedup_zone_change_and_hold() {
    let tmp = TempDir::new().unwrap();
    let recent = RecentClockWrites::new();
    let hold = ClockHold::for_local_dir(tmp.path());
    let mut ci = ClockInit::new(SYNTH_ADDR, recent.clone(), hold.clone());

    ci.reset(REASON_CONNECTED);
    assert_eq!(ci.due(1000.0, 540), None); // not ready yet
    ci.ready();
    assert_eq!(ci.due(1000.0, 540).as_deref(), Some(REASON_CONNECTED));
    let r = ci.started(1000.0, 540).unwrap();
    ci.finished(&r, OK, "ok", Some(540), 1001.0, "cloud");

    // Quick reconnect within 90s is suppressed as redundant
    ci.reset(REASON_CONNECTED);
    ci.ready();
    assert_eq!(ci.due(1020.0, 540), None);

    // Zone change bypasses recent dedup
    assert_eq!(ci.due(1030.0, 480).as_deref(), Some("time zone changed"));

    // Diagnostic hold suppresses automatic writes but allows manual sync
    hold.start(2.0, "test", 2000.0).unwrap();
    ci.reset(REASON_CONNECTED);
    ci.ready();
    assert_eq!(ci.due(2005.0, 540), None);
    assert_eq!(hold.status(2005.0).unwrap().suppressed, 1);

    ci.request_manual().unwrap();
    assert_eq!(ci.due(2006.0, 540).as_deref(), Some(REASON_MANUAL));

    // Persisted hold file survives reload
    let hold2 = ClockHold::for_local_dir(tmp.path());
    assert!(hold2.active(2010.0));
    assert!(!hold2.active(2000.0 + 7201.0));
}

// ----------------------------------------------------------------------------- TelemetryStore & WakeControl
#[test]
fn telemetry_store_watchdog_resume_and_wake_control() {
    let tmp = TempDir::new().unwrap();
    let mut store = TelemetryStore::new(Settings::default().acquisition(), 0.0);
    store.on_status(ConnState::Discovering, "scanning", 10.0, 10.0);
    assert!(store.check_bluetooth_watchdog(false, 120.0, true, 189.0).is_none());
    let alert = store.check_bluetooth_watchdog(false, 120.0, true, 195.0).unwrap();
    assert!(alert.reconnect);
    // One-shot until state changes
    assert!(store.check_bluetooth_watchdog(false, 120.0, true, 250.0).is_none());

    // Sleep/resume gap + 20 s debounce
    assert_eq!(store.check_resume_gap(100.0), None);
    assert_eq!(store.check_resume_gap(101.0), None);
    assert_eq!(store.check_resume_gap(150.0), Some(49.0));
    assert!(store.mark_resume(150.0));
    assert!(!store.mark_resume(160.0));
    assert!(store.mark_resume(171.0));

    // WakeControlHandler
    let mut settings = Settings::default();
    let mut disp = DisplayCoordinator::new(&settings, 1000.0);
    let mut trace = DisplayTrace::new(tmp.path().join("logs"));
    let handler = WakeControlHandler::new("1.5.13", ClockHold::in_memory());
    let ctx = DisplayTickContext {
        now: 1000.0,
        conn_state: ConnState::Connected,
        is_cloud: false,
        ..Default::default()
    };

    let pause_rep = handler.handle(
        "pause",
        &ctx,
        2.0,
        0.0,
        &QuietStatus::default(),
        None,
        &mut settings,
        &mut trace,
        &mut disp,
    );
    assert_eq!(pause_rep.reply, "ok paused 180");
    assert_eq!(pause_rep.effects, vec![WakeCommandEffect::HoldPolling(180.0)]);

    let st_rep = handler.handle(
        "trace start 60",
        &ctx,
        2.0,
        180.0,
        &QuietStatus::default(),
        None,
        &mut settings,
        &mut trace,
        &mut disp,
    );
    assert!(st_rep.reply.starts_with("ok display-trace-"));
    assert!(trace.active());
    let stop_rep = handler.handle(
        "trace stop",
        &ctx,
        2.0,
        180.0,
        &QuietStatus::default(),
        None,
        &mut settings,
        &mut trace,
        &mut disp,
    );
    assert!(stop_rep.reply.starts_with("ok "));
    assert!(!trace.active());
}

// ----------------------------------------------------------------------------- TransportEngine & ConnectionCoordinator
struct StubBackend {
    kind: TransportKind,
    clean_stop: bool,
    started: bool,
}

impl TransportBackend for StubBackend {
    fn capabilities(&self) -> TransportCapabilities {
        if self.kind == TransportKind::Cloud {
            CLOUD_CAPABILITIES
        } else {
            BLUETOOTH_CAPABILITIES
        }
    }
    fn state(&self) -> ConnState {
        ConnState::Connected
    }
    fn start(&mut self) {
        self.started = true;
    }
    fn connect(&mut self) {}
    fn disconnect(&mut self, _timeout_s: Option<f64>) -> bool {
        true
    }
    fn shutdown(&mut self, _timeout_s: f64, _verify_release: bool) -> bool {
        self.clean_stop
    }
    fn stop_report(&self) -> StopReport {
        StopReport {
            link_closed: Some(self.clean_stop),
            link_released: Some(self.clean_stop),
        }
    }
    fn set_poll_interval(&mut self, _seconds: f64) {}
    fn set_auto_reconnect(&mut self, _enabled: bool) {}
}

#[test]
fn transport_switch_enforces_netpolicy_and_unreleased_bt_lockout() {
    let mut eng = TransportEngine::new(
        |kind| {
            Box::new(StubBackend {
                kind,
                clean_stop: false, // simulate Windows holding the BT link
                started: false,
            })
        },
        TransportKind::Bluetooth,
    );
    let mut settings = Settings::default();
    let mut conn = ConnectionCoordinator::new();

    // Switching BT -> Cloud succeeds with clean=false warning and sets netpolicy cloud_allowed=true
    let out = conn.switch_transport(&mut eng, &mut settings, TransportKind::Cloud, false, true);
    assert!(out.changed);
    assert!(!out.clean);
    assert!(netpolicy::cloud_allowed());
    assert_eq!(settings.transport, "cloud");

    // Switching back to BT is refused because previous BT link was unreleased!
    let back = conn.switch_transport(&mut eng, &mut settings, TransportKind::Bluetooth, false, true);
    assert!(!back.changed);
    assert!(!back.clean);
    assert!(back.problem.contains("Exit the dashboard"));

    // Thread-local temporary_cloud_access does not leak outside scope
    netpolicy::set_cloud_allowed(false);
    assert!(!netpolicy::cloud_allowed());
    {
        let _guard = netpolicy::temporary_cloud_access();
        assert!(netpolicy::cloud_allowed());
    }
    assert!(!netpolicy::cloud_allowed());
}

// ----------------------------------------------------------------------------- Presenters
#[test]
fn presenters_appearance_upload_and_pairing_parity() {
    let mut ap = AppearancePresenter::new(BTreeMap::new(), BTreeMap::new());
    ap.library_ids = vec!["ABCDEF".into()];
    ap.want_candidate = "ABCDEF".into();
    let mut order = BTreeMap::new();
    order.insert("FCA4BD".into(), 0);
    let plan = ap.plan_gallery(&["FCA4BD".into()], &order, None, Some("FCA4BD"), true);
    assert!(plan.grouped);
    assert_eq!(plan.selected.as_deref(), Some("ABCDEF"));
    assert!(ap.want_candidate.is_empty());

    let cfg = ScreensaverConfig {
        enabled: true,
        time_24h: true,
        clock_style: 0,
        wallpaper: "FCA4BD".into(),
        stored: vec!["FCA4BD".into()],
    };
    let act_cloud = ap.candidate_state(Some("ABCDEF"), Some(&cfg), true, None, false, None);
    assert_eq!(act_cloud.state, "library");
    assert!(act_cloud.enabled);
    let act_ble = ap.candidate_state(Some("ABCDEF"), Some(&cfg), false, None, false, None);
    assert!(!act_ble.enabled);

    // UploadPresenter gates & auto-action
    let mut up = UploadPresenter::new(false, "ABCDEF", true, true);
    let res = UploadResultView {
        wallpaper_id: "ABCDEF".into(),
        reused: true,
        registered: true,
        reported: false,
        installed: false,
        list_checked: true,
        instructed: false,
    };
    assert_eq!(up.consume_auto_action(&res), "resend");
    assert_eq!(up.consume_auto_action(&res), ""); // one-shot
    let up_new = UploadPresenter::new(false, "", false, false);
    let pre = UploadPreflightView {
        online: Some(true),
        duplicate_id: String::new(),
        charger_ble_address: SYNTH_ADDR.into(),
        needs_confirmation: true,
        custom_ids: vec!["111111".into()],
    };
    assert!(!up_new.start_blocked(Some(&pre), true, SYNTH_ADDR, false, false, false, true).is_empty());
    assert!(up_new.start_blocked(Some(&pre), true, SYNTH_ADDR, false, false, true, true).is_empty());

    // PairingPresenter
    assert_eq!(PairingPresenter::back_target(0, true), None);
    assert_eq!(PairingPresenter::back_target(2, true), Some(1));
    assert_eq!(PairingPresenter::back_target(2, false), Some(0));
    assert!(PairingPresenter::is_close_blocked("provision"));
    assert_eq!(PairingPresenter::classify_failure("auth_failed", true, false), "auth");
    let mut steps = vec![StepState::Pending; 8];
    let idx = PairingPresenter::advance_steps(&mut steps, "WIFI_CONNECTED").unwrap();
    assert_eq!(idx, 4);
    assert!(steps[..4].iter().all(|&s| s == StepState::Done));
    assert_eq!(steps[4], StepState::Active);
}

// ----------------------------------------------------------------------------- Config, CSV, Logsafe
#[test]
fn config_v1_migration_a10_hostile_json_and_secret_filter() {
    let tmp = TempDir::new().unwrap();
    let v1 = json!({
        "address": SYNTH_ADDR,
        "poll_interval": 2.0,
        "night_mode": "dark",
        "night_start": "23:00",
        "night_end": "06:00",
        "night_backup": {"timer": 5, "screensaver": "010100464341344244"},
        "mode_control_enabled": true
    });
    fs::write(config::settings_path(tmp.path()), v1.to_string()).unwrap();
    let s = config::load(tmp.path());
    assert_eq!(s.config_version, 2);
    assert_eq!(s.profiles.len(), 1);
    assert_eq!(s.active_data.address, SYNTH_ADDR);
    assert_eq!(s.profiles[0].csv_tag, ""); // preserves v1 CSV filenames
    assert!(s.active_data.brightness_schedule_enabled); // v1 default preserved!
    assert_eq!(s.active_data.brightness_timezone, ""); // a v1 file without a zone follows Windows

    // Backup created
    let backups: Vec<_> = fs::read_dir(tmp.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("settings.v1-backup-"))
        .collect();
    assert_eq!(backups.len(), 1);

    // Hostile JSON types (Audit A10): never crashes, resets unsafe write flags
    let tmp2 = TempDir::new().unwrap();
    let hostile = json!({
        "config_version": 2,
        "poll_interval": "not-a-number",
        "graph_window_s": true,
        "mode_control_enabled": "yes",
        "cloud_mode_control_enabled": 1,
        "connect_delay_s": 9999.0,
        "profiles": [
            {"id": "aaa", "address": SYNTH_ADDR, "identity": {"product_id": "030002", "access_token": "SECRET", "iotId": "LEAK"}},
            {"id": "aaa", "address": SYNTH_ADDR_2, "night_mode": 42},
            {"id": "bad", "address": "not-mac"},
            "junk"
        ]
    });
    fs::write(config::settings_path(tmp2.path()), hostile.to_string()).unwrap();
    let s2 = config::load(tmp2.path());
    assert_eq!(s2.poll_interval, 2.0);
    assert_eq!(s2.graph_window_s, 300);
    assert!(!s2.mode_control_enabled);
    assert!(!s2.cloud_mode_control_enabled);
    assert_eq!(s2.connect_delay_s, 120.0);
    assert_eq!(s2.profiles.len(), 2);
    assert_ne!(s2.profiles[0].id, s2.profiles[1].id);
    let ident = s2.profiles[0].identity.as_ref().unwrap();
    assert!(ident.contains_key("product_id"));
    assert!(!ident.contains_key("access_token"));
    assert!(!ident.contains_key("iotId"));
}

#[test]
fn logsafe_rotating_eviction_and_csv_legacy_append() {
    let red = LogRedactor::new();
    for i in 0..10 {
        red.remember(&format!("rotating_token_value_{i:02}"), "token");
    }
    assert_eq!(red.known_len(), MAX_PER_ROTATING_LABEL);
    assert!(red.scrub("rotating_token_value_09").contains("<token>"));
    assert!(!red.scrub("rotating_token_value_00").contains("<token>"));
    red.forget_label("token");
    assert_eq!(red.known_len(), 0);

    // CSV write & legacy append compatibility
    let tmp = TempDir::new().unwrap();
    let mut logger = CsvTelemetryLogger::new(tmp.path(), "a1b2c3");
    logger.mode_label = "Adaptive".into();
    logger.write(&make_ports(1_760_000_000.0, 200, 15, 300, 1)).unwrap();
    let csv_path = logger.path.clone().unwrap();
    logger.close();
    let rows = x783_core::csvlog::read_rows(&csv_path).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["C1_W"], "30.0");
    assert_eq!(rows[0]["mode"], "Adaptive");
}

// ----------------------------------------------------------------------------- SQLite Management Journal & Interlock
#[test]
fn sqlite_management_journal_append_only_and_pairing_lease() {
    let tmp = TempDir::new().unwrap();
    let j = ManagementJournal::open_with_reset_tables(tmp.path()).unwrap();
    let target = Target {
        account_key: account_key("america", "synthetic-user-1"),
        region: "america".into(),
        serial: "SYNTHSERIAL01".into(),
        mac: SYNTH_ADDR.into(),
        iot_id: "synth-iot-id-1".into(),
        operation_id: String::new(),
        name: "X783".into(),
    };
    let begun = j.begin(&target, Some(1000.0)).unwrap();
    assert_eq!(j.pending().unwrap().len(), 1);

    // Append-only trigger rejects UPDATE and DELETE
    {
        let raw_db = rusqlite::Connection::open(&j.path).unwrap();
        assert!(
            raw_db
                .execute("DELETE FROM events", [])
                .is_err(),
            "append-only trigger must forbid DELETE"
        );
        assert!(
            raw_db
                .execute("UPDATE operations SET target='{}'", [])
                .is_err(),
            "append-only trigger must forbid UPDATE"
        );
    }

    // Complete removal lifecycle
    j.transition(&begun.operation_id, "authorized", &["intent"], None, Some(1001.0))
        .unwrap();
    j.transition(
        &begun.operation_id,
        "transmission_started",
        &["authorized"],
        None,
        Some(1002.0),
    )
    .unwrap();
    j.transition(
        &begun.operation_id,
        "confirmed_removed",
        &["transmission_started"],
        None,
        Some(1005.0),
    )
    .unwrap();
    assert_eq!(j.last_confirmed_removal(SYNTH_ADDR).unwrap(), Some(1005.0));
    assert_eq!(j.awaiting_cleanup().unwrap().len(), 1);
    j.mark_cleanup_applied(&begun.operation_id, Some(1006.0)).unwrap();
    assert!(j.awaiting_cleanup().unwrap().is_empty());

    // Pairing lease RAII guard blocks concurrent unbind while held, releases on drop
    let coord = DeviceManagementCoordinator::new(tmp.path());
    {
        let _lease = coord.acquire_pairing_lease().unwrap();
        assert_eq!(coord.pending_setup_leases().len(), 1);
        assert!(j.begin(&target, Some(1010.0)).is_err());
    }
    assert!(coord.pending_setup_leases().is_empty());
    assert_eq!(coord.last_confirmed_removal(SYNTH_ADDR), Some(1005.0));

    // Verify remote reset stays disabled when env var is unset
    if std::env::var("X783_RESET_TEST").is_err() {
        assert!(enabled_reset_paths().is_empty());
    }
}

// ----------------------------------------------------------------------------- Windows DPAPI Stores
#[cfg(windows)]
#[test]
fn dpapi_cloud_account_and_factor_stores_roundtrip_and_recovery() {
    let tmp = TempDir::new().unwrap();

    // 1. CloudSessionStore rotation + backwards clock jump recovery
    let mut old_sess = Map::new();
    old_sess.insert(
        "gateway".into(),
        json!({"token": "synth-old", "generation": 1}),
    );
    old_sess.insert("region".into(), json!("america"));
    assert!(CloudSessionStore::save(tmp.path(), &old_sess).unwrap());

    let mut new_sess = Map::new();
    new_sess.insert(
        "gateway".into(),
        json!({"token": "synth-new", "refresh_token": "synth-ref", "generation": 2}),
    );
    new_sess.insert("region".into(), json!("america"));
    assert!(CloudSessionStore::save(tmp.path(), &new_sess).unwrap());
    let loaded = CloudSessionStore::load(tmp.path()).unwrap();
    assert_eq!(loaded["gateway"]["token"], "synth-new");
    assert!(!loaded.contains_key("_seq"));

    // Corrupt staging files never replace valid committed session
    fs::write(tmp.path().join("cloud-session.bin.tmp"), b"corrupt").unwrap();
    fs::write(tmp.path().join("cloud-session.bin.pending"), b"corrupt").unwrap();
    let loaded2 = CloudSessionStore::load(tmp.path()).unwrap();
    assert_eq!(loaded2["gateway"]["token"], "synth-new");

    CloudSessionStore::delete(tmp.path());
    assert!(CloudSessionStore::load(tmp.path()).is_none());

    // 2. AccountSessionStore schema validation & unreadable set-aside
    let acc_dir = tmp.path().join("acc");
    assert_eq!(AccountSessionStore::load(&acc_dir), AccountLoadOutcome::Missing);
    let mut rec = Map::new();
    rec.insert("identity".into(), json!("app"));
    rec.insert("region".into(), json!("america"));
    rec.insert("user_id".into(), json!("synth-user-123"));
    rec.insert("country".into(), json!("US"));
    rec.insert("email".into(), json!("owner@example.com"));
    rec.insert("token".into(), json!("synth-token-abc"));
    rec.insert("refresh_token".into(), json!("synth-refresh-xyz"));
    rec.insert("expires_at".into(), json!(1_900_000_000.0));
    rec.insert("ended".into(), json!(""));
    rec.insert("serial".into(), json!(1));
    assert!(AccountSessionStore::save(&acc_dir, &rec).unwrap());
    match AccountSessionStore::load(&acc_dir) {
        AccountLoadOutcome::Ok(m) => assert_eq!(m["email"], "owner@example.com"),
        other => panic!("expected Ok, got {other:?}"),
    }

    // Corrupt account file -> Unreadable + set_aside preserves .unreadable
    fs::write(AccountSessionStore::path(&acc_dir), b"corrupt-blob").unwrap();
    assert_eq!(AccountSessionStore::load(&acc_dir), AccountLoadOutcome::Unreadable);
    AccountSessionStore::set_aside(&acc_dir).unwrap();
    assert!(acc_dir.join("account-session.bin.unreadable").exists());

    // 3. FactorStore A09 create-only install
    let factor_path = tmp.path().join("factor.dpapi");
    let fstore = FactorStore::new(&factor_path);
    let material = [0x42u8; 16];
    fstore.store(&material).unwrap();
    assert_eq!(&*fstore.load().unwrap(), &material);
    // Second store refuses to overwrite existing factor
    assert!(fstore.store(&[0x99u8; 16]).is_err());
    // Wrong length rejected
    assert!(FactorStore::new(tmp.path().join("bad.dpapi")).store(&[1u8; 15]).is_err());
}

#[test]
fn edge_cases_port_state_setting_ops_trace_devices_and_readback() {
    use x783_core::devices::{
        ACTION_DETAILS, ACTION_REMOVE_ACCOUNT, ACTION_USE_BLUETOOTH, CloudAssociationSnapshot,
        INVENTORY_FRESH, INVENTORY_REMOVED, build_device_list,
    };
    use x783_core::port_state::{PortStates, PortTracker, TRACE_MAX_POINTS, nice_ceiling, supply_badge};
    use x783_protocol::{PortIdentity, PortReading, diff_state_readback, format_readback_mismatch};

    // nice_ceiling parity
    assert_eq!(nice_ceiling(0.0), 5.0);
    assert_eq!(nice_ceiling(5.0), 5.0);
    assert_eq!(nice_ceiling(5.1), 10.0);
    assert_eq!(nice_ceiling(23.0), 25.0);
    assert_eq!(nice_ceiling(154.0), 200.0);
    assert_eq!(nice_ceiling(310.0), 350.0);

    // supply_badge parity (PPS, bare V, unmapped hex, DC omits protocol, 0V empty)
    let mk = |rec, v, a, w, proto| PortReading {
        identity: PortIdentity::for_record(rec),
        volts: v,
        amps: a,
        watts: w,
        flag: 1,
        extra_byte: proto,
        raw: String::new(),
    };
    assert_eq!(supply_badge(&mk(0, 9.1, 0.0, 0.0, Some(6))), "PPS · 9.1 V");
    assert_eq!(supply_badge(&mk(0, 5.0, 0.5, 2.5, Some(0))), "5.0 V");
    assert_eq!(supply_badge(&mk(0, 9.0, 1.0, 9.0, Some(0x0B))), "0x0B · 9.0 V");
    assert_eq!(supply_badge(&mk(7, 20.0, 1.0, 20.0, None)), "20.0 V");
    assert_eq!(supply_badge(&mk(0, 0.0, 0.0, 0.0, Some(5))), "");

    // PortStates::configure scaling
    let mut ps = PortStates::new();
    ps.configure(2.0);
    assert_eq!((ps.max_dt, ps.end_after_s, ps.gap_end_s), (10.0, 30.0, 600.0));
    ps.configure(30.0);
    assert_eq!((ps.max_dt, ps.end_after_s, ps.gap_end_s), (90.0, 90.0, 600.0));

    // Trace decimation preserves <= TRACE_MAX_POINTS
    let mut tr = PortTracker::new("C1");
    let r = mk(0, 20.0, 1.0, 20.0, Some(5));
    for i in 0..(TRACE_MAX_POINTS + 20) {
        tr.update((i * 2) as f64, &r);
    }
    let s = tr.session.as_ref().unwrap();
    assert!(s.trace.len() <= TRACE_MAX_POINTS);
    assert!(s.trace_merges >= 1);

    // SettingOps send timeout -> VERIFYING -> late result binds / verify timeout -> UNKNOWN
    let mut ops = SettingOps::new();
    let op = ops.submit(SettingValue::Timer(10), "Settings", 0.0).unwrap();
    ops.start(op.seq, 1.0);
    let exp1 = ops.expire(200.0);
    assert_eq!(exp1.len(), 1);
    assert_eq!(exp1[0].state, OpState::Verifying);
    assert!(exp1[0].engine_silent);
    assert_eq!(
        ops.result_target_seq(x783_core::setting_ops::SettingKind::Timer),
        Some(op.seq)
    );
    let exp2 = ops.expire(400.0);
    assert_eq!(exp2.len(), 1);
    assert_eq!(exp2[0].state, OpState::Unknown);

    // DisplayTrace across-midnight clock_reading diff
    let tmp = TempDir::new().unwrap();
    let mut trace = DisplayTrace::new(tmp.path());
    trace.start(60.0, Map::new(), 1000.0).unwrap();
    let pc = jiff::civil::date(2026, 6, 20).at(23, 59, 0, 0);
    let mark = trace.clock_reading("00:01:00", pc, 1001.0).unwrap().unwrap();
    assert_eq!(mark["difference_s"], 120);
    let pc2 = jiff::civil::date(2026, 6, 21).at(0, 1, 0, 0);
    let mark2 = trace.clock_reading("23:59:00", pc2, 1002.0).unwrap().unwrap();
    assert_eq!(mark2["difference_s"], -120);
    trace.stop("done", 1005.0);

    // diff_state_readback & format_readback_mismatch
    let mut expect = BTreeMap::new();
    expect.insert(2usize, 80u8);
    let (wrong, others) = diff_state_readback(&[0, 58, 60, 5], &[0, 58, 60, 1], &expect);
    assert_eq!(wrong, vec![2]);
    assert_eq!(others, vec![3]);
    assert!(format_readback_mismatch(&wrong, &others, "").contains("read-back mismatch"));

    // devices::build_device_list (removed vs fresh)
    let snap = CloudAssociationSnapshot {
        account: "a".repeat(24),
        region: "america".into(),
        address: SYNTH_ADDR.into(),
        iot_id: "iot1".into(),
        generation: 1,
    };
    let list_removed = build_device_list(
        SYNTH_ADDR,
        "Desk",
        true,
        "Disconnected",
        Some(&snap),
        None,
        None,
        "none",
        "",
        None,
        Some(58),
        Some(500.0),
        Some(400.0),
    );
    assert_eq!(list_removed.len(), 1);
    assert_eq!(list_removed[0].account_source, INVENTORY_REMOVED);
    assert_eq!(list_removed[0].in_account, Some(false));
    assert!(list_removed[0].actions.contains(&ACTION_USE_BLUETOOTH.to_string()));
    assert!(!list_removed[0].actions.contains(&ACTION_REMOVE_ACCOUNT.to_string()));

    // Other device gets details only
    let other_raw = serde_json::json!({
        "productSerialNo": "030001",
        "deviceUniqueCode": "SER99",
        "deviceType": "smart_charger",
        "deviceMac": SYNTH_ADDR_2,
        "nickName": "Other"
    })
    .as_object()
    .unwrap()
    .clone();
    let list_fresh = build_device_list(
        SYNTH_ADDR,
        "Desk",
        true,
        "Connected",
        Some(&snap),
        None,
        Some(&[other_raw]),
        INVENTORY_FRESH,
        &"a".repeat(24),
        Some(1),
        Some(58),
        None,
        None,
    );
    assert_eq!(list_fresh.len(), 2);
    assert_eq!(list_fresh[1].actions, vec![ACTION_DETAILS.to_string()]);

    // config::saved_address is strictly read-only on v1 file
    let tmp_ro = TempDir::new().unwrap();
    fs::write(
        config::settings_path(tmp_ro.path()),
        json!({"address": SYNTH_ADDR}).to_string(),
    )
    .unwrap();
    assert_eq!(config::saved_address(tmp_ro.path()), SYNTH_ADDR);
    let backups = fs::read_dir(tmp_ro.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains("backup"))
        .count();
    assert_eq!(backups, 0);

    // Keep DisplayWriteRequest compile-checked
    let req = DisplayWriteRequest::Appearance {
        time_24h: true,
        clock_style: 0,
        wallpaper: "FCA4BD".into(),
    };
    assert!(matches!(req, DisplayWriteRequest::Appearance { .. }));
    let _ = Value::Null;
    let _ = BTreeSet::<String>::new();
}

#[cfg(not(debug_assertions))]
#[test]
fn release_build_always_denies_remote_reset() {
    assert!(enabled_reset_paths().is_empty());
    assert!(x783_core::journal::require_reset_enabled("bluetooth").is_err());
    assert!(x783_core::journal::require_reset_enabled("cloud").is_err());
}

// ----------------------------------------------------------------------------- Night policy refinements
#[test]
fn confirmed_night_step_restores_the_attempt_budget() {
    let z = AppZone::fixed(540, "UTC+09:00");
    let mut nc = NightController::new(z.clone());
    nc.configure(night::MODE_DARK, 22 * 60 + 30, 6 * 60 + 30, z.clone());
    nc.on_connection(true);
    let t = z.instant("2026-06-20".parse().unwrap(), 23 * 60);
    let mut at = t;
    // Two failed timer writes, then the third succeeds.
    for (status, wait) in [("failed", 70.0), ("failed", 310.0), ("confirmed", 5.0)] {
        nc.on_state(&make_state(at, 20, 5, true, "FCA4BD"), at);
        assert_eq!(nc.decide(at), Some(NightWrite::Timer(1)));
        nc.on_result(night::KIND_TIMER, status, "", at + 1.0);
        at += wait;
    }
    // The clock step must still be possible, or the screen shows the clock all night.
    nc.on_state(&make_state(at, 20, 1, true, "FCA4BD"), at);
    assert_eq!(nc.decide(at), Some(NightWrite::Clock(false)));
}

#[test]
fn a_whole_night_suspends_once_and_restores_in_the_morning() {
    let mut settings = Settings::default();
    let prof = settings.new_profile(SYNTH_ADDR, "Desk", None);
    settings.add_profile(prof, true);
    settings.active_data.night_mode = night::MODE_DARK.into();
    settings.active_data.night_start = "22:30".into();
    settings.active_data.night_end = "06:30".into();
    settings.active_data.brightness_timezone = "Asia/Tokyo".into();
    let z = AppZone::resolve("Asia/Tokyo");
    let start = z.instant("2026-06-20".parse().unwrap(), 22 * 60);
    let end = z.instant("2026-06-21".parse().unwrap(), 7 * 60);
    let mut disp = DisplayCoordinator::new(&settings, start);
    let mut dev = (5u8, true);
    let (mut quiet_on, mut quiet_off, mut writes, mut quiet) = (Vec::new(), Vec::new(), 0, false);
    let mut ctx = DisplayTickContext {
        now: start,
        conn_state: ConnState::Connected,
        is_cloud: true,
        ..Default::default()
    };
    disp.on_connection(&ctx, None);
    let mut last_read = f64::NEG_INFINITY;
    let mut t = start;
    while t < end {
        ctx.now = t;
        if !quiet && t - last_read >= 60.0 {
            last_read = t;
            disp.on_state(&make_state(t, 40, dev.0, dev.1, "FCA4BD"), &mut settings, t);
        }
        let mut pending = None;
        for eff in disp.tick(&ctx, &mut settings, None) {
            match eff {
                DisplayEffect::WriteDisplay(req) => pending = Some(req),
                DisplayEffect::SetQuiet { mode: Some(QuietMode::Dark), .. } => {
                    quiet = true;
                    quiet_on.push(t);
                }
                DisplayEffect::SetQuiet { mode: None, .. } => {
                    quiet = false;
                    last_read = f64::NEG_INFINITY;
                    quiet_off.push(t);
                }
                _ => {}
            }
        }
        if let Some(req) = pending {
            writes += 1;
            let kind = match req {
                DisplayWriteRequest::Timer(m) => {
                    dev.0 = m;
                    night::KIND_TIMER
                }
                DisplayWriteRequest::Clock(on) => {
                    dev.1 = on;
                    night::KIND_CLOCK
                }
                other => panic!("unexpected {other:?}"),
            };
            disp.on_state(&make_state(t, 40, dev.0, dev.1, "FCA4BD"), &mut settings, t);
            disp.on_display_result(kind, "confirmed", "", &ctx, &mut settings, None);
        }
        t += 1.0;
    }
    let edge_on = z.instant("2026-06-20".parse().unwrap(), 22 * 60 + 30);
    let edge_off = z.instant("2026-06-21".parse().unwrap(), 6 * 60 + 30);
    assert_eq!((quiet_on.len(), quiet_off.len(), writes), (1, 1, 4));
    assert!(quiet_on[0] - edge_on < 30.0, "dark within seconds of 22:30");
    assert_eq!(quiet_off[0], edge_off);
    assert_eq!(dev, (5, true), "daytime settings restored");
    assert!(settings.active_data.night_backup.is_none());
}

#[test]
fn continuous_policy_round_trips_and_disables_the_night_hint() {
    let mut settings = Settings::default();
    settings.active_data.night_mode = night::MODE_DARK.into();
    settings.active_data.night_start = "22:30".into();
    settings.active_data.night_end = "06:30".into();
    settings.active_data.brightness_timezone = "Asia/Tokyo".into();
    let t = AppZone::resolve("Asia/Tokyo").instant("2026-06-20".parse().unwrap(), 23 * 60);
    let disp = DisplayCoordinator::new(&settings, t);
    let ctx = DisplayTickContext { now: t, is_cloud: true, ..Default::default() };
    assert!(disp.night_pause_expected(&ctx, &settings));
    settings.active_data.night_ble_policy = night::BLE_CONTINUOUS.into();
    assert!(!disp.night_pause_expected(&ctx, &settings));
}

// ----------------------------------------------------------------------------- Transport and polling changes
fn load(ts: f64, watts: f64) -> x783_protocol::PortSnapshot {
    use x783_protocol::{PortIdentity, PortReading, PortSnapshot};
    let ports = (0..8)
        .map(|i| {
            let w = if i < 3 { watts } else { 0.0 };
            PortReading {
                identity: PortIdentity::for_record(i),
                volts: if w > 0.0 { 20.0 } else { 0.0 },
                amps: w / 20.0,
                watts: w,
                flag: u8::from(w > 0.0),
                extra_byte: Some(0),
                raw: String::new(),
            }
        })
        .collect();
    PortSnapshot { timestamp: ts, ports, total_watts: 3.0 * watts, raw_frame: "AA06".into(), warnings: Vec::new() }
}

fn via(transport: &str, cloud_poll: f64) -> x783_core::history::Acquisition {
    Settings { transport: transport.into(), cloud_poll_interval: cloud_poll, ..Default::default() }.acquisition()
}

#[test]
fn sessions_judge_an_interval_by_the_polling_its_first_reading_was_made_with() {
    // Slower polling, then faster again. Each change lands between two readings.
    let mut store = TelemetryStore::new(via("cloud", 10.0), 0.0);
    let session = |s: &TelemetryStore| s.port_states.get(0).unwrap().session.clone().unwrap();
    for t in [0.0, 13.0, 26.0] {
        store.on_ports(load(t, 40.0), false);
    }
    store.set_acquisition(via("cloud", 30.0), 27.0);
    store.on_ports(load(66.0, 40.0), false); // 40 s: a gap for the reading at 26 s
    assert_eq!((session(&store).measured_s, session(&store).unmeasured_s), (26.0, 40.0));
    store.on_ports(load(106.0, 40.0), false); // 40 s: ordinary at 30 s polling
    assert_eq!((session(&store).measured_s, session(&store).unmeasured_s), (66.0, 40.0));
    store.set_acquisition(via("cloud", 10.0), 107.0);
    store.on_ports(load(146.0, 40.0), false); // the reading at 106 s still had 90 s
    assert_eq!((session(&store).measured_s, session(&store).unmeasured_s), (106.0, 40.0));
    store.on_ports(load(186.0, 40.0), false);
    assert_eq!((session(&store).measured_s, session(&store).unmeasured_s), (106.0, 80.0));
    assert!((session(&store).energy_wh - 40.0 * 106.0 / 3600.0).abs() < 1e-9);
}

#[test]
fn a_transport_change_ends_no_session_and_alters_no_earlier_energy() {
    let mut store = TelemetryStore::new(via("cloud", 10.0), 0.0);
    let mut t = 0.0;
    let mut ended = 0;
    for round in 0..6 {
        let (kind, step) = if round % 2 == 0 { ("cloud", 13.0) } else { ("bluetooth", 2.0) };
        let before = store.port_states.clone();
        store.set_acquisition(via(kind, 10.0), t);
        store.on_status(ConnState::Disconnected, "transport switched", t, t);
        for port in 0..3 {
            // As text, since the marks for gaps in the trace are NaN
            let of = |s: &x783_core::port_state::PortStates| format!("{:?}", s.get(port).map(|p| &p.session));
            assert_eq!(of(&store.port_states), of(&before), "a change alone alters nothing");
        }
        store.on_status(ConnState::Connected, "connected", t, t);
        for _ in 0..10 {
            t += step;
            ended += store.on_ports(load(t, 60.0), false).0.len();
        }
    }
    assert_eq!(ended, 0);
    for port in 0..3 {
        let s = store.port_states.get(port).unwrap().session.clone().unwrap();
        assert_eq!(s.start, 13.0);
        assert_eq!(s.measured_s + s.unmeasured_s, t - 13.0, "all of the time is accounted for");
        // To Bluetooth the next reading came in time; to the Cloud it took 13 s, more than Bluetooth allows
        assert_eq!(s.unmeasured_s, 2.0 * 13.0);
        assert!((s.energy_wh - 60.0 * s.measured_s / 3600.0).abs() < 1e-9);
    }
}

#[test]
fn a_transport_change_leaves_the_csv_file_as_it_was() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().to_string_lossy().into_owned();
    let read = || {
        let files: Vec<_> = std::fs::read_dir(tmp.path()).unwrap().map(|f| f.unwrap().path()).collect();
        assert_eq!(files.len(), 1, "one file for both transports");
        std::fs::read_to_string(&files[0]).unwrap()
    };
    let mut store = TelemetryStore::new(via("cloud", 10.0), 0.0);
    store.apply_csv_setting(true, &dir, "T1");
    let noon = 1_781_512_200.0;
    for i in 0..4 {
        store.on_ports(load(noon + 13.0 * f64::from(i), 20.0), false);
    }
    let cloud = read();
    store.set_acquisition(via("bluetooth", 10.0), noon + 50.0);
    store.on_status(ConnState::Disconnected, "transport switched", 0.0, noon + 50.0);
    assert_eq!(read(), cloud);
    store.on_ports(load(noon + 60.0, 20.0), false);
    let both = read();
    assert!(both.starts_with(&cloud), "earlier rows are untouched");
    assert_eq!(both.lines().count(), 1 + 5, "a gap adds no row");
    let columns: std::collections::BTreeSet<_> = both.lines().map(|l| l.split(',').count()).collect();
    assert_eq!(columns.len(), 1, "every row has the columns of the header");
}

#[test]
fn new_stop_limits_move_neither_the_end_nor_the_energy_of_a_finished_charge() {
    // At 60 s polling output must be off for 180 s, at Bluetooth polling for 30 s. The change may
    // decide sooner that the charge is over, but not when it ended or what it delivered.
    let finish = |switch: bool| {
        let mut store = TelemetryStore::new(via("cloud", 60.0), 0.0);
        let mut ended = Vec::new();
        for i in 0..=5 {
            ended.extend(store.on_ports(load(60.0 * f64::from(i), 50.0), false).0);
        }
        ended.extend(store.on_ports(load(360.0, 0.0), false).0);
        if switch {
            store.set_acquisition(via("bluetooth", 60.0), 361.0);
            store.on_status(ConnState::Disconnected, "transport switched", 0.0, 361.0);
        }
        for i in 1..=6 {
            ended.extend(store.on_ports(load(360.0 + 40.0 * f64::from(i), 0.0), false).0);
        }
        assert_eq!(ended.len(), 3);
        ended.iter().map(|s| (s.start, s.end, s.energy_wh, s.peak_w)).collect::<Vec<_>>()
    };
    assert_eq!(finish(true), finish(false));
}

#[test]
fn only_missing_readings_and_suspensions_make_an_interval_unmeasured() {
    let session = |s: &TelemetryStore| {
        let s = s.port_states.get(0).unwrap().session.clone().unwrap();
        (s.measured_s, s.unmeasured_s, s.unobserved_s)
    };
    let mut store = TelemetryStore::new(via("cloud", 10.0), 0.0);
    store.on_status(ConnState::Connected, "", 0.0, 0.0);
    store.on_ports(load(0.0, 40.0), false);
    // The link is lost and back before a reading is overdue
    store.on_status(ConnState::Reconnecting, "", 5.0, 5.0);
    store.on_status(ConnState::Connected, "", 9.0, 9.0);
    store.on_ports(load(13.0, 40.0), false);
    assert_eq!(session(&store), (13.0, 0.0, 0.0));
    // Lost for longer: the readings are missing
    store.on_status(ConnState::Reconnecting, "", 20.0, 20.0);
    store.on_ports(load(53.0, 40.0), false);
    assert_eq!(session(&store), (13.0, 40.0, 0.0));
    // Missing although the link stayed up
    store.on_ports(load(93.0, 40.0), false);
    assert_eq!(session(&store), (13.0, 80.0, 0.0));
    // A short suspension is not measured either, and it is known to be planned
    store.suspend(95.0);
    store.connection.resume(100.0);
    store.on_ports(load(105.0, 40.0), false);
    assert_eq!(session(&store), (13.0, 92.0, 12.0));
    // Two readings of the same instant do not disturb the next interval
    store.on_ports(load(105.0, 40.0), false);
    store.on_ports(load(118.0, 40.0), false);
    assert_eq!(session(&store), (26.0, 92.0, 12.0));
}

// ----------------------------------------------------------------------------- Changes made by hand
#[test]
fn engine_results_are_told_apart() {
    use x783_core::app_core::ChangeStage::{self, *};
    // Texts of both engines, as in their `engine.rs`
    for (status, detail, stage) in [
        ("applying", "sending command to charger via UGREEN Cloud", Sending),
        ("confirmed", "brightness confirmed at 40%", Confirmed),
        ("busy", "another configuration change is already in progress", NotSent),
        ("failed", "not sent: the charger is not connected", NotSent),
        ("unknown", "not sent: could not read current charger state", NotSent),
        ("failed", "not connected over Bluetooth", NotSent),
        ("failed", "connection ended before the brightness change was sent", NotSent),
        ("failed", "could not read current charger state before write", NotSent),
        ("failed", "waiting for the first charger state reading (AA 01)", NotSent),
        ("failed", "charger rejected the command (status 0x01)", Refused),
        ("failed", "charger rejected brightness (status 0x02)", Refused),
        ("failed", "read-back mismatch (charger reports 80%)", Failed),
        ("unknown", "brightness read-back timed out", TimedOut),
        ("unknown", "no result from the connection", TimedOut),
        ("unknown", "acknowledged; read-back unavailable (nothing resent)", Unverified),
        ("unknown", "malformed acknowledgement from charger (nothing resent)", Unverified),
        ("unknown", "connection ended during brightness write (closed)", Unverified),
    ] {
        assert_eq!(ChangeStage::of_result(status, detail), stage, "{status}: {detail}");
    }
}

#[test]
fn a_manual_brightness_is_not_saved_or_sent_after_sleep_or_a_lost_connection() {
    use x783_core::app_core::ChangeStage;
    let mut settings = Settings::default();
    let mut disp = DisplayCoordinator::new(&settings, 1000.0);
    let mut ctx = DisplayTickContext {
        now: 1000.0,
        conn_state: ConnState::Connected,
        is_cloud: true,
        ..Default::default()
    };
    let st = make_state(1000.0, 80, 5, true, "FCA4BD");
    disp.on_connection(&ctx, None);
    disp.on_state(&st, &mut settings, 1000.0);

    // Another change is on its way: the brightness waits for it, and sleep comes in between
    let (_, effects) = disp.request_appearance(None, None, Some(10), "ui", &ctx, &mut settings, Some(&st));
    assert!(!effects.is_empty());
    let effects = disp.request_brightness(40, &ctx, &mut settings, Some(&st));
    assert!(!effects.iter().any(|e| matches!(e, DisplayEffect::WriteBrightness(_))), "one write at a time");
    assert_eq!(disp.brightness.pending_manual(), Some(40));
    assert!(settings.active_data.brightness_override.is_none(), "not saved before it is confirmed");
    disp.resync(1001.0);
    assert!(disp.brightness.pending_manual().is_none());
    let change = disp.last_change(1001.0).unwrap();
    assert_eq!(change.stage, ChangeStage::NotSent);
    assert!(change.text.contains("brightness 40%") && change.text.contains("asleep"), "{}", change.text);

    // Sent, then the connection is lost: unclear, and never sent again
    let mut disp = DisplayCoordinator::new(&settings, 2000.0);
    ctx.now = 2000.0;
    disp.on_connection(&ctx, None);
    disp.on_state(&make_state(2000.0, 80, 5, true, "FCA4BD"), &mut settings, 2000.0);
    let effects = disp.request_brightness(40, &ctx, &mut settings, Some(&st));
    assert!(effects.contains(&DisplayEffect::WriteBrightness(40)));
    ctx.conn_state = ConnState::Reconnecting;
    ctx.now = 2005.0;
    disp.on_connection(&ctx, Some(&st));
    assert_eq!(disp.last_change(2005.0).unwrap().stage, ChangeStage::Unverified);
    assert!(disp.request_brightness(20, &ctx, &mut settings, Some(&st)).is_empty());
    assert_eq!(disp.last_change(2005.0).unwrap().stage, ChangeStage::NotSent);
    ctx.conn_state = ConnState::Connected;
    for i in 0..60 {
        ctx.now = 2010.0 + f64::from(i) * 5.0;
        let fresh = make_state(ctx.now, 80, 5, true, "FCA4BD");
        let mut effects = disp.on_connection(&ctx, Some(&fresh));
        effects.extend(disp.on_state(&fresh, &mut settings, ctx.now));
        effects.extend(disp.tick(&ctx, &mut settings, Some(&fresh)));
        assert!(!effects.iter().any(|e| matches!(e, DisplayEffect::WriteBrightness(_))), "{effects:?}");
    }
}

#[test]
fn a_lost_connection_is_not_described_as_the_planned_pause() {
    let mut settings = Settings::default();
    settings.active_data.night_mode = night::MODE_DARK.into();
    settings.active_data.night_start = "22:30".into();
    settings.active_data.night_end = "06:30".into();
    settings.active_data.brightness_timezone = "Asia/Tokyo".into();
    let t = AppZone::resolve("Asia/Tokyo").instant("2026-06-20".parse().unwrap(), 23 * 60);
    let mut disp = DisplayCoordinator::new(&settings, t);
    let ctx = DisplayTickContext {
        now: t,
        conn_state: ConnState::Connected,
        is_cloud: true,
        ..Default::default()
    };
    disp.on_connection(&ctx, None);
    let dark = make_state(t, 40, 1, false, "FCA4BD");
    disp.on_state(&dark, &mut settings, t);
    disp.tick(&ctx, &mut settings, Some(&dark));
    assert!(!disp.night_can_resume(t), "nothing is held, so there is nothing to resume");
    let lost = DisplayTickContext { conn_state: ConnState::Reconnecting, now: t + 5.0, ..ctx };
    disp.on_connection(&lost, Some(&dark));
    let status = disp.monitoring_status(t + 5.0, ConnState::Reconnecting, &QuietStatus::default(), &settings);
    assert!(!status.suspended && status.reason.starts_with("No connection"), "{}", status.reason);
    assert!(status.reason.contains("not the planned pause"), "{}", status.reason);
}
