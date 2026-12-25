//! LCD brightness schedule and synchronization state machine (pure logic).
//!
//! Exact behavioural port of `desktop/x783_dashboard/brightness.py`:
//! - Target computed for *now* only (missed transitions are never replayed).
//! - Writes only while connected, with a fresh read-back (`<= READBACK_MAX_AGE_S`), when device
//!   differs from target, for validated levels only, one at a time, with `MIN_WRITE_SPACING_S`
//!   pacing, `BACKOFF_S` failure backoff, and at most `MAX_ATTEMPTS` per target period.
//! - External changes on the charger/app become a `Source::External` override until the next
//!   schedule transition rather than fighting the user.
//!
//! Not in Python: real dimming at night ([`NightDim`], only when the owner switched it on). It is one more
//! source of the same target, so there is still a single place that decides and writes the brightness:
//!
//! | Order | What applies | When |
//! |---|---|---|
//! | 1 | A manual or external change | Made inside the current night, until the night ends |
//! | 2 | The night level | Inside the night window |
//! | 3 | A manual or external change | Until its end; a night in between only interrupts it |
//! | 4 | The schedule | While it is on |
//! | 5 | The owner's level from before the night | Until a reading shows it again |

use std::collections::BTreeMap;

use jiff::ToSpan;
use serde::{Deserialize, Serialize};
use x783_protocol::{BRIGHTNESS_APP_LEVELS, BRIGHTNESS_NOT_VALIDATED, BRIGHTNESS_VALIDATED_LEVELS};

use crate::timezone::AppZone;

pub const DEFAULT_TIMEZONE: &str = "";
pub const MAX_ENTRIES: usize = 12;
pub const BACKOFF_S: [f64; 4] = [60.0, 300.0, 900.0, 1800.0];
pub const MAX_ATTEMPTS: u32 = 3;
pub const READBACK_MAX_AGE_S: f64 = 120.0;
pub const IN_FLIGHT_TIMEOUT_S: f64 = 60.0;
pub const MIN_WRITE_SPACING_S: f64 = 4.0;

pub const SOURCE_SCHEDULE: &str = "schedule";
pub const SOURCE_MANUAL: &str = "manual";
pub const SOURCE_EXTERNAL: &str = "external";
/// The night level.
pub const SOURCE_NIGHT: &str = "night";
/// The owner's level from before the night is put back.
pub const SOURCE_RESTORE: &str = "restore";
pub const UNTIL_NEXT: &str = "next";
pub const UNTIL_RESUME: &str = "resume";

/// Suggested default schedule entries (used only once enabled).
pub fn default_schedule_entries() -> Vec<Entry> {
    vec![
        Entry { minute: 6 * 60 + 30, level: 20 },
        Entry { minute: 9 * 60, level: 60 },
        Entry { minute: 12 * 60, level: 100 },
        Entry { minute: 18 * 60, level: 40 },
        Entry { minute: 22 * 60 + 30, level: 20 },
    ]
}

/// One schedule entry (`minute` after local midnight `0..1440`, `level` percentage).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Entry {
    pub minute: u16,
    pub level: u8,
}

impl Entry {
    pub fn time_text(self) -> String {
        format!("{:02}:{:02}", self.minute / 60, self.minute % 60)
    }
}

/// Settings representation `{"time": "HH:MM", "level": n}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleEntrySetting {
    pub time: String,
    pub level: u8,
}

/// Parse `"HH:MM"` into minutes after local midnight (`0..1440`).
pub fn parse_time(text: &str) -> Option<u16> {
    let mut parts = text.trim().split(':');
    let h: u16 = parts.next()?.parse().ok()?;
    let m: u16 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    (h < 24 && m < 60).then_some(h * 60 + m)
}

/// Parse raw settings entries into sorted, deduplicated (last-wins), level-snapped entries capped at `MAX_ENTRIES`.
pub fn parse_entries_raw(raw: &[serde_json::Value], levels: &[u8]) -> Vec<Entry> {
    let mut sorted_levels: Vec<u8> = levels.to_vec();
    sorted_levels.sort_unstable();
    if sorted_levels.is_empty() {
        return Vec::new();
    }
    let mut by_minute: BTreeMap<u16, Entry> = BTreeMap::new();
    for row in raw {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let Some(time_str) = obj.get("time").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(minute) = parse_time(time_str) else {
            continue;
        };
        let raw_level = match obj.get("level") {
            Some(serde_json::Value::Number(n)) => {
                if let Some(i) = n.as_i64() {
                    i
                } else if let Some(f) = n.as_f64() {
                    if f.is_finite() { f as i64 } else { continue }
                } else {
                    continue;
                }
            }
            Some(serde_json::Value::String(s)) => match s.trim().parse::<i64>() {
                Ok(i) => i,
                Err(_) => continue,
            },
            _ => continue,
        };
        let snapped = *sorted_levels
            .iter()
            .min_by_key(|&&v| ((i64::from(v) - raw_level).abs(), v))
            .unwrap();
        by_minute.insert(minute, Entry { minute, level: snapped });
    }
    by_minute.into_values().take(MAX_ENTRIES).collect()
}

pub fn parse_entries(raw: &[serde_json::Value]) -> Vec<Entry> {
    parse_entries_raw(raw, &BRIGHTNESS_APP_LEVELS)
}

pub fn entries_to_settings(entries: &[Entry]) -> Vec<ScheduleEntrySetting> {
    let mut sorted = entries.to_vec();
    sorted.sort();
    sorted
        .into_iter()
        .map(|e| ScheduleEntrySetting {
            time: e.time_text(),
            level: e.level,
        })
        .collect()
}

/// Time-zone-aware schedule evaluator (DST-safe via [`AppZone`]).
#[derive(Debug, Clone)]
pub struct Schedule {
    pub entries: Vec<Entry>,
    pub zone: AppZone,
}

impl Schedule {
    pub fn new(mut entries: Vec<Entry>, zone: AppZone) -> Self {
        entries.sort();
        Self { entries, zone }
    }

    fn transitions(&self, t: f64) -> Vec<(f64, Entry)> {
        let day = self.zone.local(t).date();
        let mut out = Vec::with_capacity(self.entries.len() * 3);
        for offset in [-1i64, 0, 1] {
            if let Ok(d) = day.checked_add(offset.days()) {
                for &e in &self.entries {
                    out.push((self.zone.instant(d, e.minute), e));
                }
            }
        }
        out.sort_by(|a, b| a.0.total_cmp(&b.0));
        out
    }

    /// Latest transition at or before `t` (rolls back to yesterday's last entry after midnight).
    pub fn active(&self, t: f64) -> Option<(f64, Entry)> {
        self.transitions(t)
            .into_iter()
            .rfind(|(ts, _)| *ts <= t)
    }

    /// Earliest transition strictly after `t`.
    pub fn next(&self, t: f64) -> Option<(f64, Entry)> {
        self.transitions(t).into_iter().find(|(ts, _)| *ts > t)
    }
}

/// The night window that repeats every day: when it began if `now` lies inside, and its next edge.
/// The same start and end means that there is no window.
pub fn daily_window(start: u16, end: u16, zone: &AppZone, now: f64) -> (Option<f64>, f64) {
    let edges = Schedule::new(vec![Entry { minute: start, level: 1 }, Entry { minute: end, level: 0 }], zone.clone());
    let since = edges.active(now).filter(|(_, e)| start != end && e.level == 1).map(|(t, _)| t);
    (since, edges.next(now).map_or(now + 86400.0, |(t, _)| t))
}

/// Real dimming during the night window, switched on by the owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NightDim {
    pub level: u8,
    pub start: u16,
    pub end: u16,
}

/// The owner's brightness from before the night. Saved before the first dimming write, never replaced
/// during the night, and forgotten once a reading shows that it (or whatever applies by then) is back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnLevel {
    pub level: u8,
    /// The night level that was sent last.
    pub dimmed: u8,
}

impl OwnLevel {
    pub fn to_json(self) -> serde_json::Value {
        serde_json::json!({ "level": self.level, "dimmed": self.dimmed })
    }

    pub fn from_json(v: &serde_json::Value) -> Option<Self> {
        let level = |key: &str| {
            let n = u8::try_from(v.get(key)?.as_u64()?).ok()?;
            BRIGHTNESS_APP_LEVELS.contains(&n).then_some(n)
        };
        Some(Self { level: level("level")?, dimmed: level("dimmed")? })
    }
}

/// From `at` on, another level or another reason for it applies.
#[derive(Debug, Clone, PartialEq)]
pub struct LevelChange {
    pub at: f64,
    /// `None` if it depends on a level that is not known yet.
    pub level: Option<u8>,
    /// `None` if nothing controls the brightness from then on.
    pub source: Option<String>,
}

/// Active manual or external brightness override.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Override {
    pub level: u8,
    pub until: Option<f64>,
    #[serde(default = "default_manual_source")]
    pub source: String,
    #[serde(default)]
    pub set_at: f64,
}

fn default_manual_source() -> String {
    SOURCE_MANUAL.to_string()
}

impl Override {
    pub fn from_json(v: &serde_json::Value) -> Option<Self> {
        let obj = v.as_object()?;
        let lvl = obj.get("level")?.as_i64()?;
        if !(0..=255).contains(&lvl) {
            return None;
        }
        let until = match obj.get("until") {
            None | Some(serde_json::Value::Null) => None,
            Some(u) => {
                let f = u.as_f64()?;
                if !f.is_finite() {
                    return None;
                }
                Some(f)
            }
        };
        let source = obj
            .get("source")
            .and_then(|s| s.as_str())
            .unwrap_or(SOURCE_MANUAL)
            .to_string();
        let set_at = obj
            .get("set_at")
            .and_then(|s| s.as_f64())
            .unwrap_or(0.0);
        if !set_at.is_finite() {
            return None;
        }
        Some(Self {
            level: lvl as u8,
            until,
            source,
            set_at,
        })
    }
}

/// Computed brightness target for a given wall-clock instant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Target {
    pub level: u8,
    pub source: String,
    pub since: f64,
    pub entry: Option<Entry>,
}

/// Status summary reported to UI / diagnostics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrightnessStatus {
    pub target: Option<Target>,
    pub next: Option<(f64, Entry)>,
    pub device_level: Option<u8>,
    pub device_fresh: bool,
    pub control: String,
    pub override_state: Option<Override>,
    pub last_result: String,
}

/// A level set by hand that the charger has not confirmed yet.
#[derive(Debug, Clone, PartialEq)]
struct PendingManual {
    level: u8,
    set_at: f64,
    /// What applied before, and applies again if the change does not get through.
    previous: Option<Override>,
}

/// Pure-Rust brightness schedule & synchronization state machine.
#[derive(Debug, Clone)]
pub struct BrightnessController {
    pub entries: Vec<Entry>,
    pub enabled: bool,
    pub zone: AppZone,
    pub override_state: Option<Override>,
    pub dim: Option<NightDim>,
    pub own: Option<OwnLevel>,
    pub allowed_levels: Vec<u8>,
    pub connected: bool,
    pub device_level: Option<u8>,
    pub device_level_at: Option<f64>,
    pub in_flight: Option<(u8, f64)>,
    pub last_result: String,
    attempt_key: Option<(u8, u64)>,
    attempts: u32,
    next_attempt_at: f64,
    expected: Option<u8>,
    last_write_at: f64,
    pending_manual: Option<PendingManual>,
    dirty: bool,
}

impl Default for BrightnessController {
    fn default() -> Self {
        Self::new(AppZone::resolve(DEFAULT_TIMEZONE))
    }
}

impl BrightnessController {
    pub fn new(zone: AppZone) -> Self {
        Self {
            entries: Vec::new(),
            enabled: true,
            zone,
            override_state: None,
            dim: None,
            own: None,
            allowed_levels: BRIGHTNESS_VALIDATED_LEVELS.to_vec(),
            connected: false,
            device_level: None,
            device_level_at: None,
            in_flight: None,
            last_result: String::new(),
            attempt_key: None,
            attempts: 0,
            next_attempt_at: 0.0,
            expected: None,
            last_write_at: f64::NEG_INFINITY,
            pending_manual: None,
            dirty: false,
        }
    }

    /// Take and clear the "settings persistence needed" flag (replaces Python `on_change` callback).
    pub fn take_changed(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    pub fn schedule(&self) -> Schedule {
        Schedule::new(self.entries.clone(), self.zone.clone())
    }

    pub fn configure(&mut self, mut entries: Vec<Entry>, enabled: bool, zone: AppZone) {
        entries.sort();
        self.entries = entries;
        self.enabled = enabled;
        self.zone = zone;
        self.reset_attempts();
    }

    fn reset_attempts(&mut self) {
        self.attempt_key = None;
        self.attempts = 0;
        self.next_attempt_at = 0.0;
    }

    /// The night in which the brightness is dimmed: when it began if `now` lies inside, and its next edge.
    pub fn dim_window(&self, now: f64) -> Option<(Option<f64>, f64)> {
        self.dim.map(|d| daily_window(d.start, d.end, &self.zone, now))
    }

    /// The change by hand that keeps this night from being dimmed.
    pub fn night_override(&self, now: f64) -> Option<&Override> {
        let since = self.dim_window(now)?.0?;
        self.override_state.as_ref().filter(|o| o.set_at >= since && o.until.is_none_or(|u| now < u))
    }

    /// What should apply at `t`, as far as it is known now.
    pub fn target_at(&self, t: f64) -> Option<Target> {
        let current = self.override_state.as_ref().filter(|o| o.until.is_none_or(|u| t < u));
        let by_override = |o: &Override| Target {
            level: o.level,
            source: o.source.clone(),
            since: o.set_at,
            entry: None,
        };
        let night = self.dim_window(t);
        if let (Some(d), Some((Some(since), _))) = (self.dim, night) {
            return Some(match current {
                Some(o) if o.set_at >= since => by_override(o),
                _ => Target { level: d.level, source: SOURCE_NIGHT.into(), since, entry: None },
            });
        }
        if let Some(o) = current {
            return Some(by_override(o));
        }
        if self.enabled
            && let Some((since, entry)) = self.schedule().active(t)
        {
            return Some(Target {
                level: entry.level,
                source: SOURCE_SCHEDULE.to_string(),
                since,
                entry: Some(entry),
            });
        }
        // The next edge as the period, so that every morning has its own attempts
        self.own.map(|o| Target {
            level: o.level,
            source: SOURCE_RESTORE.into(),
            since: night.map_or(0.0, |(_, next)| next),
            entry: None,
        })
    }

    pub fn target(&mut self, now: f64) -> Option<Target> {
        if self.override_state.as_ref().and_then(|o| o.until).is_some_and(|until| now >= until) {
            self.override_state = None;
            self.dirty = true;
        }
        self.target_at(now)
    }

    /// Every change of the level within the next 24 hours, for what is configured now.
    pub fn upcoming(&self, now: f64) -> Vec<LevelChange> {
        let horizon = now + 86400.0;
        let mut at: Vec<f64> = Vec::new();
        if self.enabled {
            at.extend(self.schedule().transitions(now).into_iter().map(|(t, _)| t));
        }
        if self.dim.is_some() {
            let mut edge = now;
            while let Some((_, next)) = self.dim_window(edge)
                && next <= horizon
            {
                at.push(next);
                edge = next;
            }
        }
        at.extend(self.override_state.as_ref().and_then(|o| o.until));
        at.retain(|t| *t > now && *t <= horizon);
        at.sort_by(f64::total_cmp);
        at.dedup();

        // Without a schedule the level from before the night comes back
        let own = self.own.map(|o| o.level).or(self.device_level);
        let applies = |t: f64| match self.target_at(t) {
            Some(x) => (Some(x.level), Some(x.source)),
            None => (own, None),
        };
        let mut before = applies(now);
        let mut out = Vec::new();
        for t in at {
            let next = applies(t);
            if before != next {
                out.push(LevelChange { at: t, level: next.0, source: next.1.clone() });
            }
            before = next;
        }
        out
    }

    pub fn next_transition(&self, now: f64) -> Option<(f64, Entry)> {
        if self.entries.is_empty() {
            None
        } else {
            self.schedule().next(now)
        }
    }

    /// Until when a change made now is kept: the next scheduled level, or the end of the dimmed night. Without a
    /// schedule it stays, and is the owner's level from then on.
    fn override_end(&self, now: f64) -> Option<f64> {
        if !self.enabled || self.entries.is_empty() {
            return None;
        }
        match self.dim_window(now) {
            Some((Some(_), end)) => Some(end),
            _ => self.next_transition(now).map(|(t, _)| t),
        }
    }

    /// Keep the current change until the owner resumes the schedule.
    pub fn keep_override(&mut self) -> bool {
        let Some(o) = self.override_state.as_mut().filter(|o| o.until.is_some()) else { return false };
        o.until = None;
        self.dirty = true;
        true
    }

    /// Let the night level apply again. A change from before this night is not affected.
    pub fn resume_night(&mut self, now: f64) -> bool {
        if self.night_override(now).is_none() {
            return false;
        }
        self.resume_schedule();
        true
    }

    pub fn set_manual(&mut self, level: u8, until: &str, now: f64) {
        let end = if until == UNTIL_NEXT { self.override_end(now) } else { None };
        let previous = match self.pending_manual.take() {
            Some(p) => p.previous,
            None => self.override_state.take(),
        };
        self.pending_manual = Some(PendingManual { level, set_at: now, previous });
        self.override_state = Some(Override {
            level,
            until: end,
            source: SOURCE_MANUAL.to_string(),
            set_at: now,
        });
        self.reset_attempts();
        self.dirty = true;
    }

    /// Level set by hand and not confirmed yet.
    pub fn pending_manual(&self) -> Option<u8> {
        self.pending_manual.as_ref().map(|p| p.level)
    }

    /// What may be saved: an unconfirmed manual level must not come back after a restart.
    pub fn persisted_override(&self) -> Option<Override> {
        match &self.pending_manual {
            Some(p) => p.previous.clone(),
            None => self.override_state.clone(),
        }
    }

    fn settle_manual(&mut self) {
        if self.pending_manual.take().is_some() {
            self.dirty = true;
        }
    }

    /// Give up an unconfirmed manual level. What applied before it applies again, so nothing of it is
    /// sent later. Returns the level and whether it had been handed to the connection.
    pub fn abandon_manual(&mut self) -> Option<(u8, bool)> {
        let p = self.pending_manual.take()?;
        let sent = self.in_flight.take_if(|(level, _)| *level == p.level).is_some();
        if self.override_state.as_ref().is_some_and(|o| o.source == SOURCE_MANUAL && o.set_at == p.set_at) {
            self.override_state = p.previous;
        }
        self.expected = None;
        self.reset_attempts();
        self.dirty = true;
        Some((p.level, sent))
    }

    /// Give up a manual level that got no result, or could not be sent, within [`IN_FLIGHT_TIMEOUT_S`].
    pub fn expire_manual(&mut self, now: f64) -> Option<(u8, bool)> {
        let p = self.pending_manual.as_ref()?;
        let since = match self.in_flight {
            Some((level, started)) if level == p.level => started,
            _ => p.set_at,
        };
        (now - since > IN_FLIGHT_TIMEOUT_S).then(|| self.abandon_manual()).flatten()
    }

    /// Register an explicit owner write as this controller's in-flight write, so the scheduler
    /// neither sends the same level again nor mistakes the read-back for an external change.
    /// Works while readings are suspended, when [`Self::decide`] has no fresh device level.
    pub fn begin_manual_write(&mut self, level: u8, now: f64) -> bool {
        if !self.connected || self.in_flight.is_some() || !self.allowed_levels.contains(&level) {
            return false;
        }
        let Some(tgt) = self.target(now).filter(|t| t.level == level) else {
            return false;
        };
        self.attempt_key = Some((tgt.level, tgt.since.to_bits()));
        self.attempts = 1;
        self.in_flight = Some((level, now));
        self.last_write_at = now;
        true
    }

    pub fn resume_schedule(&mut self) {
        self.pending_manual = None;
        self.override_state = None;
        self.reset_attempts();
        self.dirty = true;
    }

    pub fn resync(&mut self) {
        self.device_level_at = None;
        self.in_flight = None;
        self.reset_attempts();
    }

    pub fn on_connection(&mut self, connected: bool) {
        if connected != self.connected {
            self.connected = connected;
            self.device_level_at = None;
            self.in_flight = None;
            if connected {
                self.reset_attempts();
            }
        }
    }

    pub fn on_device_level(&mut self, level: Option<u8>, ts: f64) {
        let Some(level) = level else {
            return;
        };
        let fresh = self.device_level_at.is_some();
        let changed = fresh && self.device_level.is_some_and(|prev| prev != level);
        if changed && self.in_flight.is_none() && self.expected != Some(level) {
            let tgt = self.target(ts);
            if tgt.is_some_and(|t| t.level != level) {
                self.override_state = Some(Override {
                    level,
                    until: self.override_end(ts),
                    source: SOURCE_EXTERNAL.to_string(),
                    set_at: ts,
                });
                self.reset_attempts();
                self.dirty = true;
            }
        }
        self.device_level = Some(level);
        self.device_level_at = Some(ts);
        if matches!(self.dim_window(ts), Some((Some(_), _))) {
            // What the charger shows during the night without a change by hand is what was sent
            if self.night_override(ts).is_none()
                && let Some(own) = self.own.as_mut().filter(|o| level != o.level && level != o.dimmed)
            {
                own.dimmed = level;
                self.dirty = true;
            }
        } else if let Some(own) = self.own {
            let back = self.target_at(ts).is_none_or(|t| t.level == level);
            // Changed elsewhere while the app was away: that is newer than the level saved here
            let replaced = !fresh && level != own.dimmed;
            if back || replaced {
                self.own = None;
                self.dirty = true;
            }
        }
        // A change made elsewhere has replaced the manual one, or the level is reached without a write
        if self.in_flight.is_none()
            && self.pending_manual.as_ref().is_some_and(|p| {
                p.level == level
                    || self.override_state.as_ref().is_none_or(|o| o.source != SOURCE_MANUAL)
            })
        {
            self.settle_manual();
        }
    }

    /// Handle engine write result (`status`: `"applying"`, `"confirmed"`, `"failed"`, `"unknown"`, `"busy"`).
    pub fn on_result(&mut self, level: u8, status: &str, detail: &str, now: f64) {
        if status == "applying" {
            return;
        }
        self.in_flight = None;
        if status == "confirmed" {
            self.expected = Some(level);
            self.next_attempt_at = 0.0;
            self.last_result = format!("{level} % confirmed");
            if self.pending_manual() == Some(level) {
                self.settle_manual();
            }
        } else {
            let idx = self.attempts.saturating_sub(1) as usize;
            let delay = BACKOFF_S[idx.min(BACKOFF_S.len() - 1)];
            self.next_attempt_at = now + delay;
            self.last_result = format!("{level} % {status}: {detail}");
        }
    }

    /// Decide the single brightness level to write now, or `None`. Marks write as in-flight.
    pub fn decide(&mut self, now: f64) -> Option<u8> {
        if let Some((_, started)) = self.in_flight
            && now - started > IN_FLIGHT_TIMEOUT_S
        {
            self.in_flight = None;
        }
        let tgt = self.target(now)?;
        let dev_at = self.device_level_at?;
        if !self.connected
            || self.in_flight.is_some()
            || now - dev_at > READBACK_MAX_AGE_S
            || self.device_level == Some(tgt.level)
        {
            return None;
        }
        if !self.allowed_levels.contains(&tgt.level) {
            return None;
        }
        let key = (tgt.level, tgt.since.to_bits());
        if self.attempt_key != Some(key) {
            self.attempt_key = Some(key);
            self.attempts = 0;
            self.next_attempt_at = 0.0;
        }
        if self.attempts >= MAX_ATTEMPTS || now < self.next_attempt_at {
            return None;
        }
        if now - self.last_write_at < MIN_WRITE_SPACING_S {
            return None;
        }
        if tgt.source == SOURCE_NIGHT {
            let level = self.own.map(|o| o.level).or(self.device_level)?;
            let own = Some(OwnLevel { level, dimmed: tgt.level });
            if self.own != own {
                self.own = own;
                self.dirty = true;
            }
        }
        self.attempts += 1;
        self.in_flight = Some((tgt.level, now));
        self.last_write_at = now;
        Some(tgt.level)
    }

    pub fn format_time(&self, t: f64, now: f64) -> String {
        self.zone.format_relative_time(t, now)
    }

    pub fn status(&mut self, now: f64) -> BrightnessStatus {
        let tgt = self.target(now);
        let nxt = if self.enabled {
            self.next_transition(now)
        } else {
            None
        };
        let control = if self.allowed_levels.is_empty() {
            BRIGHTNESS_NOT_VALIDATED.to_string()
        } else if let Some(ref t) = tgt {
            if !self.connected {
                format!("not connected - {} % will be applied after reconnecting", t.level)
            } else if !self.allowed_levels.contains(&t.level) {
                format!("{} % is not a validated level - not sent", t.level)
            } else if let Some((lvl, _)) = self.in_flight {
                format!("writing {lvl} %")
            } else if self.device_level_at.is_none() {
                "waiting for the charger's state".to_string()
            } else if self.device_level == Some(t.level) {
                "in sync".to_string()
            } else if self.attempts >= MAX_ATTEMPTS {
                "write failed repeatedly - waiting for the next change".to_string()
            } else if now < self.next_attempt_at {
                format!("retry after {}", self.format_time(self.next_attempt_at, now))
            } else {
                "pending".to_string()
            }
        } else {
            "automatic control off".to_string()
        };
        BrightnessStatus {
            target: tgt,
            next: nxt,
            device_level: self.device_level,
            device_fresh: self.device_level_at.is_some(),
            control,
            override_state: self.override_state.clone(),
            last_result: self.last_result.clone(),
        }
    }
}
