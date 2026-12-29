//! Connection-time & manual `SET 06` clock initialization, duplicate suppression, and diagnostic hold.
//!
//! Exact behavioural port of `desktop/x783_dashboard/clock_init.py`:
//! - One write per connection / back-online / time-zone-change event (never periodic).
//! - Manual "Sync clock now" runs once per click, bypassing the recent-write cache and diagnostic hold.
//! - Diagnostic hold (`clock-hold.json`) suppresses automatic writes only, expires automatically
//!   (<= 72 h), and persists with `fsync` + atomic rename.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::Offset;
use serde::{Deserialize, Serialize};
use x783_protocol::{ProtocolError, build_time_init_frame, diff_state_readback};

pub const KIND: &str = "time-init";
pub const REASON_CONNECTED: &str = "connected";
pub const REASON_ONLINE: &str = "back online";
pub const REASON_ZONE: &str = "time zone changed";
pub const REASON_MANUAL: &str = "manual";

pub const RECENT_S: f64 = 90.0;
pub const ZONE_RECHECK_S: f64 = 5.0;

pub const OK: &str = "accepted";
pub const FAILED: &str = "failed";
pub const UNKNOWN: &str = "unknown";
pub const SUPPRESSED: &str = "suppressed";
pub const SKIPPED: &str = "skipped";

pub const HOLD_FILE: &str = "clock-hold.json";
pub const HOLD_MAX_H: f64 = 72.0;

/// Compute naive local wall clock + UTC offset minutes for `now` (whole seconds, truncated).
pub fn local_payload(now: f64, offset_minutes: i32) -> (DateTime, i32) {
    let whole_s = now.floor() as i64;
    let ts = Timestamp::from_second(whole_s).unwrap_or(Timestamp::UNIX_EPOCH);
    let off = Offset::from_seconds(offset_minutes * 60).unwrap_or(Offset::UTC);
    (off.to_datetime(ts), offset_minutes)
}

/// Process-wide record of accepted clock writes per charger (suppresses BLE <-> Cloud duplicates).
#[derive(Debug, Default, Clone)]
pub struct RecentClockWrites {
    inner: Arc<Mutex<HashMap<String, (f64, i32)>>>,
}

impl RecentClockWrites {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn note(&self, address: &str, when: f64, offset: i32) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(address.to_ascii_uppercase(), (when, offset));
    }

    pub fn fresh(&self, address: &str, now: f64, offset: i32) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match guard.get(&address.to_ascii_uppercase()) {
            Some(&(when, off)) => off == offset && (0.0..RECENT_S).contains(&(now - when)),
            None => false,
        }
    }

    pub fn clear(&self) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

/// Persisted diagnostic clock hold file structure (`clock-hold.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HoldRecord {
    pub until: f64,
    pub started: f64,
    #[serde(default)]
    pub by: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HoldStatus {
    pub until: f64,
    pub started: f64,
    pub by: String,
    pub suppressed: u64,
}

/// Diagnostic hold suppressing automatic `SET 06` writes (manual sync still works).
#[derive(Debug, Clone)]
pub struct ClockHold {
    path: Option<PathBuf>,
    state: Arc<Mutex<HoldInner>>,
}

#[derive(Debug, Default)]
struct HoldInner {
    record: Option<HoldRecord>,
    loaded: bool,
    suppressed: u64,
}

impl ClockHold {
    pub fn in_memory() -> Self {
        Self {
            path: None,
            state: Arc::new(Mutex::new(HoldInner::default())),
        }
    }

    pub fn with_file(path: impl Into<PathBuf>) -> Self {
        Self {
            path: Some(path.into()),
            state: Arc::new(Mutex::new(HoldInner::default())),
        }
    }

    pub fn for_local_dir(local_dir: &Path) -> Self {
        Self::with_file(local_dir.join(HOLD_FILE))
    }

    fn load_locked(&self, inner: &mut HoldInner) {
        if inner.loaded {
            return;
        }
        inner.loaded = true;
        let Some(ref p) = self.path else {
            return;
        };
        if !p.exists() {
            return;
        }
        let parsed = fs::read_to_string(p)
            .ok()
            .and_then(|s| serde_json::from_str::<HoldRecord>(&s).ok());
        match parsed {
            Some(rec) if rec.until.is_finite() && rec.started.is_finite() && rec.until > rec.started => {
                inner.record = Some(rec);
            }
            _ => {
                let _ = fs::remove_file(p);
            }
        }
    }

    fn remove_file(&self) {
        if let Some(ref p) = self.path {
            let _ = fs::remove_file(p);
        }
    }

    pub fn active(&self, now: f64) -> bool {
        let mut inner = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.load_locked(&mut inner);
        let Some(ref rec) = inner.record else {
            return false;
        };
        if now >= rec.until {
            inner.record = None;
            inner.suppressed = 0;
            self.remove_file();
            return false;
        }
        true
    }

    pub fn start(&self, hours: f64, by: impl Into<String>, now: f64) -> Result<HoldRecord, String> {
        if !hours.is_finite() || hours <= 0.0 || hours > HOLD_MAX_H {
            return Err(format!("hours must be > 0 and <= {HOLD_MAX_H}"));
        }
        let rec = HoldRecord {
            until: now + hours * 3600.0,
            started: now,
            by: by.into(),
        };
        let mut inner = self.state.lock().unwrap_or_else(|e| e.into_inner());
        inner.loaded = true;
        let was_none = inner.record.is_none();
        inner.record = Some(rec.clone());
        if was_none {
            inner.suppressed = 0;
        }
        if let Some(ref p) = self.path {
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let tmp = PathBuf::from(format!("{}.tmp", p.display()));
            let payload = serde_json::to_string(&rec).map_err(|e| e.to_string())?;
            {
                let mut f = File::create(&tmp).map_err(|e| e.to_string())?;
                f.write_all(payload.as_bytes()).map_err(|e| e.to_string())?;
                f.flush().map_err(|e| e.to_string())?;
                f.sync_all().map_err(|e| e.to_string())?;
            }
            fs::rename(&tmp, p).map_err(|e| e.to_string())?;
        }
        Ok(rec)
    }

    pub fn stop(&self) -> bool {
        let mut inner = self.state.lock().unwrap_or_else(|e| e.into_inner());
        inner.loaded = true;
        let was = inner.record.take().is_some();
        inner.suppressed = 0;
        self.remove_file();
        was
    }

    pub fn status(&self, now: f64) -> Option<HoldStatus> {
        if !self.active(now) {
            return None;
        }
        let inner = self.state.lock().unwrap_or_else(|e| e.into_inner());
        inner.record.as_ref().map(|r| HoldStatus {
            until: r.until,
            started: r.started,
            by: r.by.clone(),
            suppressed: inner.suppressed,
        })
    }

    pub fn note_suppressed(&self) {
        let mut inner = self.state.lock().unwrap_or_else(|e| e.into_inner());
        inner.suppressed += 1;
    }
}

/// Diagnostic record of the last `SET 06` attempt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClockAttemptRecord {
    pub reason: String,
    pub status: String,
    pub detail: String,
    pub at: f64,
    pub offset: Option<i32>,
    #[serde(default)]
    pub sent: String,
    #[serde(default)]
    pub transport: String,
}

/// Per-engine clock initialization policy tracker.
#[derive(Debug, Clone)]
pub struct ClockInit {
    pub address: String,
    pub enabled: bool,
    pub pending: Option<String>,
    pub manual: bool,
    pub in_flight: bool,
    pub is_ready: bool,
    pub attempted_offset: Option<i32>,
    last_zone_check: f64,
    sent: Option<DateTime>,
    pub last: Option<ClockAttemptRecord>,
    recent: RecentClockWrites,
    hold: ClockHold,
}

impl ClockInit {
    pub fn new(address: impl Into<String>, recent: RecentClockWrites, hold: ClockHold) -> Self {
        Self {
            address: address.into(),
            enabled: true,
            pending: None,
            manual: false,
            in_flight: false,
            is_ready: false,
            attempted_offset: None,
            last_zone_check: 0.0,
            sent: None,
            last: None,
            recent,
            hold,
        }
    }

    pub fn payload(&mut self, now: f64, offset_minutes: i32) -> (DateTime, i32) {
        let (local, off) = local_payload(now, offset_minutes);
        self.sent = Some(local);
        (local, off)
    }

    pub fn request_manual(&mut self) -> Result<(), &'static str> {
        if !self.enabled {
            return Err("clock writes are switched off in this copy");
        }
        if self.in_flight || self.manual {
            return Err("the clock is already being set");
        }
        if !self.is_ready {
            return Err("wait for the first charger reading");
        }
        self.manual = true;
        Ok(())
    }

    pub fn reset(&mut self, reason: &str) {
        if self.in_flight {
            return;
        }
        self.pending = Some(reason.to_string());
        self.is_ready = false;
        self.manual = false;
        if reason == REASON_CONNECTED {
            self.attempted_offset = None;
        }
    }

    pub fn ready(&mut self) {
        self.is_ready = true;
    }

    /// The last attempt had a result that is not an open question, so a mere hiccup of the connection is no reason
    /// for another write. `false` before the first attempt.
    pub fn settled(&self) -> bool {
        self.last.as_ref().is_some_and(|r| matches!(r.status.as_str(), OK | SKIPPED | SUPPRESSED))
    }

    /// An automatic write that never left this computer stays due.
    pub fn retry(&mut self, reason: &str) {
        self.pending = Some(reason.to_string());
    }

    pub fn cancel(&mut self) {
        self.pending = None;
        self.is_ready = false;
        self.in_flight = false;
        self.manual = false;
    }

    /// Return the reason a `SET 06` write is due right now, or `None`.
    pub fn due(&mut self, now: f64, offset_minutes: i32) -> Option<String> {
        if !self.enabled || self.in_flight || !self.is_ready {
            return None;
        }
        if self.manual {
            return Some(REASON_MANUAL.to_string());
        }
        if self.pending.is_none()
            && let Some(prev_off) = self.attempted_offset
            && now - self.last_zone_check >= ZONE_RECHECK_S
        {
            self.last_zone_check = now;
            if offset_minutes != prev_off {
                self.pending = Some(REASON_ZONE.to_string());
            }
        }
        let reason = self.pending.clone()?;
        if self.hold.active(now) {
            self.pending = None;
            self.attempted_offset = Some(offset_minutes);
            self.hold.note_suppressed();
            self.last = Some(ClockAttemptRecord {
                reason,
                status: SUPPRESSED.to_string(),
                detail: "automatic clock synchronisation is held for a clock-drift measurement; nothing was sent".into(),
                at: now,
                offset: Some(offset_minutes),
                sent: String::new(),
                transport: String::new(),
            });
            return None;
        }
        if reason != REASON_ZONE && self.recent.fresh(&self.address, now, offset_minutes) {
            self.pending = None;
            self.attempted_offset = Some(offset_minutes);
            self.last = Some(ClockAttemptRecord {
                reason,
                status: SKIPPED.to_string(),
                detail: "a clock write was accepted moments ago".into(),
                at: now,
                offset: Some(offset_minutes),
                sent: String::new(),
                transport: String::new(),
            });
            return None;
        }
        Some(reason)
    }

    pub fn started(&mut self, now: f64, offset_minutes: i32) -> Option<String> {
        if self.manual {
            self.manual = false;
            self.in_flight = true;
            self.attempted_offset = Some(offset_minutes);
            self.last_zone_check = now;
            return Some(REASON_MANUAL.to_string());
        }
        let reason = self.pending.take();
        self.in_flight = true;
        self.attempted_offset = Some(offset_minutes);
        self.last_zone_check = now;
        reason
    }

    pub fn finished(
        &mut self,
        reason: &str,
        status: &str,
        detail: &str,
        offset: Option<i32>,
        now: f64,
        transport_name: &str,
    ) -> ClockAttemptRecord {
        self.in_flight = false;
        if let Some(off) = offset {
            self.attempted_offset = Some(off);
        }
        let sent_text = self
            .sent
            .take()
            .map(|dt| format!("{:02}:{:02}:{:02}", dt.hour(), dt.minute(), dt.second()))
            .unwrap_or_default();
        let rec = ClockAttemptRecord {
            reason: reason.to_string(),
            status: status.to_string(),
            detail: detail.to_string(),
            at: now,
            offset: self.attempted_offset,
            sent: sent_text,
            transport: transport_name.to_string(),
        };
        self.last = Some(rec.clone());
        if status == OK
            && let Some(off) = self.attempted_offset
        {
            self.recent.note(&self.address, now, off);
        }
        rec
    }
}

/// Shared `SET 06` frame builder for Bluetooth and Cloud engines.
pub fn build_write_frame(
    ci: &mut ClockInit,
    now: f64,
    offset_minutes: i32,
) -> Result<(Vec<u8>, i32), ProtocolError> {
    let (local, offset) = ci.payload(now, offset_minutes);
    let frame = build_time_init_frame(local, offset)?;
    Ok((frame, offset))
}

/// Shared `11 06` acknowledgement interpretation.
pub fn interpret_ack_code(code: u8) -> (&'static str, String) {
    if code != 0 {
        (
            FAILED,
            format!("charger rejected the command (status 0x{code:02X})"),
        )
    } else {
        (OK, "acknowledged by the charger".into())
    }
}

/// Return any `AA 01` byte offsets that changed unexpectedly during a `SET 06` write.
pub fn unexpected_state_changes(before: &[u8], after: &[u8]) -> Vec<usize> {
    let (_wrong, others) = diff_state_readback(before, after, &Default::default());
    others
}
