//! Tracked display setting operations (`Settings -> Save`) with verify-never-resend lifecycle.
//!
//! Exact behavioural port of `desktop/x783_dashboard/setting_ops.py`:
//! `QUEUED -> SENDING -> VERIFYING -> CONFIRMED / FAILED / UNKNOWN`.
//! Never double-sends the same kind while active; unknown outcomes verify by read-back only.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};
use x783_protocol::ScreensaverConfig;

pub const SEND_TIMEOUT_S: f64 = 120.0;
pub const VERIFY_TIMEOUT_S: f64 = 180.0;
const RECENT_MAX: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingKind {
    Clock,
    Appearance,
    Timer,
}

impl SettingKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Clock => "clock",
            Self::Appearance => "appearance",
            Self::Timer => "timer",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SettingValue {
    Clock(bool),
    Appearance {
        time_24h: bool,
        clock_style: u8,
        wallpaper: String,
    },
    Timer(u8),
}

impl SettingValue {
    pub const fn kind(&self) -> SettingKind {
        match self {
            Self::Clock(_) => SettingKind::Clock,
            Self::Appearance { .. } => SettingKind::Appearance,
            Self::Timer(_) => SettingKind::Timer,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpState {
    Queued,
    Sending,
    Verifying,
    Confirmed,
    Failed,
    Unknown,
}

impl OpState {
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Sending | Self::Verifying)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Sending => "sending",
            Self::Verifying => "verifying",
            Self::Confirmed => "confirmed",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }
}

pub fn timeout_words(minutes: u8) -> String {
    if minutes == 0 {
        "never (always on)".into()
    } else {
        format!("{minutes} min")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingOp {
    pub seq: u64,
    pub kind: SettingKind,
    pub value: SettingValue,
    pub source: String,
    pub created: f64,
    pub state: OpState,
    pub detail: String,
    pub sent_at: Option<f64>,
    pub verify_after: Option<f64>,
    pub ended_at: Option<f64>,
    pub engine_silent: bool,
}

impl SettingOp {
    pub const fn is_active(&self) -> bool {
        self.state.is_active()
    }

    pub fn tag(&self) -> String {
        format!("#{}", self.seq)
    }

    pub fn words(&self) -> String {
        match &self.value {
            SettingValue::Clock(on) => format!("clock {}", if *on { "on" } else { "off" }),
            SettingValue::Appearance { .. } => "time format, clock style and wallpaper".into(),
            SettingValue::Timer(mins) => format!("screen timeout {}", timeout_words(*mins)),
        }
    }

    pub fn describe(&self) -> String {
        match &self.value {
            SettingValue::Appearance {
                time_24h,
                clock_style,
                wallpaper,
            } => format!(
                "appearance {}-hour, style {clock_style}, wallpaper {wallpaper}",
                if *time_24h { "24" } else { "12" }
            ),
            _ => self.words(),
        }
    }
}

/// Check whether the charger's read-back matches `value` (`None` if insufficient data).
pub fn matches_readback(
    value: &SettingValue,
    cfg: Option<&ScreensaverConfig>,
    sleep_time: Option<u8>,
) -> Option<bool> {
    match value {
        SettingValue::Timer(mins) => sleep_time.map(|s| s == *mins),
        SettingValue::Clock(on) => cfg.map(|c| c.enabled == *on),
        SettingValue::Appearance {
            time_24h,
            clock_style,
            wallpaper,
        } => cfg.map(|c| {
            c.time_24h == *time_24h && c.clock_style == *clock_style && c.wallpaper == *wallpaper
        }),
    }
}

pub fn actual_words(
    kind: SettingKind,
    cfg: Option<&ScreensaverConfig>,
    sleep_time: Option<u8>,
) -> String {
    match kind {
        SettingKind::Timer => match sleep_time {
            None => "unknown".into(),
            Some(m) => format!("screen timeout {}", timeout_words(m)),
        },
        SettingKind::Clock => match cfg {
            None => "unknown".into(),
            Some(c) => format!("clock {}", if c.enabled { "on" } else { "off" }),
        },
        SettingKind::Appearance => match cfg {
            None => "unknown".into(),
            Some(c) => format!(
                "{}-hour, style {}, wallpaper {}",
                if c.time_24h { "24" } else { "12" },
                c.clock_style,
                c.wallpaper
            ),
        },
    }
}

/// Queue and verification tracker for owner-initiated display setting writes.
#[derive(Debug, Default, Clone)]
pub struct SettingOps {
    seq: u64,
    pub ops: Vec<SettingOp>,
    pub recent: VecDeque<SettingOp>,
}

impl SettingOps {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn active(&self, kind: Option<SettingKind>) -> Option<&SettingOp> {
        self.ops
            .iter()
            .find(|op| op.is_active() && kind.is_none_or(|k| op.kind == k))
    }

    pub fn busy(&self) -> bool {
        self.active(None).is_some()
    }

    pub fn sending(&self, kind: SettingKind) -> Option<&SettingOp> {
        self.ops
            .iter()
            .find(|o| o.state == OpState::Sending && o.kind == kind)
    }

    /// Operation an engine result belongs to (the one being sent, or an engine-silent verifying one).
    pub fn result_target_seq(&self, kind: SettingKind) -> Option<u64> {
        self.ops
            .iter()
            .find(|o| o.state == OpState::Sending && o.kind == kind)
            .or_else(|| {
                self.ops.iter().find(|o| {
                    o.state == OpState::Verifying && o.kind == kind && o.engine_silent
                })
            })
            .map(|o| o.seq)
    }

    pub fn in_slot(&self) -> Option<&SettingOp> {
        self.ops.iter().find(|o| o.state == OpState::Sending)
    }

    pub fn next_queued(&self) -> Option<&SettingOp> {
        self.ops.iter().find(|o| o.state == OpState::Queued)
    }

    /// Overlay active pending clock/appearance requests onto the charger's last read-back.
    pub fn overlay(&self, cfg: Option<&ScreensaverConfig>) -> Option<ScreensaverConfig> {
        let mut out = cfg?.clone();
        for op in &self.ops {
            if !op.is_active() {
                continue;
            }
            match &op.value {
                SettingValue::Clock(on) => out.enabled = *on,
                SettingValue::Appearance {
                    time_24h,
                    clock_style,
                    wallpaper,
                } => {
                    out.time_24h = *time_24h;
                    out.clock_style = *clock_style;
                    out.wallpaper = wallpaper.clone();
                }
                SettingValue::Timer(_) => {}
            }
        }
        Some(out)
    }

    pub fn overlay_timer(&self, minutes: Option<u8>) -> Option<u8> {
        for op in &self.ops {
            if op.is_active()
                && let SettingValue::Timer(m) = op.value
            {
                return Some(m);
            }
        }
        minutes
    }

    pub fn signature(&self) -> Vec<(u64, OpState)> {
        let mut sig: Vec<(u64, OpState)> = self.ops.iter().map(|o| (o.seq, o.state)).collect();
        let skip = self.recent.len().saturating_sub(2);
        sig.extend(self.recent.iter().skip(skip).map(|o| (o.seq, o.state)));
        sig
    }

    pub fn submit(
        &mut self,
        value: SettingValue,
        source: impl Into<String>,
        now: f64,
    ) -> Result<SettingOp, String> {
        let kind = value.kind();
        if let Some(busy) = self.active(Some(kind)) {
            return Err(format!("{} is still being applied", busy.words()));
        }
        self.seq += 1;
        let op = SettingOp {
            seq: self.seq,
            kind,
            value,
            source: source.into(),
            created: now,
            state: OpState::Queued,
            detail: String::new(),
            sent_at: None,
            verify_after: None,
            ended_at: None,
            engine_silent: false,
        };
        self.ops.push(op.clone());
        Ok(op)
    }

    pub fn start(&mut self, seq: u64, now: f64) -> Option<SettingOp> {
        let op = self.ops.iter_mut().find(|o| o.seq == seq)?;
        op.state = OpState::Sending;
        op.sent_at = Some(now);
        Some(op.clone())
    }

    pub fn finish(&mut self, seq: u64, status: &str, detail: &str, now: f64) -> Option<SettingOp> {
        let idx = self.ops.iter().position(|o| o.seq == seq)?;
        if status == "confirmed" {
            return Some(self.end_at(idx, OpState::Confirmed, detail.to_string(), now));
        }
        if status == "unknown" && !detail.starts_with("not sent") {
            let op = &mut self.ops[idx];
            op.state = OpState::Verifying;
            op.detail = detail.to_string();
            op.verify_after = Some(now);
            op.engine_silent = false;
            return Some(op.clone());
        }
        Some(self.end_at(idx, OpState::Failed, detail.to_string(), now))
    }

    pub fn on_state(
        &mut self,
        cfg: Option<&ScreensaverConfig>,
        stamp: f64,
        sleep_time: Option<u8>,
        now: f64,
    ) -> Vec<SettingOp> {
        let seqs: Vec<u64> = self
            .ops
            .iter()
            .filter(|o| {
                o.state == OpState::Verifying
                    && o.verify_after.is_some_and(|va| stamp >= va)
            })
            .map(|o| o.seq)
            .collect();

        let mut done = Vec::new();
        for seq in seqs {
            let Some(idx) = self.ops.iter().position(|o| o.seq == seq) else {
                continue;
            };
            let Some(ok) = matches_readback(&self.ops[idx].value, cfg, sleep_time) else {
                continue;
            };
            let kind = self.ops[idx].kind;
            let ended = if ok {
                self.end_at(
                    idx,
                    OpState::Confirmed,
                    "verified by a later state read".into(),
                    now,
                )
            } else {
                self.end_at(
                    idx,
                    OpState::Failed,
                    format!(
                        "not applied: the charger still reports {}",
                        actual_words(kind, cfg, sleep_time)
                    ),
                    now,
                )
            };
            done.push(ended);
        }
        done
    }

    pub fn drop_queued(&mut self, reason: &str, now: f64) -> Vec<SettingOp> {
        let seqs: Vec<u64> = self
            .ops
            .iter()
            .filter(|o| o.state == OpState::Queued)
            .map(|o| o.seq)
            .collect();
        let mut dropped = Vec::new();
        for seq in seqs {
            if let Some(idx) = self.ops.iter().position(|o| o.seq == seq) {
                dropped.push(self.end_at(idx, OpState::Failed, format!("not sent: {reason}"), now));
            }
        }
        dropped
    }

    pub fn expire(&mut self, now: f64) -> Vec<SettingOp> {
        let seqs: Vec<u64> = self.ops.iter().map(|o| o.seq).collect();
        let mut changed = Vec::new();
        for seq in seqs {
            let Some(idx) = self.ops.iter().position(|o| o.seq == seq) else {
                continue;
            };
            let op = &mut self.ops[idx];
            if op.state == OpState::Sending
                && op.sent_at.is_some_and(|s| now - s > SEND_TIMEOUT_S)
            {
                op.state = OpState::Verifying;
                op.detail = "no result from the connection".into();
                op.verify_after = Some(now);
                op.engine_silent = true;
                changed.push(op.clone());
            } else if op.state == OpState::Verifying
                && op.verify_after.is_some_and(|v| now - v > VERIFY_TIMEOUT_S)
            {
                let ended = self.end_at(
                    idx,
                    OpState::Unknown,
                    "no state read to verify it".into(),
                    now,
                );
                changed.push(ended);
            }
        }
        changed
    }

    pub fn clear(&mut self, reason: &str, now: f64) {
        while !self.ops.is_empty() {
            let st = if self.ops[0].state == OpState::Queued {
                OpState::Failed
            } else {
                OpState::Unknown
            };
            self.end_at(0, st, reason.to_string(), now);
        }
    }

    fn end_at(&mut self, idx: usize, state: OpState, detail: String, now: f64) -> SettingOp {
        let mut op = self.ops.remove(idx);
        op.state = state;
        op.detail = detail;
        op.ended_at = Some(now);
        if self.recent.len() == RECENT_MAX {
            self.recent.pop_front();
        }
        self.recent.push_back(op.clone());
        op
    }
}
