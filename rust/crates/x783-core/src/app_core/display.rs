//! UI-agnostic display coordinator: brightness schedule, night display, `setting_ops` write
//! arbitration, night quiet policy (BLE & Cloud), clock sync, and upload confirmation.
//!
//! Pure effect-producing port of `desktop/x783_dashboard/app_core/display.py`.

use std::collections::BTreeSet;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};
use x783_protocol::{SLEEP_TIME_APP_VALUES, ScreensaverConfig, StateSnapshot};

use crate::brightness::{
    self, BrightnessController, BrightnessStatus, Entry, LevelChange, NightDim, OwnLevel, SOURCE_NIGHT, UNTIL_NEXT,
    parse_time,
};
use crate::clock_init::ClockAttemptRecord;
use crate::config::{ClockLastSetting, Settings};
use crate::night::{self, DisplayState, NightController, NightStatus, NightWrite, UserChange};
use crate::setting_ops::{self, OpState, SettingKind, SettingOp, SettingOps, SettingValue};
use crate::timezone::AppZone;
use crate::transport::{ConnState, DisplayWriteRequest, QuietMode, QuietStatus};

pub const QUIET_TEST_MAX_S: f64 = 15.0 * 60.0;
/// How long a finished manual change stays on the page.
const SHOW_CONFIRMED_S: f64 = 60.0;
const SHOW_NOT_SENT_S: f64 = 120.0;
const SHOW_PROBLEM_S: f64 = 1800.0;

/// How far a change made by hand has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeStage {
    Sending,
    /// Read back from the charger, or acknowledged for the clock time.
    Confirmed,
    /// The charger answered with an error.
    Refused,
    /// Sent, but the charger reports another value.
    Failed,
    /// No answer in time. It may have been applied.
    TimedOut,
    /// An answer that does not tell. It may have been applied.
    Unverified,
    /// Never left the computer, and is not kept for later.
    NotSent,
}

impl ChangeStage {
    /// From the result of either engine (`x783-cloud` and `x783-ble`, `engine.rs`).
    pub fn of_result(status: &str, detail: &str) -> Self {
        let has = |words: &[&str]| words.iter().any(|w| detail.contains(w));
        match status {
            "applying" => Self::Sending,
            "confirmed" => Self::Confirmed,
            "busy" => Self::NotSent,
            _ if detail.starts_with("not sent")
                || has(&[
                        "not connected over Bluetooth",
                        "was sent",
                        "before write",
                        "not an X783",
                        "has not been verified",
                        "waiting for the first",
                    ]) =>
            {
                Self::NotSent
            }
            _ if has(&["rejected"]) => Self::Refused,
            _ if has(&["timed out", "timeout", "no result from the connection", "did not answer in time"]) => {
                Self::TimedOut
            }
            "unknown" => Self::Unverified,
            _ => Self::Failed,
        }
    }

    /// Whether the charger may have applied the change although nothing confirmed it.
    pub const fn is_open(self) -> bool {
        matches!(self, Self::TimedOut | Self::Unverified)
    }
}

/// The control a manual change was made with, so that its result can be shown there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Control {
    Brightness,
    Timeout,
    /// Clock on or off, its format and position.
    Clock,
    ClockSync,
    Wallpaper,
}

/// The last change made by hand with one control and what became of it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManualChange {
    pub control: Control,
    pub stage: ChangeStage,
    pub text: String,
    pub at: f64,
}

impl ManualChange {
    fn is_shown(&self, now: f64) -> bool {
        let shown = match self.stage {
            ChangeStage::Sending => f64::INFINITY,
            ChangeStage::Confirmed => SHOW_CONFIRMED_S,
            ChangeStage::NotSent => SHOW_NOT_SENT_S,
            _ => SHOW_PROBLEM_S,
        };
        now - self.at <= shown
    }
}

/// Explicit side-effects requested by [`DisplayCoordinator`] for the host/runtime to execute.
#[derive(Debug, Clone, PartialEq)]
pub enum DisplayEffect {
    WriteBrightness(u8),
    WriteDisplay(DisplayWriteRequest),
    SetQuiet { mode: Option<QuietMode>, interval_s: f64 },
    ExpectQuiet(bool),
    RequestStateRead,
    MarkPlannedGap,
    SaveSettings,
    StatusMessage { text: String, duration_ms: u32 },
    QuietChanged,
    TraceRequest { origin: String, kind: String, value: String },
    TraceNote { what: String, policy: String },
}

/// Something that happened to the display settings, for the summary of the night.
#[derive(Debug, Clone, PartialEq)]
pub struct DisplayEvent {
    pub at: f64,
    pub kind: DisplayEventKind,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayEventKind {
    /// A reading shows all settings for the night.
    NightInPlace,
    /// A reading shows the owner's settings again.
    Restored,
    /// An automatic change was confirmed by its read-back.
    Confirmed,
    /// An automatic change was refused or could not be confirmed.
    Problem,
    /// Changed by hand here, on the charger or in another app.
    Override,
    Resumed,
    ReadingsPaused,
    ReadingsResumed,
}

/// One coming change of the display settings: brightness and night together, for every view of the app.
#[derive(Debug, Clone, PartialEq)]
pub struct Upcoming {
    pub at: f64,
    /// The brightness from then on, if it changes.
    pub brightness: Option<LevelChange>,
    /// The night begins (`true`) or ends (`false`).
    pub night: Option<bool>,
}

/// Snapshot of runtime transport/connection context supplied on each coordinator call.
#[derive(Debug, Clone)]
pub struct DisplayTickContext {
    pub now: f64,
    pub conn_state: ConnState,
    pub is_cloud: bool,
    pub supports_quiet: bool,
    pub has_display_write: bool,
    pub has_brightness_write: bool,
    pub cloud_write_brightness: bool,
    pub cloud_write_timer: bool,
    pub cloud_write_clock: bool,
    pub cloud_write_appearance: bool,
    pub mode_busy: bool,
}

impl Default for DisplayTickContext {
    fn default() -> Self {
        Self {
            now: 0.0,
            conn_state: ConnState::Disconnected,
            is_cloud: false,
            supports_quiet: true,
            has_display_write: true,
            has_brightness_write: true,
            cloud_write_brightness: true,
            cloud_write_timer: true,
            cloud_write_clock: true,
            cloud_write_appearance: true,
            mode_busy: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplaySnapshot {
    pub brightness: BrightnessStatus,
    pub night: NightStatus,
    pub quiet_mode: Option<String>,
    pub monitoring_paused: bool,
    pub appearance_busy: bool,
    pub appearance_status: String,
    pub clock_sync_busy: bool,
    pub clock_info: Option<ClockAttemptRecord>,
}

/// Why routine charger readings are (not) running, for status text and diagnostics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MonitoringStatus {
    /// `dark`, `sample` or `continuous`: the configured policy for Screen off nights.
    pub policy: String,
    /// No routine query is being sent right now.
    pub suspended: bool,
    /// Periodic sampling is in a reading burst right now.
    pub sampling_now: bool,
    /// When readings are expected again (next sample, or the end of the night window).
    pub resume_at: Option<f64>,
    pub reason: String,
}

/// What is known about the charger's screen, kept apart by strength of evidence.
/// No protocol reply reports whether the LCD is lit, so `physical` never claims an observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayEvidence {
    pub requested: String,
    pub acknowledged: String,
    pub reported: String,
    pub physical: String,
}

#[derive(Debug)]
pub struct DisplayCoordinator {
    pub brightness: BrightnessController,
    pub night: NightController,
    pub setting_ops: SettingOps,
    pub clock_info: Option<ClockAttemptRecord>,
    pub manual_clock_pending: bool,
    appearance_done: Vec<String>,
    appearance_note: String,
    pub appearance_status: String,
    pub quiet_mode: Option<String>,
    pub quiet_interval: u16,
    /// `(policy: "dark"|"sample", interval_min, expires_at_epoch)`
    pub quiet_test: Option<(String, u16, f64)>,
    pub quiet_unexpected_logged: f64,
    /// Last display write the engine confirmed (`words`, epoch seconds).
    pub last_confirmed: Option<(String, f64)>,
    /// When routine readings were last suspended.
    pub suspended_since: Option<f64>,
    /// At most one for each control, the latest last.
    changes: Vec<ManualChange>,
    events: Vec<DisplayEvent>,
    night_in_place: bool,
    /// Brightness sent by hand that got no clear result, and since when a reading can settle it.
    open_brightness: Option<(u8, f64)>,
    /// Short name of the appearance change under way: one command carries several settings.
    appearance_words: String,
    undo: Vec<(u64, UserChange)>,
}

impl DisplayCoordinator {
    pub fn new(settings: &Settings, now: f64) -> Self {
        let clock_info = settings.active_data.clock_last.as_ref().map(|cl| ClockAttemptRecord {
            reason: cl.reason.clone(),
            status: cl.status.clone(),
            detail: cl.detail.clone(),
            at: cl.at,
            offset: cl.offset,
            sent: cl.sent.clone(),
            transport: cl.transport.clone(),
        });
        let mut coord = Self {
            brightness: BrightnessController::default(),
            night: NightController::default(),
            setting_ops: SettingOps::new(),
            clock_info,
            manual_clock_pending: false,
            appearance_done: Vec::new(),
            appearance_note: String::new(),
            appearance_status: String::new(),
            quiet_mode: None,
            quiet_interval: 0,
            quiet_test: None,
            quiet_unexpected_logged: 0.0,
            last_confirmed: None,
            suspended_since: None,
            changes: Vec::new(),
            events: Vec::new(),
            night_in_place: false,
            open_brightness: None,
            appearance_words: String::new(),
            undo: Vec::new(),
        };
        coord.configure(settings, now);
        coord
    }

    pub fn configure(&mut self, settings: &Settings, now: f64) {
        let d = &settings.active_data;
        let zone = AppZone::resolve(&d.brightness_timezone);
        let sched_vals: Vec<serde_json::Value> = d
            .brightness_schedule
            .iter()
            .map(|e| serde_json::json!({ "time": e.time, "level": e.level }))
            .collect();
        self.brightness.configure(
            brightness::parse_entries(&sched_vals),
            d.brightness_schedule_enabled,
            zone.clone(),
        );
        if self.brightness.pending_manual().is_none() {
            self.brightness.override_state = d.brightness_override.clone();
        }
        self.configure_night(settings, zone, now);
    }

    pub fn configure_night(&mut self, settings: &Settings, zone: AppZone, now: f64) {
        let d = &settings.active_data;
        let start = parse_time(&d.night_start).unwrap_or(22 * 60 + 30);
        let end = parse_time(&d.night_end).unwrap_or(6 * 60 + 30);
        self.night.configure(&d.night_mode, start, end, zone);
        self.configure_dim(settings);
        self.brightness.own = d.night_brightness_backup.as_ref().filter(|v| of_charger(v, &d.address)).and_then(OwnLevel::from_json);

        self.night.backup =
            d.night_backup.as_ref().filter(|v| of_charger(v, &d.address)).and_then(DisplayState::from_json);

        if let Some(ref h) = d.night_hold {
            let same_mode = h.get("mode").and_then(|v| v.as_str()) == Some(d.night_mode.as_str());
            let same_start = h.get("start").and_then(|v| v.as_str()) == Some(d.night_start.as_str());
            let same_end = h.get("end").and_then(|v| v.as_str()) == Some(d.night_end.as_str());
            let same_addr = h
                .get("address")
                .and_then(|v| v.as_str())
                .is_none_or(|a| a == d.address);
            if same_mode
                && same_start
                && same_end
                && same_addr
                && let Some(until) = h.get("until").and_then(|v| v.as_f64())
                && until > now
            {
                self.night.hold_until = Some(until);
            }
        }
        self.night.clock_sync_enabled = d.clock_sync_enabled;
        self.night.clock_sync_last = d.clock_sync_last;
        self.night.clock_sync_attempt = d.clock_sync_attempt;
        self.night.clock_sync_attempt_result = d.clock_sync_attempt_result.clone();
    }

    /// Dimming belongs to the clock at night and only happens if the owner switched it on.
    fn configure_dim(&mut self, settings: &Settings) {
        let d = &settings.active_data;
        self.brightness.dim = (d.night_dim_enabled && self.night.mode == night::MODE_CLOCK).then_some(NightDim {
            level: d.night_dim_level,
            start: self.night.start,
            end: self.night.end,
        });
        self.night_in_place = false;
    }

    /// Windows has changed to another time zone. Nothing else about the schedules changes.
    pub fn follow_system_zone(&mut self) -> bool {
        self.brightness.zone.system && self.set_zone(AppZone::resolve(""))
    }

    pub fn set_zone(&mut self, zone: AppZone) -> bool {
        if zone.name == self.brightness.zone.name {
            return false;
        }
        self.brightness.zone = zone.clone();
        self.night.zone = zone;
        true
    }

    /// Change the dimming of the clock at night. It applies at once if it is night.
    pub fn set_night_dim(&mut self, on: bool, level: u8, settings: &mut Settings, now: f64) -> Vec<DisplayEffect> {
        if !self.brightness.allowed_levels.contains(&level) {
            return Vec::new();
        }
        let d = &mut settings.active_data;
        (d.night_dim_enabled, d.night_dim_level) = (on, level);
        self.brightness.resume_night(now);
        self.configure_dim(settings);
        self.sync_settings_from_controllers(settings, now);
        vec![DisplayEffect::SaveSettings]
    }

    /// Save another schedule or time zone. The rules are those of [`crate::schedule_edit`].
    pub fn set_schedule(
        &mut self,
        entries: &[Entry],
        timezone: &str,
        settings: &mut Settings,
        now: f64,
    ) -> Vec<DisplayEffect> {
        self.sync_settings_from_controllers(settings, now);
        settings.active_data.brightness_schedule = brightness::entries_to_settings(entries);
        settings.active_data.brightness_timezone = timezone.trim().to_string();
        self.configure(settings, now);
        vec![DisplayEffect::SaveSettings]
    }

    /// Save another night window.
    pub fn set_night_window(
        &mut self,
        start: u16,
        end: u16,
        settings: &mut Settings,
        now: f64,
    ) -> Vec<DisplayEffect> {
        self.sync_settings_from_controllers(settings, now);
        let hhmm = |minute| Entry { minute, level: 0 }.time_text();
        settings.active_data.night_start = hhmm(start);
        settings.active_data.night_end = hhmm(end);
        settings.active_data.night_hold = None;
        self.configure(settings, now);
        vec![DisplayEffect::SaveSettings]
    }

    /// Let the whole night schedule apply again after a change by hand.
    pub fn resume_night(&mut self, now: f64) {
        let held = self.night_can_resume(now);
        if self.brightness.night_override(now).is_some() {
            self.forget_pending_brightness(now);
        }
        self.brightness.resume_night(now);
        self.night.resume_schedule();
        if held {
            self.event(DisplayEventKind::Resumed, "Night schedule resumed", now);
        }
    }

    /// Let the brightness schedule apply again after a change by hand.
    pub fn resume_brightness(&mut self, now: f64) {
        self.forget_pending_brightness(now);
        self.brightness.resume_schedule();
    }

    /// The owner takes back a manual level before its result is known.
    fn forget_pending_brightness(&mut self, now: f64) {
        let Some(level) = self.brightness.pending_manual() else { return };
        if self.brightness.in_flight.is_some_and(|(sent, _)| sent == level) {
            self.open_brightness = Some((level, now));
        } else {
            self.changes.retain(|c| c.control != Control::Brightness);
        }
    }

    fn event(&mut self, kind: DisplayEventKind, text: &str, at: f64) {
        self.events.push(DisplayEvent { at, kind, text: text.to_string() });
    }

    /// What has happened since the last call.
    pub fn take_events(&mut self) -> Vec<DisplayEvent> {
        std::mem::take(&mut self.events)
    }

    /// Everything that is going to change within 24 hours, for what is configured now.
    pub fn upcoming(&self, now: f64) -> Vec<Upcoming> {
        let mut out: Vec<Upcoming> = self
            .brightness
            .upcoming(now)
            .into_iter()
            .map(|c| Upcoming { at: c.at, brightness: Some(c), night: None })
            .collect();
        if self.night.mode != night::MODE_OFF && self.night.start != self.night.end {
            let mut t = now;
            loop {
                let (inside, edge) = self.night.window(t);
                if edge > now + 86400.0 {
                    break;
                }
                match out.iter_mut().find(|u| u.at == edge) {
                    Some(u) => u.night = Some(!inside),
                    None => out.push(Upcoming { at: edge, brightness: None, night: Some(!inside) }),
                }
                t = edge;
            }
        }
        out.sort_by(|a, b| a.at.total_cmp(&b.at));
        out
    }

    pub fn sync_settings_from_controllers(&mut self, settings: &mut Settings, now: f64) -> bool {
        let mut changed = false;
        if self.brightness.take_changed() {
            settings.active_data.brightness_override = self.brightness.persisted_override();
            let address = settings.active_data.address.clone();
            settings.active_data.night_brightness_backup = self.brightness.own.map(|own| {
                let mut v = own.to_json();
                v["address"] = serde_json::Value::String(address);
                v
            });
            changed = true;
        }
        if self.night.take_changed() {
            let addr = settings.active_data.address.clone();
            settings.active_data.night_backup = self.night.backup.as_ref().map(|b| {
                let mut m = b.to_json_map();
                if let Some(obj) = m.as_object_mut() {
                    obj.insert("address".into(), serde_json::Value::String(addr.clone()));
                }
                m
            });
            settings.active_data.night_hold = self
                .night
                .hold_until
                .filter(|&u| u > now)
                .map(|until| {
                    serde_json::json!({
                        "until": until,
                        "address": addr,
                        "mode": settings.active_data.night_mode,
                        "start": settings.active_data.night_start,
                        "end": settings.active_data.night_end,
                    })
                });
            settings.active_data.clock_sync_last = self.night.clock_sync_last;
            settings.active_data.clock_sync_attempt = self.night.clock_sync_attempt;
            settings.active_data.clock_sync_attempt_result =
                self.night.clock_sync_attempt_result.clone();
            changed = true;
        }
        changed
    }

    pub fn set_night_mode(
        &mut self,
        mode: &str,
        settings: &mut Settings,
        now: f64,
    ) -> (bool, Vec<DisplayEffect>) {
        if night::mode_label(mode).is_none() || mode == settings.active_data.night_mode {
            return (false, Vec::new());
        }
        settings.active_data.night_mode = mode.to_string();
        let start = self.night.start;
        let end = self.night.end;
        let zone = self.night.zone.clone();
        self.night.configure(mode, start, end, zone);
        self.brightness.resume_night(now);
        self.configure_dim(settings);
        settings.active_data.night_hold = None;
        self.sync_settings_from_controllers(settings, now);
        (true, vec![DisplayEffect::SaveSettings])
    }

    pub fn on_connection(
        &mut self,
        ctx: &DisplayTickContext,
        last_state: Option<&StateSnapshot>,
    ) -> Vec<DisplayEffect> {
        let writable_bright = ctx.conn_state == ConnState::Connected
            && (!ctx.is_cloud || ctx.cloud_write_brightness);
        let writable_night = ctx.conn_state == ConnState::Connected
            && (!ctx.is_cloud || (ctx.cloud_write_timer && ctx.cloud_write_clock));
        if ctx.conn_state != ConnState::Connected {
            self.abandon_brightness("the connection was interrupted", ctx.now);
            self.open_brightness = None;
            if std::mem::take(&mut self.manual_clock_pending) {
                self.note(
                    Control::ClockSync,
                    ChangeStage::Unverified,
                    "Unable to verify the charger clock: the connection was interrupted. It is not sent again.",
                    ctx.now,
                );
            }
        }
        self.brightness.on_connection(writable_bright);
        self.night.on_connection(writable_night);

        let mut effects = Vec::new();
        if ctx.conn_state != ConnState::Connected {
            let dropped = self
                .setting_ops
                .drop_queued("the connection was interrupted", ctx.now);
            for op in dropped {
                self.report_op(&op, last_state, &mut effects);
            }
        }
        effects
    }

    pub fn on_clock_init(
        &mut self,
        info: ClockAttemptRecord,
        settings: &mut Settings,
    ) -> (Option<String>, Vec<DisplayEffect>) {
        let mut effects = Vec::new();
        self.clock_info = Some(info.clone());
        if matches!(info.status.as_str(), "accepted" | "failed" | "unknown") && info.at > 0.0 {
            settings.active_data.clock_last = Some(ClockLastSetting {
                at: info.at,
                status: info.status.clone(),
                reason: info.reason.clone(),
                transport: info.transport.clone(),
                detail: info.detail.clone(),
                offset: info.offset,
                sent: info.sent.clone(),
            });
            effects.push(DisplayEffect::SaveSettings);
        }
        if info.reason == "manual" {
            self.manual_clock_pending = false;
            let msg = match info.status.as_str() {
                "accepted" => "Charger clock set; the charger acknowledged it.".to_string(),
                "failed" => format!("The charger clock was not set: {}", info.detail),
                "unknown" => {
                    "The charger did not acknowledge the clock command; it was not sent again."
                        .to_string()
                }
                _ => String::new(),
            };
            let stage = match info.status.as_str() {
                "accepted" => Some(ChangeStage::Confirmed),
                "failed" => Some(ChangeStage::Failed),
                "unknown" => Some(ChangeStage::Unverified),
                _ => None,
            };
            if let Some(stage) = stage {
                self.note(Control::ClockSync, stage, &msg, info.at);
            }
            effects.push(DisplayEffect::StatusMessage {
                text: msg.clone(),
                duration_ms: 10_000,
            });
            return (Some(msg), effects);
        }
        (None, effects)
    }

    pub fn can_request_clock_sync(
        &self,
        conn_state: ConnState,
        has_state: bool,
    ) -> Result<(), &'static str> {
        if conn_state != ConnState::Connected || !has_state {
            return Err("the charger is not connected yet");
        }
        if self.setting_ops.busy() {
            return Err("another charger setting is being applied");
        }
        Ok(())
    }

    /// Why no setting can be changed by hand right now. Nothing is kept for a later connection.
    pub fn manual_blocked(
        &self,
        ctx: &DisplayTickContext,
        last_state: Option<&StateSnapshot>,
    ) -> Option<&'static str> {
        if ctx.conn_state != ConnState::Connected {
            return Some("the charger is not connected");
        }
        if last_state.is_none() {
            return Some("the charger's settings have not been read yet");
        }
        None
    }

    fn note(&mut self, control: Control, stage: ChangeStage, text: &str, now: f64) {
        self.changes.retain(|c| c.control != control);
        self.changes.push(ManualChange { control, stage, text: text.to_string(), at: now });
    }

    /// A manual change that was refused before it reached this coordinator.
    pub fn note_not_sent(&mut self, control: Control, what: &str, why: &str, now: f64) {
        self.note(control, ChangeStage::NotSent, &format!("Not sent: {what}. Reason: {why}."), now);
    }

    /// The charger clock was asked for by hand and the connection took the request.
    pub fn note_clock_requested(&mut self, now: f64) {
        self.manual_clock_pending = true;
        self.note(Control::ClockSync, ChangeStage::Sending, "Sending the time of this PC to the charger…", now);
    }

    /// The last manual change, as long as it is of interest.
    pub fn last_change(&self, now: f64) -> Option<&ManualChange> {
        self.changes.last().filter(|c| c.is_shown(now))
    }

    /// The last change made with one control, as long as it is of interest.
    pub fn change_of(&self, control: Control, now: f64) -> Option<&ManualChange> {
        self.changes.iter().find(|c| c.control == control && c.is_shown(now))
    }

    /// Change the brightness by hand: sent now, or not at all.
    pub fn request_brightness(
        &mut self,
        level: u8,
        ctx: &DisplayTickContext,
        settings: &mut Settings,
        last_state: Option<&StateSnapshot>,
    ) -> Vec<DisplayEffect> {
        let what = format!("brightness {level}%");
        if let Some(why) = self.manual_blocked(ctx, last_state) {
            self.note_not_sent(Control::Brightness, &what, why, ctx.now);
            return Vec::new();
        }
        if !self.brightness.allowed_levels.contains(&level) {
            self.note_not_sent(Control::Brightness, &what, "this level is not supported", ctx.now);
            return Vec::new();
        }
        self.open_brightness = None;
        self.brightness.set_manual(level, UNTIL_NEXT, ctx.now);
        self.note(Control::Brightness, ChangeStage::Sending, &format!("Sending {what} to the charger…"), ctx.now);
        let mut effects = Vec::new();
        // While another change is on its way, `tick` sends it as soon as that one is finished
        if !self.writes_busy(ctx.mode_busy) && self.brightness.begin_manual_write(level, ctx.now) {
            effects.push(DisplayEffect::TraceRequest {
                origin: "owner".into(),
                kind: "brightness".into(),
                value: level.to_string(),
            });
            effects.push(DisplayEffect::WriteBrightness(level));
        }
        if self.sync_settings_from_controllers(settings, ctx.now) {
            effects.push(DisplayEffect::SaveSettings);
        }
        effects
    }

    /// Brightness sent by hand whose result is still unclear.
    pub fn open_brightness(&self) -> Option<u8> {
        self.open_brightness.map(|(level, _)| level)
    }

    /// Give up a manual brightness that is not confirmed, so that it cannot be sent later.
    fn abandon_brightness(&mut self, why: &str, now: f64) {
        if let Some((level, sent)) = self.brightness.abandon_manual() {
            self.note_brightness_given_up(level, sent, why, now);
        }
    }

    fn note_brightness_given_up(&mut self, level: u8, sent: bool, why: &str, now: f64) {
        if sent {
            self.note(
                Control::Brightness,
                ChangeStage::Unverified,
                &format!("Unable to verify brightness {level}%: {why}. It is not sent again."),
                now,
            );
        } else {
            self.note_not_sent(Control::Brightness, &format!("brightness {level}%"), why, now);
        }
    }

    /// A reading settles a brightness whose result was unclear.
    fn settle_open_brightness(&mut self, reported: Option<u8>, stamp: f64, now: f64) {
        let (Some((level, since)), Some(got)) = (self.open_brightness, reported) else { return };
        if stamp < since {
            return;
        }
        self.open_brightness = None;
        if got == level {
            self.note(Control::Brightness, ChangeStage::Confirmed, &format!("Charger confirmed: brightness {level}%."), now);
        } else {
            self.note(
                Control::Brightness,
                ChangeStage::Failed,
                &format!("Not applied: brightness {level}%. The charger reports {got}%."),
                now,
            );
        }
    }

    fn control_of(&self, op: &SettingOp) -> Control {
        match op.kind {
            SettingKind::Timer => Control::Timeout,
            SettingKind::Appearance if self.appearance_words == "wallpaper" => Control::Wallpaper,
            _ => Control::Clock,
        }
    }

    fn change_words(&self, op: &SettingOp) -> String {
        match op.kind {
            SettingKind::Appearance if !self.appearance_words.is_empty() => self.appearance_words.clone(),
            _ => op.words(),
        }
    }

    pub fn appearance_supported(
        &self,
        ctx: &DisplayTickContext,
        last_state: Option<&StateSnapshot>,
    ) -> Option<&'static str> {
        if !ctx.has_display_write {
            return Some("not available in this mode");
        }
        if ctx.is_cloud && !(ctx.cloud_write_appearance || ctx.cloud_write_clock) {
            return Some("this connection cannot change display settings");
        }
        let st = match (ctx.conn_state == ConnState::Connected, last_state) {
            (true, Some(s)) => s,
            _ => return Some("connect to the charger to read its display settings"),
        };
        if st.screensaver.is_none() {
            return Some("this charger does not report display appearance settings");
        }
        None
    }

    pub fn timer_supported(
        &self,
        ctx: &DisplayTickContext,
        last_state: Option<&StateSnapshot>,
    ) -> Option<&'static str> {
        if !ctx.has_display_write {
            return Some("not available in this mode");
        }
        if ctx.is_cloud && !ctx.cloud_write_timer {
            return Some("this connection cannot change the screen timeout");
        }
        let st = match (ctx.conn_state == ConnState::Connected, last_state) {
            (true, Some(s)) => s,
            _ => return Some("connect to the charger to read its screen timeout"),
        };
        if st.sleep_time.is_none() {
            return Some("this charger does not report a screen timeout");
        }
        None
    }

    pub fn appearance_busy(&self) -> bool {
        self.setting_ops.busy()
    }

    pub fn setting_active(&self, kind: SettingKind) -> Option<&SettingOp> {
        self.setting_ops.active(Some(kind))
    }

    pub fn requested_screensaver(&self, cfg: Option<&ScreensaverConfig>) -> Option<ScreensaverConfig> {
        self.setting_ops.overlay(cfg)
    }

    pub fn settings_status_text(&self) -> String {
        let Some(op) = self.setting_ops.active(None) else {
            return self.appearance_status.clone();
        };
        if op.state == OpState::Verifying {
            return format!(
                "Not confirmed yet: {} ({}). Checking what the charger reports; nothing is sent again.",
                op.words(),
                op.detail
            );
        }
        let dt = TimeZone::system().to_datetime(
            Timestamp::from_second(op.created.floor() as i64).unwrap_or(Timestamp::UNIX_EPOCH),
        );
        let when = format!("{:02}:{:02}:{:02}", dt.hour(), dt.minute(), dt.second());
        format!(
            "Applying to charger… {} (saved {when}). Settings shows it until the charger confirms it.",
            op.words()
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn request_appearance(
        &mut self,
        clock_on: Option<bool>,
        appearance: Option<(bool, u8, String)>,
        timer: Option<u8>,
        source: &str,
        ctx: &DisplayTickContext,
        settings: &mut Settings,
        last_state: Option<&StateSnapshot>,
    ) -> (String, Vec<DisplayEffect>) {
        if (clock_on.is_some() || appearance.is_some())
            && let Some(why) = self.appearance_supported(ctx, last_state)
        {
            self.appearance_status = format!("Not sent: {why}");
            let what = clock_on.map_or_else(
                || "the appearance".to_string(),
                |on| format!("clock {}", if on { "on" } else { "off" }),
            );
            let control = match (&appearance, last_state.and_then(|s| s.screensaver.as_ref())) {
                (Some(a), Some(c)) if a.2 != c.wallpaper => Control::Wallpaper,
                _ => Control::Clock,
            };
            self.note_not_sent(control, &what, why, ctx.now);
            return (self.appearance_status.clone(), Vec::new());
        }
        if timer.is_some()
            && let Some(why) = self.timer_supported(ctx, last_state)
        {
            self.appearance_status = format!("Not sent: {why}");
            let mins = timer.unwrap_or_default();
            self.note_not_sent(Control::Timeout, &format!("screen timeout {}", setting_ops::timeout_words(mins)), why, ctx.now);
            return (self.appearance_status.clone(), Vec::new());
        }

        let mut refused = Vec::new();
        let mut queued = 0usize;
        let mut asked = if timer.is_some() { Control::Timeout } else { Control::Clock };

        if let Some(mins) = timer {
            if !SLEEP_TIME_APP_VALUES.contains(&mins) {
                self.appearance_status = format!(
                    "Not sent: {mins} is not a screen timeout the charger supports"
                );
                return (self.appearance_status.clone(), Vec::new());
            }
            match self
                .setting_ops
                .submit(SettingValue::Timer(mins), source, ctx.now)
            {
                Ok(op) => {
                    queued += 1;
                    let change = self.night.user_set_timer(mins, ctx.now);
                    self.undo.push((op.seq, change));
                }
                Err(reason) => refused.push(reason),
            }
        }
        if let Some(on) = clock_on {
            match self
                .setting_ops
                .submit(SettingValue::Clock(on), source, ctx.now)
            {
                Ok(op) => {
                    queued += 1;
                    let change = self.night.user_set_clock(on, ctx.now);
                    self.undo.push((op.seq, change));
                    self.appearance_note = self.night.clock_note(on, ctx.now);
                }
                Err(reason) => refused.push(reason),
            }
        }
        if let Some((time_24h, clock_style, wallpaper)) = appearance {
            let now_set = last_state.and_then(|s| s.screensaver.as_ref());
            let words = match self.setting_ops.overlay(now_set) {
                Some(c) if c.wallpaper != wallpaper => "wallpaper",
                Some(c) if c.clock_style != clock_style && clock_style == 1 => "clock on the left",
                Some(c) if c.clock_style != clock_style => "clock in the centre",
                Some(c) if c.time_24h != time_24h && time_24h => "24-hour clock",
                Some(c) if c.time_24h != time_24h => "12-hour clock",
                _ => "wallpaper and clock layout",
            };
            if words == "wallpaper" {
                asked = Control::Wallpaper;
            }
            if self.setting_ops.active(Some(SettingKind::Appearance)).is_none() {
                self.appearance_words = words.into();
            }
            match self.setting_ops.submit(
                SettingValue::Appearance {
                    time_24h,
                    clock_style,
                    wallpaper,
                },
                source,
                ctx.now,
            ) {
                Ok(_) => queued += 1,
                Err(reason) => refused.push(reason),
            }
        }

        if queued == 0 {
            self.appearance_status = if refused.is_empty() {
                String::new()
            } else {
                format!("Not sent: {}", refused.join("; "))
            };
            if !refused.is_empty() {
                self.note(
                    asked,
                    ChangeStage::NotSent,
                    &format!("Not sent: {}. Try again when it is finished.", refused.join("; ")),
                    ctx.now,
                );
            }
            return (self.appearance_status.clone(), Vec::new());
        }
        if clock_on.is_none() {
            self.appearance_note.clear();
        }
        self.appearance_status = if refused.is_empty() {
            "Sending to the charger…".to_string()
        } else {
            format!("Sending to the charger… ({})", refused.join("; "))
        };
        let what = self.setting_ops.ops.last().map(|op| self.change_words(op)).unwrap_or_default();
        self.note(asked, ChangeStage::Sending, &format!("Sending to the charger: {what}…"), ctx.now);
        let effects = self.tick(ctx, settings, last_state);
        (self.appearance_status.clone(), effects)
    }

    pub fn on_display_result(
        &mut self,
        kind: &str,
        status: &str,
        detail: &str,
        ctx: &DisplayTickContext,
        settings: &mut Settings,
        last_state: Option<&StateSnapshot>,
    ) -> Vec<DisplayEffect> {
        if status == "confirmed" {
            let words = match (kind, self.night.in_flight.as_ref().map(|(w, _)| w)) {
                (night::KIND_TIMER, Some(NightWrite::Timer(m))) => format!("screen timeout {m} min"),
                (night::KIND_CLOCK, Some(NightWrite::Clock(on))) => {
                    format!("clock {}", if *on { "on" } else { "off" })
                }
                _ => format!("{kind} change"),
            };
            self.last_confirmed = Some((words, ctx.now));
        }
        self.automatic_result(kind, status, detail, ctx.now);
        let parsed_kind = match kind {
            "clock" => Some(SettingKind::Clock),
            "appearance" => Some(SettingKind::Appearance),
            "timer" => Some(SettingKind::Timer),
            _ => None,
        };
        if let Some(sk) = parsed_kind
            && let Some(seq) = self.setting_ops.result_target_seq(sk)
        {
            let mut effects = Vec::new();
            if status == "applying" {
                if let Some(op) = self.setting_ops.ops.iter().find(|o| o.seq == seq) {
                    self.appearance_status = format!("Applying to charger… {}", op.words());
                    effects.push(DisplayEffect::StatusMessage {
                        text: self.appearance_status.clone(),
                        duration_ms: 0,
                    });
                }
                return effects;
            }
            if let Some(op) = self.setting_ops.finish(seq, status, detail, ctx.now) {
                self.report_op(&op, last_state, &mut effects);
            }
            effects.extend(self.tick(ctx, settings, last_state));
            return effects;
        }
        self.night.on_result(kind, status, detail, ctx.now);
        let mut effects = Vec::new();
        if self.sync_settings_from_controllers(settings, ctx.now) {
            effects.push(DisplayEffect::SaveSettings);
        }
        effects
    }

    pub fn on_brightness_result(
        &mut self,
        level: u8,
        status: &str,
        detail: &str,
        ctx: &DisplayTickContext,
        settings: &mut Settings,
        last_state: Option<&StateSnapshot>,
    ) -> Vec<DisplayEffect> {
        let mut effects = Vec::new();
        let by_hand = self.brightness.pending_manual() == Some(level)
            || self.open_brightness.is_some_and(|(open, _)| open == level);
        self.brightness.on_result(level, status, detail, ctx.now);
        if !by_hand {
            self.automatic_event(&format!("brightness {level}%"), status, detail, ctx.now);
        } else if status == "confirmed" {
            self.event(DisplayEventKind::Override, &format!("Changed by hand: brightness {level}%"), ctx.now);
        }
        if by_hand && status != "applying" {
            let stage = ChangeStage::of_result(status, detail);
            // One attempt only, like every other manual setting. The schedule keeps its own retries
            self.brightness.abandon_manual();
            self.open_brightness = stage.is_open().then_some((level, ctx.now));
            let what = format!("brightness {level}%");
            match stage {
                ChangeStage::NotSent => self.note_not_sent(Control::Brightness, &what, plain_reason(detail), ctx.now),
                _ => {
                    let shows = match self.brightness.device_level {
                        Some(got) if !stage.is_open() && stage != ChangeStage::Confirmed => {
                            format!(" The charger reports {got}%.")
                        }
                        _ => String::new(),
                    };
                    self.note(Control::Brightness, stage, &format!("{}{shows}", stage_text(stage, &what)), ctx.now);
                }
            }
            if self.sync_settings_from_controllers(settings, ctx.now) {
                effects.push(DisplayEffect::SaveSettings);
            }
        }
        if self.setting_ops.next_queued().is_some() && self.brightness.in_flight.is_none() {
            effects.extend(self.tick(ctx, settings, last_state));
        }
        effects
    }

    /// Note the outcome of a change made by a schedule. Changes by hand are noted with their control.
    fn automatic_result(&mut self, kind: &str, status: &str, detail: &str, now: f64) {
        let what = match self.night.in_flight.as_ref().map(|(w, _)| w) {
            Some(NightWrite::Timer(m)) if kind == night::KIND_TIMER => {
                format!("screen timeout {}", setting_ops::timeout_words(*m))
            }
            Some(NightWrite::Clock(on)) if kind == night::KIND_CLOCK => {
                format!("clock {}", if *on { "on" } else { "off" })
            }
            _ => return,
        };
        self.automatic_event(&what, status, detail, now);
    }

    fn automatic_event(&mut self, what: &str, status: &str, detail: &str, now: f64) {
        match ChangeStage::of_result(status, detail) {
            ChangeStage::Sending => {}
            ChangeStage::Confirmed => self.event(DisplayEventKind::Confirmed, &format!("Confirmed: {what}"), now),
            stage => {
                let text = stage_text(stage, what);
                let first = text.split_inclusive(". ").next().unwrap_or(&text).trim_end();
                self.event(DisplayEventKind::Problem, first.trim_end_matches('.'), now);
            }
        }
    }

    fn brightness_reported(&mut self, level: Option<u8>, stamp: f64, now: f64) {
        let wanted = self.brightness.pending_manual();
        self.brightness.on_device_level(level, stamp);
        if let (Some(wanted), None, Some(got)) = (wanted, self.brightness.pending_manual(), level) {
            self.open_brightness = Some((wanted, stamp));
            self.settle_open_brightness(Some(got), stamp, now);
        } else {
            self.settle_open_brightness(level, stamp, now);
        }
    }

    pub fn on_brightness_report(&mut self, level: u8, ts: f64, settings: &mut Settings) -> Vec<DisplayEffect> {
        self.brightness_reported(Some(level), ts, ts);
        if self.sync_settings_from_controllers(settings, ts) {
            vec![DisplayEffect::SaveSettings]
        } else {
            Vec::new()
        }
    }

    pub fn on_state(
        &mut self,
        st: &StateSnapshot,
        settings: &mut Settings,
        now: f64,
    ) -> Vec<DisplayEffect> {
        let mut effects = Vec::new();
        if self.confirm_uploads(st, settings) {
            effects.push(DisplayEffect::SaveSettings);
        }
        let before = (self.night.backup.is_some() || self.brightness.own.is_some(), self.night.hold_until);
        let set_at = self.brightness.override_state.as_ref().map(|o| o.set_at);
        self.brightness_reported(st.brightness, st.timestamp, now);
        self.night.on_state(st, st.timestamp);
        let elsewhere = self
            .brightness
            .override_state
            .as_ref()
            .is_some_and(|o| o.source == brightness::SOURCE_EXTERNAL && Some(o.set_at) != set_at);
        if elsewhere || (self.night.hold_until.is_some() && self.night.hold_until != before.1) {
            self.event(DisplayEventKind::Override, "Changed on the charger or in another app", st.timestamp);
        }
        if before.0 && self.night.backup.is_none() && self.brightness.own.is_none() {
            self.event(DisplayEventKind::Restored, "Your own settings are back", st.timestamp);
        }
        let in_place = self.night_in_place_at(st.timestamp);
        if in_place && !self.night_in_place {
            self.event(DisplayEventKind::NightInPlace, "The charger reported all night settings", st.timestamp);
        }
        self.night_in_place = in_place;
        if self.sync_settings_from_controllers(settings, now) {
            effects.push(DisplayEffect::SaveSettings);
        }
        let done = self.setting_ops.on_state(
            st.screensaver.as_ref(),
            st.timestamp,
            st.sleep_time,
            now,
        );
        for op in done {
            self.report_op(&op, Some(st), &mut effects);
        }
        effects
    }

    pub fn confirm_uploads(&self, st: &StateSnapshot, settings: &mut Settings) -> bool {
        let Some(ref sc) = st.screensaver else {
            return false;
        };
        let stored: BTreeSet<&str> = sc.stored.iter().map(String::as_str).collect();
        let mut changed = false;
        for entry in &mut settings.active_data.custom_wallpapers {
            if matches!(entry.state.as_str(), "reported" | "registered")
                && stored.contains(entry.id.as_str())
            {
                entry.state = "installed".to_string();
                changed = true;
            }
        }
        changed
    }

    fn report_op(
        &mut self,
        op: &SettingOp,
        last_state: Option<&StateSnapshot>,
        effects: &mut Vec<DisplayEffect>,
    ) {
        let at = op.ended_at.or(op.verify_after).unwrap_or(op.created);
        let what = self.change_words(op);
        let control = self.control_of(op);
        if op.state == OpState::Confirmed {
            self.undo.retain(|(seq, _)| *seq != op.seq);
            self.note(control, ChangeStage::Confirmed, &stage_text(ChangeStage::Confirmed, &what), at);
            self.event(DisplayEventKind::Override, &format!("Changed by hand: {what}"), at);
            self.appearance_done.push(op.words());
            if self.setting_ops.busy() {
                return;
            }
            let mut text = format!("Charger confirmed: {}.", self.appearance_done.join(", "));
            if !self.appearance_note.is_empty()
                && self.appearance_done.iter().any(|w| w.starts_with("clock off"))
            {
                text.push(' ');
                text.push_str(&self.appearance_note);
            }
            self.appearance_status = text.clone();
            effects.push(DisplayEffect::StatusMessage {
                text,
                duration_ms: 30_000,
            });
            self.appearance_done.clear();
        } else if op.state == OpState::Verifying {
            let stage = match ChangeStage::of_result("unknown", &op.detail) {
                ChangeStage::TimedOut => ChangeStage::TimedOut,
                _ => ChangeStage::Unverified,
            };
            self.note(control, stage, &stage_text(stage, &what), at);
            let text = format!(
                "Not confirmed yet: {} ({}). Checking what the charger reports; nothing is sent again.",
                op.words(),
                op.detail
            );
            self.appearance_status = text.clone();
            effects.push(DisplayEffect::RequestStateRead);
            effects.push(DisplayEffect::StatusMessage {
                text,
                duration_ms: 30_000,
            });
        } else {
            let dropped = self
                .setting_ops
                .drop_queued(&format!("{} was not applied", op.words()), op.ended_at.unwrap_or(op.created));
            // Latest first, so that each one restores what the one before it had set
            for late in dropped.iter().rev() {
                self.undo_change(late.seq);
            }
            if op.state == OpState::Unknown {
                self.undo.retain(|(seq, _)| *seq != op.seq);
            } else {
                self.undo_change(op.seq);
            }
            let cfg = last_state.and_then(|s| s.screensaver.as_ref());
            let sleep = last_state.and_then(|s| s.sleep_time);
            let shows = if cfg.is_some() || (op.kind == SettingKind::Timer && sleep.is_some()) {
                format!(
                    " The charger shows {}.",
                    setting_ops::actual_words(op.kind, cfg, sleep)
                )
            } else {
                String::new()
            };
            let mut text = if op.state == OpState::Unknown {
                format!(
                    "Not confirmed: {} ({}). Nothing was sent again.{shows}",
                    op.words(),
                    op.detail
                )
            } else {
                format!("Not applied: {} ({}).{shows}", op.words(), op.detail)
            };
            if !self.appearance_done.is_empty() {
                text = format!(
                    "Charger confirmed: {}. {text}",
                    self.appearance_done.join(", ")
                );
            }
            self.appearance_status = text.clone();
            effects.push(DisplayEffect::StatusMessage {
                text,
                duration_ms: 30_000,
            });
            self.appearance_done.clear();

            let stage = if op.state == OpState::Unknown {
                ChangeStage::Unverified
            } else {
                match ChangeStage::of_result("failed", &op.detail) {
                    // The answer was unclear at first, and a reading has settled it since
                    ChangeStage::TimedOut if op.verify_after.is_some() => ChangeStage::Failed,
                    other => other,
                }
            };
            let mut text = match (stage, op.kind) {
                (ChangeStage::NotSent, _) => format!("Not sent: {what}. Reason: {}.", plain_reason(&op.detail)),
                (ChangeStage::Unverified, _) => {
                    format!("Unable to verify: {what}. No reading came to check it, and nothing is sent again.")
                }
                (_, SettingKind::Appearance) => stage_text(stage, &what),
                _ => format!("{}{}", stage_text(stage, &what), shows.replace("shows", "reports")),
            };
            for late in &dropped {
                let (name, its) = (self.change_words(late), self.control_of(late));
                if its == control {
                    text.push_str(&format!(" Also not sent: {name}."));
                } else {
                    self.note_not_sent(its, &name, "the change before it was not applied", at);
                }
            }
            self.note(control, stage, &text, at);
        }
    }

    fn undo_change(&mut self, seq: u64) {
        if let Some(i) = self.undo.iter().position(|(s, _)| *s == seq) {
            let (_, change) = self.undo.remove(i);
            self.night.undo_user_change(&change);
        }
    }

    /// The latest readings show everything the night schedule asks for.
    fn night_in_place_at(&self, now: f64) -> bool {
        let Some(dev) = self.night.device.as_ref().filter(|_| self.night.window(now).0) else { return false };
        let display = match self.night.mode.as_str() {
            night::MODE_DARK => dev.key() == (night::DARK_TIMER_MIN, false),
            night::MODE_CLOCK => dev.clock_on(),
            _ => return false,
        };
        let dimmed = self.brightness.dim.is_none_or(|d| self.brightness.device_level == Some(d.level));
        display && dimmed && !self.night_can_resume(now)
    }

    pub fn writes_busy(&self, mode_busy: bool) -> bool {
        self.night.in_flight.is_some()
            || self.brightness.in_flight.is_some()
            || self.setting_ops.in_slot().is_some()
            || self.setting_ops.next_queued().is_some()
            || mode_busy
    }

    pub fn brightness_settled(&mut self, now: f64) -> bool {
        let ctrl = self.brightness.status(now).control;
        !(ctrl == "pending"
            || ctrl == "waiting for the charger's state"
            || ctrl.starts_with("writing")
            || ctrl.starts_with("retry after"))
    }

    pub fn sample_min(&self, settings: &Settings) -> u16 {
        self.quiet_test
            .as_ref()
            .map_or(settings.active_data.night_sample_min, |t| t.1)
    }

    pub fn night_quiet_target(
        &mut self,
        ctx: &DisplayTickContext,
        settings: &Settings,
    ) -> Option<String> {
        if !ctx.supports_quiet {
            return None;
        }
        let test = match &self.quiet_test {
            Some(t) if ctx.now < t.2 => Some(t.clone()),
            Some(_) => {
                self.quiet_test = None;
                None
            }
            None => None,
        };
        if test.is_none() {
            if self.night.mode != night::MODE_DARK || !self.night.enabled {
                return None;
            }
            if !self.night.window(ctx.now).0 {
                return None;
            }
        }
        let dev = self.night.device.as_ref()?;
        if dev.key() != (night::DARK_TIMER_MIN, false) {
            return None;
        }
        let policy = test
            .map(|t| t.0)
            .unwrap_or_else(|| settings.active_data.night_ble_policy.clone());
        if policy == night::BLE_CONTINUOUS {
            return None;
        }
        if self.quiet_mode.is_none() {
            let fresh = self
                .night
                .device_at
                .is_some_and(|at| ctx.now - at <= night::READBACK_MAX_AGE_S);
            let settled = self.brightness_settled(ctx.now);
            if ctx.conn_state != ConnState::Connected
                || !fresh
                || self.writes_busy(ctx.mode_busy)
                || !settled
            {
                return None;
            }
        }
        Some(policy)
    }

    pub fn night_pause_expected(&self, ctx: &DisplayTickContext, settings: &Settings) -> bool {
        if !ctx.is_cloud {
            return false;
        }
        if let Some(ref t) = self.quiet_test
            && ctx.now < t.2
        {
            return true;
        }
        self.night.mode == night::MODE_DARK
            && self.night.enabled
            && settings.active_data.night_ble_policy != night::BLE_CONTINUOUS
            && self.night.window(ctx.now).0
    }

    /// Explain the current monitoring state: why readings are suspended and when they resume, or
    /// why a Screen off night is not dark yet.
    pub fn monitoring_status(
        &mut self,
        now: f64,
        conn_state: ConnState,
        quiet: &QuietStatus,
        settings: &Settings,
    ) -> MonitoringStatus {
        let policy = settings.active_data.night_ble_policy.clone();
        let (is_night, next_edge) = self.night.window(now);
        let at = |t: f64| self.night.format_time(t, now);
        let test_until = self.quiet_test.as_ref().map(|t| t.2);
        let mut out = MonitoringStatus {
            policy: policy.clone(),
            suspended: false,
            sampling_now: false,
            resume_at: None,
            reason: String::new(),
        };
        if conn_state != ConnState::Connected {
            let night_pause = self.quiet_mode.is_some()
                || (is_night && self.night.mode == night::MODE_DARK && policy != night::BLE_CONTINUOUS);
            out.reason = if night_pause {
                "No connection to the charger. This is not the planned pause for the night. After reconnecting, Screen off and \
                 the pause are applied again; whether the screen is lit until then is unknown."
                    .into()
            } else if is_night && self.night.mode != night::MODE_OFF {
                "No connection to the charger. The night display is applied after reconnecting.".into()
            } else {
                "No connection to the charger, so there are no readings.".into()
            };
            return out;
        }
        match self.quiet_mode.as_deref() {
            Some(night::BLE_SAMPLE) => {
                let mins = self.sample_min(settings);
                out.sampling_now = quiet.burst;
                out.suspended = !quiet.burst;
                out.resume_at = quiet.next_burst_in.map(|s| now + s);
                out.reason = if quiet.burst {
                    format!("Taking a reading now. The screen may light briefly; samples every {mins} min.")
                } else {
                    match out.resume_at {
                        Some(t) => format!(
                            "Readings every {mins} min to limit screen wake-ups. Next about {}.",
                            at(t)
                        ),
                        None => format!("Readings every {mins} min to limit screen wake-ups."),
                    }
                };
            }
            Some(_) => {
                let until = test_until.unwrap_or(next_edge);
                out.suspended = true;
                out.resume_at = Some(until);
                out.reason = format!(
                    "Readings are suspended because every charger query wakes the screen. They resume at {}.",
                    at(until)
                );
            }
            None if self.night.mode == night::MODE_CLOCK && self.night_can_resume(now) => {
                out.reason = format!(
                    "Continuous readings. The night schedule is on hold after a manual display change, until {}.",
                    at(self.night.hold_until.unwrap_or(next_edge))
                );
            }
            None if self.night.mode != night::MODE_DARK => {
                out.reason = "Continuous readings. Screen off is not scheduled.".into();
            }
            None if !is_night => {
                out.reason = match policy.as_str() {
                    night::BLE_CONTINUOUS => format!(
                        "Continuous readings, also from {}: the screen may stay lit.",
                        at(next_edge)
                    ),
                    night::BLE_SAMPLE => format!("Continuous readings. Sampling starts at {}.", at(next_edge)),
                    _ => format!("Continuous readings. They pause at {}.", at(next_edge)),
                };
            }
            None if self.night.hold_until.is_some() => {
                out.reason = format!(
                    "The night schedule is on hold after a manual display change, until {}. Readings continue.",
                    at(self.night.hold_until.unwrap_or(next_edge))
                );
            }
            None if policy == night::BLE_CONTINUOUS => {
                out.reason = "Continuous readings by choice. Each one can wake the screen, so it may stay lit.".into();
            }
            None => {
                let state = self.night.status(now).state;
                out.reason = if state == "in sync" {
                    "Screen off is set. Readings pause as soon as other display changes finish.".into()
                } else if state.starts_with("write failed") {
                    "The charger did not accept Screen off after several attempts. Readings continue.".into()
                } else {
                    "Applying Screen off. Readings pause once the charger confirms it.".into()
                };
            }
        }
        out
    }

    /// Night values are in place of the owner's own ones; which those are and when they come back.
    pub fn night_values_note(&self, now: f64) -> String {
        let mut own = Vec::new();
        if let (Some(b), Some(dev)) = (&self.night.backup, &self.night.device)
            && b.key() != dev.key()
        {
            own.push(format!("timeout {}", setting_ops::timeout_words(b.timer)));
            own.push(format!("clock {}", if b.clock_on() { "on" } else { "off" }));
        }
        let (is_night, edge) = self.night.window(now);
        // With a schedule in control, its level comes next, not the one from before the night
        let after = if is_night { self.brightness.target_at(edge) } else { self.brightness.target_at(now) };
        if let (Some(_), Some(next)) = (self.brightness.own, after)
            && self.brightness.device_level.is_some_and(|l| l != next.level)
            && self.brightness.night_override(now).is_none()
        {
            own.insert(0, format!("brightness {}%", next.level));
        }
        if own.is_empty() {
            return String::new();
        }
        let own = own.join(", ");
        if is_night && self.night.mode != night::MODE_OFF {
            format!(
                "Values for the night. Your own settings ({own}) return at {}, if the app is running and connected.",
                self.night.format_time(edge, now)
            )
        } else {
            format!("Your own settings ({own}) are not restored yet. This happens as soon as the charger confirms it.")
        }
    }

    /// A manual change keeps tonight's schedule from applying, so there is something to resume.
    pub fn night_can_resume(&self, now: f64) -> bool {
        self.night.mode != night::MODE_OFF
            && self.night.window(now).0
            && (self.night.hold_until.is_some_and(|until| now < until) || self.brightness.night_override(now).is_some())
    }

    /// Requested / acknowledged / reported display state; the physical screen is never observed.
    pub fn display_evidence(&mut self, now: f64) -> DisplayEvidence {
        let words = |d: &DisplayState| {
            format!(
                "timeout {}, clock {}",
                if d.timer == 0 { "never".into() } else { format!("{} min", d.timer) },
                if d.clock_on() { "on" } else { "off" }
            )
        };
        let requested = match (self.night.in_flight.clone(), self.night.target(now)) {
            (Some((w, _)), _) => match w {
                NightWrite::Timer(m) => format!("sending: screen timeout {m} min"),
                NightWrite::Clock(on) => format!("sending: clock {}", if on { "on" } else { "off" }),
                NightWrite::Time(_) => "sending: clock time".into(),
            },
            (None, Some(t)) => words(&t),
            (None, None) => "no scheduled change".into(),
        };
        let acknowledged = self.last_confirmed.as_ref().map_or_else(
            || "nothing confirmed this session".into(),
            |(what, at)| format!("{what}, {}", self.night.format_time(*at, now)),
        );
        let reported = match (&self.night.device, self.night.device_at) {
            (Some(d), Some(at)) => format!("{}, read {}", words(d), self.night.format_time(at, now)),
            (Some(d), None) => format!("{} (before the last reconnect)", words(d)),
            _ => "not read yet".into(),
        };
        let expected_dark = self
            .night
            .device
            .as_ref()
            .is_some_and(|d| d.key() == (night::DARK_TIMER_MIN, false));
        let physical = match (self.quiet_mode.as_deref(), self.suspended_since) {
            _ if !self.night.connected => {
                "unknown: no connection to the charger".into()
            }
            (Some(night::BLE_STAY_DARK), Some(since)) if expected_dark => format!(
                "expected dark from about {} (not observed)",
                self.night
                    .format_time(since + 60.0 * f64::from(night::DARK_TIMER_MIN), now)
            ),
            _ => "unknown: the charger does not report whether its screen is lit".into(),
        };
        DisplayEvidence {
            requested,
            acknowledged,
            reported,
            physical,
        }
    }

    /// Serialized display arbitration tick (setting_ops -> brightness -> night -> quiet policy).
    pub fn tick(
        &mut self,
        ctx: &DisplayTickContext,
        settings: &mut Settings,
        last_state: Option<&StateSnapshot>,
    ) -> Vec<DisplayEffect> {
        let mut effects = Vec::new();
        for op in self.setting_ops.expire(ctx.now) {
            self.report_op(&op, last_state, &mut effects);
        }
        if let Some((level, sent)) = self.brightness.expire_manual(ctx.now) {
            if sent {
                self.open_brightness = Some((level, ctx.now));
                let what = format!("brightness {level}%");
                self.note(Control::Brightness, ChangeStage::TimedOut, &stage_text(ChangeStage::TimedOut, &what), ctx.now);
            } else {
                self.note_brightness_given_up(level, false, "it could not be sent within a minute", ctx.now);
            }
        }

        let idle = self.night.in_flight.is_none()
            && self.brightness.in_flight.is_none()
            && self.setting_ops.in_slot().is_none();
        if idle
            && ctx.conn_state == ConnState::Connected
            && let Some(seq) = self.setting_ops.next_queued().map(|o| o.seq)
            && let Some(op) = self.setting_ops.start(seq, ctx.now)
        {
            effects.push(DisplayEffect::TraceRequest {
                origin: format!(
                    "owner: {}",
                    if op.source.is_empty() {
                        "Settings"
                    } else {
                        &op.source
                    }
                ),
                kind: op.kind.as_str().to_string(),
                value: op.describe(),
            });
            let req = match &op.value {
                SettingValue::Timer(m) => DisplayWriteRequest::Timer(*m),
                SettingValue::Clock(on) => DisplayWriteRequest::Clock(*on),
                SettingValue::Appearance {
                    time_24h,
                    clock_style,
                    wallpaper,
                } => DisplayWriteRequest::Appearance {
                    time_24h: *time_24h,
                    clock_style: *clock_style,
                    wallpaper: wallpaper.clone(),
                },
            };
            effects.push(DisplayEffect::WriteDisplay(req));
        }

        let mut writes = Vec::new();
        if ctx.has_brightness_write
            && self.night.in_flight.is_none()
            && self.setting_ops.in_slot().is_none()
            && let Some(level) = self.brightness.decide(ctx.now)
        {
            effects.push(DisplayEffect::TraceRequest {
                origin: if self.brightness.pending_manual() == Some(level) {
                    "owner".into()
                } else if self.brightness.target_at(ctx.now).is_some_and(|t| t.source == SOURCE_NIGHT) {
                    "night dimming".into()
                } else {
                    "brightness schedule".into()
                },
                kind: "brightness".into(),
                value: level.to_string(),
            });
            writes.push(DisplayEffect::WriteBrightness(level));
        }

        if ctx.has_display_write
            && self.brightness.in_flight.is_none()
            && self.setting_ops.in_slot().is_none()
            && let Some(nw) = self.night.decide(ctx.now)
        {
            let (kind, val_text, req) = match nw {
                NightWrite::Timer(m) => (
                    night::KIND_TIMER,
                    m.to_string(),
                    DisplayWriteRequest::Timer(m),
                ),
                NightWrite::Clock(on) => (
                    night::KIND_CLOCK,
                    on.to_string(),
                    DisplayWriteRequest::Clock(on),
                ),
                NightWrite::Time(_) => (
                    night::KIND_TIME,
                    "PC time".to_string(),
                    DisplayWriteRequest::Time,
                ),
            };
            effects.push(DisplayEffect::TraceRequest {
                origin: "night display".into(),
                kind: kind.into(),
                value: val_text,
            });
            writes.push(DisplayEffect::WriteDisplay(req));
        }

        // What has to be restored later is on the disk before the first change is sent
        if self.sync_settings_from_controllers(settings, ctx.now) {
            effects.push(DisplayEffect::SaveSettings);
        }
        effects.append(&mut writes);

        // Sync night monitoring quiet policy
        effects.push(DisplayEffect::ExpectQuiet(self.night_pause_expected(ctx, settings)));
        let want = self.night_quiet_target(ctx, settings);
        let sample_m = self.sample_min(settings);
        let changed = want != self.quiet_mode
            || (want.as_deref() == Some(night::BLE_SAMPLE) && self.quiet_interval != sample_m);
        if changed {
            self.quiet_mode = want.clone();
            self.quiet_interval = sample_m;
            self.suspended_since = want.as_ref().map(|_| ctx.now);
            match want.as_deref() {
                None => self.event(DisplayEventKind::ReadingsResumed, "Continuous readings resumed", ctx.now),
                Some(night::BLE_SAMPLE) => {
                    self.event(DisplayEventKind::ReadingsPaused, &format!("Readings every {sample_m} min"), ctx.now);
                }
                Some(_) => self.event(DisplayEventKind::ReadingsPaused, "Readings paused", ctx.now),
            }
            match want.as_deref() {
                None => {
                    effects.push(DisplayEffect::SetQuiet {
                        mode: None,
                        interval_s: 0.0,
                    });
                    effects.push(DisplayEffect::TraceNote {
                        what: "night monitoring".into(),
                        policy: "routine polling".into(),
                    });
                }
                Some(policy) => {
                    let qm = if policy == night::BLE_SAMPLE {
                        QuietMode::Sample
                    } else {
                        QuietMode::Dark
                    };
                    effects.push(DisplayEffect::SetQuiet {
                        mode: Some(qm),
                        interval_s: 60.0 * f64::from(sample_m),
                    });
                    effects.push(DisplayEffect::MarkPlannedGap);
                    effects.push(DisplayEffect::TraceNote {
                        what: "night monitoring".into(),
                        policy: policy.to_string(),
                    });
                }
            }
            effects.push(DisplayEffect::QuietChanged);
        }

        effects
    }

    pub fn reset_quiet_on_transport_switch(&mut self) {
        self.quiet_mode = None;
        self.suspended_since = None;
    }

    pub fn monitoring_paused(&self) -> bool {
        self.quiet_mode.is_some()
    }

    pub fn quiet_text(&self, status: &QuietStatus, settings: &Settings) -> String {
        if self.quiet_mode.as_deref() == Some(night::BLE_SAMPLE) {
            if status.burst {
                return "Screen off, sampling now".into();
            }
            let base = format!("Screen off, readings every {} min", self.sample_min(settings));
            return match status.next_burst_in {
                Some(nxt) => format!("{base} (next in {} min)", ((nxt / 60.0).round() as i64).max(1)),
                None => base,
            };
        }
        "Screen off, monitoring paused".into()
    }

    /// After sleep: what was asked for before it is not sent any more.
    pub fn resync(&mut self, now: f64) {
        self.abandon_brightness("the computer was asleep", now);
        for op in self.setting_ops.drop_queued("the computer was asleep", now).iter().rev() {
            self.undo_change(op.seq);
            let what = self.change_words(op);
            self.note_not_sent(self.control_of(op), &what, "the computer was asleep", now);
        }
        self.brightness.resync();
        self.night.resync();
    }

    pub fn snapshot(&mut self, now: f64) -> DisplaySnapshot {
        DisplaySnapshot {
            brightness: self.brightness.status(now),
            night: self.night.status(now),
            quiet_mode: self.quiet_mode.clone(),
            monitoring_paused: self.monitoring_paused(),
            appearance_busy: self.appearance_busy(),
            appearance_status: self.settings_status_text(),
            clock_sync_busy: self.manual_clock_pending,
            clock_info: self.clock_info.clone(),
        }
    }
}

/// Saved values belong to the charger they were read from.
fn of_charger(v: &serde_json::Value, address: &str) -> bool {
    v.get("address").and_then(|a| a.as_str()).is_none_or(|a| a == address)
}

fn stage_text(stage: ChangeStage, what: &str) -> String {
    match stage {
        ChangeStage::Sending => format!("Sending to the charger: {what}…"),
        ChangeStage::Confirmed => format!("Charger confirmed: {what}."),
        ChangeStage::Refused => format!("Refused by the charger: {what}."),
        ChangeStage::Failed => format!("Not applied: {what}."),
        ChangeStage::TimedOut => format!(
            "No answer from the charger: {what}. Nothing is sent again; the next reading of its settings shows whether it was applied."
        ),
        ChangeStage::Unverified => format!(
            "Unable to verify: {what}. Nothing is sent again; the next reading of its settings shows whether it was applied."
        ),
        ChangeStage::NotSent => format!("Not sent: {what}."),
    }
}

/// The reason inside an engine result such as `not sent: the charger is not connected`.
fn plain_reason(detail: &str) -> &str {
    let d = detail.strip_prefix("not sent: ").unwrap_or(detail);
    if d.is_empty() { "another change is in progress" } else { d }
}
