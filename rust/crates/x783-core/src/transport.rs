//! Explicit transport contract (`TransportBackend` / `TransportEngine`) eliminating dynamic
//! `__getattr__` leakage and `.inner` unwrapping (M2.1).
//!
//! Enforces the safety invariant: at most one transport engine exists at a time; switching shuts
//! down the previous engine completely (including verifying Bluetooth link release) before
//! constructing the next one, and blocks returning to Bluetooth if Windows failed to release the
//! previous BLE link.

use serde::{Deserialize, Serialize};

use crate::connectivity::CloudHealth;

pub const STOP_TIMEOUT_S: f64 = 25.0;
pub const RELEASE_ACTION: &str = "Exit the dashboard (tray icon → Exit) and start it again: that releases the Bluetooth connection. The charger does not need to be restarted.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportKind {
    Bluetooth,
    Cloud,
}

impl TransportKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bluetooth => "bluetooth",
            Self::Cloud => "cloud",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Bluetooth => "Bluetooth — Direct connection",
            Self::Cloud => "UGREEN Cloud — Internet connection",
        }
    }

    pub fn from_setting(s: &str) -> Self {
        if s == "cloud" {
            Self::Cloud
        } else {
            Self::Bluetooth
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportCapabilities {
    pub kind: TransportKind,
    pub is_cloud: bool,
    pub supports_ble_scan: bool,
    pub supports_ble_probe: bool,
    pub supports_account_session: bool,
    pub supports_custom_wallpaper_upload: bool,
    pub supports_polling_pause: bool,
    pub supports_quiet_expect: bool,
}

pub const BLUETOOTH_CAPABILITIES: TransportCapabilities = TransportCapabilities {
    kind: TransportKind::Bluetooth,
    is_cloud: false,
    supports_ble_scan: true,
    supports_ble_probe: false,
    supports_account_session: false,
    supports_custom_wallpaper_upload: false,
    supports_polling_pause: true,
    supports_quiet_expect: false,
};

pub const CLOUD_CAPABILITIES: TransportCapabilities = TransportCapabilities {
    kind: TransportKind::Cloud,
    is_cloud: true,
    supports_ble_scan: false,
    supports_ble_probe: true,
    supports_account_session: true,
    supports_custom_wallpaper_upload: true,
    supports_polling_pause: false,
    supports_quiet_expect: true,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConnState {
    Disconnected,
    Discovering,
    Connecting,
    Connected,
    Reconnecting,
}

impl ConnState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disconnected => "Disconnected",
            Self::Discovering => "Discovering",
            Self::Connecting => "Connecting",
            Self::Connected => "Connected",
            Self::Reconnecting => "Reconnecting",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuietMode {
    Dark,
    Sample,
}

impl QuietMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Sample => "sample",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QuietStatus {
    pub mode: Option<QuietMode>,
    pub interval_s: f64,
    pub burst: bool,
    pub next_burst_in: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopReport {
    pub link_closed: Option<bool>,
    pub link_released: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitchResult {
    pub changed: bool,
    pub clean: bool,
    pub problem: String,
}

/// Display write command dispatched through [`TransportBackend::request_display`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisplayWriteRequest {
    Timer(u8),
    Clock(bool),
    Appearance {
        time_24h: bool,
        clock_style: u8,
        wallpaper: String,
    },
    Time,
}

/// Explicit common interface implemented by Bluetooth (`R3`), Cloud (`R2`), and test engines.
pub trait TransportBackend: Send {
    fn capabilities(&self) -> TransportCapabilities;
    fn state(&self) -> ConnState;
    fn start(&mut self);
    fn connect(&mut self);
    fn disconnect(&mut self, timeout_s: Option<f64>) -> bool;
    fn shutdown(&mut self, timeout_s: f64, verify_release: bool) -> bool;
    fn stop_report(&self) -> StopReport {
        StopReport::default()
    }
    fn set_poll_interval(&mut self, seconds: f64);
    fn set_auto_reconnect(&mut self, enabled: bool);
    fn set_quiet(&mut self, _mode: Option<QuietMode>, _interval_s: f64) {}
    fn quiet_status(&self) -> QuietStatus {
        QuietStatus::default()
    }
    fn expect_quiet(&mut self, _enabled: bool) {}
    fn hold_polling(&mut self, _seconds: f64) {}
    fn polling_hold_left(&self) -> f64 {
        0.0
    }
    fn request_state_read(&mut self) {}
    fn request_mode_change(&mut self, _code: u8, _priority_mask: Option<u8>) {}
    fn request_brightness(&mut self, _level: u8) {}
    fn request_display(&mut self, _req: DisplayWriteRequest) {}
    fn request_clock_sync(&mut self) -> Result<(), String> {
        Err("not available in this mode".into())
    }
    fn clock_sync_busy(&self) -> bool {
        false
    }
    fn reset_inflight(&self) -> bool {
        false
    }
    fn writes_allowed(&self, _kind: &str) -> bool {
        true
    }
    fn mode_allowed(&self, _code: u8, _priority_mask: Option<u8>) -> bool {
        true
    }
    fn has_session(&self) -> bool {
        false
    }
    fn health(&self) -> Option<CloudHealth> {
        None
    }
    fn stored_account_tag(&self) -> String {
        String::new()
    }
}

/// Single-active-transport owner enforcing verified teardown before switching.
pub struct TransportEngine<F>
where
    F: FnMut(TransportKind) -> Box<dyn TransportBackend>,
{
    factory: F,
    kind: TransportKind,
    inner: Box<dyn TransportBackend>,
    unreleased: String,
}

impl<F> TransportEngine<F>
where
    F: FnMut(TransportKind) -> Box<dyn TransportBackend>,
{
    pub fn new(mut factory: F, kind: TransportKind) -> Self {
        let inner = factory(kind);
        Self {
            factory,
            kind,
            inner,
            unreleased: String::new(),
        }
    }

    pub fn kind(&self) -> TransportKind {
        self.kind
    }

    pub fn is_cloud(&self) -> bool {
        self.kind == TransportKind::Cloud
    }

    pub fn capabilities(&self) -> TransportCapabilities {
        self.inner.capabilities()
    }

    pub fn unreleased_reason(&self) -> &str {
        &self.unreleased
    }

    pub fn backend(&self) -> &dyn TransportBackend {
        self.inner.as_ref()
    }

    pub fn backend_mut(&mut self) -> &mut dyn TransportBackend {
        self.inner.as_mut()
    }

    /// Stop the current engine cleanly, verify Bluetooth link release, then start the target engine.
    pub fn switch(&mut self, target: TransportKind, timeout_s: f64) -> SwitchResult {
        if target == self.kind {
            return SwitchResult {
                changed: false,
                clean: true,
                problem: String::new(),
            };
        }
        if target == TransportKind::Bluetooth && !self.unreleased.is_empty() {
            return SwitchResult {
                changed: false,
                clean: false,
                problem: format!("{} {RELEASE_ACTION}", self.unreleased),
            };
        }
        self.inner.disconnect(None);
        let ok = self.inner.shutdown(timeout_s, true);
        let report = self.inner.stop_report();
        let mut problem = String::new();
        if self.kind == TransportKind::Bluetooth {
            if !ok {
                problem = "The Bluetooth connection did not stop in time.".into();
            } else if report.link_closed == Some(false) {
                problem = "The Bluetooth disconnect did not complete, so Windows may still hold the charger.".into();
            }
        }
        if !problem.is_empty() {
            self.unreleased = problem.clone();
        }
        self.kind = target;
        self.inner = (self.factory)(target);
        self.inner.start();
        let full_problem = if problem.is_empty() {
            String::new()
        } else {
            format!("{problem} {RELEASE_ACTION}")
        };
        SwitchResult {
            changed: true,
            clean: problem.is_empty(),
            problem: full_problem,
        }
    }
}
