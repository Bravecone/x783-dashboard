//! Night display modes (`Clock only`, `Screen off`, `No display changes`) and retired daily clock sync.
//!
//! Exact behavioural port of `desktop/x783_dashboard/night.py`:
//! - Manages ONLY `(screen_timer, clock_on)`; appearance bytes `[1..9]` are always preserved from
//!   the charger's live state.
//! - Daytime backup is persisted BEFORE the first night write, never overwritten during night
//!   restarts/reconnects, and cleared only after morning restoration is verified by read-back.
//! - External changes or dashboard owner edits set `hold_until` the next night transition.

use jiff::civil::DateTime;
use serde::{Deserialize, Serialize};
use x783_protocol::{CLOCK_SYNC_CONFIRMED, DISPLAY_SETTINGS_VALIDATED, StateSnapshot};

use crate::brightness::{DEFAULT_TIMEZONE, daily_window};
use crate::timezone::AppZone;

pub const MODE_CLOCK: &str = "clock";
pub const MODE_DARK: &str = "dark";
pub const MODE_OFF: &str = "off";

pub const DEFAULT_START: &str = "22:30";
pub const DEFAULT_END: &str = "06:30";
pub const DARK_TIMER_MIN: u8 = 1;
pub const BACKOFF_S: [f64; 3] = [60.0, 300.0, 900.0];
pub const MAX_ATTEMPTS: u32 = 3;
pub const MIN_WRITE_SPACING_S: f64 = 4.0;
pub const READBACK_MAX_AGE_S: f64 = 120.0;
pub const IN_FLIGHT_TIMEOUT_S: f64 = 60.0;
pub const CLOCK_SYNC_INTERVAL_S: f64 = 24.0 * 3600.0;

pub const BLE_STAY_DARK: &str = "dark";
pub const BLE_SAMPLE: &str = "sample";
/// Routine polling continues all night. Any charger query wakes a dark screen (verified
/// with a camera), so darkness cannot be guaranteed. Python 1.5.13 reads this value as `dark`.
pub const BLE_CONTINUOUS: &str = "continuous";
pub const SAMPLE_INTERVALS_MIN: [u16; 5] = [5, 10, 15, 30, 60];
pub const DEFAULT_SAMPLE_MIN: u16 = 10;
pub const SCREEN_LIT_PER_WAKE_S: f64 = 60.0;
pub const DEFAULT_DIM_LEVEL: u8 = 20;

pub const KIND_TIMER: &str = "timer";
pub const KIND_SCREENSAVER: &str = "screensaver";
pub const KIND_TIME: &str = "time";
pub const KIND_CLOCK: &str = "clock";
pub const KIND_APPEARANCE: &str = "appearance";

pub fn mode_label(mode: &str) -> Option<&'static str> {
    match mode {
        MODE_CLOCK => Some("Clock only"),
        MODE_DARK => Some("Screen off"),
        MODE_OFF => Some("No display changes"),
        _ => None,
    }
}

pub fn ble_policy_label(policy: &str) -> Option<&'static str> {
    match policy {
        BLE_STAY_DARK => Some("Keep screen dark"),
        BLE_SAMPLE => Some("Periodic sampling"),
        BLE_CONTINUOUS => Some("Continuous monitoring"),
        _ => None,
    }
}

/// Estimated screen-on time of periodic sampling over one night window.
pub fn sample_duty_text(interval_min: u16, start: u16, end: u16) -> String {
    let diff = ((i32::from(end) - i32::from(start)).rem_euclid(1440)) as u32;
    let night_min = if diff == 0 { 1440 } else { diff };
    let interval = u32::from(interval_min.max(1));
    let wakes = (night_min / interval).max(1);
    let lit_min = ((wakes as f64) * SCREEN_LIT_PER_WAKE_S / 60.0).round() as u32;
    let pct = (100.0 * SCREEN_LIT_PER_WAKE_S / ((interval * 60) as f64)).round() as u32;
    format!(
        "about {lit_min} min of screen light over the {} h {:02} min night ({wakes} wakes, ≈{pct} % of the time; estimate)",
        night_min / 60,
        night_min % 60
    )
}

/// Captured display timer + 9-byte screensaver block (`AA 01 DATA[3]` and `DATA[40..49]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayState {
    pub timer: u8,
    pub block: [u8; 9],
}

impl DisplayState {
    pub const fn clock_on(&self) -> bool {
        self.block[0] != 0
    }

    pub const fn key(&self) -> (u8, bool) {
        (self.timer, self.clock_on())
    }

    pub fn to_json_map(&self) -> serde_json::Value {
        serde_json::json!({
            "timer": self.timer,
            "screensaver": hex::encode(self.block),
        })
    }

    pub fn from_json(v: &serde_json::Value) -> Option<Self> {
        let obj = v.as_object()?;
        let hex_str = obj.get("screensaver")?.as_str()?;
        let bytes = hex::decode(hex_str).ok()?;
        let block: [u8; 9] = bytes.try_into().ok()?;
        let timer = obj.get("timer")?.as_i64()?;
        if !(0..=255).contains(&timer) {
            return None;
        }
        Some(Self {
            timer: timer as u8,
            block,
        })
    }

    pub fn from_snapshot(st: &StateSnapshot) -> Option<Self> {
        let raw = hex::decode(&st.raw_frame).ok()?;
        if raw.len() < 4 + 49 + 2 {
            return None;
        }
        let data = &raw[4..raw.len() - 2];
        let block: [u8; 9] = data[40..49].try_into().ok()?;
        Some(Self {
            timer: data[3],
            block,
        })
    }
}

pub fn with_clock(block: &[u8; 9], on: bool) -> [u8; 9] {
    let mut out = *block;
    out[0] = u8::from(on);
    out
}

/// Write decided by [`NightController::decide`].
#[derive(Debug, Clone, PartialEq)]
pub enum NightWrite {
    Timer(u8),
    Clock(bool),
    Time(f64),
}

impl NightWrite {
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Timer(_) => KIND_TIMER,
            Self::Clock(_) => KIND_CLOCK,
            Self::Time(_) => KIND_TIME,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NightStatus {
    pub night: bool,
    pub next: f64,
    pub mode: String,
    pub state: String,
    pub backup: Option<DisplayState>,
    pub device: Option<DisplayState>,
    pub last_result: String,
    pub clock_sync_last: Option<f64>,
    pub clock_sync_attempt: Option<f64>,
    pub clock_sync_attempt_result: String,
}

/// What a manual timeout or clock change altered here, so that it can be taken back if the charger does not
/// get it. Otherwise a refused value would be "restored" to the charger in the morning.
#[derive(Debug, Clone, PartialEq)]
pub struct UserChange {
    timer: Option<u8>,
    clock: Option<bool>,
    hold_before: Option<f64>,
    hold_set: Option<f64>,
    backup_before: Option<DisplayState>,
}

/// Pure-Rust night display state machine.
#[derive(Debug, Clone)]
pub struct NightController {
    pub mode: String,
    pub start: u16,
    pub end: u16,
    pub zone: AppZone,
    pub backup: Option<DisplayState>,
    pub enabled: bool,
    pub connected: bool,
    pub device: Option<DisplayState>,
    pub device_at: Option<f64>,
    pub in_flight: Option<(NightWrite, f64)>,
    pub last_result: String,
    pub hold_until: Option<f64>,
    pub clock_sync_enabled: bool,
    pub clock_sync_last: f64,
    pub clock_sync_attempt: f64,
    pub clock_sync_attempt_result: String,
    pub clock_sync_confirmed: bool,
    attempt_key: Option<((u8, bool), u64)>,
    attempts: u32,
    next_attempt_at: f64,
    last_write_at: f64,
    expected: Option<DisplayState>,
    sync_next_attempt: f64,
    dirty: bool,
}

impl Default for NightController {
    fn default() -> Self {
        Self::new(AppZone::resolve(DEFAULT_TIMEZONE))
    }
}

impl NightController {
    pub fn new(zone: AppZone) -> Self {
        Self {
            mode: MODE_CLOCK.to_string(),
            start: 22 * 60 + 30,
            end: 6 * 60 + 30,
            zone,
            backup: None,
            enabled: DISPLAY_SETTINGS_VALIDATED,
            connected: false,
            device: None,
            device_at: None,
            in_flight: None,
            last_result: String::new(),
            hold_until: None,
            clock_sync_enabled: false,
            clock_sync_last: 0.0,
            clock_sync_attempt: 0.0,
            clock_sync_attempt_result: String::new(),
            clock_sync_confirmed: CLOCK_SYNC_CONFIRMED,
            attempt_key: None,
            attempts: 0,
            next_attempt_at: 0.0,
            last_write_at: f64::NEG_INFINITY,
            expected: None,
            sync_next_attempt: 0.0,
            dirty: false,
        }
    }

    pub fn take_changed(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    /// `(inside_night_window_now, instant_of_next_transition)`.
    pub fn window(&self, now: f64) -> (bool, f64) {
        let (since, next) = daily_window(self.start, self.end, &self.zone, now);
        (since.is_some(), next)
    }

    pub fn target(&mut self, now: f64) -> Option<DisplayState> {
        if let Some(hold) = self.hold_until {
            if now < hold {
                return None;
            }
            self.hold_until = None;
        }
        let (is_night, _) = self.window(now);
        let dev = self.device.as_ref()?;
        let base = self.backup.as_ref().unwrap_or(dev);
        let block = dev.block;
        if is_night && self.mode == MODE_DARK {
            return Some(DisplayState {
                timer: DARK_TIMER_MIN,
                block: with_clock(&block, false),
            });
        }
        if is_night && self.mode == MODE_CLOCK {
            let want = DisplayState {
                timer: base.timer,
                block: with_clock(&block, true),
            };
            return if self.backup.is_some() || want.key() != dev.key() {
                Some(want)
            } else {
                None
            };
        }
        if let Some(ref b) = self.backup {
            return Some(DisplayState {
                timer: b.timer,
                block: with_clock(&block, b.clock_on()),
            });
        }
        None
    }

    pub fn configure(&mut self, mode: &str, start: u16, end: u16, zone: AppZone) {
        self.mode = if mode_label(mode).is_some() {
            mode.to_string()
        } else {
            MODE_CLOCK.to_string()
        };
        self.start = start;
        self.end = end;
        self.zone = zone;
        self.hold_until = None;
        self.reset();
    }

    fn reset(&mut self) {
        self.attempt_key = None;
        self.attempts = 0;
        self.next_attempt_at = 0.0;
    }

    pub fn resync(&mut self) {
        self.device_at = None;
        self.in_flight = None;
        self.reset();
    }

    pub fn on_connection(&mut self, connected: bool) {
        if connected != self.connected {
            self.connected = connected;
            self.device_at = None;
            self.in_flight = None;
            if connected {
                self.reset();
            }
        }
    }

    pub fn on_state(&mut self, st: &StateSnapshot, ts: f64) {
        let Some(cur) = DisplayState::from_snapshot(st) else {
            return;
        };
        let fresh = self.device_at.is_some();
        let changed = fresh && self.device.as_ref().is_some_and(|prev| prev.key() != cur.key());
        if changed
            && self.in_flight.is_none()
            && self.expected.as_ref().is_none_or(|exp| exp.key() != cur.key())
        {
            let tgt = self.target(ts);
            if tgt.is_some_and(|t| t.key() != cur.key()) {
                let (_, nxt) = self.window(ts);
                self.hold_until = Some(nxt);
                self.reset();
                self.dirty = true;
            }
        }
        self.device = Some(cur.clone());
        self.device_at = Some(ts);
        if let Some(backup_key) = self.backup.as_ref().map(DisplayState::key) {
            let tgt = self.target(ts);
            if cur.key() == backup_key && tgt.is_some_and(|t| t.key() == backup_key) {
                self.backup = None;
                self.dirty = true;
            }
        }
    }

    pub fn on_result(&mut self, kind: &str, status: &str, detail: &str, now: f64) {
        if status == "applying" {
            return;
        }
        self.in_flight = None;
        if kind == KIND_TIME {
            self.clock_sync_attempt = now;
            self.clock_sync_attempt_result = status.to_string();
            if status == "confirmed" {
                self.clock_sync_last = now;
                self.dirty = true;
            } else {
                self.sync_next_attempt = now + 3600.0;
            }
            self.last_result = format!("clock sync {status}: {detail}");
            return;
        }
        if status == "confirmed" {
            // Timer and clock share one attempt budget: a confirmed step is progress, so the next
            // step starts with a full budget instead of inheriting earlier failures.
            self.attempts = 0;
            self.next_attempt_at = 0.0;
            self.last_result = format!("{kind} confirmed");
        } else {
            let idx = self.attempts.saturating_sub(1) as usize;
            let delay = BACKOFF_S[idx.min(BACKOFF_S.len() - 1)];
            self.next_attempt_at = now + delay;
            self.last_result = format!("{kind} {status}: {detail}");
        }
    }

    pub fn decide(&mut self, now: f64) -> Option<NightWrite> {
        if let Some((_, started)) = &self.in_flight
            && now - *started > IN_FLIGHT_TIMEOUT_S
        {
            self.in_flight = None;
        }
        let dev_at = self.device_at?;
        if !self.connected
            || self.in_flight.is_some()
            || now - dev_at > READBACK_MAX_AGE_S
            || !self.enabled
        {
            return None;
        }
        let dev = self.device.clone()?;
        if let Some(tgt) = self.target(now)
            && tgt.key() != dev.key()
        {
            let next_edge = self.window(now).1;
            let key = (tgt.key(), next_edge.to_bits());
            if self.attempt_key != Some(key) {
                self.attempt_key = Some(key);
                self.attempts = 0;
                self.next_attempt_at = 0.0;
            }
            if self.attempts >= MAX_ATTEMPTS
                || now < self.next_attempt_at
                || now - self.last_write_at < MIN_WRITE_SPACING_S
            {
                return None;
            }
            if self.backup.is_none() {
                self.backup = Some(dev.clone());
                self.dirty = true;
            }
            let write = if tgt.timer != dev.timer {
                self.expected = Some(DisplayState {
                    timer: tgt.timer,
                    block: dev.block,
                });
                NightWrite::Timer(tgt.timer)
            } else {
                self.expected = Some(DisplayState {
                    timer: dev.timer,
                    block: with_clock(&dev.block, tgt.clock_on()),
                });
                NightWrite::Clock(tgt.clock_on())
            };
            self.attempts += 1;
            self.last_write_at = now;
            self.in_flight = Some((write.clone(), now));
            return Some(write);
        }
        self.decide_clock_sync(now)
    }

    pub fn decide_clock_sync(&mut self, now: f64) -> Option<NightWrite> {
        if !(self.clock_sync_enabled && self.clock_sync_confirmed) {
            return None;
        }
        if now - self.clock_sync_last < CLOCK_SYNC_INTERVAL_S
            || now < self.sync_next_attempt
            || now - self.last_write_at < MIN_WRITE_SPACING_S
        {
            return None;
        }
        self.last_write_at = now;
        let write = NightWrite::Time(now);
        self.in_flight = Some((write.clone(), now));
        Some(write)
    }

    pub fn user_set_clock(&mut self, on: bool, now: f64) -> UserChange {
        let mut change = self.user_change(None, Some(on));
        if let Some(ref mut b) = self.backup
            && b.clock_on() != on
        {
            b.block = with_clock(&b.block, on);
        }
        let (_, nxt) = self.window(now);
        self.hold_until = Some(nxt);
        change.hold_set = self.hold_until;
        self.reset();
        self.dirty = true;
        change
    }

    fn user_change(&self, timer: Option<u8>, clock: Option<bool>) -> UserChange {
        UserChange {
            timer,
            clock,
            hold_before: self.hold_until,
            hold_set: None,
            backup_before: self.backup.clone(),
        }
    }

    /// Take back a manual change that the charger did not get.
    pub fn undo_user_change(&mut self, change: &UserChange) {
        if self.hold_until == change.hold_set {
            self.hold_until = change.hold_before;
        }
        if let (Some(b), Some(before)) = (&mut self.backup, &change.backup_before) {
            if change.timer == Some(b.timer) {
                b.timer = before.timer;
            }
            if change.clock == Some(b.clock_on()) {
                b.block = with_clock(&b.block, before.clock_on());
            }
        }
        self.reset();
        self.dirty = true;
    }

    pub fn user_set_timer(&mut self, minutes: u8, now: f64) -> UserChange {
        let mut change = self.user_change(Some(minutes), None);
        if let Some(ref mut b) = self.backup
            && b.timer != minutes
        {
            b.timer = minutes;
        }
        let (_, nxt) = self.window(now);
        self.hold_until = Some(nxt);
        change.hold_set = self.hold_until;
        self.reset();
        self.dirty = true;
        change
    }

    /// Drop a manual/external hold so the night schedule applies again immediately.
    pub fn resume_schedule(&mut self) {
        if self.hold_until.take().is_some() {
            self.dirty = true;
        }
        self.expected = None;
        self.reset();
    }

    pub fn clock_note(&self, on: bool, now: f64) -> String {
        if self.mode != MODE_CLOCK || on || self.start == self.end {
            return String::new();
        }
        let (is_night, _) = self.window(now);
        let start = format!("{:02}:{:02}", self.start / 60, self.start % 60);
        let end = format!("{:02}:{:02}", self.end / 60, self.end % 60);
        if is_night {
            format!("It stays off tonight. Night display “Clock only” shows the clock again from {start}.")
        } else {
            format!("Night display “Clock only” still shows the clock from {start} to {end}.")
        }
    }

    pub fn format_time(&self, t: f64, now: f64) -> String {
        self.zone.format_relative_time(t, now)
    }

    pub fn status(&mut self, now: f64) -> NightStatus {
        let (is_night, nxt) = self.window(now);
        let tgt = if self.device.is_some() || self.backup.is_some() {
            self.target(now)
        } else {
            None
        };
        let state = if self.mode == MODE_OFF {
            "night display changes off".to_string()
        } else if !self.enabled {
            "display commands not validated".to_string()
        } else if self.hold_until.is_some() {
            "changed on the charger / in the app - respected until the next transition".to_string()
        } else if !self.connected {
            if self.backup.is_some() && !is_night {
                "not connected - restore pending".to_string()
            } else {
                "not connected".to_string()
            }
        } else if let Some((ref w, _)) = self.in_flight {
            format!("writing {}", w.kind())
        } else if self.device_at.is_none() {
            "waiting for the charger's state".to_string()
        } else if let (Some(t), Some(d)) = (&tgt, &self.device)
            && t.key() != d.key()
        {
            if self.attempts >= MAX_ATTEMPTS {
                "write failed repeatedly - waiting for the next transition".to_string()
            } else {
                "pending".to_string()
            }
        } else {
            "in sync".to_string()
        };

        NightStatus {
            night: is_night,
            next: nxt,
            mode: self.mode.clone(),
            state,
            backup: self.backup.clone(),
            device: self.device.clone(),
            last_result: self.last_result.clone(),
            clock_sync_last: (self.clock_sync_last > 0.0).then_some(self.clock_sync_last),
            clock_sync_attempt: (self.clock_sync_attempt > 0.0).then_some(self.clock_sync_attempt),
            clock_sync_attempt_result: self.clock_sync_attempt_result.clone(),
        }
    }
}

/// Local naive datetime in `zone` and its UTC offset in minutes east of UTC (for `SET 06`).
pub fn time_payload_for(now: f64, zone: &AppZone) -> (DateTime, i32) {
    let whole = now.floor();
    let local = zone.local(whole);
    let offset = zone.utc_offset_minutes(whole);
    (local, offset)
}
