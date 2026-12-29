//! Native async Windows Bluetooth LE monitoring & control engine (`desktop/x783_dashboard/monitor.py`).
//!
//! Implements [`x783_core::transport::TransportBackend`] over [`BleRadio`] + [`ChargerLink`],
//! preserving the exact connection lifecycle, cancel-once teardown with orphan retry and passive
//! link-release verification, Stay Dark / Periodic Sampling night monitoring, single-slot write
//! arbitration with ack + `AA 01` read-back verification, `SET 06` clock initialization, and
//! release-build hard-denial of remote factory reset.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use x783_core::clock_init::{
    ClockAttemptRecord, ClockHold, ClockInit, FAILED as CLOCK_FAILED, OK as CLOCK_OK,
    REASON_CONNECTED, RecentClockWrites, UNKNOWN as CLOCK_UNKNOWN, build_write_frame,
    interpret_ack_code, unexpected_state_changes,
};
use x783_core::timezone::system_utc_offset_minutes;
use x783_core::transport::{
    BLUETOOTH_CAPABILITIES, ConnState, DisplayWriteRequest, QuietMode, QuietStatus, StopReport,
    TransportBackend, TransportCapabilities,
};
use x783_protocol::advert::{UgreenAdvert, identify, norm_address};
use x783_protocol::{
    PortSnapshot, QUERY_PORTS, QUERY_STATE, SCREENSAVER_END, SCREENSAVER_START,
    SET_BRIGHTNESS, SET_CHARGING_MODE, SET_SCREENSAVER, SET_SLEEP_TIME, StateSnapshot, ack_status,
    brightness_ack_status, build_brightness_frame, build_mode_block, build_screensaver_frame,
    build_set_mode_frame, build_sleep_time_frame, check_screensaver_change, diff_state_readback,
    format_readback_mismatch, parse_port_frame, parse_screensaver, parse_state_frame,
    set_ack_status,
};

use crate::backend::{
    BleConnection, BleRadio, ScanMode, WindowsLinkStatus, parse_bluetooth_address,
};
use crate::error::{BleError, describe_link_error};
use crate::link::{ChargerLink, LinkCallbackEvent, LinkStats};
use crate::probe::{MAX_OTHERS_HEARD, passive_advert_seen};

pub const DEFAULT_POLL_INTERVAL_S: f64 = 2.0;
pub const MIN_POLL_INTERVAL_S: f64 = 0.5;
pub const DEFAULT_STATE_INTERVAL_S: f64 = 30.0;
pub const DEFAULT_DISCOVERY_TIMEOUT_S: f64 = 120.0;
pub const DISCOVERY_GRACE_S: f64 = 20.0;
pub const DEFAULT_CONNECT_TIMEOUT_S: f64 = 20.0;
pub const DEFAULT_QUERY_TIMEOUT_S: f64 = 4.0;
pub const DEFAULT_MODE_ACK_TIMEOUT_S: f64 = 5.0;
pub const UNSUBSCRIBE_TIMEOUT_S: f64 = 2.0;
pub const DISCONNECT_TIMEOUT_S: f64 = 5.0;
pub const LINK_RELEASE_WAIT_S: f64 = 6.0;
pub const HOLD_POLLING_MAX_S: f64 = 300.0;
pub const SAMPLE_BURST_S: f64 = 45.0;
pub const SAMPLE_MIN_INTERVAL_S: f64 = 300.0;
pub const MAX_CONSECUTIVE_TIMEOUTS: u32 = 3;
pub const MAX_TIMEOUTS_LINK_UP: u32 = 10;
pub const BACKOFF_STEPS_S: &[f64] = &[2.0, 5.0, 10.0, 20.0, 30.0, 60.0];
pub const DISCOVERY_RETRY_STEPS_S: &[f64] = &[15.0, 30.0, 60.0, 120.0, 300.0];
pub const QUIET_LOG_LIMIT: usize = 200;

fn now_epoch_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BleWriteStage {
    Applying,
    Confirmed,
    Failed,
    Unknown,
    Busy,
}

impl BleWriteStage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Applying => "applying",
            Self::Confirmed => "confirmed",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
            Self::Busy => "busy",
        }
    }
}

/// Configurable timing parameters for [`BleEngine`].
///
/// [`BleTiming::default()`] matches the exact production constants in `monitor.py`; tests may
/// shorten intervals to exercise recovery, burst sampling, and timeouts in milliseconds.
#[derive(Debug, Clone)]
pub struct BleTiming {
    pub poll_interval_s: f64,
    pub min_poll_interval_s: f64,
    pub state_interval_s: f64,
    pub discovery_timeout_s: f64,
    pub discovery_grace_s: f64,
    pub connect_timeout_s: f64,
    pub query_timeout_s: f64,
    pub mode_ack_timeout_s: f64,
    pub unsubscribe_timeout_s: f64,
    pub disconnect_timeout_s: f64,
    pub link_release_wait_s: f64,
    pub sample_burst_s: f64,
    pub sample_min_interval_s: f64,
    pub max_consecutive_timeouts: u32,
    pub max_timeouts_link_up: u32,
    pub backoff_steps_s: Vec<f64>,
    pub discovery_retry_steps_s: Vec<f64>,
    pub align_clock_whole_second: bool,
}

impl Default for BleTiming {
    fn default() -> Self {
        Self {
            poll_interval_s: DEFAULT_POLL_INTERVAL_S,
            min_poll_interval_s: MIN_POLL_INTERVAL_S,
            state_interval_s: DEFAULT_STATE_INTERVAL_S,
            discovery_timeout_s: DEFAULT_DISCOVERY_TIMEOUT_S,
            discovery_grace_s: DISCOVERY_GRACE_S,
            connect_timeout_s: DEFAULT_CONNECT_TIMEOUT_S,
            query_timeout_s: DEFAULT_QUERY_TIMEOUT_S,
            mode_ack_timeout_s: DEFAULT_MODE_ACK_TIMEOUT_S,
            unsubscribe_timeout_s: UNSUBSCRIBE_TIMEOUT_S,
            disconnect_timeout_s: DISCONNECT_TIMEOUT_S,
            link_release_wait_s: LINK_RELEASE_WAIT_S,
            sample_burst_s: SAMPLE_BURST_S,
            sample_min_interval_s: SAMPLE_MIN_INTERVAL_S,
            max_consecutive_timeouts: MAX_CONSECUTIVE_TIMEOUTS,
            max_timeouts_link_up: MAX_TIMEOUTS_LINK_UP,
            backoff_steps_s: BACKOFF_STEPS_S.to_vec(),
            discovery_retry_steps_s: DISCOVERY_RETRY_STEPS_S.to_vec(),
            align_clock_whole_second: true,
        }
    }
}

/// Asynchronous events pushed by [`BleEngine`] to the UI / coordinator loop.
#[derive(Debug, Clone)]
pub enum BleEvent {
    StateChanged {
        state: ConnState,
        detail: String,
    },
    DeviceState(StateSnapshot),
    PortSnapshot {
        snapshot: PortSnapshot,
        raw_hex: String,
    },
    Rssi {
        rssi: i16,
        ts: f64,
    },
    WriteOutcome {
        kind: String,
        stage: BleWriteStage,
        detail: String,
    },
    ClockInit(ClockAttemptRecord),
    BrightnessReport {
        level: u8,
        ts: f64,
    },
    PictureStatus {
        ok: bool,
        ts: f64,
    },
    FrameLog {
        dir: &'static str,
        raw_hex: String,
        note: String,
        ts: f64,
    },
    Diagnostic(String),
    Stats(LinkStats),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuietLogEntry {
    pub elapsed_s: u64,
    pub event: &'static str,
    pub detail: String,
}

#[derive(Debug, Clone)]
enum PendingWrite {
    Mode { code: u8, priority_mask: Option<u8> },
    Brightness { level: u8 },
    Display(DisplayWriteRequest),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionOutcome {
    Stopped,
    NotFound,
    ConnectFailed,
    ScanError,
    LinkLost,
}

struct SessionRunResult {
    outcome: SessionOutcome,
    got_data: bool,
    detail: String,
}

/// Snapshot of the active BLE session required for a debug-only remote factory reset check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResetSnapshot {
    pub address: String,
    pub generation: u64,
    pub transport: &'static str,
}

struct SharedState {
    address: String,
    trusted_x783: bool,
    conn_state: ConnState,
    want_connected: bool,
    stopping: bool,
    auto_reconnect: bool,
    mode_control_enabled: bool,
    poll_interval_s: f64,
    state_ok: bool,
    session_advert: Option<UgreenAdvert>,
    sessions_started: u64,
    link_generation: u64,
    link_connected_now: bool,
    link_address: Option<String>,
    hold_until: Option<Instant>,

    // Night quiet state (persists across reconnects until changed)
    quiet_mode: Option<QuietMode>,
    quiet_interval_s: f64,
    burst_until: Option<Instant>,
    next_burst_at: Option<Instant>,
    burst_reads: u64,
    quiet_log: VecDeque<QuietLogEntry>,

    // Single-slot write queues (mode, brightness, display)
    mode_req: Option<(u8, Option<u8>)>,
    brightness_req: Option<u8>,
    display_req: Option<DisplayWriteRequest>,
    reset_active: bool,

    // Clock init tracker
    clock_init: ClockInit,

    // Stop / release report & orphans
    link_closed: Option<bool>,
    link_released: Option<bool>,
    orphans: Vec<Arc<dyn BleConnection>>,
    started_at: Instant,
}

impl SharedState {
    fn new(
        address: String,
        trusted_x783: bool,
        timing: &BleTiming,
        recent: RecentClockWrites,
        hold: ClockHold,
    ) -> Self {
        let addr = norm_address(&address);
        Self {
            address: addr.clone(),
            trusted_x783,
            conn_state: ConnState::Disconnected,
            want_connected: false,
            stopping: false,
            auto_reconnect: true,
            mode_control_enabled: false,
            poll_interval_s: timing.poll_interval_s.max(timing.min_poll_interval_s),
            state_ok: false,
            session_advert: None,
            sessions_started: 0,
            link_generation: 0,
            link_connected_now: false,
            link_address: None,
            hold_until: None,
            quiet_mode: None,
            quiet_interval_s: 0.0,
            burst_until: None,
            next_burst_at: None,
            burst_reads: 0,
            quiet_log: VecDeque::with_capacity(QUIET_LOG_LIMIT),
            mode_req: None,
            brightness_req: None,
            display_req: None,
            reset_active: false,
            clock_init: ClockInit::new(addr, recent, hold),
            link_closed: None,
            link_released: None,
            orphans: Vec::new(),
            started_at: Instant::now(),
        }
    }

    fn push_quiet_log(&mut self, event: &'static str, detail: impl Into<String>) {
        if self.quiet_log.len() >= QUIET_LOG_LIMIT {
            self.quiet_log.pop_front();
        }
        self.quiet_log.push_back(QuietLogEntry {
            elapsed_s: self.started_at.elapsed().as_secs(),
            event,
            detail: detail.into(),
        });
    }

    fn config_busy(&self) -> bool {
        self.reset_active
            || self.mode_req.is_some()
            || self.brightness_req.is_some()
            || self.display_req.is_some()
    }

    fn write_block_reason(&self) -> Option<&'static str> {
        if let Some(ref adv) = self.session_advert {
            if !adv.is_x783() {
                return Some("connected device is not an X783 charger");
            }
        } else if !self.trusted_x783 {
            return Some("charger identity has not been verified as an X783");
        }
        if !self.state_ok {
            return Some("waiting for the first charger state reading (AA 01)");
        }
        None
    }

    fn eval_quiet(&mut self, now: Instant, sample_burst_s: f64) -> (bool, bool) {
        let Some(mode) = self.quiet_mode else {
            return (false, false);
        };
        match mode {
            QuietMode::Dark => (true, false),
            QuietMode::Sample => {
                if let Some(until) = self.burst_until {
                    if now < until {
                        return (false, true);
                    }
                    let reads = self.burst_reads;
                    self.burst_until = None;
                    self.burst_reads = 0;
                    self.push_quiet_log("burst end", format!("{reads} AA 06 reads"));
                }
                if let Some(next_at) = self.next_burst_at
                    && now >= next_at
                {
                    let burst_dur = Duration::from_secs_f64(sample_burst_s);
                    let interval_dur = Duration::from_secs_f64(self.quiet_interval_s);
                    self.burst_until = Some(now + burst_dur);
                    self.next_burst_at = Some(now + interval_dur);
                    self.burst_reads = 0;
                    self.push_quiet_log(
                        "burst start",
                        format!("{:.0} s AA 06 burst", sample_burst_s),
                    );
                    return (false, true);
                }
                (true, false)
            }
        }
    }

    fn quiet_status_snapshot(&self, now: Instant) -> QuietStatus {
        let burst = self.burst_until.is_some_and(|u| now < u);
        let next_burst_in = if self.quiet_mode == Some(QuietMode::Sample) && !burst {
            self.next_burst_at
                .map(|t| t.saturating_duration_since(now).as_secs_f64())
        } else {
            None
        };
        QuietStatus {
            mode: self.quiet_mode,
            interval_s: self.quiet_interval_s,
            burst,
            next_burst_in,
        }
    }
}

/// Native async Windows Bluetooth LE transport engine.
pub struct BleEngine {
    rt: tokio::runtime::Handle,
    radio: Arc<dyn BleRadio>,
    timing: Arc<BleTiming>,
    shared: Arc<Mutex<SharedState>>,
    ev_tx: mpsc::UnboundedSender<BleEvent>,
    wake_poll: Arc<Notify>,
    reset_done: Arc<Notify>,
    supervisor_cancel: Arc<Mutex<Option<CancellationToken>>>,
    supervisor_task: Arc<Mutex<Option<JoinHandle<()>>>>,
}

impl BleEngine {
    /// Construct a new `BleEngine` using `radio` (`WinRtBleRadio` in production, mock in tests).
    pub fn new(
        rt: tokio::runtime::Handle,
        local_dir: impl Into<PathBuf>,
        radio: Arc<dyn BleRadio>,
        address: impl Into<String>,
        trusted_x783: bool,
        recent_clock_writes: RecentClockWrites,
        timing: BleTiming,
    ) -> (Self, mpsc::UnboundedReceiver<BleEvent>) {
        let local_path = local_dir.into();
        let hold = ClockHold::for_local_dir(&local_path);
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Mutex::new(SharedState::new(
            address.into(),
            trusted_x783,
            &timing,
            recent_clock_writes,
            hold,
        )));
        let engine = Self {
            rt,
            radio,
            timing: Arc::new(timing),
            shared,
            ev_tx,
            wake_poll: Arc::new(Notify::new()),
            reset_done: Arc::new(Notify::new()),
            supervisor_cancel: Arc::new(Mutex::new(None)),
            supervisor_task: Arc::new(Mutex::new(None)),
        };
        (engine, ev_rx)
    }

    pub fn set_address(&mut self, address: impl Into<String>, trusted_x783: bool) {
        let addr = norm_address(&address.into());
        let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        s.address = addr.clone();
        s.trusted_x783 = trusted_x783;
        s.clock_init.address = addr;
    }

    pub fn set_mode_control_enabled(&mut self, enabled: bool) {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mode_control_enabled = enabled;
    }

    pub fn quiet_log(&self) -> Vec<QuietLogEntry> {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .quiet_log
            .iter()
            .cloned()
            .collect()
    }

    pub fn sessions_started(&self) -> u64 {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sessions_started
    }

    /// Return the active link snapshot eligible for debug-only remote factory reset, or `None`.
    pub fn factory_reset_snapshot(&self) -> Option<ResetSnapshot> {
        let s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if s.conn_state != ConnState::Connected
            || !s.link_connected_now
            || s.write_block_reason().is_some()
        {
            return None;
        }
        let link_addr = s.link_address.as_ref()?;
        if norm_address(link_addr) != s.address {
            return None;
        }
        Some(ResetSnapshot {
            address: s.address.clone(),
            generation: s.link_generation,
            transport: "bluetooth",
        })
    }

    /// Remote factory reset entry point: unconditionally refused in release builds.
    pub fn factory_reset_now(
        &self,
        _target_address: &str,
        _expected_generation: u64,
    ) -> Result<(String, Option<u8>), BleError> {
        #[cfg(not(debug_assertions))]
        {
            Err(BleError::NotAuthorized(
                "remote factory reset is disabled in release builds".into(),
            ))
        }

        #[cfg(debug_assertions)]
        {
            x783_core::journal::require_reset_enabled("bluetooth")
                .map_err(|e| BleError::NotAuthorized(e.to_string()))?;
            // Live execution of SET 03 over BLE is intentionally restricted to explicit debug
            // link-level harness tests; the product engine refuses unless wired to a confirmed
            // journal boundary.
            Err(BleError::NotAuthorized(
                "BLE engine remote factory reset requires explicit debug link harness".into(),
            ))
        }
    }

    /// Observe whether the BLE link dropped after a reset without reconnecting.
    pub fn observe_factory_reset(&self) -> &'static str {
        let s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if !s.link_connected_now || s.conn_state == ConnState::Disconnected {
            "observed_link_lost"
        } else {
            "observed_unavailable"
        }
    }

    /// Async shutdown usable directly inside `#[tokio::test]` and async callers without blocking
    /// the current Tokio worker thread.
    pub async fn shutdown_async(&self, timeout_s: f64, verify_release: bool) -> bool {
        // Cancel-once signal (never cancels an in-progress GATT teardown a second time).
        self.signal_disconnect_once();

        let task = self
            .supervisor_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();

        let task_wait = Duration::from_secs_f64(timeout_s.clamp(0.1, 10.0));
        let done = match task {
            Some(handle) => tokio::time::timeout(task_wait, handle).await.is_ok(),
            None => true,
        };

        // Retry disconnecting any orphaned clients from a timed-out teardown.
        let orphans: Vec<Arc<dyn BleConnection>> = {
            let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut s.orphans)
        };
        let mut remaining_orphans = Vec::new();
        let disc_dur = Duration::from_secs_f64(self.timing.disconnect_timeout_s);
        for conn in orphans {
            let res = tokio::time::timeout(disc_dur, conn.disconnect_and_release()).await;
            let ok = match res {
                Ok(Ok(())) => true,
                Ok(Err(_)) => !conn.is_connected(),
                Err(_) => false,
            };
            if !ok {
                remaining_orphans.push(conn);
            }
        }
        let (target_addr, should_verify_release) = {
            let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if remaining_orphans.is_empty() && s.link_closed == Some(false) {
                s.link_closed = Some(true);
            }
            s.orphans = remaining_orphans;
            let verify = verify_release && done && s.link_closed == Some(true);
            (s.address.clone(), verify)
        };

        if should_verify_release {
            let wait = Duration::from_secs_f64(self.timing.link_release_wait_s);
            let outer = wait + Duration::from_secs(3);
            let cancel = CancellationToken::new();
            let seen = tokio::time::timeout(
                outer,
                passive_advert_seen(self.radio.as_ref(), &target_addr, wait, cancel),
            )
            .await
            .ok()
            .flatten();
            // `seen` is `Some(true)` if heard advertising again, else `None` (NEVER `Some(false)`).
            self.shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .link_released = seen;
        }

        let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        s.stopping = false;
        done && s.orphans.is_empty()
    }

    fn signal_disconnect_once(&self) {
        let should_cancel = {
            let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            s.want_connected = false;
            if s.stopping {
                false
            } else {
                s.stopping = true;
                true
            }
        };
        if should_cancel
            && let Some(tok) = self
                .supervisor_cancel
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
        {
            tok.cancel();
        }
        self.wake_poll.notify_one();
    }

    fn emit_state(
        shared: &Arc<Mutex<SharedState>>,
        ev_tx: &mpsc::UnboundedSender<BleEvent>,
        state: ConnState,
        detail: impl Into<String>,
    ) {
        let detail = detail.into();
        shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .conn_state = state;
        let _ = ev_tx.send(BleEvent::StateChanged { state, detail });
    }
}

impl TransportBackend for BleEngine {
    fn capabilities(&self) -> TransportCapabilities {
        BLUETOOTH_CAPABILITIES
    }

    fn state(&self) -> ConnState {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .conn_state
    }

    fn start(&mut self) {
        // Tokio runtime is already active; supervisor starts on `connect()`.
    }

    fn connect(&mut self) {
        let addr = {
            let s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            s.address.clone()
        };
        if addr.is_empty() {
            Self::emit_state(
                &self.shared,
                &self.ev_tx,
                ConnState::Disconnected,
                "no charger Bluetooth address configured",
            );
            return;
        }

        // Single supervisor task at a time; no-op if already active (`monitor.py:678-680`).
        {
            let mut task_guard = self
                .supervisor_task
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            // A connection that is still closing takes no new request: the next one waits until it is gone
            let mut closing = None;
            if let Some(handle) = task_guard.take_if(|h| !h.is_finished()) {
                let cancelled = self
                    .supervisor_cancel
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled);
                if !cancelled {
                    *task_guard = Some(handle);
                    let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                    s.want_connected = true;
                    s.stopping = false;
                    return;
                }
                closing = Some(handle);
            }

            {
                let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                s.want_connected = true;
                s.stopping = false;
                s.link_closed = None;
                s.link_released = None;
            }

            let cancel = CancellationToken::new();
            *self
                .supervisor_cancel
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(cancel.clone());

            let radio = self.radio.clone();
            let timing = self.timing.clone();
            let shared = self.shared.clone();
            let ev_tx = self.ev_tx.clone();
            let wake_poll = self.wake_poll.clone();
            let reset_done = self.reset_done.clone();

            let handle = self.rt.spawn(async move {
                if let Some(old) = closing {
                    let _ = old.await;
                    let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
                    s.link_closed = None;
                    s.link_released = None;
                }
                supervisor_loop(radio, timing, shared, ev_tx, wake_poll, reset_done, cancel).await;
            });
            *task_guard = Some(handle);
        }
    }

    fn disconnect(&mut self, _timeout_s: Option<f64>) -> bool {
        self.signal_disconnect_once();
        true
    }

    fn shutdown(&mut self, timeout_s: f64, verify_release: bool) -> bool {
        self.signal_disconnect_once();
        let rt = self.rt.clone();
        let radio = self.radio.clone();
        let timing = self.timing.clone();
        let shared = self.shared.clone();
        let supervisor_task = self.supervisor_task.clone();

        // Spawn a plain OS thread to avoid `block_on` panic if called from a Tokio thread.
        std::thread::spawn(move || {
            rt.block_on(async move {
                let task = supervisor_task
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                let task_wait = Duration::from_secs_f64(timeout_s.clamp(0.1, 10.0));
                let done = match task {
                    Some(handle) => tokio::time::timeout(task_wait, handle).await.is_ok(),
                    None => true,
                };

                let orphans: Vec<Arc<dyn BleConnection>> = {
                    let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
                    std::mem::take(&mut s.orphans)
                };
                let mut remaining = Vec::new();
                let disc_dur = Duration::from_secs_f64(timing.disconnect_timeout_s);
                for conn in orphans {
                    let res = tokio::time::timeout(disc_dur, conn.disconnect_and_release()).await;
                    let ok = match res {
                        Ok(Ok(())) => true,
                        Ok(Err(_)) => !conn.is_connected(),
                        Err(_) => false,
                    };
                    if !ok {
                        remaining.push(conn);
                    }
                }
                let (target_addr, should_verify) = {
                    let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
                    if remaining.is_empty() && s.link_closed == Some(false) {
                        s.link_closed = Some(true);
                    }
                    s.orphans = remaining;
                    (
                        s.address.clone(),
                        verify_release && done && s.link_closed == Some(true),
                    )
                };

                if should_verify {
                    let wait = Duration::from_secs_f64(timing.link_release_wait_s);
                    let outer = wait + Duration::from_secs(3);
                    let cancel = CancellationToken::new();
                    let seen = tokio::time::timeout(
                        outer,
                        passive_advert_seen(radio.as_ref(), &target_addr, wait, cancel),
                    )
                    .await
                    .ok()
                    .flatten();
                    shared.lock().unwrap_or_else(|e| e.into_inner()).link_released = seen;
                }

                let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
                s.stopping = false;
                done && s.orphans.is_empty()
            })
        })
        .join()
        .unwrap_or(false)
    }

    fn stop_report(&self) -> StopReport {
        let s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        StopReport {
            link_closed: s.link_closed,
            link_released: s.link_released,
        }
    }

    fn set_poll_interval(&mut self, seconds: f64) {
        let clamped = seconds.max(self.timing.min_poll_interval_s);
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .poll_interval_s = clamped;
        self.wake_poll.notify_one();
    }

    fn set_auto_reconnect(&mut self, enabled: bool) {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .auto_reconnect = enabled;
    }

    fn set_quiet(&mut self, mode: Option<QuietMode>, interval_s: f64) {
        let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let clamped_interval = if mode == Some(QuietMode::Sample) {
            interval_s.max(self.timing.sample_min_interval_s)
        } else {
            0.0
        };
        if s.quiet_mode == mode && (s.quiet_interval_s - clamped_interval).abs() < 0.001 {
            return;
        }
        s.quiet_mode = mode;
        s.quiet_interval_s = clamped_interval;
        s.burst_until = None;
        s.burst_reads = 0;
        let now = Instant::now();
        s.next_burst_at = if mode == Some(QuietMode::Sample) {
            Some(now + Duration::from_secs_f64(clamped_interval))
        } else {
            None
        };
        let label = match mode {
            None => "routine".to_string(),
            Some(QuietMode::Dark) => "dark (zero routine queries)".to_string(),
            Some(QuietMode::Sample) => format!("sample every {:.0} s", clamped_interval),
        };
        s.push_quiet_log("policy", label);
        drop(s);
        self.wake_poll.notify_one();
    }

    fn quiet_status(&self) -> QuietStatus {
        let s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        s.quiet_status_snapshot(Instant::now())
    }

    fn hold_polling(&mut self, seconds: f64) {
        let clamped = seconds.clamp(0.0, HOLD_POLLING_MAX_S);
        let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if clamped <= 0.0 {
            s.hold_until = None;
        } else {
            s.hold_until = Some(Instant::now() + Duration::from_secs_f64(clamped));
        }
        drop(s);
        self.wake_poll.notify_one();
    }

    fn polling_hold_left(&self) -> f64 {
        let s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        match s.hold_until {
            Some(until) => until.saturating_duration_since(Instant::now()).as_secs_f64(),
            None => 0.0,
        }
    }

    fn request_mode_change(&mut self, code: u8, priority_mask: Option<u8>) {
        // Validate frame against strict allow-list BEFORE queueing.
        if let Err(e) = build_set_mode_frame(code, priority_mask) {
            let _ = self.ev_tx.send(BleEvent::WriteOutcome {
                kind: "mode".into(),
                stage: BleWriteStage::Failed,
                detail: e.to_string(),
            });
            return;
        }
        let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if s.conn_state != ConnState::Connected {
            let _ = self.ev_tx.send(BleEvent::WriteOutcome {
                kind: "mode".into(),
                stage: BleWriteStage::Failed,
                detail: "not connected over Bluetooth".into(),
            });
            return;
        }
        if let Some(reason) = s.write_block_reason() {
            let _ = self.ev_tx.send(BleEvent::WriteOutcome {
                kind: "mode".into(),
                stage: BleWriteStage::Failed,
                detail: reason.into(),
            });
            return;
        }
        if s.reset_active || s.mode_req.is_some() {
            let _ = self.ev_tx.send(BleEvent::WriteOutcome {
                kind: "mode".into(),
                stage: BleWriteStage::Busy,
                detail: "another mode write is already in progress".into(),
            });
            return;
        }
        s.mode_req = Some((code, priority_mask));
        drop(s);
        let _ = self.ev_tx.send(BleEvent::WriteOutcome {
            kind: "mode".into(),
            stage: BleWriteStage::Applying,
            detail: "sending charging mode over Bluetooth".into(),
        });
        self.wake_poll.notify_one();
    }

    fn request_brightness(&mut self, level: u8) {
        if let Err(e) = build_brightness_frame(level, false) {
            let _ = self.ev_tx.send(BleEvent::WriteOutcome {
                kind: "brightness".into(),
                stage: BleWriteStage::Failed,
                detail: e.to_string(),
            });
            return;
        }
        let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if s.conn_state != ConnState::Connected {
            let _ = self.ev_tx.send(BleEvent::WriteOutcome {
                kind: "brightness".into(),
                stage: BleWriteStage::Failed,
                detail: "not connected over Bluetooth".into(),
            });
            return;
        }
        if let Some(reason) = s.write_block_reason() {
            let _ = self.ev_tx.send(BleEvent::WriteOutcome {
                kind: "brightness".into(),
                stage: BleWriteStage::Failed,
                detail: reason.into(),
            });
            return;
        }
        if s.config_busy() {
            let _ = self.ev_tx.send(BleEvent::WriteOutcome {
                kind: "brightness".into(),
                stage: BleWriteStage::Busy,
                detail: "another charger setting write is already in progress".into(),
            });
            return;
        }
        s.brightness_req = Some(level);
        drop(s);
        let _ = self.ev_tx.send(BleEvent::WriteOutcome {
            kind: "brightness".into(),
            stage: BleWriteStage::Applying,
            detail: format!("setting brightness to {level}%"),
        });
        self.wake_poll.notify_one();
    }

    fn request_display(&mut self, req: DisplayWriteRequest) {
        let kind = display_req_kind(&req);
        if matches!(req, DisplayWriteRequest::Time) {
            let _ = self.request_clock_sync();
            return;
        }
        if let DisplayWriteRequest::Timer(mins) = req
            && let Err(e) = build_sleep_time_frame(mins, false)
        {
            let _ = self.ev_tx.send(BleEvent::WriteOutcome {
                kind: kind.into(),
                stage: BleWriteStage::Failed,
                detail: e.to_string(),
            });
            return;
        }
        let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if s.conn_state != ConnState::Connected {
            let _ = self.ev_tx.send(BleEvent::WriteOutcome {
                kind: kind.into(),
                stage: BleWriteStage::Failed,
                detail: "not connected over Bluetooth".into(),
            });
            return;
        }
        if let Some(reason) = s.write_block_reason() {
            let _ = self.ev_tx.send(BleEvent::WriteOutcome {
                kind: kind.into(),
                stage: BleWriteStage::Failed,
                detail: reason.into(),
            });
            return;
        }
        if s.config_busy() {
            let _ = self.ev_tx.send(BleEvent::WriteOutcome {
                kind: kind.into(),
                stage: BleWriteStage::Busy,
                detail: "another charger setting write is already in progress".into(),
            });
            return;
        }
        s.display_req = Some(req);
        drop(s);
        let _ = self.ev_tx.send(BleEvent::WriteOutcome {
            kind: kind.into(),
            stage: BleWriteStage::Applying,
            detail: format!("sending {kind} over Bluetooth"),
        });
        self.wake_poll.notify_one();
    }

    fn request_clock_sync(&mut self) -> Result<(), String> {
        let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if s.conn_state != ConnState::Connected {
            return Err("not connected over Bluetooth".into());
        }
        if let Some(reason) = s.write_block_reason() {
            return Err(reason.into());
        }
        s.clock_init.request_manual().map_err(|e| e.to_string())?;
        drop(s);
        self.wake_poll.notify_one();
        Ok(())
    }

    fn clock_sync_busy(&self) -> bool {
        let s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        s.clock_init.in_flight || s.clock_init.manual
    }

    fn reset_inflight(&self) -> bool {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset_active
    }

    fn mode_allowed(&self, code: u8, priority_mask: Option<u8>) -> bool {
        build_set_mode_frame(code, priority_mask).is_ok()
    }
}

fn display_req_kind(req: &DisplayWriteRequest) -> &'static str {
    match req {
        DisplayWriteRequest::Timer(_) => "timer",
        DisplayWriteRequest::Clock(_) => "clock",
        DisplayWriteRequest::Appearance { .. } => "appearance",
        DisplayWriteRequest::Time => "time-init",
    }
}

// =================================================================================================
// Supervisor & Session Loops
// =================================================================================================

async fn supervisor_loop(
    radio: Arc<dyn BleRadio>,
    timing: Arc<BleTiming>,
    shared: Arc<Mutex<SharedState>>,
    ev_tx: mpsc::UnboundedSender<BleEvent>,
    wake_poll: Arc<Notify>,
    reset_done: Arc<Notify>,
    cancel: CancellationToken,
) {
    let mut attempt: usize = 0;
    let mut misses: usize = 0;
    let mut link_lost_before = false;

    loop {
        let want = shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .want_connected;
        if !want || cancel.is_cancelled() {
            break;
        }

        let res = run_single_session(
            &radio,
            &timing,
            &shared,
            &ev_tx,
            &wake_poll,
            &reset_done,
            &cancel,
            link_lost_before,
        )
        .await;

        if res.got_data {
            attempt = 0;
            misses = 0;
            link_lost_before = false;
        }
        if res.outcome == SessionOutcome::LinkLost {
            link_lost_before = true;
        }

        let (want_still, auto_reconnect) = {
            let s = shared.lock().unwrap_or_else(|e| e.into_inner());
            (s.want_connected, s.auto_reconnect)
        };
        if !want_still || cancel.is_cancelled() || res.outcome == SessionOutcome::Stopped {
            BleEngine::emit_state(&shared, &ev_tx, ConnState::Disconnected, "disconnected");
            break;
        }
        if !auto_reconnect {
            let detail = match res.outcome {
                SessionOutcome::NotFound => format!("{} (not advertising)", res.detail),
                _ => res.detail,
            };
            BleEngine::emit_state(&shared, &ev_tx, ConnState::Disconnected, detail);
            break;
        }

        let delay_s = if res.outcome == SessionOutcome::NotFound {
            let idx = misses.min(timing.discovery_retry_steps_s.len().saturating_sub(1));
            misses = misses.saturating_add(1);
            timing.discovery_retry_steps_s.get(idx).copied().unwrap_or(15.0)
        } else {
            let idx = attempt.min(timing.backoff_steps_s.len().saturating_sub(1));
            attempt = attempt.saturating_add(1);
            timing.backoff_steps_s.get(idx).copied().unwrap_or(2.0)
        };

        BleEngine::emit_state(
            &shared,
            &ev_tx,
            ConnState::Reconnecting,
            format!("{} — retrying in {:.0} s", res.detail, delay_s),
        );

        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                BleEngine::emit_state(&shared, &ev_tx, ConnState::Disconnected, "disconnected");
                break;
            }
            _ = tokio::time::sleep(Duration::from_secs_f64(delay_s)) => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_single_session(
    radio: &Arc<dyn BleRadio>,
    timing: &Arc<BleTiming>,
    shared: &Arc<Mutex<SharedState>>,
    ev_tx: &mpsc::UnboundedSender<BleEvent>,
    wake_poll: &Arc<Notify>,
    reset_done: &Arc<Notify>,
    cancel: &CancellationToken,
    link_lost_before: bool,
) -> SessionRunResult {
    let target_addr = {
        let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
        s.session_advert = None;
        s.state_ok = false;
        s.link_connected_now = false;
        s.link_address = None;
        s.hold_until = None;
        s.clock_init.cancel();
        s.address.clone()
    };

    // Stage 1: Discovery
    BleEngine::emit_state(
        shared,
        ev_tx,
        ConnState::Discovering,
        "searching for the charger over Bluetooth",
    );

    let disc_res = discover_target(
        radio.as_ref(),
        &target_addr,
        Duration::from_secs_f64(timing.discovery_timeout_s),
        Duration::from_secs_f64(timing.discovery_grace_s),
        cancel,
        link_lost_before,
    )
    .await;

    let (bt_addr, adv_addr, adv_obj, rssi) = match disc_res {
        Ok(found) => found,
        Err(DiscoveryFailure::Cancelled) => {
            return SessionRunResult {
                outcome: SessionOutcome::Stopped,
                got_data: false,
                detail: "cancelled".into(),
            };
        }
        Err(DiscoveryFailure::NotFound(msg)) => {
            return SessionRunResult {
                outcome: SessionOutcome::NotFound,
                got_data: false,
                detail: msg,
            };
        }
        Err(DiscoveryFailure::ScanError(msg)) => {
            return SessionRunResult {
                outcome: SessionOutcome::ScanError,
                got_data: false,
                detail: msg,
            };
        }
    };

    {
        let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
        s.session_advert = adv_obj;
        s.sessions_started += 1;
    }
    if let Some(r) = rssi {
        let _ = ev_tx.send(BleEvent::Rssi {
            rssi: r,
            ts: now_epoch_s(),
        });
    }

    // Stage 2: Connect + GATT FFE0/FFE1 + Start Notify
    BleEngine::emit_state(shared, ev_tx, ConnState::Connecting, "connecting over Bluetooth");

    let connect_cap = Duration::from_secs_f64(timing.connect_timeout_s + 5.0);
    let conn = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            return SessionRunResult {
                outcome: SessionOutcome::Stopped,
                got_data: false,
                detail: "cancelled during connect".into(),
            };
        }
        res = radio.connect(bt_addr, &adv_addr, connect_cap) => match res {
            Ok(c) => c,
            Err(e) => {
                return SessionRunResult {
                    outcome: SessionOutcome::ConnectFailed,
                    got_data: false,
                    detail: format!("Bluetooth connect failed: {}", describe_link_error(&e)),
                };
            }
        }
    };

    let (cb_tx, mut cb_rx) = mpsc::unbounded_channel::<LinkCallbackEvent>();
    let link = match ChargerLink::start(conn.clone(), cb_tx).await {
        Ok(l) => Arc::new(l),
        Err(e) => {
            teardown_connection(None, conn, timing, shared, ev_tx, reset_done).await;
            return SessionRunResult {
                outcome: SessionOutcome::ConnectFailed,
                got_data: false,
                detail: format!("FFE1 notification setup failed: {}", describe_link_error(&e)),
            };
        }
    };

    // Forward frame & unsolicited notifications from ChargerLink to BleEvent channel.
    let ev_fwd = ev_tx.clone();
    let fwd_task = tokio::spawn(async move {
        while let Some(ev) = cb_rx.recv().await {
            match ev {
                LinkCallbackEvent::Frame {
                    dir,
                    raw_hex,
                    note,
                    ts,
                } => {
                    let _ = ev_fwd.send(BleEvent::FrameLog {
                        dir,
                        raw_hex,
                        note,
                        ts,
                    });
                }
                LinkCallbackEvent::BrightnessReport { level, ts } => {
                    let _ = ev_fwd.send(BleEvent::BrightnessReport { level, ts });
                }
                LinkCallbackEvent::PictureStatus { ok, ts } => {
                    let _ = ev_fwd.send(BleEvent::PictureStatus { ok, ts });
                }
            }
        }
    });

    let mtu = link.mtu();
    {
        let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
        s.link_generation = s.link_generation.saturating_add(1);
        s.link_connected_now = true;
        s.link_address = Some(adv_addr.clone());
        s.clock_init.reset(REASON_CONNECTED);
        s.hold_until = None;
    }

    BleEngine::emit_state(
        shared,
        ev_tx,
        ConnState::Connected,
        format!("waiting for the first charger reading (MTU {mtu})"),
    );

    // Stage 3: Poll & Write Loop
    let (outcome, got_data, detail) = poll_loop(
        &link,
        &conn,
        timing,
        shared,
        ev_tx,
        wake_poll,
        cancel,
        mtu,
    )
    .await;

    // Stage 4: Guaranteed Teardown (CCCD None + COM release + orphan tracking)
    teardown_connection(Some(link), conn, timing, shared, ev_tx, reset_done).await;
    fwd_task.abort();
    let _ = fwd_task.await;

    SessionRunResult {
        outcome,
        got_data,
        detail,
    }
}

enum DiscoveryFailure {
    Cancelled,
    NotFound(String),
    ScanError(String),
}

async fn discover_target(
    radio: &dyn BleRadio,
    target_addr: &str,
    discovery_timeout: Duration,
    grace: Duration,
    cancel: &CancellationToken,
    link_lost_before: bool,
) -> Result<(u64, String, Option<UgreenAdvert>, Option<i16>), DiscoveryFailure> {
    let watch_cancel = cancel.child_token();
    let mut rx = match radio
        .watch_advertisements(ScanMode::Passive, watch_cancel.clone())
        .await
    {
        Ok(rx) => rx,
        Err(e) => {
            watch_cancel.cancel();
            return Err(DiscoveryFailure::ScanError(format!(
                "Bluetooth scan failed ({}) — check that Windows Bluetooth is on",
                describe_link_error(&e)
            )));
        }
    };

    let inner_deadline = tokio::time::Instant::now() + discovery_timeout;
    let outer_deadline = tokio::time::Instant::now() + discovery_timeout + grace;
    let mut adverts: u64 = 0;
    let mut others_seen: BTreeSet<String> = BTreeSet::new();
    let mut found: Option<(u64, String, Option<UgreenAdvert>, Option<i16>)> = None;
    let mut timed_out_outer = false;

    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                watch_cancel.cancel();
                return Err(DiscoveryFailure::Cancelled);
            }
            _ = tokio::time::sleep_until(inner_deadline) => {
                break;
            }
            _ = tokio::time::sleep_until(outer_deadline) => {
                timed_out_outer = true;
                break;
            }
            maybe = rx.recv() => {
                let Some(adv) = maybe else {
                    break;
                };
                adverts += 1;
                let uuids: Vec<&str> = adv.service_uuids.iter().map(String::as_str).collect();
                let ident = identify(
                    &adv.address,
                    adv.name.as_deref(),
                    &uuids,
                    &adv.manufacturer_data,
                    target_addr,
                );
                let wrong_ugreen = ident.advert.as_ref().is_some_and(|a| !a.is_x783());
                if ident.is_target && !wrong_ugreen {
                    found = Some((adv.bluetooth_address, adv.address, ident.advert, adv.rssi));
                    break;
                }
                if others_seen.len() < MAX_OTHERS_HEARD {
                    others_seen.insert(adv.address);
                }
            }
        }
    }

    watch_cancel.cancel();
    drop(rx);

    if let Some(f) = found {
        return Ok(f);
    }
    if timed_out_outer {
        return Err(DiscoveryFailure::ScanError(
            "Windows Bluetooth did not answer".into(),
        ));
    }

    // ScanMiss diagnostics: only now (on discovery timeout) may we query Windows' cached link status.
    let win_link = match parse_bluetooth_address(target_addr) {
        Some(bt) => radio.windows_link_status(bt).await,
        None => WindowsLinkStatus::Unknown,
    };
    let msg = if win_link == WindowsLinkStatus::Connected {
        "charger not advertising — Windows reports it is already connected (another program may hold the link)".into()
    } else if adverts == 0 {
        "no Bluetooth advertisements at all — check that Windows Bluetooth is turned on".into()
    } else if link_lost_before {
        format!(
            "charger not found ({} other devices heard) after link loss — it may be off, out of range, or connected to Cloud",
            others_seen.len()
        )
    } else {
        format!(
            "charger not advertising ({} other devices heard) — it may be off, out of range, or online in Cloud",
            others_seen.len()
        )
    };
    Err(DiscoveryFailure::NotFound(msg))
}

#[allow(clippy::too_many_arguments)]
async fn poll_loop(
    link: &Arc<ChargerLink>,
    conn: &Arc<dyn BleConnection>,
    timing: &Arc<BleTiming>,
    shared: &Arc<Mutex<SharedState>>,
    ev_tx: &mpsc::UnboundedSender<BleEvent>,
    wake_poll: &Arc<Notify>,
    cancel: &CancellationToken,
    mtu: u16,
) -> (SessionOutcome, bool, String) {
    let mut disc_rx = conn.subscribe_disconnect();
    let mut next_state_at: Option<Instant> = None;
    let mut was_silent_or_held = false;
    let mut got_data = false;
    let mut consecutive_timeouts: u32 = 0;

    loop {
        if cancel.is_cancelled() || !shared.lock().unwrap_or_else(|e| e.into_inner()).want_connected {
            return (SessionOutcome::Stopped, got_data, "disconnected".into());
        }
        if *disc_rx.borrow() || !link.is_connected() {
            return (
                SessionOutcome::LinkLost,
                got_data,
                "Bluetooth connection dropped".into(),
            );
        }

        // 1. Service single-slot pending writes in strict priority order:
        //    mode -> brightness -> clock_init -> display.
        if let Some(write) = take_next_explicit_write(shared) {
            let bump_state = execute_explicit_write(write, link, timing, shared, ev_tx).await;
            match bump_state {
                WriteLoopResult::Ok(true) => {
                    next_state_at =
                        Some(Instant::now() + Duration::from_secs_f64(timing.state_interval_s));
                }
                WriteLoopResult::Ok(false) => {
                    next_state_at = None;
                }
                WriteLoopResult::LinkLost(msg) => {
                    return (SessionOutcome::LinkLost, got_data, msg);
                }
            }
            continue;
        }

        // Check if manual or automatic SET 06 clock init is due.
        let now_mono = Instant::now();
        let (held, silent, burst) = {
            let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
            let held = s.hold_until.is_some_and(|u| now_mono < u);
            if !held {
                s.hold_until = None;
            }
            let (silent, burst) = s.eval_quiet(now_mono, timing.sample_burst_s);
            (held, silent, burst)
        };

        // Manual clock sync runs even during hold/quiet; automatic clock sync ONLY runs during
        // normal active polling (never during hold, Stay Dark, or Periodic Sampling bursts).
        let clock_due = {
            let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
            let allow_auto = !held && !silent && !burst;
            if s.clock_init.manual || allow_auto {
                let now = now_epoch_s();
                let off = system_utc_offset_minutes(now);
                s.clock_init.due(now, off).map(|r| (r, off))
            } else {
                None
            }
        };
        if let Some((reason, offset)) = clock_due {
            if let Err(msg) =
                execute_clock_init(&reason, offset, link, timing, shared, ev_tx).await
            {
                return (SessionOutcome::LinkLost, got_data, msg);
            }
            continue;
        }

        // 2. If held or silent (Stay Dark / between Periodic Sampling bursts): send ZERO frames!
        if held || silent {
            was_silent_or_held = true;
            let sleep_for = compute_quiet_sleep(shared, now_mono);
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return (SessionOutcome::Stopped, got_data, "disconnected".into());
                }
                _ = disc_rx.changed() => {
                    if *disc_rx.borrow() {
                        return (SessionOutcome::LinkLost, got_data, "Bluetooth connection dropped".into());
                    }
                }
                _ = wake_poll.notified() => {}
                _ = tokio::time::sleep(sleep_for) => {}
            }
            continue;
        }

        // Resuming from hold or quiet ALWAYS begins with a fresh AA 01 (unless in a sample burst).
        if was_silent_or_held {
            was_silent_or_held = false;
            if !burst {
                next_state_at = None;
            }
        }

        let iter_start = Instant::now();
        let query_timeout = Duration::from_secs_f64(timing.query_timeout_s);

        // 3. Periodic AA 01 state read (skipped during Periodic Sampling bursts — AA 06 only!).
        let need_state = !burst && next_state_at.is_none_or(|t| iter_start >= t);
        if need_state {
            match link.query(QUERY_STATE, query_timeout).await {
                Ok(frame) => {
                    consecutive_timeouts = 0;
                    if let Ok(st) = parse_state_frame(&frame, now_epoch_s()) {
                        {
                            let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
                            s.state_ok = true;
                            s.clock_init.ready();
                        }
                        let _ = ev_tx.send(BleEvent::DeviceState(st));
                        next_state_at = Some(
                            Instant::now() + Duration::from_secs_f64(timing.state_interval_s),
                        );
                    }
                }
                Err(BleError::Timeout(_)) => {
                    consecutive_timeouts += 1;
                    let limit = if link.is_connected() {
                        timing.max_timeouts_link_up
                    } else {
                        timing.max_consecutive_timeouts
                    };
                    if consecutive_timeouts >= limit {
                        return (
                            SessionOutcome::LinkLost,
                            got_data,
                            format!("charger stopped answering ({consecutive_timeouts} timeouts)"),
                        );
                    }
                }
                Err(e) => {
                    return (
                        SessionOutcome::LinkLost,
                        got_data,
                        format!("AA 01 query failed: {}", describe_link_error(&e)),
                    );
                }
            }
        }

        if cancel.is_cancelled()
            || !shared.lock().unwrap_or_else(|e| e.into_inner()).want_connected
        {
            return (SessionOutcome::Stopped, got_data, "disconnected".into());
        }
        if *disc_rx.borrow() || !link.is_connected() {
            return (
                SessionOutcome::LinkLost,
                got_data,
                "Bluetooth connection dropped".into(),
            );
        }

        // 4. AA 06 port power telemetry read.
        match link.query(QUERY_PORTS, query_timeout).await {
            Ok(frame) => {
                consecutive_timeouts = 0;
                if let Ok(snap) = parse_port_frame(&frame, now_epoch_s()) {
                    if !got_data {
                        got_data = true;
                        BleEngine::emit_state(
                            shared,
                            ev_tx,
                            ConnState::Connected,
                            format!("MTU {mtu}"),
                        );
                    }
                    if burst {
                        shared
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .burst_reads += 1;
                    }
                    let _ = ev_tx.send(BleEvent::PortSnapshot {
                        snapshot: snap,
                        raw_hex: frame.raw_hex(),
                    });
                    let _ = ev_tx.send(BleEvent::Stats(link.stats()));
                }
            }
            Err(BleError::Timeout(_)) => {
                consecutive_timeouts += 1;
                let limit = if link.is_connected() {
                    timing.max_timeouts_link_up
                } else {
                    timing.max_consecutive_timeouts
                };
                if consecutive_timeouts >= limit {
                    return (
                        SessionOutcome::LinkLost,
                        got_data,
                        format!("charger stopped answering ({consecutive_timeouts} timeouts)"),
                    );
                }
            }
            Err(e) => {
                return (
                    SessionOutcome::LinkLost,
                    got_data,
                    format!("AA 06 query failed: {}", describe_link_error(&e)),
                );
            }
        }

        // 5. Interruptible poll cadence sleep.
        let poll_s = shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .poll_interval_s;
        let elapsed = iter_start.elapsed().as_secs_f64();
        let rem = (poll_s - elapsed).max(0.05);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return (SessionOutcome::Stopped, got_data, "disconnected".into());
            }
            _ = disc_rx.changed() => {
                if *disc_rx.borrow() {
                    return (SessionOutcome::LinkLost, got_data, "Bluetooth connection dropped".into());
                }
            }
            _ = wake_poll.notified() => {}
            _ = tokio::time::sleep(Duration::from_secs_f64(rem)) => {}
        }
    }
}

fn compute_quiet_sleep(shared: &Arc<Mutex<SharedState>>, now: Instant) -> Duration {
    let s = shared.lock().unwrap_or_else(|e| e.into_inner());
    let mut wait = Duration::from_secs(1);
    if let Some(u) = s.hold_until {
        let rem = u.saturating_duration_since(now);
        if rem < wait {
            wait = rem.max(Duration::from_millis(25));
        }
    }
    if s.quiet_mode == Some(QuietMode::Sample)
        && let Some(nb) = s.next_burst_at
    {
        let rem = nb.saturating_duration_since(now);
        if rem < wait {
            wait = rem.max(Duration::from_millis(25));
        }
    }
    wait
}

fn take_next_explicit_write(shared: &Arc<Mutex<SharedState>>) -> Option<PendingWrite> {
    let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((code, mask)) = s.mode_req.take() {
        return Some(PendingWrite::Mode {
            code,
            priority_mask: mask,
        });
    }
    if let Some(level) = s.brightness_req.take() {
        return Some(PendingWrite::Brightness { level });
    }
    if let Some(req) = s.display_req.take() {
        return Some(PendingWrite::Display(req));
    }
    None
}

enum WriteLoopResult {
    /// Completed without fatal link drop; `bool` = whether a fresh `AA 01` read-back was received.
    Ok(bool),
    LinkLost(String),
}

async fn execute_explicit_write(
    write: PendingWrite,
    link: &Arc<ChargerLink>,
    timing: &Arc<BleTiming>,
    shared: &Arc<Mutex<SharedState>>,
    ev_tx: &mpsc::UnboundedSender<BleEvent>,
) -> WriteLoopResult {
    let ack_timeout = Duration::from_secs_f64(timing.mode_ack_timeout_s);
    let query_timeout = Duration::from_secs_f64(timing.query_timeout_s);

    match write {
        PendingWrite::Mode {
            code,
            priority_mask,
        } => {
            let frame = match build_set_mode_frame(code, priority_mask) {
                Ok(f) => f,
                Err(e) => {
                    let _ = ev_tx.send(BleEvent::WriteOutcome {
                        kind: "mode".into(),
                        stage: BleWriteStage::Failed,
                        detail: e.to_string(),
                    });
                    return WriteLoopResult::Ok(false);
                }
            };
            let want_block = match build_mode_block(code, priority_mask) {
                Ok(b) => b,
                Err(e) => {
                    let _ = ev_tx.send(BleEvent::WriteOutcome {
                        kind: "mode".into(),
                        stage: BleWriteStage::Failed,
                        detail: e.to_string(),
                    });
                    return WriteLoopResult::Ok(false);
                }
            };

            match link
                .set_raw(&frame, SET_CHARGING_MODE, "SET 04 charging mode", ack_timeout)
                .await
            {
                Ok(ack) => {
                    if let Ok(status) = ack_status(&ack)
                        && status != 0
                    {
                        let _ = ev_tx.send(BleEvent::WriteOutcome {
                            kind: "mode".into(),
                            stage: BleWriteStage::Failed,
                            detail: format!("charger rejected mode change (status 0x{status:02X})"),
                        });
                        return WriteLoopResult::Ok(false);
                    }
                }
                Err(BleError::Timeout(_)) => {
                    // Missing ack: proceed to AA 01 read-back (matches `monitor.py:1169-1174`).
                }
                Err(e) => {
                    let msg = describe_link_error(&e);
                    let _ = ev_tx.send(BleEvent::WriteOutcome {
                        kind: "mode".into(),
                        stage: BleWriteStage::Unknown,
                        detail: format!("connection ended during mode write ({msg})"),
                    });
                    return WriteLoopResult::LinkLost(msg);
                }
            }

            // Verify via AA 01 full 36-byte mode_block read-back.
            match link.query(QUERY_STATE, query_timeout).await {
                Ok(st_frame) => match parse_state_frame(&st_frame, now_epoch_s()) {
                    Ok(st) => {
                        let matched = st.mode_block == want_block;
                        let label = st.mode_label.clone();
                        let _ = ev_tx.send(BleEvent::DeviceState(st));
                        if matched {
                            let _ = ev_tx.send(BleEvent::WriteOutcome {
                                kind: "mode".into(),
                                stage: BleWriteStage::Confirmed,
                                detail: format!("confirmed by read-back ({label})"),
                            });
                        } else {
                            let _ = ev_tx.send(BleEvent::WriteOutcome {
                                kind: "mode".into(),
                                stage: BleWriteStage::Failed,
                                detail: format!("read-back mismatch (charger reports {label})"),
                            });
                        }
                        WriteLoopResult::Ok(true)
                    }
                    Err(e) => {
                        let _ = ev_tx.send(BleEvent::WriteOutcome {
                            kind: "mode".into(),
                            stage: BleWriteStage::Unknown,
                            detail: format!("read-back decode failed: {e}"),
                        });
                        WriteLoopResult::Ok(false)
                    }
                },
                Err(BleError::Timeout(_)) => {
                    let _ = ev_tx.send(BleEvent::WriteOutcome {
                        kind: "mode".into(),
                        stage: BleWriteStage::Unknown,
                        detail: "read-back timed out (mode not resent)".into(),
                    });
                    WriteLoopResult::Ok(false)
                }
                Err(e) => {
                    let msg = describe_link_error(&e);
                    let _ = ev_tx.send(BleEvent::WriteOutcome {
                        kind: "mode".into(),
                        stage: BleWriteStage::Unknown,
                        detail: format!("connection dropped before read-back ({msg})"),
                    });
                    WriteLoopResult::LinkLost(msg)
                }
            }
        }

        PendingWrite::Brightness { level } => {
            let frame = match build_brightness_frame(level, false) {
                Ok(f) => f,
                Err(e) => {
                    let _ = ev_tx.send(BleEvent::WriteOutcome {
                        kind: "brightness".into(),
                        stage: BleWriteStage::Failed,
                        detail: e.to_string(),
                    });
                    return WriteLoopResult::Ok(false);
                }
            };
            match link
                .set_raw(&frame, SET_BRIGHTNESS, format!("SET 01 brightness {level}%"), ack_timeout)
                .await
            {
                Ok(ack) => {
                    if let Ok(status) = brightness_ack_status(&ack)
                        && status != 0
                    {
                        let _ = ev_tx.send(BleEvent::WriteOutcome {
                            kind: "brightness".into(),
                            stage: BleWriteStage::Failed,
                            detail: format!("charger rejected brightness (status 0x{status:02X})"),
                        });
                        return WriteLoopResult::Ok(false);
                    }
                }
                Err(BleError::Timeout(_)) => {}
                Err(e) => {
                    let msg = describe_link_error(&e);
                    let _ = ev_tx.send(BleEvent::WriteOutcome {
                        kind: "brightness".into(),
                        stage: BleWriteStage::Unknown,
                        detail: format!("connection ended during brightness write ({msg})"),
                    });
                    return WriteLoopResult::LinkLost(msg);
                }
            }
            match link.query(QUERY_STATE, query_timeout).await {
                Ok(st_frame) => match parse_state_frame(&st_frame, now_epoch_s()) {
                    Ok(st) => {
                        let matched = st.brightness == Some(level);
                        let got = st.brightness;
                        let _ = ev_tx.send(BleEvent::DeviceState(st));
                        if matched {
                            let _ = ev_tx.send(BleEvent::WriteOutcome {
                                kind: "brightness".into(),
                                stage: BleWriteStage::Confirmed,
                                detail: format!("brightness confirmed at {level}%"),
                            });
                        } else {
                            let _ = ev_tx.send(BleEvent::WriteOutcome {
                                kind: "brightness".into(),
                                stage: BleWriteStage::Failed,
                                detail: format!(
                                    "brightness read-back mismatch (wanted {level}%, got {got:?})"
                                ),
                            });
                        }
                        WriteLoopResult::Ok(true)
                    }
                    Err(e) => {
                        let _ = ev_tx.send(BleEvent::WriteOutcome {
                            kind: "brightness".into(),
                            stage: BleWriteStage::Unknown,
                            detail: format!("brightness read-back decode failed: {e}"),
                        });
                        WriteLoopResult::Ok(false)
                    }
                },
                Err(BleError::Timeout(_)) => {
                    let _ = ev_tx.send(BleEvent::WriteOutcome {
                        kind: "brightness".into(),
                        stage: BleWriteStage::Unknown,
                        detail: "brightness read-back timed out".into(),
                    });
                    WriteLoopResult::Ok(false)
                }
                Err(e) => {
                    let msg = describe_link_error(&e);
                    let _ = ev_tx.send(BleEvent::WriteOutcome {
                        kind: "brightness".into(),
                        stage: BleWriteStage::Unknown,
                        detail: msg.clone(),
                    });
                    WriteLoopResult::LinkLost(msg)
                }
            }
        }

        PendingWrite::Display(req) => {
            let kind = display_req_kind(&req);
            // Fresh AA 01 read right before composing SET 02 / SET 05 (`monitor.py:1255-1285`).
            let before_frame = match link.query(QUERY_STATE, query_timeout).await {
                Ok(f) => f,
                Err(BleError::Timeout(_)) => {
                    let _ = ev_tx.send(BleEvent::WriteOutcome {
                        kind: kind.into(),
                        stage: BleWriteStage::Failed,
                        detail: "could not read current charger state before write".into(),
                    });
                    return WriteLoopResult::Ok(false);
                }
                Err(e) => {
                    let msg = describe_link_error(&e);
                    let _ = ev_tx.send(BleEvent::WriteOutcome {
                        kind: kind.into(),
                        stage: BleWriteStage::Failed,
                        detail: msg.clone(),
                    });
                    return WriteLoopResult::LinkLost(msg);
                }
            };
            let before_data = before_frame.data.clone();
            let (cmd, frame, expect) = match compose_display_frame(&req, &before_data) {
                Ok(built) => built,
                Err(msg) => {
                    let _ = ev_tx.send(BleEvent::WriteOutcome {
                        kind: kind.into(),
                        stage: BleWriteStage::Failed,
                        detail: msg,
                    });
                    return WriteLoopResult::Ok(false);
                }
            };

            match link
                .set_raw(&frame, cmd, format!("SET {cmd:02X} {kind}"), ack_timeout)
                .await
            {
                Ok(ack) => match set_ack_status(&ack, cmd) {
                    Ok(0) => {}
                    Ok(status) => {
                        let _ = ev_tx.send(BleEvent::WriteOutcome {
                            kind: kind.into(),
                            stage: BleWriteStage::Failed,
                            detail: format!("charger rejected {kind} (status 0x{status:02X})"),
                        });
                        return WriteLoopResult::Ok(false);
                    }
                    Err(_) => {
                        let _ = ev_tx.send(BleEvent::WriteOutcome {
                            kind: kind.into(),
                            stage: BleWriteStage::Unknown,
                            detail: format!("malformed acknowledgement for {kind}"),
                        });
                        return WriteLoopResult::Ok(false);
                    }
                },
                Err(BleError::Timeout(_)) => {
                    // Missing ack: continue to read-back diff.
                }
                Err(e) => {
                    let msg = describe_link_error(&e);
                    let _ = ev_tx.send(BleEvent::WriteOutcome {
                        kind: kind.into(),
                        stage: BleWriteStage::Unknown,
                        detail: msg.clone(),
                    });
                    return WriteLoopResult::LinkLost(msg);
                }
            }

            // Post-write AA 01 read-back checking BOTH expected and unexpected byte diffs.
            match link.query(QUERY_STATE, query_timeout).await {
                Ok(after_frame) => {
                    let (wrong, others) =
                        diff_state_readback(&before_data, &after_frame.data, &expect);
                    if let Ok(st) = parse_state_frame(&after_frame, now_epoch_s()) {
                        let _ = ev_tx.send(BleEvent::DeviceState(st));
                    }
                    if wrong.is_empty() && others.is_empty() {
                        let _ = ev_tx.send(BleEvent::WriteOutcome {
                            kind: kind.into(),
                            stage: BleWriteStage::Confirmed,
                            detail: format!("{kind} confirmed by read-back"),
                        });
                    } else {
                        let _ = ev_tx.send(BleEvent::WriteOutcome {
                            kind: kind.into(),
                            stage: BleWriteStage::Failed,
                            detail: format_readback_mismatch(&wrong, &others, ""),
                        });
                    }
                    let _ = shared;
                    WriteLoopResult::Ok(true)
                }
                Err(BleError::Timeout(_)) => {
                    let _ = ev_tx.send(BleEvent::WriteOutcome {
                        kind: kind.into(),
                        stage: BleWriteStage::Unknown,
                        detail: format!("{kind} read-back timed out"),
                    });
                    WriteLoopResult::Ok(false)
                }
                Err(e) => {
                    let msg = describe_link_error(&e);
                    let _ = ev_tx.send(BleEvent::WriteOutcome {
                        kind: kind.into(),
                        stage: BleWriteStage::Unknown,
                        detail: msg.clone(),
                    });
                    WriteLoopResult::LinkLost(msg)
                }
            }
        }
    }
}

type ComposedDisplayFrame = (u8, Vec<u8>, BTreeMap<usize, u8>);

fn compose_display_frame(
    req: &DisplayWriteRequest,
    before_data: &[u8],
) -> Result<ComposedDisplayFrame, String> {
    match req {
        DisplayWriteRequest::Timer(mins) => {
            let frame = build_sleep_time_frame(*mins, false).map_err(|e| e.to_string())?;
            let mut expect = BTreeMap::new();
            expect.insert(3, *mins);
            Ok((SET_SLEEP_TIME, frame, expect))
        }
        DisplayWriteRequest::Clock(enabled) => {
            if before_data.len() < SCREENSAVER_END {
                return Err("charger state frame did not include screensaver fields".into());
            }
            let before_block = &before_data[SCREENSAVER_START..SCREENSAVER_END];
            let mut next_block = [0u8; 9];
            next_block.copy_from_slice(before_block);
            next_block[0] = u8::from(*enabled);
            check_screensaver_change(before_block, &next_block, false)
                .map_err(|e| e.to_string())?;
            let frame = build_screensaver_frame(&next_block, false).map_err(|e| e.to_string())?;
            let mut expect = BTreeMap::new();
            expect.insert(SCREENSAVER_START, next_block[0]);
            Ok((SET_SCREENSAVER, frame, expect))
        }
        DisplayWriteRequest::Appearance {
            time_24h,
            clock_style,
            wallpaper,
        } => {
            if before_data.len() < SCREENSAVER_END {
                return Err("charger state frame did not include screensaver fields".into());
            }
            let current = parse_screensaver(before_data)
                .ok_or_else(|| "charger state frame did not include screensaver fields".to_string())?;
            if wallpaper != &current.wallpaper
                && wallpaper != "FFFFFF"
                && !current.stored.iter().any(|w| w == wallpaper)
            {
                return Err(format!(
                    "wallpaper '{wallpaper}' is not stored on the charger"
                ));
            }
            let before_block = &before_data[SCREENSAVER_START..SCREENSAVER_END];
            let mut next_block = [0u8; 9];
            next_block.copy_from_slice(before_block);
            next_block[1] = u8::from(*time_24h);
            next_block[2] = *clock_style;
            if wallpaper == "FFFFFF" {
                next_block[3..9].fill(0xFF);
            } else {
                let wb = wallpaper.as_bytes();
                if wb.len() != 6 {
                    return Err("wallpaper id must be 6 characters".into());
                }
                next_block[3..9].copy_from_slice(wb);
            }
            check_screensaver_change(before_block, &next_block, false)
                .map_err(|e| e.to_string())?;
            let frame = build_screensaver_frame(&next_block, false).map_err(|e| e.to_string())?;
            let mut expect = BTreeMap::new();
            for (i, &b) in next_block.iter().enumerate() {
                expect.insert(SCREENSAVER_START + i, b);
            }
            Ok((SET_SCREENSAVER, frame, expect))
        }
        DisplayWriteRequest::Time => Err("use request_clock_sync for SET 06".into()),
    }
}

async fn execute_clock_init(
    reason: &str,
    offset: i32,
    link: &Arc<ChargerLink>,
    timing: &Arc<BleTiming>,
    shared: &Arc<Mutex<SharedState>>,
    ev_tx: &mpsc::UnboundedSender<BleEvent>,
) -> Result<(), String> {
    let query_timeout = Duration::from_secs_f64(timing.query_timeout_s);
    let ack_timeout = Duration::from_secs_f64(timing.mode_ack_timeout_s);

    {
        let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
        s.clock_init.started(now_epoch_s(), offset);
    }

    let before_data = match link.query(QUERY_STATE, query_timeout).await {
        Ok(f) => f.data,
        Err(BleError::Timeout(_)) => {
            let rec = shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clock_init
                .finished(
                    reason,
                    CLOCK_FAILED,
                    "pre-write state read timed out",
                    Some(offset),
                    now_epoch_s(),
                    "bluetooth",
                );
            let _ = ev_tx.send(BleEvent::ClockInit(rec));
            return Ok(());
        }
        Err(e) => {
            let msg = describe_link_error(&e);
            let rec = shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clock_init
                .finished(
                    reason,
                    CLOCK_FAILED,
                    &msg,
                    Some(offset),
                    now_epoch_s(),
                    "bluetooth",
                );
            let _ = ev_tx.send(BleEvent::ClockInit(rec));
            return Err(msg);
        }
    };

    if timing.align_clock_whole_second {
        let frac = now_epoch_s().fract();
        if frac > 0.01 && frac < 0.99 {
            tokio::time::sleep(Duration::from_secs_f64(1.0 - frac)).await;
        }
    }

    let (frame, used_offset) = {
        let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
        match build_write_frame(&mut s.clock_init, now_epoch_s(), offset) {
            Ok(built) => built,
            Err(e) => {
                let rec = s.clock_init.finished(
                    reason,
                    CLOCK_FAILED,
                    &e.to_string(),
                    Some(offset),
                    now_epoch_s(),
                    "bluetooth",
                );
                let _ = ev_tx.send(BleEvent::ClockInit(rec));
                return Ok(());
            }
        }
    };

    let (status, detail) = match link
        .set_raw(
            &frame,
            x783_protocol::SET_TIME,
            format!("SET 06 clock ({reason})"),
            ack_timeout,
        )
        .await
    {
        Ok(ack) => match set_ack_status(&ack, x783_protocol::SET_TIME) {
            Ok(code) => interpret_ack_code(code),
            Err(_) => (CLOCK_UNKNOWN, "malformed clock acknowledgement".into()),
        },
        Err(BleError::Timeout(_)) => (
            CLOCK_UNKNOWN,
            "clock acknowledgement timed out (not resent)".into(),
        ),
        Err(e) => {
            let msg = describe_link_error(&e);
            let rec = shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clock_init
                .finished(
                    reason,
                    CLOCK_UNKNOWN,
                    &msg,
                    Some(used_offset),
                    now_epoch_s(),
                    "bluetooth",
                );
            let _ = ev_tx.send(BleEvent::ClockInit(rec));
            return Err(msg);
        }
    };

    if status == CLOCK_OK
        && let Ok(after) = link.query(QUERY_STATE, query_timeout).await
    {
        let unexpected = unexpected_state_changes(&before_data, &after.data);
        if !unexpected.is_empty() {
            let _ = ev_tx.send(BleEvent::Diagnostic(format!(
                "SET 06 clock init: unexpected AA 01 byte changes at {unexpected:?}"
            )));
        }
    }

    let rec = shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clock_init
        .finished(
            reason,
            status,
            &detail,
            Some(used_offset),
            now_epoch_s(),
            "bluetooth",
        );
    let _ = ev_tx.send(BleEvent::ClockInit(rec));
    Ok(())
}

async fn teardown_connection(
    link: Option<Arc<ChargerLink>>,
    conn: Arc<dyn BleConnection>,
    timing: &Arc<BleTiming>,
    shared: &Arc<Mutex<SharedState>>,
    ev_tx: &mpsc::UnboundedSender<BleEvent>,
    reset_done: &Arc<Notify>,
) {
    // Wait if a debug factory reset is actively waiting for ACK (`monitor.py:1522`).
    while shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .reset_active
    {
        reset_done.notified().await;
    }

    // Abandon queued unsent mode / brightness / display writes cleanly.
    let abandoned = {
        let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
        s.link_connected_now = false;
        s.link_address = None;
        s.state_ok = false;
        s.hold_until = None;
        s.clock_init.cancel();
        let mut list = Vec::new();
        if s.mode_req.take().is_some() {
            list.push(("mode", "connection ended before the mode change was sent"));
        }
        if s.brightness_req.take().is_some() {
            list.push(("brightness", "connection ended before the brightness change was sent"));
        }
        if let Some(req) = s.display_req.take() {
            list.push((
                display_req_kind(&req),
                "connection ended before the display setting was sent",
            ));
        }
        list
    };
    for (kind, msg) in abandoned {
        let _ = ev_tx.send(BleEvent::WriteOutcome {
            kind: kind.into(),
            stage: BleWriteStage::Failed,
            detail: msg.into(),
        });
    }

    // Step 1: Unsubscribe CCCD = None (bounded, errors swallowed so disconnect always runs).
    if let Some(l) = link {
        let _ = tokio::time::timeout(Duration::from_secs_f64(timing.unsubscribe_timeout_s), l.stop())
            .await;
    }

    // Step 2: Deterministic disconnect & COM release (with orphan tracking on failure/timeout).
    let disc_res = tokio::time::timeout(
        Duration::from_secs_f64(timing.disconnect_timeout_s),
        conn.disconnect_and_release(),
    )
    .await;

    let closed_ok = match disc_res {
        Ok(Ok(())) => true,
        Ok(Err(_)) => !conn.is_connected(),
        Err(_) => false,
    };

    let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
    s.link_closed = Some(closed_ok);
    if !closed_ok {
        s.orphans.push(conn);
    }
}
