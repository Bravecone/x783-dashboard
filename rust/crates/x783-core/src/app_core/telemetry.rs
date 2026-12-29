//! UI-agnostic telemetry store: history, port states, CSV logging, staleness, BT watchdog, and sleep/resume.
//!
//! Exact behavioural port of `desktop/x783_dashboard/app_core/telemetry.py`.

use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use x783_protocol::{PortSnapshot, StateSnapshot};

use crate::connection_log::{ConnectionLog, LossCause};
use crate::csvlog::CsvTelemetryLogger;
use crate::history::{Acquisition, History, WindowStats, measured, paused_from};
use crate::night_summary::NightRecorder;
use crate::port_state::{PortStates, Session};
use crate::transport::ConnState;

pub const RESUME_GAP_S: f64 = 30.0;
pub const RESUME_DEBOUNCE_S: f64 = 20.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WatchdogAlert {
    pub quiet_s: f64,
    pub conn_state: ConnState,
    pub status_detail: String,
    pub detail: String,
    pub reconnect: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    pub conn_state: ConnState,
    pub status_detail: String,
    pub stale: bool,
    pub total_watts: Option<f64>,
    pub last_timestamp: Option<f64>,
    pub mode_label: Option<String>,
    pub window_stats: WindowStats,
    pub csv_active: bool,
}

/// Headless owner of live telemetry samples, per-port charge sessions, CSV output, staleness, and watchdog.
#[derive(Debug)]
pub struct TelemetryStore {
    pub history: History,
    pub port_states: PortStates,
    /// Connection events and suspended periods. They explain the history but never alter it.
    pub connection: ConnectionLog,
    /// What is known about the last night.
    pub night: NightRecorder,
    acquisition: Acquisition,
    pub csv: Option<CsvTelemetryLogger>,
    pub last_ports: Option<PortSnapshot>,
    pub last_state: Option<StateSnapshot>,
    pub conn_state: ConnState,
    pub status_detail: String,
    pub status_at: f64,
    pub stuck_reported: bool,
    pub last_tick_wall: Option<f64>,
    pub last_resume: f64,
}

impl TelemetryStore {
    pub fn new(acquisition: Acquisition, mono_now: f64) -> Self {
        let mut port_states = PortStates::new();
        port_states.configure(acquisition.poll_s);
        let mut history = History::default();
        history.set_acquisition(acquisition);
        Self {
            history,
            port_states,
            connection: ConnectionLog::new(acquisition.transport),
            night: NightRecorder::default(),
            acquisition,
            csv: None,
            last_ports: None,
            last_state: None,
            conn_state: ConnState::Disconnected,
            status_detail: String::new(),
            status_at: mono_now,
            stuck_reported: false,
            last_tick_wall: None,
            last_resume: 0.0,
        }
    }

    pub fn on_status(&mut self, state: ConnState, detail: &str, mono_now: f64, now: f64) {
        self.connection.on_state(state, now);
        self.night.on_link(state);
        self.status_at = mono_now;
        self.conn_state = state;
        self.status_detail = detail.to_string();
        if !matches!(state, ConnState::Discovering | ConnState::Connecting) {
            self.stuck_reported = false;
        }
    }

    /// Record a port snapshot into history, port_states, and optional CSV.
    /// Returns `(ended_sessions, optional_csv_io_error)`.
    pub fn on_ports(
        &mut self,
        snap: PortSnapshot,
        paused: bool,
    ) -> (Vec<Session>, Option<io::Error>) {
        let port_watts: Vec<f64> = snap.ports.iter().map(|p| p.watts).collect();
        let readings = snap.ports.iter().map(|p| crate::history::ElectricalReading {
            volts: p.volts as f32,
            amps: p.amps as f32,
            protocol: p.protocol_code(),
        }).collect();
        // The same decision as for energy, coverage and graphs
        let before = self.history.latest().filter(|(ts, _)| snap.timestamp > *ts);
        let pause = before.map_or(f64::INFINITY, |(ts, _)| paused_from(ts, self.connection.paused(f64::INFINITY)));
        if let Some((ts, how)) = before
            && !measured(ts, how, snap.timestamp, pause)
        {
            self.port_states.mark_unobserved();
        }
        let before = before.zip(self.last_ports.as_ref()).map(|((ts, how), last)| (ts, last.total_watts, how));
        self.night.on_reading(snap.timestamp, snap.total_watts, before, pause);
        self.history.add_with_readings(snap.timestamp, snap.total_watts, &port_watts, readings);
        self.connection.on_reading(self.acquisition.transport, snap.timestamp);
        let ended = self.port_states.update(&snap);
        if paused {
            self.port_states.mark_planned_gap();
        }
        let csv_err = if let Some(ref mut csv) = self.csv {
            csv.write(&snap).err()
        } else {
            None
        };
        self.last_ports = Some(snap);
        (ended, csv_err)
    }

    pub fn on_state(&mut self, st: StateSnapshot) {
        if let Some(ref mut csv) = self.csv {
            csv.mode_label = st.mode_label.clone();
        }
        self.last_state = Some(st);
    }

    /// Set the transport and polling interval of the next readings, for the history and the sessions.
    /// A transport that was not announced with `ConnectionLog::request` counts as requested now.
    pub fn set_acquisition(&mut self, acquisition: Acquisition, now: f64) {
        let old = std::mem::replace(&mut self.acquisition, acquisition);
        if old.transport != acquisition.transport {
            self.connection.request(acquisition.transport, now);
        } else if old.poll_s != acquisition.poll_s {
            self.connection.on_polling(acquisition.transport, old.poll_s, acquisition.poll_s, now);
        }
        self.history.set_acquisition(acquisition);
        self.port_states.configure(acquisition.poll_s);
    }

    /// Readings are suspended on purpose from `now` until `ConnectionLog::resume`.
    pub fn suspend(&mut self, now: f64) {
        self.port_states.mark_planned_gap();
        self.connection.suspend(now);
        self.night.on_pause(true);
    }

    /// The planned pause is over.
    pub fn resume(&mut self, now: f64) {
        self.connection.resume(now);
        self.night.on_pause(false);
    }

    pub fn mark_planned_gap(&mut self) {
        self.port_states.mark_planned_gap();
    }

    pub fn clear_for_charger_switch(&mut self, acquisition: Acquisition) {
        self.history.clear();
        self.port_states = PortStates::new();
        self.port_states.configure(acquisition.poll_s);
        self.history.set_acquisition(acquisition);
        self.acquisition = acquisition;
        self.connection = ConnectionLog::new(acquisition.transport);
        self.night = NightRecorder::default();
        self.last_ports = None;
        self.last_state = None;
    }

    pub fn apply_csv_setting(&mut self, enabled: bool, csv_dir: &str, csv_tag: &str) -> String {
        let dir_path = PathBuf::from(csv_dir);
        let clean_tag: String = csv_tag
            .chars()
            .filter(|c| c.is_alphanumeric())
            .take(16)
            .collect();
        if enabled
            && let Some(ref mut csv) = self.csv
            && (csv.tag != clean_tag || csv.directory != dir_path)
        {
            csv.close();
            self.csv = None;
        }
        if enabled && self.csv.is_none() {
            let mut logger = CsvTelemetryLogger::new(dir_path, csv_tag);
            if let Some(ref st) = self.last_state {
                logger.mode_label = st.mode_label.clone();
            }
            self.csv = Some(logger);
            return format!("CSV → {csv_dir}");
        }
        if !enabled && let Some(mut csv) = self.csv.take() {
            csv.close();
            return String::new();
        }
        if enabled && self.csv.is_some() {
            format!("CSV → {csv_dir}")
        } else {
            String::new()
        }
    }

    /// Whether the CSV file of today can be written. `None` when it can, or when nothing is recorded.
    pub fn probe_csv(&mut self, now: f64) -> Option<io::Error> {
        self.csv.as_mut().and_then(|c| c.probe(now).err())
    }

    pub fn close(&mut self) {
        if let Some(mut csv) = self.csv.take() {
            csv.close();
        }
    }

    pub fn stale_after(poll_s: f64, is_cloud: bool) -> f64 {
        (3.0 * poll_s).max(6.0) + if is_cloud { 10.0 } else { 0.0 }
    }

    pub fn is_stale(&self, now: f64, poll_s: f64, is_cloud: bool) -> bool {
        let Some(ref last) = self.last_ports else {
            return false;
        };
        self.conn_state != ConnState::Connected
            || (now - last.timestamp) > Self::stale_after(poll_s, is_cloud)
    }

    pub fn check_bluetooth_watchdog(
        &mut self,
        is_cloud: bool,
        discovery_timeout: f64,
        auto_reconnect: bool,
        mono_now: f64,
    ) -> Option<WatchdogAlert> {
        if is_cloud
            || !matches!(self.conn_state, ConnState::Discovering | ConnState::Connecting)
            || self.stuck_reported
        {
            return None;
        }
        let limit = discovery_timeout + 60.0;
        let quiet = mono_now - self.status_at;
        if quiet < limit {
            return None;
        }
        self.stuck_reported = true;
        let detail = format!(
            "Bluetooth made no progress for {quiet:.0} s{}",
            if auto_reconnect {
                " - trying again"
            } else {
                " - select Connect to try again"
            }
        );
        Some(WatchdogAlert {
            quiet_s: quiet,
            conn_state: self.conn_state,
            status_detail: self.status_detail.clone(),
            detail,
            reconnect: auto_reconnect,
        })
    }

    pub fn check_resume_gap(&mut self, wall_now: f64) -> Option<f64> {
        let gap = self
            .last_tick_wall
            .filter(|&prev| wall_now - prev > RESUME_GAP_S)
            .map(|prev| wall_now - prev);
        self.last_tick_wall = Some(wall_now);
        gap
    }

    pub fn mark_resume(&mut self, now: f64) -> bool {
        if self.last_resume > 0.0 && now - self.last_resume < RESUME_DEBOUNCE_S {
            return false;
        }
        self.last_resume = now;
        self.connection.expect_loss(LossCause::Resume);
        true
    }

    pub fn snapshot(
        &self,
        now: f64,
        poll_s: f64,
        is_cloud: bool,
        graph_window_s: f64,
    ) -> TelemetrySnapshot {
        let stale = self.is_stale(now, poll_s, is_cloud);
        let stats = if self.last_ports.is_some() {
            self.history.stats(graph_window_s, now)
        } else {
            WindowStats { peak: 0.0, avg: 0.0 }
        };
        TelemetrySnapshot {
            conn_state: self.conn_state,
            status_detail: self.status_detail.clone(),
            stale,
            total_watts: self.last_ports.as_ref().map(|p| p.total_watts),
            last_timestamp: self.last_ports.as_ref().map(|p| p.timestamp),
            mode_label: self.last_state.as_ref().map(|s| s.mode_label.clone()),
            window_stats: stats,
            csv_active: self.csv.is_some(),
        }
    }
}
