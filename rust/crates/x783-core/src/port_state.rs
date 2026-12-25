//! Derived per-port output states and output sessions, computed only from `AA 06` telemetry.
//!
//! Preserves every invariant from `desktop/x783_dashboard/port_state.py`:
//! - States describe charger output only, never connected battery state.
//! - Planned gaps (`Stay Dark`) never end a session and are never integrated into energy.
//! - 0.1 A resolution-limit alternation (`0.0 A <-> 0.1 A`) is tracked over a contiguous 15-sample window.
//! - Sessions integrate trapezoidal Wh over measured sample pairs (`dt <= max_dt`) and record
//!   `resolution_wh` / `approximate` / `incomplete` honestly.
//!
//! One deliberate difference: a loss of the link or a change of transport does not by itself make an
//! interval unmeasured. The rule shared with the graphs (`history::measured`) decides.

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};
use x783_protocol::{PortRawState, PortReading, PortSnapshot, handshake_protocol_name};

pub const LOW_MAX_AMPS: f64 = 0.1;
pub const RESOLUTION_WINDOW: usize = 15;
pub const GAP_END_S: f64 = 600.0;
pub const IDLE_END_S: f64 = 600.0;
pub const TRACE_MAX_POINTS: usize = 3000;
pub const APPROXIMATE_SHARE: f64 = 0.10;

pub const DERIVED_NOTE: &str =
    "Inferred from the charger's V / A / W telemetry; not a state reported by the charger.";
pub const LOW_RES_NOTE: &str = "The charger reports current in 0.1 A increments. At very low loads, readings may alternate between zero and the smallest measurable step. This does not necessarily mean charging is repeatedly stopping and restarting.";
pub const APPROXIMATE_NOTE: &str = "≈ approximate: much of this session's output was at or below the charger's 0.1 A step. The true current behind readings of 0.0 and 0.1 A is unknown, and pulses shorter than a poll are not captured. No correction is applied.";

/// Inferred output state key for a single port.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputStateKey {
    Off,
    Idle,
    Low,
    LowRes,
    Active,
}

impl OutputStateKey {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Idle => "idle",
            Self::Low => "low",
            Self::LowRes => "lowres",
            Self::Active => "active",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Idle => "No measurable current",
            Self::Low => "Low output",
            Self::LowRes => "Low output · limited resolution",
            Self::Active => "Delivering",
        }
    }

    pub const fn delivering(self) -> bool {
        matches!(self, Self::Low | Self::Active)
    }

    pub fn description(self) -> String {
        match self {
            Self::Off => "No output on this port.".into(),
            Self::Idle => "Output flag set but 0.0 A / 0.0 W reported. The current may be below the charger's 0.1 A step, the device may draw nothing, or it may have been unplugged: the telemetry cannot tell these apart.".into(),
            Self::Low => "Delivering at 0.1 A or less (the charger's smallest current step). This says nothing about the connected device's battery.".into(),
            Self::LowRes => format!("{LOW_RES_NOTE} Shown while this port's recent readings alternate between 0.0 A and 0.1 A with the output flag and voltage set. It says nothing about the connected device's battery."),
            Self::Active => "Delivering power (more than 0.1 A measured).".into(),
        }
    }
}

/// Output state value with label and description.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputState {
    pub key: OutputStateKey,
    pub label: String,
    pub description: String,
}

impl OutputState {
    pub fn from_key(key: OutputStateKey) -> Self {
        Self {
            key,
            label: key.label().to_string(),
            description: key.description(),
        }
    }

    pub const fn delivering(&self) -> bool {
        self.key.delivering()
    }
}

/// Classify a single port reading without history.
pub fn classify(r: &PortReading) -> OutputState {
    let key = match r.state() {
        PortRawState::Off => OutputStateKey::Off,
        PortRawState::Enabled => OutputStateKey::Idle,
        PortRawState::Active => {
            if r.amps <= LOW_MAX_AMPS {
                OutputStateKey::Low
            } else {
                OutputStateKey::Active
            }
        }
    };
    OutputState::from_key(key)
}

#[inline]
pub fn has_output(r: &PortReading) -> bool {
    r.watts > 0.0 || r.amps > 0.0
}

#[inline]
pub fn port_live(r: &PortReading) -> bool {
    r.flag != 0 && r.volts > 0.0
}

#[inline]
pub fn current_steps(r: &PortReading) -> i32 {
    (r.amps * 10.0).round() as i32
}

/// Resolution-aware classification checking for contiguous `0 <-> 1` current-step alternation.
pub fn classify_recent(r: &PortReading, recent: &VecDeque<Option<i32>>) -> OutputState {
    let st = classify(r);
    if matches!(st.key, OutputStateKey::Idle | OutputStateKey::Low)
        && port_live(r)
        && current_steps(r) <= 1
        && !recent.iter().any(Option::is_none)
        && recent.contains(&Some(0))
        && recent.contains(&Some(1))
    {
        return OutputState::from_key(OutputStateKey::LowRes);
    }
    st
}

/// Short protocol prefix from the live protocol byte (`"PPS"`, `"PD"`, `"0x0B"`, or `""`).
pub fn protocol_short(r: &PortReading) -> String {
    match r.protocol_code() {
        None | Some(0) => String::new(),
        Some(code) => match handshake_protocol_name(code) {
            Some(name) => name.to_string(),
            None => format!("0x{code:02X}"),
        },
    }
}

/// Supply badge text (`"PPS · 9.1 V"`, `"PD · 20.0 V"`, `"5.0 V"`, or `""` at 0 V).
pub fn supply_badge(r: &PortReading) -> String {
    if r.volts <= 0.0 {
        return String::new();
    }
    let name = protocol_short(r);
    if name.is_empty() {
        format!("{:.1} V", r.volts)
    } else {
        format!("{name} · {:.1} V", r.volts)
    }
}

/// A continuous output session observed on one port.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Session {
    pub port: String,
    pub start: f64,
    pub last_active: f64,
    pub partial: bool,
    pub energy_wh: f64,
    pub peak_w: f64,
    pub resolution_wh: f64,
    pub low_res_s: f64,
    pub measured_s: f64,
    pub unmeasured_s: f64,
    pub unobserved_s: f64,
    pub end: Option<f64>,
    pub end_reason: String,
    /// `(timestamp, watts)` pairs; `watts.is_nan()` marks a gap.
    pub trace: Vec<(f64, f64)>,
    pub trace_merges: u32,
}

impl Session {
    pub fn new(port: impl Into<String>, start: f64, partial: bool) -> Self {
        Self {
            port: port.into(),
            start,
            last_active: start,
            partial,
            energy_wh: 0.0,
            peak_w: 0.0,
            resolution_wh: 0.0,
            low_res_s: 0.0,
            measured_s: 0.0,
            unmeasured_s: 0.0,
            unobserved_s: 0.0,
            end: None,
            end_reason: String::new(),
            trace: Vec::new(),
            trace_merges: 0,
        }
    }

    pub fn duration_s(&self) -> f64 {
        self.end.unwrap_or(self.last_active) - self.start
    }

    pub fn average_w(&self) -> Option<f64> {
        if self.measured_s <= 0.0 {
            None
        } else {
            Some(self.energy_wh * 3600.0 / self.measured_s)
        }
    }

    pub fn approximate(&self) -> bool {
        self.resolution_wh > 0.0 && self.resolution_wh >= APPROXIMATE_SHARE * self.energy_wh
    }

    pub fn approximate_note(&self) -> String {
        format!(
            "{APPROXIMATE_NOTE} One 0.1 A step over the {} spent at that limit corresponds to {}.",
            format_duration(self.low_res_s),
            format_energy(self.resolution_wh)
        )
    }

    pub fn incomplete(&self) -> bool {
        self.unobserved_s > 0.0
    }

    pub fn energy_text(&self) -> String {
        if self.incomplete() {
            format!("≥ {} measured", format_energy(self.energy_wh))
        } else if self.approximate() {
            format!("≈ {}", format_energy(self.energy_wh))
        } else {
            format_energy(self.energy_wh)
        }
    }

    pub fn summary(&self) -> String {
        let mut s = format!("{} · {}", format_duration(self.duration_s()), self.energy_text());
        if let Some(avg) = self.average_w() {
            s.push_str(&format!(" · avg {avg:.1} W"));
        }
        s.push_str(&format!(" · peak {:.1} W", self.peak_w));
        if self.incomplete() {
            s.push_str(&format!(
                " · incomplete: {} not observed (monitoring paused at night)",
                format_duration(self.unobserved_s)
            ));
        }
        let other_unmeasured = self.unmeasured_s - self.unobserved_s;
        if other_unmeasured > 0.5 {
            s.push_str(&format!(" · {} without data", format_duration(other_unmeasured)));
        }
        if self.partial {
            s.push_str(" (started before data)");
        }
        if self.approximate() {
            s.push_str(&format!(
                " (approximate: up to {} unresolved at the 0.1 A step)",
                format_energy(self.resolution_wh)
            ));
        }
        s
    }

    fn add_point(&mut self, t: f64, w: f64) {
        self.trace.push((t, w));
        if self.trace.len() > TRACE_MAX_POINTS {
            let mut merged = Vec::with_capacity(self.trace.len().div_ceil(2));
            let (pairs, rem) = self.trace.as_chunks::<2>();
            for &[a, b] in pairs {
                merged.push(((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0));
            }
            if let Some(&last) = rem.first() {
                merged.push(last);
            }
            self.trace = merged;
            self.trace_merges += 1;
        }
    }
}

/// Stateful per-port session and output-state tracker.
#[derive(Debug, Clone)]
pub struct PortTracker {
    pub port: String,
    pub max_dt: f64,
    pub end_after_s: f64,
    pub gap_end_s: f64,
    pub idle_end_s: f64,
    pub session: Option<Session>,
    pub last_session: Option<Session>,
    pub state: Option<OutputState>,
    pub state_since: Option<f64>,
    pub last_reading: Option<PortReading>,
    recent: VecDeque<Option<i32>>,
    last_t: Option<f64>,
    /// `max_dt` when the last reading arrived: it decides how long that reading holds.
    last_max_dt: f64,
    last_w: f64,
    inactive_since: Option<f64>,
    off_since: Option<f64>,
    inactive_after_gap: bool,
    pending_measured: f64,
    pending_unmeasured: f64,
    pending_resolution: f64,
    pending_low_s: f64,
    last_low: bool,
    /// The interval up to the next reading was not measured, whatever its length.
    unobserved: bool,
    planned_gap: bool,
    inactive_after_planned: bool,
    pending_unobserved: f64,
}

impl PortTracker {
    pub fn new(port: impl Into<String>) -> Self {
        Self::with_limits(port, 10.0, 30.0, GAP_END_S, IDLE_END_S)
    }

    pub fn with_limits(
        port: impl Into<String>,
        max_dt: f64,
        end_after_s: f64,
        gap_end_s: f64,
        idle_end_s: f64,
    ) -> Self {
        Self {
            port: port.into(),
            max_dt,
            end_after_s,
            gap_end_s,
            idle_end_s,
            session: None,
            last_session: None,
            state: None,
            state_since: None,
            last_reading: None,
            recent: VecDeque::with_capacity(RESOLUTION_WINDOW),
            last_t: None,
            last_max_dt: max_dt,
            last_w: 0.0,
            inactive_since: None,
            off_since: None,
            inactive_after_gap: false,
            pending_measured: 0.0,
            pending_unmeasured: 0.0,
            pending_resolution: 0.0,
            pending_low_s: 0.0,
            last_low: false,
            unobserved: false,
            planned_gap: false,
            inactive_after_planned: false,
            pending_unobserved: 0.0,
        }
    }

    /// The caller knows that the interval up to the next reading was not measured. The Python app
    /// marks every loss of the link this way; here only the shared rule in `history` decides.
    pub fn mark_unobserved(&mut self) {
        self.unobserved = true;
    }

    pub fn mark_planned_gap(&mut self) {
        self.planned_gap = true;
    }

    pub fn update(&mut self, t: f64, r: &PortReading) -> Option<Session> {
        let gap = self.last_t.map(|prev| t - prev);
        if let Some(g) = gap
            && g <= 0.0
        {
            if g == 0.0 {
                // The same instant over another transport: that reading is the one that holds
                self.last_max_dt = self.max_dt;
            }
            return None;
        }
        let mut ended = None;
        let output = has_output(r);
        let w = if output { r.watts } else { 0.0 };
        let measured = gap.is_some_and(|g| g <= self.last_max_dt) && !self.unobserved;
        let planned = self.planned_gap && gap.is_some() && !measured;
        self.unobserved = false;
        self.planned_gap = false;

        if planned {
            if self.session.is_some()
                && let Some(g) = gap
            {
                self.pending_unobserved += g;
            }
            if self.inactive_since.is_some() || !output {
                self.inactive_after_planned = true;
            }
            self.inactive_since = None;
            self.off_since = None;
        }
        if !measured {
            self.recent.clear();
        }
        if self.recent.len() == RESOLUTION_WINDOW {
            self.recent.pop_front();
        }
        self.recent
            .push_back(port_live(r).then(|| current_steps(r)));
        let st = classify_recent(r, &self.recent);
        let low = port_live(r) && current_steps(r) <= 1;
        let unresolved = measured && low && self.last_low;

        if let Some(s) = &self.session
            && let Some(g) = gap
            && g >= self.gap_end_s
            && !planned
        {
            let when = s.last_active;
            ended = self.end_session(when, format!("no data for {}", format_duration(g)));
        }

        if output {
            self.inactive_since = None;
            self.off_since = None;
            self.inactive_after_planned = false;
            let last_t = self.last_t;
            let last_w = self.last_w;
            let s = match self.session.as_mut() {
                None => {
                    self.session = Some(Session::new(self.port.clone(), t, !measured));
                    self.session.as_mut().unwrap()
                }
                Some(s) => {
                    let g = gap.unwrap_or(0.0);
                    if measured {
                        s.energy_wh += (last_w + w) / 2.0 * g / 3600.0;
                        s.measured_s += self.pending_measured + g;
                        s.unmeasured_s += self.pending_unmeasured;
                        if unresolved {
                            s.resolution_wh += r.volts * LOW_MAX_AMPS * g / 3600.0;
                            s.low_res_s += g;
                        }
                    } else {
                        s.measured_s += self.pending_measured;
                        s.unmeasured_s += self.pending_unmeasured + g;
                        if let Some(pt) = last_t {
                            s.add_point(pt + g / 2.0, f64::NAN);
                        }
                    }
                    s.last_active = t;
                    s
                }
            };
            s.resolution_wh += self.pending_resolution;
            s.low_res_s += self.pending_low_s;
            s.unobserved_s += self.pending_unobserved;
            self.pending_unobserved = 0.0;
            self.pending_measured = 0.0;
            self.pending_unmeasured = 0.0;
            self.pending_resolution = 0.0;
            self.pending_low_s = 0.0;
            s.peak_w = s.peak_w.max(w);
            s.add_point(t, w);
        } else if let Some(s) = self.session.as_mut() {
            let g = gap.unwrap_or(0.0);
            if measured && self.last_w > 0.0 {
                s.energy_wh += self.last_w / 2.0 * g / 3600.0;
                s.measured_s += g / 2.0;
                self.pending_measured += g / 2.0;
            } else if measured {
                self.pending_measured += g;
            } else {
                self.pending_unmeasured += g;
                if let Some(pt) = self.last_t {
                    s.add_point(pt + g / 2.0, f64::NAN);
                }
            }
            if unresolved {
                let share = if self.last_w > 0.0 { 0.5 } else { 1.0 };
                s.resolution_wh += (1.0 - share) * r.volts * LOW_MAX_AMPS * g / 3600.0;
                s.low_res_s += (1.0 - share) * g;
                self.pending_resolution += share * r.volts * LOW_MAX_AMPS * g / 3600.0;
                self.pending_low_s += share * g;
            }
            if self.inactive_since.is_none() {
                self.inactive_since = Some(t);
                self.inactive_after_gap = !measured;
            }
            if port_live(r) {
                self.off_since = None;
            } else if self.off_since.is_none() {
                self.off_since = Some(t);
            }
            s.add_point(t, 0.0);
            let last_active = s.last_active;
            if let Some(off_since) = self.off_since
                && t - off_since >= self.end_after_s
            {
                let reason = if self.inactive_after_planned {
                    "output had stopped when monitoring resumed (end time unknown: it ended during the planned pause)".to_string()
                } else if self.inactive_after_gap {
                    "output had stopped when data resumed".to_string()
                } else {
                    "output stopped".to_string()
                };
                ended = self.end_session(last_active, reason);
            } else if let Some(inact) = self.inactive_since
                && t - inact >= self.idle_end_s
            {
                let reason = format!(
                    "no measurable current for {} (port still enabled; device may be idle or unplugged)",
                    format_duration(self.idle_end_s)
                );
                ended = self.end_session(last_active, reason);
            }
        }

        if self.state.as_ref().is_none_or(|prev| prev.key != st.key) {
            self.state_since = Some(t);
        }
        self.state = Some(st);
        self.last_reading = Some(r.clone());
        self.last_t = Some(t);
        self.last_max_dt = self.max_dt;
        self.last_w = w;
        self.last_low = low;
        ended
    }

    fn end_session(&mut self, when: f64, reason: String) -> Option<Session> {
        let mut s = self.session.take()?;
        s.end = Some(when);
        s.end_reason = reason;
        if let Some(cut) = s.trace.iter().position(|&(pt, _)| pt > when) {
            s.trace.truncate(cut + 1);
        }
        self.last_session = Some(s.clone());
        self.inactive_since = None;
        self.off_since = None;
        self.inactive_after_planned = false;
        self.pending_unobserved = 0.0;
        self.pending_measured = 0.0;
        self.pending_unmeasured = 0.0;
        self.pending_resolution = 0.0;
        self.pending_low_s = 0.0;
        Some(s)
    }
}

/// Collection of trackers for all ports, updated from each `AA 06` [`PortSnapshot`].
#[derive(Debug, Clone)]
pub struct PortStates {
    pub trackers: BTreeMap<usize, PortTracker>,
    pub max_dt: f64,
    pub end_after_s: f64,
    pub gap_end_s: f64,
    pub idle_end_s: f64,
}

impl Default for PortStates {
    fn default() -> Self {
        Self {
            trackers: BTreeMap::new(),
            max_dt: 10.0,
            end_after_s: 30.0,
            gap_end_s: GAP_END_S,
            idle_end_s: IDLE_END_S,
        }
    }
}

impl PortStates {
    pub fn new() -> Self {
        Self::default()
    }

    /// Scale gap limits with the polling interval (`0.5..=120.0 s`). Applies from the next reading on:
    /// the interval after the last reading is still judged by the limit it was made with.
    pub fn configure(&mut self, poll_interval: f64) {
        self.max_dt = crate::history::gap_limit_s(poll_interval);
        self.end_after_s = (3.0 * poll_interval).max(30.0);
        self.gap_end_s = (5.0 * poll_interval).max(GAP_END_S);
        self.idle_end_s = (10.0 * poll_interval).max(IDLE_END_S);
        for tr in self.trackers.values_mut() {
            tr.max_dt = self.max_dt;
            tr.end_after_s = self.end_after_s;
            tr.gap_end_s = self.gap_end_s;
            tr.idle_end_s = self.idle_end_s;
        }
    }

    pub fn update(&mut self, snap: &PortSnapshot) -> Vec<Session> {
        let mut ended = Vec::new();
        for r in &snap.ports {
            let rec = r.identity.record;
            let tr = self.trackers.entry(rec).or_insert_with(|| {
                PortTracker::with_limits(
                    r.identity.short.clone(),
                    self.max_dt,
                    self.end_after_s,
                    self.gap_end_s,
                    self.idle_end_s,
                )
            });
            if let Some(s) = tr.update(snap.timestamp, r) {
                ended.push(s);
            }
        }
        ended
    }

    pub fn mark_unobserved(&mut self) {
        for tr in self.trackers.values_mut() {
            tr.mark_unobserved();
        }
    }

    pub fn mark_planned_gap(&mut self) {
        for tr in self.trackers.values_mut() {
            tr.mark_planned_gap();
        }
    }

    pub fn get(&self, record: usize) -> Option<&PortTracker> {
        self.trackers.get(&record)
    }

    pub fn reset(&mut self) {
        self.trackers.clear();
    }
}

/// Format duration matching Python `port_state.format_duration`.
pub fn format_duration(seconds: f64) -> String {
    let sec = (seconds.max(0.0)) as u64;
    if sec < 60 {
        return format!("{sec} s");
    }
    let m = sec / 60;
    if m < 60 {
        if m >= 10 || sec.is_multiple_of(60) {
            format!("{m} min")
        } else {
            format!("{m} min {:02} s", sec % 60)
        }
    } else {
        format!("{} h {:02} min", m / 60, m % 60)
    }
}

/// Format energy matching Python `port_state.format_energy`.
pub fn format_energy(wh: f64) -> String {
    if wh < 10.0 {
        format!("{wh:.2} Wh")
    } else {
        format!("{wh:.1} Wh")
    }
}

/// Clean chart Y-axis ceiling (`(0, 5, 5.1, 23, 154, 310) -> (5, 5, 10, 25, 200, 350)`).
pub fn nice_ceiling(peak: f64) -> f64 {
    for &step in &[5.0, 10.0, 15.0, 25.0, 50.0, 75.0, 100.0, 150.0, 200.0, 250.0, 300.0, 350.0] {
        if peak <= step {
            return step;
        }
    }
    ((peak / 50.0).ceil()) * 50.0
}
