//! Native async UGREEN Cloud monitoring & control engine (`desktop/x783_dashboard/cloud_monitor.py`).
//!
//! Implements [`x783_core::transport::TransportBackend`] on top of `tokio` + [`GatewayClient`]
//! with instant `<1 s` `CancellationToken` shutdown, Stay Dark zero-query quiet mode,
//! status-3 offline resilience, bounded automatic gateway recovery (3 attempts, max 2 cycles / 6 h),
//! single-slot write arbitration with ack + read-back verification, and A02/A03/A04 race safety.

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;
use x783_core::clock_init::{
    ClockAttemptRecord, ClockHold, ClockInit, FAILED as CLOCK_FAILED, OK as CLOCK_OK,
    REASON_CONNECTED, REASON_MANUAL, REASON_ONLINE, RecentClockWrites, UNKNOWN as CLOCK_UNKNOWN,
    build_write_frame, interpret_ack_code,
};
use x783_core::config::norm_address;
use x783_core::connectivity::{
    CloudHealth, CloudProblem, P_GATEWAY, P_NETWORK, P_NOT_LINKED, P_OFFLINE, P_RATE, P_RECOVERING,
    P_SERVICE,
};
use x783_core::dpapi::CloudSessionStore;
use x783_core::timezone::system_utc_offset_minutes;
use x783_core::transport::{
    CLOUD_CAPABILITIES, ConnState, DisplayWriteRequest, QuietMode, QuietStatus, StopReport,
    TransportBackend, TransportCapabilities,
};
use x783_protocol::{
    PortSnapshot, SCREENSAVER_END, SCREENSAVER_START, ScreensaverConfig, StateSnapshot,
    build_brightness_frame, build_screensaver_frame, build_set_mode_frame, build_sleep_time_frame,
    check_screensaver_change, diff_state_readback, format_readback_mismatch, parse_port_frame,
    parse_screensaver, parse_state_frame,
};

use crate::account::{AccountApi, AccountIdentity, account_tag, now_epoch_s};
use crate::account_session::AccountSessionManager;
use crate::devices::{AccountChargerEntry, MatchKind, account_chargers, match_charger};
use crate::diag::CloudDiagnostics;
use crate::error::CloudError;
use crate::gateway::{QueryReply, 
    GATEWAY_NOT_LINKED, GatewayClient, GatewaySessionState, SessionOrder, session_order,
};
use crate::http::{HttpTransport, RequestStats, TimedTransport};

pub const MIN_POLL_S: f64 = 10.0;
pub const STATE_EVERY_S: f64 = 60.0;
pub const STATUS_EVERY_S: f64 = 60.0;
pub const OFFLINE_RECHECK_S: f64 = 60.0;
pub const RATE_LIMIT_PAUSE_S: f64 = 120.0;
pub const QUICK_RETRY_S: f64 = 3.0;
pub const NETWORK_BACKOFF_S: &[f64] = &[10.0, 20.0, 30.0, 60.0, 120.0];
pub const MISSES_BEFORE_CHECK: u32 = 3;
pub const SAMPLE_MIN_INTERVAL_S: f64 = 300.0;
pub const SAMPLE_BURST_S: f64 = 45.0;
pub const NIGHT_PENDING_S: f64 = 120.0;
pub const QUIET_REPORT_S: f64 = 3600.0;
pub const RECOVERY_LIMIT: usize = 2;
pub const RECOVERY_WINDOW_S: f64 = 6.0 * 3600.0;
pub const RECOVERY_BACKOFF_S: &[f64] = &[0.0, 30.0, 120.0];
pub const PORT_ACTIVE_W: f64 = 1.0;
pub const PORT_STOPPED_W: f64 = 0.5;

pub const CLOUD_WRITES_VALIDATED: &[&str] = &[
    "brightness",
    "timer",
    "appearance",
    "clock",
    "screensaver",
    "time-init",
];

pub const CLOUD_MODES_VALIDATED: &[(u8, Option<u8>)] = &[
    (0x00, None),
    (0x01, None),
    (0x03, Some(0x01)),
    (0x03, Some(0x05)),
];

pub fn is_validated_cloud_mode(code: u8, priority_mask: Option<u8>) -> bool {
    CLOUD_MODES_VALIDATED.contains(&(code, priority_mask))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOutcomeStage {
    Applying,
    Confirmed,
    Failed,
    Unknown,
    Busy,
}

impl WriteOutcomeStage {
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

#[derive(Debug, Clone)]
pub struct CloudTiming {
    pub min_poll_s: f64,
    pub state_every_s: f64,
    pub status_every_s: f64,
    pub offline_recheck_s: f64,
    pub quick_retry_s: f64,
    pub rate_limit_pause_s: f64,
    pub sample_min_interval_s: f64,
    pub sample_burst_s: f64,
    pub night_pending_s: f64,
    pub recovery_backoff_s: Vec<f64>,
    pub network_backoff_s: Vec<f64>,
    pub write_settle_s: f64,
}

impl Default for CloudTiming {
    fn default() -> Self {
        Self {
            min_poll_s: MIN_POLL_S,
            state_every_s: STATE_EVERY_S,
            status_every_s: STATUS_EVERY_S,
            offline_recheck_s: OFFLINE_RECHECK_S,
            quick_retry_s: QUICK_RETRY_S,
            rate_limit_pause_s: RATE_LIMIT_PAUSE_S,
            sample_min_interval_s: SAMPLE_MIN_INTERVAL_S,
            sample_burst_s: SAMPLE_BURST_S,
            night_pending_s: NIGHT_PENDING_S,
            recovery_backoff_s: RECOVERY_BACKOFF_S.to_vec(),
            network_backoff_s: NETWORK_BACKOFF_S.to_vec(),
            write_settle_s: 2.0,
        }
    }
}

/// Stored outer payload in `cloud-session.bin` (matching Python `securestore` schema).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StoredCloudSession {
    pub region: String,
    pub account: String,
    pub address: String,
    pub iot_id: String,
    pub name: String,
    pub device_code: String,
    pub chargers: Vec<AccountChargerEntry>,
    pub gateway: GatewaySessionState,
}

impl StoredCloudSession {
    pub fn to_json_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("region".into(), Value::String(self.region.clone()));
        m.insert("account".into(), Value::String(self.account.clone()));
        m.insert("address".into(), Value::String(self.address.clone()));
        m.insert("iot_id".into(), Value::String(self.iot_id.clone()));
        m.insert("name".into(), Value::String(self.name.clone()));
        m.insert("device_code".into(), Value::String(self.device_code.clone()));
        let chargers: Vec<Value> = self
            .chargers
            .iter()
            .map(|c| {
                serde_json::json!({
                    "address": c.address,
                    "iot_id": c.iot_id,
                    "name": c.name,
                    "device_code": c.device_code,
                })
            })
            .collect();
        m.insert("chargers".into(), Value::Array(chargers));
        m.insert("gateway".into(), Value::Object(self.gateway.to_json_map()));
        m
    }

    pub fn from_json_map(m: &Map<String, Value>) -> Option<Self> {
        let gw_obj = m.get("gateway")?.as_object()?;
        let gateway = GatewaySessionState::from_json_map(gw_obj)?;
        let chargers = m
            .get("chargers")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| {
                        let o = item.as_object()?;
                        Some(AccountChargerEntry {
                            address: norm_address(o.get("address")?.as_str()?),
                            iot_id: o.get("iot_id")?.as_str()?.to_string(),
                            name: o
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("UGREEN X783")
                                .to_string(),
                            device_code: o
                                .get("device_code")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            online: None,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Some(Self {
            region: m
                .get("region")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            account: m
                .get("account")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            address: norm_address(m.get("address").and_then(Value::as_str).unwrap_or("")),
            iot_id: m
                .get("iot_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            name: m
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("UGREEN X783")
                .to_string(),
            device_code: m
                .get("device_code")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            chargers,
            gateway,
        })
    }

    pub fn iot_id_for(&self, address: &str) -> Option<String> {
        let target = norm_address(address);
        if target.is_empty() {
            return (!self.iot_id.is_empty()).then(|| self.iot_id.clone());
        }
        if self.address == target && !self.iot_id.is_empty() {
            return Some(self.iot_id.clone());
        }
        self.chargers
            .iter()
            .find(|c| norm_address(&c.address) == target && !c.iot_id.is_empty())
            .map(|c| c.iot_id.clone())
    }
}

/// Events emitted by [`CloudEngine`] to the application UI / coordinators.
#[derive(Debug, Clone)]
pub enum CloudEvent {
    StateChanged {
        state: ConnState,
        detail: String,
    },
    DeviceState(StateSnapshot),
    PortSnapshot {
        snapshot: PortSnapshot,
        reply_time_s: f64,
    },
    WriteOutcome {
        kind: String,
        stage: WriteOutcomeStage,
        detail: String,
    },
    ClockInit(ClockAttemptRecord),
    Diagnostic(String),
    FrameLog(String),
    SessionChanged {
        has_session: bool,
        account_tag: String,
    },
}

#[derive(Debug, Clone)]
enum PendingWrite {
    Mode {
        code: u8,
        priority_mask: Option<u8>,
        target_addr: String,
    },
    Brightness {
        level: u8,
        target_addr: String,
    },
    Display {
        req: DisplayWriteRequest,
        target_addr: String,
    },
}

impl PendingWrite {
    fn kind(&self) -> &'static str {
        match self {
            Self::Mode { .. } => "mode",
            Self::Brightness { .. } => "brightness",
            Self::Display { req, .. } => match req {
                DisplayWriteRequest::Timer(_) => "timer",
                DisplayWriteRequest::Clock(_) => "clock",
                DisplayWriteRequest::Appearance { .. } => "appearance",
                DisplayWriteRequest::Time => "time-init",
            },
        }
    }

    fn target_addr(&self) -> &str {
        match self {
            Self::Mode { target_addr, .. }
            | Self::Brightness { target_addr, .. }
            | Self::Display { target_addr, .. } => target_addr,
        }
    }
}

struct SharedState {
    conn_state: ConnState,
    signin_required: bool,
    auth_why: String,
    auth_state: String,
    problem: Option<CloudProblem>,
    charger_status: Option<i64>,
    last_reply: Option<f64>,
    last_answer: Option<f64>,
    target_address: String,
    poll_interval_s: f64,
    auto_reconnect: bool,
    quiet_mode: Option<QuietMode>,
    quiet_interval_s: f64,
    quiet_burst: bool,
    quiet_next_burst_in: Option<f64>,
    night_hint: bool,
    paused_for_upload: bool,
    management_active: bool,
    reset_inflight: bool,
    closing: bool,
    auth_generation: u64,
    session: Option<StoredCloudSession>,
    /// The file does not hold the present session.
    session_unsaved: bool,
    gateway: Option<Arc<GatewayClient>>,
    pending_write: Option<PendingWrite>,
    in_flight_write: Option<String>,
    state_read_requested: bool,
    manual_clock_requested: bool,
    clock_sync_busy: bool,
    last_ports: Option<PortSnapshot>,
    recoveries: VecDeque<f64>,
    recovery_category: String,
    cloud_mode_control_enabled: bool,
}

impl SharedState {
    fn health(&self) -> CloudHealth {
        CloudHealth {
            signin_required: self.signin_required,
            auth_why: self.auth_why.clone(),
            auth_state: self.auth_state.clone(),
            last_reply: self.last_reply,
            last_answer: self.last_answer,
            quiet: self.quiet_mode == Some(QuietMode::Dark),
            problem: self.problem.clone(),
        }
    }
}

/// Native async UGREEN Cloud Engine implementing [`TransportBackend`].
pub struct CloudEngine {
    rt: tokio::runtime::Handle,
    folder: PathBuf,
    raw_transport: Arc<dyn HttpTransport>,
    timed_transport: Arc<TimedTransport>,
    stats: RequestStats,
    accounts: Option<Arc<AccountSessionManager>>,
    recent_clock: RecentClockWrites,
    timing: CloudTiming,
    shared: Arc<Mutex<SharedState>>,
    wake_notify: Arc<Notify>,
    events_tx: mpsc::UnboundedSender<CloudEvent>,
    worker_cancel: Mutex<Option<CancellationToken>>,
    worker_handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl CloudEngine {
    pub fn new(
        rt: tokio::runtime::Handle,
        folder: impl Into<PathBuf>,
        transport: Arc<dyn HttpTransport>,
        accounts: Option<Arc<AccountSessionManager>>,
        target_address: impl Into<String>,
        timing: CloudTiming,
    ) -> (Self, mpsc::UnboundedReceiver<CloudEvent>) {
        let folder = folder.into();
        let stats = RequestStats::new();
        let timed_transport = Arc::new(TimedTransport::new(transport.clone(), stats.clone()));
        let (events_tx, events_rx) = mpsc::unbounded_channel();

        let loaded = CloudSessionStore::load(&folder)
            .and_then(|m| StoredCloudSession::from_json_map(&m));
        let (signin_required, auth_state, gateway) = match &loaded {
            Some(sess) => {
                let gw = GatewayClient::from_state(timed_transport.clone(), sess.gateway.clone())
                    .ok()
                    .map(|g| g.with_settle(timing.write_settle_s));
                (gw.is_none(), "stored".to_string(), gw)
            }
            None => (true, "none".to_string(), None),
        };

        let shared = Arc::new(Mutex::new(SharedState {
            conn_state: ConnState::Disconnected,
            signin_required,
            auth_why: String::new(),
            auth_state,
            problem: None,
            charger_status: None,
            last_reply: None,
            last_answer: None,
            target_address: norm_address(&target_address.into()),
            poll_interval_s: timing.min_poll_s,
            auto_reconnect: true,
            quiet_mode: None,
            quiet_interval_s: SAMPLE_MIN_INTERVAL_S,
            quiet_burst: false,
            quiet_next_burst_in: None,
            night_hint: false,
            paused_for_upload: false,
            management_active: false,
            reset_inflight: false,
            closing: false,
            auth_generation: 1,
            session: loaded,
            session_unsaved: false,
            gateway,
            pending_write: None,
            in_flight_write: None,
            state_read_requested: false,
            manual_clock_requested: false,
            clock_sync_busy: false,
            last_ports: None,
            recoveries: VecDeque::new(),
            recovery_category: String::new(),
            cloud_mode_control_enabled: false,
        }));

        let engine = Self {
            rt,
            folder,
            raw_transport: transport,
            timed_transport,
            stats,
            accounts,
            recent_clock: RecentClockWrites::new(),
            timing,
            shared,
            wake_notify: Arc::new(Notify::new()),
            events_tx,
            worker_cancel: Mutex::new(None),
            worker_handle: Mutex::new(None),
        };
        engine.attach_current_gateway();
        (engine, events_rx)
    }

    pub fn stats(&self) -> RequestStats {
        self.stats.clone()
    }

    pub fn gateway_transport(&self) -> Arc<dyn HttpTransport> {
        self.timed_transport.clone()
    }

    pub fn is_gateway_healthy_for(&self, address: &str) -> bool {
        let g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if g.signin_required || g.gateway.is_none() {
            return false;
        }
        if g.problem.as_ref().map(|p| p.kind.as_str()) == Some(P_GATEWAY) {
            return false;
        }
        let target = norm_address(address);
        match &g.session {
            Some(sess) => {
                if target.is_empty() {
                    !sess.iot_id.is_empty()
                } else {
                    sess.iot_id_for(&target).is_some()
                }
            }
            None => false,
        }
    }

    pub fn set_target_address(&self, address: &str) {
        let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        g.target_address = norm_address(address);
    }

    pub fn set_cloud_mode_control_enabled(&self, enabled: bool) {
        let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        g.cloud_mode_control_enabled = enabled;
    }

    pub fn set_paused_for_upload(&self, paused: bool) {
        let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        g.paused_for_upload = paused;
        self.wake_notify.notify_one();
    }

    pub fn set_management_active(&self, active: bool) {
        let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        g.management_active = active;
        self.wake_notify.notify_one();
    }

    pub fn stored_session(&self) -> Option<StoredCloudSession> {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .session
            .clone()
    }

    /// Borrow the exact owned [`GatewayClient`] instance (for wallpaper upload) without cloning credentials.
    pub fn lend_gateway(&self) -> Option<Arc<GatewayClient>> {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .gateway
            .clone()
    }

    /// Install a freshly signed-in gateway session from an authenticated [`AccountApi`] + matched charger.
    pub async fn bind_from_account(
        &self,
        api: &AccountApi,
        ble_address: &str,
    ) -> Result<StoredCloudSession, CloudError> {
        let devices = api.devices().await?;
        let matched = match_charger(&devices, ble_address)?;
        if matched.match_kind != MatchKind::Exact {
            return Err(CloudError::Identity(
                "cloud monitoring requires an exact charger MAC match".into(),
            ));
        }
        let gw = GatewayClient::sign_in(api, self.timed_transport.clone())
            .await?
            .with_settle(self.timing.write_settle_s);
        let uid = api.session().map(|s| s.user_id).unwrap_or_default();
        let tag = account_tag(api.region(), &uid);
        let stored = StoredCloudSession {
            region: api.region().to_string(),
            account: tag.clone(),
            address: norm_address(ble_address),
            iot_id: matched.iot_id.clone(),
            name: matched.name.clone(),
            device_code: matched.device_code.clone(),
            chargers: account_chargers(&devices),
            gateway: gw.export_session(),
        };
        self.install_session(stored.clone(), gw)?;
        Ok(stored)
    }

    /// Install a stored session & gateway client atomically, advancing `auth_generation` and persisting via DPAPI.
    pub fn install_session(
        &self,
        stored: StoredCloudSession,
        gw: Arc<GatewayClient>,
    ) -> Result<(), CloudError> {
        let old_gw = {
            let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if g.reset_inflight {
                return Err(CloudError::Busy("factory reset in flight".into()));
            }
            g.auth_generation += 1;
            g.session = Some(stored.clone());
            g.signin_required = false;
            g.auth_why.clear();
            g.auth_state = "stored".into();
            g.problem = None;
            g.gateway.replace(gw)
        };
        if let Some(old) = old_gw {
            old.sign_out_local();
        }
        self.note_saved(matches!(CloudSessionStore::save(&self.folder, &stored.to_json_map()), Ok(true)));
        self.attach_current_gateway();
        let _ = self.events_tx.send(CloudEvent::SessionChanged {
            has_session: true,
            account_tag: stored.account,
        });
        self.wake_notify.notify_one();
        Ok(())
    }

    /// Adopt an externally renewed gateway only if strictly newer per [`session_order`].
    pub fn adopt_gateway(&self, offered: Arc<GatewayClient>) -> SessionOrder {
        let offered_state = offered.export_session();
        let (order, old_gw, persist_map) = {
            let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if g.reset_inflight {
                return SessionOrder::Stale;
            }
            if let Some(ref cur_gw) = g.gateway {
                if Arc::ptr_eq(cur_gw, &offered) {
                    return SessionOrder::Same;
                }
                let ord = session_order(&cur_gw.export_session(), &offered_state);
                if ord != SessionOrder::Newer {
                    return ord;
                }
            }
            g.auth_generation += 1;
            let old = g.gateway.replace(offered.clone());
            let map = g.session.as_mut().map(|s| {
                s.gateway = offered_state.clone();
                s.to_json_map()
            });
            (SessionOrder::Newer, old, map)
        };

        if order == SessionOrder::Newer {
            if let Some(old) = old_gw {
                old.sign_out_local();
            }
            if let Some(map) = persist_map {
                self.note_saved(matches!(CloudSessionStore::save(&self.folder, &map), Ok(true)));
            }
            self.attach_current_gateway();
        } else {
            offered.sign_out_local();
        }
        order
    }

    /// Merge newly discovered account chargers into the current session under lock (Audit A03).
    pub fn merge_account_chargers(&self, chargers: Vec<AccountChargerEntry>) {
        let map = {
            let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let Some(ref mut sess) = g.session else {
                return;
            };
            sess.chargers = chargers.into_iter().filter(AccountChargerEntry::is_finished).collect();
            sess.to_json_map()
        };
        self.note_saved(matches!(CloudSessionStore::save(&self.folder, &map), Ok(true)));
    }

    fn note_saved(&self, saved: bool) {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).session_unsaved = !saved;
    }

    /// The Cloud session works, but the next start will not find it.
    pub fn session_unsaved(&self) -> bool {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).session_unsaved
    }

    /// Try again to save it. Under the lock, so that a renewal at the same moment is written after this one.
    pub fn retry_saving_session(&self) {
        let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if g.session_unsaved {
            let map = g.session.as_ref().map(StoredCloudSession::to_json_map);
            g.session_unsaved = map.is_some_and(|m| !matches!(CloudSessionStore::save(&self.folder, &m), Ok(true)));
        }
    }

    /// Sign out of the Cloud monitoring gateway and delete `cloud-session.bin`.
    pub fn sign_out_gateway(&self) {
        let old = {
            let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            g.auth_generation += 1;
            g.session = None;
            g.signin_required = true;
            g.auth_why = "signed out".into();
            g.auth_state = "none".into();
            g.problem = None;
            g.gateway.take()
        };
        if let Some(gw) = old {
            gw.sign_out_local();
        }
        CloudSessionStore::delete(&self.folder);
        let _ = self.events_tx.send(CloudEvent::SessionChanged {
            has_session: false,
            account_tag: String::new(),
        });
        self.wake_notify.notify_one();
    }

    pub fn wake(&self) {
        self.wake_notify.notify_one();
    }

    /// Queries and writes sent to the charger in this session, and when the last one went out.
    pub fn charger_frames(&self) -> (u64, Option<f64>) {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .gateway
            .as_ref()
            .map_or((0, None), |g| g.charger_frames())
    }

    pub fn recovery_category(&self) -> String {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .recovery_category
            .clone()
    }

    fn attach_current_gateway(&self) {
        let (gw_opt, gen_id) = {
            let g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            (g.gateway.clone(), g.auth_generation)
        };
        if let Some(gw) = gw_opt {
            let shared = self.shared.clone();
            let folder = self.folder.clone();
            let gw_weak = Arc::downgrade(&gw);
            gw.set_on_session_changed(Some(Arc::new(move |new_gw_state| {
                let Some(live_gw) = gw_weak.upgrade() else {
                    return Ok(());
                };
                let map_opt = {
                    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                    if g.auth_generation != gen_id {
                        return Ok(());
                    }
                    let same_ptr = g
                        .gateway
                        .as_ref()
                        .is_some_and(|cur| Arc::ptr_eq(cur, &live_gw));
                    if !same_ptr {
                        return Ok(());
                    }
                    let Some(ref mut sess) = g.session else {
                        return Ok(());
                    };
                    if !sess.gateway.lineage.is_empty()
                        && sess.gateway.lineage == new_gw_state.lineage
                        && new_gw_state.generation < sess.gateway.generation
                    {
                        return Ok(());
                    }
                    sess.gateway = new_gw_state;
                    Some(sess.to_json_map())
                };
                if let Some(map) = map_opt {
                    CloudSessionStore::save(&folder, &map).map_err(|e| e.to_string())?;
                }
                Ok(())
            })));
        }
    }

    fn queue_write(&self, write: PendingWrite) {
        let kind = write.kind().to_string();
        let refusal = {
            let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if g.conn_state != ConnState::Connected {
                Some((WriteOutcomeStage::Failed, "not sent: the charger is not connected"))
            } else if g.pending_write.is_some()
                || g.paused_for_upload
                || g.management_active
                || g.in_flight_write.as_deref() == Some("mode")
                || (kind == "mode" && g.in_flight_write.is_some())
            {
                Some((WriteOutcomeStage::Busy, "another configuration change is already in progress"))
            } else if kind == "mode" && !g.cloud_mode_control_enabled {
                Some((WriteOutcomeStage::Busy, "Cloud charging-mode control is disabled in Settings"))
            } else {
                g.pending_write = Some(write);
                None
            }
        };
        if let Some((stage, reason)) = refusal {
            let _ = self.events_tx.send(CloudEvent::WriteOutcome {
                kind,
                stage,
                detail: reason.into(),
            });
        } else {
            self.wake_notify.notify_one();
        }
    }

    fn spawn_worker_if_idle(&self) {
        let mut handle_guard = self.worker_handle.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref h) = *handle_guard
            && !h.is_finished()
        {
            return;
        }
        self.raw_transport.reset();
        let cancel = CancellationToken::new();
        *self.worker_cancel.lock().unwrap_or_else(|e| e.into_inner()) = Some(cancel.clone());

        let ctx = WorkerCtx {
            folder: self.folder.clone(),
            timed_transport: self.timed_transport.clone(),
            stats: self.stats.clone(),
            accounts: self.accounts.clone(),
            recent_clock: self.recent_clock.clone(),
            timing: self.timing.clone(),
            shared: self.shared.clone(),
            wake: self.wake_notify.clone(),
            events: self.events_tx.clone(),
            cancel,
        };
        let handle = self.rt.spawn(run_cloud_loop(ctx));
        *handle_guard = Some(handle);
    }

    /// Async-safe worker stop usable from inside a `current_thread` Tokio runtime as well as multi-thread.
    pub async fn stop_worker_async(&self, timeout_s: f64) -> bool {
        if let Some(tok) = self
            .worker_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            tok.cancel();
        }
        self.raw_transport.abort();
        self.wake_notify.notify_waiters();

        let handle_opt = self
            .worker_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let Some(handle) = handle_opt else {
            return true;
        };

        let deadline = Instant::now() + Duration::from_secs_f64(timeout_s.max(0.05));
        while !handle.is_finished() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        if handle.is_finished() {
            true
        } else {
            *self.worker_handle.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
            false
        }
    }

    fn stop_worker(&self, timeout_s: f64) -> bool {
        if let Some(tok) = self
            .worker_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            tok.cancel();
        }
        self.raw_transport.abort();
        self.wake_notify.notify_waiters();

        let handle_opt = self
            .worker_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let Some(handle) = handle_opt else {
            return true;
        };

        let deadline = Instant::now() + Duration::from_secs_f64(timeout_s.max(0.05));
        while !handle.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        if handle.is_finished() {
            true
        } else {
            // Audit A04: retain unfinished handle so connect() cannot launch a duplicate worker.
            *self.worker_handle.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
            false
        }
    }
}

impl TransportBackend for CloudEngine {
    fn capabilities(&self) -> TransportCapabilities {
        CLOUD_CAPABILITIES
    }

    fn state(&self) -> ConnState {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .conn_state
    }

    fn start(&mut self) {}

    fn connect(&mut self) {
        {
            let g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if g.closing {
                return;
            }
        }
        self.spawn_worker_if_idle();
    }

    fn disconnect(&mut self, timeout_s: Option<f64>) -> bool {
        self.stop_worker(timeout_s.unwrap_or(15.0))
    }

    fn shutdown(&mut self, timeout_s: f64, _verify_release: bool) -> bool {
        {
            let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if g.reset_inflight {
                return false;
            }
            g.closing = true;
        }
        let ok = self.stop_worker(timeout_s);
        if let Some(line) = self.stats.maybe_report_line(true) {
            let _ = self.events_tx.send(CloudEvent::Diagnostic(line));
        }
        ok
    }

    fn stop_report(&self) -> StopReport {
        StopReport::default()
    }

    fn set_poll_interval(&mut self, seconds: f64) {
        let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        g.poll_interval_s = seconds.max(self.timing.min_poll_s);
    }

    fn set_auto_reconnect(&mut self, enabled: bool) {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .auto_reconnect = enabled;
    }

    fn set_quiet(&mut self, mode: Option<QuietMode>, interval_s: f64) {
        let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let clamped = interval_s.max(self.timing.sample_min_interval_s);
        if g.quiet_mode == mode
            && (mode != Some(QuietMode::Sample) || (g.quiet_interval_s - clamped).abs() < 1e-6)
        {
            return;
        }
        g.quiet_mode = mode;
        g.quiet_interval_s = clamped;
        g.quiet_burst = false;
        g.quiet_next_burst_in = (mode == Some(QuietMode::Sample)).then_some(clamped);
        drop(g);
        self.wake_notify.notify_one();
    }

    fn quiet_status(&self) -> QuietStatus {
        let g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        QuietStatus {
            mode: g.quiet_mode,
            interval_s: g.quiet_interval_s,
            burst: g.quiet_burst,
            next_burst_in: g.quiet_next_burst_in,
        }
    }

    fn expect_quiet(&mut self, enabled: bool) {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .night_hint = enabled;
    }

    fn request_state_read(&mut self) {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .state_read_requested = true;
        self.wake_notify.notify_one();
    }

    fn request_mode_change(&mut self, code: u8, priority_mask: Option<u8>) {
        if !is_validated_cloud_mode(code, priority_mask) {
            let _ = self.events_tx.send(CloudEvent::WriteOutcome {
                kind: "mode".into(),
                stage: WriteOutcomeStage::Failed,
                detail: "this charging mode is not validated for Cloud writes".into(),
            });
            return;
        }
        let target_addr = self
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .target_address
            .clone();
        self.queue_write(PendingWrite::Mode {
            code,
            priority_mask,
            target_addr,
        });
    }

    fn request_brightness(&mut self, level: u8) {
        let target_addr = self
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .target_address
            .clone();
        self.queue_write(PendingWrite::Brightness { level, target_addr });
    }

    fn request_display(&mut self, req: DisplayWriteRequest) {
        let target_addr = self
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .target_address
            .clone();
        self.queue_write(PendingWrite::Display { req, target_addr });
    }

    fn request_clock_sync(&mut self) -> Result<(), String> {
        let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if g.conn_state != ConnState::Connected {
            return Err("charger is not connected over UGREEN Cloud".into());
        }
        if g.clock_sync_busy {
            return Err("clock sync is already in progress".into());
        }
        g.manual_clock_requested = true;
        drop(g);
        self.wake_notify.notify_one();
        Ok(())
    }

    fn clock_sync_busy(&self) -> bool {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clock_sync_busy
    }

    fn reset_inflight(&self) -> bool {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset_inflight
    }

    fn writes_allowed(&self, kind: &str) -> bool {
        if kind == "mode" {
            return self
                .shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cloud_mode_control_enabled;
        }
        CLOUD_WRITES_VALIDATED.contains(&kind)
    }

    fn mode_allowed(&self, code: u8, priority_mask: Option<u8>) -> bool {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cloud_mode_control_enabled
            && is_validated_cloud_mode(code, priority_mask)
    }

    fn has_session(&self) -> bool {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .gateway
            .is_some()
    }

    fn health(&self) -> Option<CloudHealth> {
        Some(
            self.shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .health(),
        )
    }

    fn stored_account_tag(&self) -> String {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .session
            .as_ref()
            .map(|s| s.account.clone())
            .unwrap_or_default()
    }
}

// ----------------------------------------------------------------------------- Async Worker Loop
struct WorkerCtx {
    folder: PathBuf,
    timed_transport: Arc<TimedTransport>,
    stats: RequestStats,
    accounts: Option<Arc<AccountSessionManager>>,
    recent_clock: RecentClockWrites,
    timing: CloudTiming,
    shared: Arc<Mutex<SharedState>>,
    wake: Arc<Notify>,
    events: mpsc::UnboundedSender<CloudEvent>,
    cancel: CancellationToken,
}

impl WorkerCtx {
    fn emit_state(&self, state: ConnState, detail: impl Into<String>) {
        let detail = detail.into();
        let clock_dropped = {
            let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            g.conn_state = state;
            state != ConnState::Connected && std::mem::take(&mut g.manual_clock_requested)
        };
        if clock_dropped {
            let _ = self.events.send(CloudEvent::ClockInit(ClockAttemptRecord {
                reason: REASON_MANUAL.into(),
                status: CLOCK_FAILED.into(),
                detail: "not sent: the connection was interrupted".into(),
                at: now_epoch_s(),
                offset: None,
                sent: String::new(),
                transport: "cloud".into(),
            }));
        }
        // Nothing waits for the next connection: by then it may no longer be wanted
        if state != ConnState::Connected {
            self.fail_pending_write(WriteOutcomeStage::Failed, "not sent: the connection was interrupted");
        }
        let _ = self.events.send(CloudEvent::StateChanged { state, detail });
    }

    fn emit_diag(&self, line: String) {
        let _ = self.events.send(CloudEvent::Diagnostic(line));
    }

    fn set_problem(&self, kind: Option<&str>) {
        let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let same = g.problem.as_ref().map(|p| p.kind.as_str()) == kind;
        if !same {
            g.problem = kind.map(|k| CloudProblem {
                kind: k.to_string(),
                since: Some(now_epoch_s()),
            });
        }
    }

    fn mark_accepted(&self, clear_problem: bool) {
        let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        g.signin_required = false;
        g.auth_why.clear();
        g.auth_state = "accepted".into();
        g.last_answer = Some(now_epoch_s());
        if clear_problem {
            g.problem = None;
        }
    }

    fn fail_pending_write(&self, stage: WriteOutcomeStage, detail: &str) {
        let pending = self
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending_write
            .take();
        if let Some(w) = pending {
            let _ = self.events.send(CloudEvent::WriteOutcome {
                kind: w.kind().into(),
                stage,
                detail: detail.into(),
            });
        }
    }

    async fn sleep_or_wake(&self, seconds: f64) -> bool {
        if seconds <= 0.0 {
            return !self.cancel.is_cancelled();
        }
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => false,
            _ = self.wake.notified() => !self.cancel.is_cancelled(),
            _ = tokio::time::sleep(Duration::from_secs_f64(seconds)) => !self.cancel.is_cancelled(),
        }
    }

    async fn try_recover_gateway(
        &self,
        failed_gw: &Arc<GatewayClient>,
        gen_before: u64,
        cause: &str,
    ) -> bool {
        let Some(ref accounts) = self.accounts else {
            return false;
        };
        let (region, tag, target_addr, expected_iot) = {
            let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if g.closing || g.management_active || self.cancel.is_cancelled() {
                return false;
            }
            let same_gw = g
                .gateway
                .as_ref()
                .is_some_and(|cur| Arc::ptr_eq(cur, failed_gw));
            if !same_gw || g.auth_generation != gen_before {
                return false;
            }
            let now = now_epoch_s();
            while let Some(&ts) = g.recoveries.front() {
                if now - ts > RECOVERY_WINDOW_S {
                    g.recoveries.pop_front();
                } else {
                    break;
                }
            }
            if g.recoveries.len() >= RECOVERY_LIMIT {
                g.recovery_category = "repeated_refusal".into();
                return false;
            }
            let Some(ref sess) = g.session else {
                return false;
            };
            if sess.account.is_empty() || sess.region.is_empty() || sess.iot_id.is_empty() {
                return false;
            }
            let addr = if g.target_address.is_empty() {
                sess.address.clone()
            } else {
                g.target_address.clone()
            };
            let iot = sess.iot_id_for(&addr).unwrap_or_else(|| sess.iot_id.clone());
            (sess.region.clone(), sess.account.clone(), addr, iot)
        };

        if !accounts.status().signed_in {
            self.shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .recovery_category = "account_required".into();
            return false;
        }

        for (attempt_idx, &delay) in self.timing.recovery_backoff_s.iter().enumerate() {
            if delay > 0.0 && !self.sleep_or_wake(delay).await {
                return false;
            }
            self.set_problem(Some(P_RECOVERING));
            self.emit_state(
                ConnState::Reconnecting,
                format!(
                    "renewing UGREEN Cloud session automatically ({cause}, attempt {})",
                    attempt_idx + 1
                ),
            );

            let managed = match accounts
                .ensure(
                    Some(&region),
                    Some(&tag),
                    AccountIdentity::App,
                    Some(self.timed_transport.clone()),
                )
                .await
            {
                Ok(m) => m,
                Err(CloudError::SignInRequired { .. } | CloudError::Auth(_)) => {
                    self.shared
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .recovery_category = "account_required".into();
                    return false;
                }
                Err(err) if err.is_cancelled_or_offline() => return false,
                Err(_) => continue,
            };

            let step_res: Result<(StoredCloudSession, Arc<GatewayClient>), CloudError> = async {
                let devices = managed.inner().devices().await?;
                let matched = match_charger(&devices, &target_addr)?;
                if matched.match_kind != MatchKind::Exact || matched.iot_id != expected_iot {
                    return Err(CloudError::Identity(
                        "automatic gateway recovery requires exact charger & iotId match".into(),
                    ));
                }
                let new_gw = GatewayClient::sign_in(managed.inner(), self.timed_transport.clone())
                    .await?
                    .with_settle(self.timing.write_settle_s);
                let stored = StoredCloudSession {
                    region: region.clone(),
                    account: tag.clone(),
                    address: norm_address(&target_addr),
                    iot_id: matched.iot_id,
                    name: matched.name,
                    device_code: matched.device_code,
                    chargers: account_chargers(&devices),
                    gateway: new_gw.export_session(),
                };
                Ok((stored, new_gw))
            }
            .await;

            managed.sign_out();

            match step_res {
                Ok((stored, new_gw)) => {
                    let installed = {
                        let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                        let still_same = g
                            .gateway
                            .as_ref()
                            .is_some_and(|cur| Arc::ptr_eq(cur, failed_gw))
                            && g.auth_generation == gen_before;
                        if !still_same {
                            false
                        } else {
                            g.auth_generation += 1;
                            g.session = Some(stored.clone());
                            g.gateway = Some(new_gw.clone());
                            g.signin_required = false;
                            g.auth_why.clear();
                            g.auth_state = "accepted".into();
                            g.problem = None;
                            g.recoveries.push_back(now_epoch_s());
                            g.recovery_category.clear();
                            true
                        }
                    };
                    if installed {
                        failed_gw.sign_out_local();
                        let saved = matches!(CloudSessionStore::save(&self.folder, &stored.to_json_map()), Ok(true));
                        self.shared.lock().unwrap_or_else(|e| e.into_inner()).session_unsaved = !saved;
                        self.fail_pending_write(
                            WriteOutcomeStage::Failed,
                            "not sent: the UGREEN Cloud session was renewed; try again",
                        );
                        self.emit_diag("cloud-diag: automatic gateway recovery succeeded".into());
                        return true;
                    } else {
                        new_gw.sign_out_local();
                        return false;
                    }
                }
                Err(CloudError::Identity(_)) => {
                    self.shared
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .recovery_category = "not_linked".into();
                    return false;
                }
                Err(CloudError::SignInRequired { .. } | CloudError::Auth(_)) => {
                    self.shared
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .recovery_category = "account_required".into();
                    return false;
                }
                Err(err) if err.is_cancelled_or_offline() => return false,
                Err(_) => continue,
            }
        }
        false
    }

    /// Guarded session end (Audit A02): never clobbers a concurrent replacement gateway.
    fn end_session(&self, failed_gw: &Arc<GatewayClient>, gen_before: u64, refused: bool) {
        let should_delete = {
            let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let still_same = g
                .gateway
                .as_ref()
                .is_some_and(|cur| Arc::ptr_eq(cur, failed_gw))
                && g.auth_generation == gen_before;
            if !still_same {
                return;
            }
            g.signin_required = true;
            if refused {
                g.auth_generation += 1;
                g.gateway = None;
                g.session = None;
                g.auth_state = "refused".into();
                g.auth_why = "UGREEN refused the Cloud gateway session".into();
                true
            } else {
                g.auth_state = "expired".into();
                g.auth_why = "UGREEN Cloud gateway session expired".into();
                false
            }
        };
        if should_delete {
            failed_gw.sign_out_local();
            CloudSessionStore::delete(&self.folder);
            let _ = self.events.send(CloudEvent::SessionChanged {
                has_session: false,
                account_tag: String::new(),
            });
        }
    }
}

async fn run_cloud_loop(ctx: WorkerCtx) {
    let mut diag = CloudDiagnostics::new();
    let clock_hold = ClockHold::for_local_dir(&ctx.folder);
    let init_addr = ctx
        .shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .target_address
        .clone();
    let mut clock_init = ClockInit::new(init_addr, ctx.recent_clock.clone(), clock_hold);

    let mut net_fail_count: usize = 0;
    let mut quick_retry_used = false;
    let mut misses: u32 = 0;
    let mut online = false;
    let mut was_offline = false;
    let mut last_status_check = Instant::now() - Duration::from_secs(3600);
    let mut last_state_check = Instant::now() - Duration::from_secs(3600);
    let mut last_quiet_report = Instant::now();
    let mut quiet_dark_status_checks: u64 = 0;
    let mut last_quiet_mode: Option<QuietMode> = None;
    let mut burst_started: Option<Instant> = None;
    let mut next_burst_at: Option<Instant> = None;
    let mut night_pending_since: Option<Instant> = None;
    let mut night_pending_state_read = false;

    ctx.emit_state(ConnState::Connecting, "connecting to UGREEN Cloud");

    loop {
        if ctx.cancel.is_cancelled() {
            break;
        }

        let (
            gw_opt,
            iot_id,
            gen_id,
            poll_s,
            paused_up,
            mgmt,
            quiet_mode,
            quiet_interval,
            night_hint,
            target_addr,
        ) = {
            let g = ctx.shared.lock().unwrap_or_else(|e| e.into_inner());
            let iot = g
                .session
                .as_ref()
                .and_then(|s| s.iot_id_for(&g.target_address))
                .unwrap_or_default();
            (
                g.gateway.clone(),
                iot,
                g.auth_generation,
                g.poll_interval_s,
                g.paused_for_upload,
                g.management_active,
                g.quiet_mode,
                g.quiet_interval_s,
                g.night_hint,
                g.target_address.clone(),
            )
        };
        clock_init.address = target_addr.clone();

        let Some(gw) = gw_opt else {
            ctx.emit_state(ConnState::Disconnected, "not signed in to UGREEN Cloud");
            break;
        };
        if iot_id.is_empty() {
            ctx.set_problem(Some(P_NOT_LINKED));
            ctx.emit_state(
                ConnState::Disconnected,
                "charger not linked to UGREEN Cloud session",
            );
            break;
        }

        if quiet_mode != last_quiet_mode {
            match quiet_mode {
                Some(QuietMode::Dark) => {
                    burst_started = None;
                    next_burst_at = None;
                    night_pending_since = None;
                    last_quiet_report = Instant::now();
                    quiet_dark_status_checks = 0;
                }
                Some(QuietMode::Sample) => {
                    burst_started = None;
                    next_burst_at = Some(Instant::now() + Duration::from_secs_f64(quiet_interval));
                    night_pending_since = None;
                }
                None => {
                    burst_started = None;
                    next_burst_at = None;
                    last_state_check = Instant::now() - Duration::from_secs(3600);
                }
            }
            last_quiet_mode = quiet_mode;
        }

        if paused_up || mgmt {
            if !ctx.sleep_or_wake(0.5).await {
                break;
            }
            continue;
        }

        if gw.is_expired_by_server() && !gw.export_session().renewable() {
            if ctx.try_recover_gateway(&gw, gen_id, "gateway_expired").await {
                continue;
            }
            ctx.end_session(&gw, gen_id, false);
            ctx.emit_state(ConnState::Disconnected, "UGREEN Cloud session expired");
            break;
        }

        // 1. Gateway status check (always runs every 60 s, even in Stay Dark, to maintain gateway auth!)
        let reported = ctx.shared.lock().unwrap_or_else(|e| e.into_inner()).conn_state == ConnState::Connected;
        let need_status = !online
            || !reported
            || last_status_check.elapsed().as_secs_f64() >= ctx.timing.status_every_s
            || misses >= MISSES_BEFORE_CHECK;

        if need_status {
            match gw.status(&iot_id).await {
                Ok(st) => {
                    last_status_check = Instant::now();
                    misses = 0;
                    net_fail_count = 0;
                    quick_retry_used = false;
                    if let Some(line) = diag.note_recovered(now_epoch_s()) {
                        ctx.emit_diag(line);
                    }
                    {
                        let mut g = ctx.shared.lock().unwrap_or_else(|e| e.into_inner());
                        g.charger_status = Some(st);
                    }
                    if quiet_mode == Some(QuietMode::Dark) {
                        quiet_dark_status_checks += 1;
                    }
                    if st != 1 {
                        ctx.mark_accepted(false);
                        online = false;
                        was_offline = true;
                        ctx.set_problem(Some(P_OFFLINE));
                        if let Some(line) = diag.note_offline(now_epoch_s(), st) {
                            ctx.emit_diag(line);
                        }
                        ctx.emit_state(
                            ConnState::Reconnecting,
                            format!(
                                "charger offline in the UGREEN cloud (status {st}); checking again in {} s",
                                ctx.timing.offline_recheck_s.round() as u64
                            ),
                        );
                        if !ctx.sleep_or_wake(ctx.timing.offline_recheck_s).await {
                            break;
                        }
                        continue;
                    } else {
                        ctx.mark_accepted(true);
                        online = true;
                        // Also after an error or a renewed session: the charger was online all the time, but
                        // the state said otherwise, and every change would be refused
                        if !reported {
                            last_state_check = Instant::now() - Duration::from_secs(3600);
                            if was_offline {
                                was_offline = false;
                                clock_init.reset(REASON_ONLINE);
                                if let Some(line) = diag.note_online(now_epoch_s()) {
                                    ctx.emit_diag(line);
                                }
                            } else if !clock_init.settled() {
                                clock_init.reset(REASON_CONNECTED);
                            }
                            if night_hint && quiet_mode.is_none() {
                                night_pending_since = Some(Instant::now());
                                night_pending_state_read = false;
                            }
                            ctx.emit_state(ConnState::Connected, "connected via UGREEN Cloud");
                        }
                    }
                }
                Err(err) => {
                    if !handle_loop_error(
                        &ctx,
                        &mut diag,
                        &gw,
                        gen_id,
                        err,
                        online,
                        &mut quick_retry_used,
                        &mut net_fail_count,
                    )
                    .await
                    {
                        break;
                    }
                    continue;
                }
            }
        }

        if ctx.cancel.is_cancelled() {
            break;
        }

        // What was asked for before this point is looked at now. A request from here on ends the next wait, also when it
        // comes while the engine is talking
        tokio::select! {
            biased;
            () = ctx.wake.notified() => {}
            () = std::future::ready(()) => {}
        }

        // 2. Explicit user write (runs even in Stay Dark; never retried)
        let pending_write = ctx
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending_write
            .take();
        if let Some(write) = pending_write {
            let kind = write.kind().to_string();
            diag.note_write(now_epoch_s(), &kind);
            {
                ctx.shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .in_flight_write = Some(kind.clone());
            }
            let res = apply_write(&ctx, &gw, &iot_id, &target_addr, write).await;
            {
                ctx.shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .in_flight_write = None;
            }
            if let Err(err) = res
                && !handle_loop_error(
                    &ctx,
                    &mut diag,
                    &gw,
                    gen_id,
                    err,
                    online,
                    &mut quick_retry_used,
                    &mut net_fail_count,
                )
                .await
            {
                break;
            }
            continue;
        }

        // 3. Explicit manual clock sync ("Sync clock now")
        let manual_clock = {
            let mut g = ctx.shared.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut g.manual_clock_requested)
        };
        if manual_clock {
            clock_init.ready();
            let _ = clock_init.request_manual();
            let res = apply_clock_init(&ctx, &gw, &iot_id, REASON_MANUAL, &mut clock_init).await;
            if let Err(err) = res
                && !handle_loop_error(
                    &ctx,
                    &mut diag,
                    &gw,
                    gen_id,
                    err,
                    online,
                    &mut quick_retry_used,
                    &mut net_fail_count,
                )
                .await
            {
                break;
            }
            continue;
        }

        // 4. Explicit state read request
        let explicit_state = {
            let mut g = ctx.shared.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut g.state_read_requested)
        };
        if explicit_state {
            match gw.query(&iot_id, 0x01, 3).await {
                Ok(Some(reply)) => {
                    last_state_check = Instant::now();
                    clock_init.ready();
                    if let Some(line) = diag.note_reply_resumed() {
                        ctx.emit_diag(line);
                    }
                    if let Ok(st) = parse_state_frame(&reply.frame, reply.reply_time_s) {
                        let _ = ctx.events.send(CloudEvent::DeviceState(st));
                    }
                    let _ = ctx.events.send(CloudEvent::FrameLog(format!(
                        "RX AA 01 ({}B)",
                        reply.frame.data.len()
                    )));
                }
                Ok(None) => {
                    if let Some(line) = diag.note_missing_reply() {
                        ctx.emit_diag(line);
                    }
                }
                Err(err) => {
                    if !handle_loop_error(
                        &ctx,
                        &mut diag,
                        &gw,
                        gen_id,
                        err,
                        online,
                        &mut quick_retry_used,
                        &mut net_fail_count,
                    )
                    .await
                    {
                        break;
                    }
                    continue;
                }
            }
        }

        let live_quiet = ctx
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .quiet_mode;

        // 5. Stay Dark (`QUIET_DARK`): ZERO routine charger queries (no AA 06, no AA 01, no auto SET 06)!
        if live_quiet == Some(QuietMode::Dark) {
            if last_quiet_report.elapsed().as_secs_f64() >= QUIET_REPORT_S {
                last_quiet_report = Instant::now();
                ctx.emit_diag(format!(
                    "cloud-diag: stay-dark hourly summary (status_checks={quiet_dark_status_checks}, routine_queries=0)"
                ));
                quiet_dark_status_checks = 0;
            }
            let wait_s = (ctx.timing.status_every_s - last_status_check.elapsed().as_secs_f64())
                .clamp(0.05, ctx.timing.status_every_s);
            if !ctx.sleep_or_wake(wait_s).await {
                break;
            }
            continue;
        }

        // 6. Startup night hint: read ONE AA 01 then hold back AA 06 / auto SET 06 up to 120 s
        if let Some(since) = night_pending_since {
            if since.elapsed().as_secs_f64() < ctx.timing.night_pending_s {
                if !night_pending_state_read {
                    night_pending_state_read = true;
                    match gw.query(&iot_id, 0x01, 3).await {
                        Ok(Some(reply)) => {
                            last_state_check = Instant::now();
                            clock_init.ready();
                            if let Ok(st) = parse_state_frame(&reply.frame, reply.reply_time_s) {
                                let _ = ctx.events.send(CloudEvent::DeviceState(st));
                            }
                            let _ = ctx.events.send(CloudEvent::FrameLog(format!(
                                "RX AA 01 ({}B), one read to confirm Screen off",
                                reply.frame.data.len()
                            )));
                        }
                        Ok(None) => {
                            let _ = ctx.events.send(CloudEvent::FrameLog(
                                "TX AA 01, one read to confirm Screen off, no reply".into(),
                            ));
                        }
                        Err(err) => {
                            if !handle_loop_error(
                                &ctx,
                                &mut diag,
                                &gw,
                                gen_id,
                                err,
                                online,
                                &mut quick_retry_used,
                                &mut net_fail_count,
                            )
                            .await
                            {
                                break;
                            }
                            continue;
                        }
                    }
                }
                if !ctx.sleep_or_wake(0.5).await {
                    break;
                }
                continue;
            } else {
                night_pending_since = None;
            }
        }

        // 7. Periodic Sampling (`QUIET_SAMPLE`): 45 s AA 06-only bursts, drift-free scheduling
        if live_quiet == Some(QuietMode::Sample) {
            let now_inst = Instant::now();
            if let Some(bs) = burst_started {
                if now_inst.duration_since(bs).as_secs_f64() >= ctx.timing.sample_burst_s {
                    burst_started = None;
                    let next = bs + Duration::from_secs_f64(quiet_interval);
                    next_burst_at = Some(next.max(now_inst));
                    let mut g = ctx.shared.lock().unwrap_or_else(|e| e.into_inner());
                    g.quiet_burst = false;
                    g.quiet_next_burst_in =
                        Some(next.saturating_duration_since(now_inst).as_secs_f64());
                }
            } else if let Some(nb) = next_burst_at
                && now_inst >= nb
            {
                burst_started = Some(now_inst);
                let mut g = ctx.shared.lock().unwrap_or_else(|e| e.into_inner());
                g.quiet_burst = true;
                g.quiet_next_burst_in = Some(0.0);
            }

            let Some(bs) = burst_started else {
                let until_burst = next_burst_at.map_or(quiet_interval, |nb| {
                    nb.saturating_duration_since(Instant::now()).as_secs_f64()
                });
                let until_status =
                    (ctx.timing.status_every_s - last_status_check.elapsed().as_secs_f64())
                        .max(0.05);
                {
                    let mut g = ctx.shared.lock().unwrap_or_else(|e| e.into_inner());
                    g.quiet_next_burst_in = Some(until_burst);
                }
                if !ctx.sleep_or_wake(until_burst.min(until_status).max(0.05)).await {
                    break;
                }
                continue;
            };

            if bs.elapsed().as_secs_f64() < ctx.timing.sample_burst_s {
                match gw.query(&iot_id, 0x06, 2).await {
                    Ok(Some(reply)) => {
                        misses = 0;
                        handle_port_reply(&ctx, &mut diag, &reply.frame, reply.reply_time_s);
                    }
                    Ok(None) => {
                        misses += 1;
                    }
                    Err(err) => {
                        if !handle_loop_error(
                            &ctx,
                            &mut diag,
                            &gw,
                            gen_id,
                            err,
                            online,
                            &mut quick_retry_used,
                            &mut net_fail_count,
                        )
                        .await
                        {
                            break;
                        }
                        continue;
                    }
                }
            }
            if !ctx.sleep_or_wake(poll_s).await {
                break;
            }
            continue;
        }

        // 8. Routine polling: periodic AA 01 state + automatic clock init + AA 06 ports
        if last_state_check.elapsed().as_secs_f64() >= ctx.timing.state_every_s {
            match gw.query(&iot_id, 0x01, 3).await {
                Ok(Some(reply)) => {
                    last_state_check = Instant::now();
                    clock_init.ready();
                    misses = 0;
                    if let Some(line) = diag.note_reply_resumed() {
                        ctx.emit_diag(line);
                    }
                    if let Ok(st) = parse_state_frame(&reply.frame, reply.reply_time_s) {
                        let _ = ctx.events.send(CloudEvent::DeviceState(st));
                    }
                    let _ = ctx.events.send(CloudEvent::FrameLog(format!(
                        "RX AA 01 ({}B)",
                        reply.frame.data.len()
                    )));
                }
                Ok(None) => {
                    misses += 1;
                    if let Some(line) = diag.note_missing_reply() {
                        ctx.emit_diag(line);
                    }
                }
                Err(err) => {
                    if !handle_loop_error(
                        &ctx,
                        &mut diag,
                        &gw,
                        gen_id,
                        err,
                        online,
                        &mut quick_retry_used,
                        &mut net_fail_count,
                    )
                    .await
                    {
                        break;
                    }
                    continue;
                }
            }
        }

        // Re-check quiet mode after AA 01 so mid-round Stay Dark prevents AA 06 & SET 06!
        if ctx
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .quiet_mode
            .is_some()
        {
            continue;
        }

        // Automatic one-shot clock SET 06 (connected / back online / Windows timezone offset change)
        let now_s = now_epoch_s();
        let tz_offset = system_utc_offset_minutes(now_s);
        if let Some(reason) = clock_init.due(now_s, tz_offset) {
            let res = apply_clock_init(&ctx, &gw, &iot_id, &reason, &mut clock_init).await;
            if let Err(err) = res
                && !handle_loop_error(
                    &ctx,
                    &mut diag,
                    &gw,
                    gen_id,
                    err,
                    online,
                    &mut quick_retry_used,
                    &mut net_fail_count,
                )
                .await
            {
                break;
            }
        }

        // Routine AA 06 port telemetry query
        match gw.query(&iot_id, 0x06, 3).await {
            Ok(Some(reply)) => {
                misses = 0;
                net_fail_count = 0;
                quick_retry_used = false;
                handle_port_reply(&ctx, &mut diag, &reply.frame, reply.reply_time_s);
            }
            Ok(None) => {
                misses += 1;
                if let Some(line) = diag.note_missing_reply() {
                    ctx.emit_diag(line);
                }
            }
            Err(err) => {
                if !handle_loop_error(
                    &ctx,
                    &mut diag,
                    &gw,
                    gen_id,
                    err,
                    online,
                    &mut quick_retry_used,
                    &mut net_fail_count,
                )
                .await
                {
                    break;
                }
                continue;
            }
        }

        if let Some(line) = ctx.stats.maybe_report_line(false) {
            ctx.emit_diag(line);
        }

        if !ctx.sleep_or_wake(poll_s).await {
            break;
        }
    }

    ctx.fail_pending_write(
        WriteOutcomeStage::Failed,
        "not sent: cloud monitoring stopped",
    );
    let cur_state = ctx.shared.lock().unwrap_or_else(|e| e.into_inner()).conn_state;
    if cur_state != ConnState::Disconnected {
        ctx.emit_state(ConnState::Disconnected, "cloud monitoring stopped");
    }
}

fn handle_port_reply(
    ctx: &WorkerCtx,
    diag: &mut CloudDiagnostics,
    frame: &x783_protocol::Frame,
    reply_time_s: f64,
) {
    if let Some(line) = diag.note_reply_resumed() {
        ctx.emit_diag(line);
    }
    if let Ok(snap) = parse_port_frame(frame, reply_time_s) {
        {
            let mut g = ctx.shared.lock().unwrap_or_else(|e| e.into_inner());
            g.last_reply = Some(reply_time_s);
            g.last_answer = Some(now_epoch_s());
            g.last_ports = Some(snap.clone());
        }
        let _ = ctx.events.send(CloudEvent::PortSnapshot {
            snapshot: snap,
            reply_time_s,
        });
        let _ = ctx
            .events
            .send(CloudEvent::FrameLog(format!("RX AA 06 ({}B)", frame.data.len())));
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_loop_error(
    ctx: &WorkerCtx,
    diag: &mut CloudDiagnostics,
    gw: &Arc<GatewayClient>,
    gen_id: u64,
    err: CloudError,
    online: bool,
    quick_retry_used: &mut bool,
    net_fail_count: &mut usize,
) -> bool {
    if ctx.cancel.is_cancelled() || err.is_cancelled_or_offline() {
        ctx.emit_state(ConnState::Disconnected, "cloud monitoring stopped");
        return false;
    }

    match err {
        CloudError::SessionExpired { .. } => {
            if ctx.try_recover_gateway(gw, gen_id, "gateway_refused").await {
                return true;
            }
            ctx.end_session(gw, gen_id, true);
            ctx.emit_state(
                ConnState::Disconnected,
                "UGREEN Cloud session was refused; sign in again",
            );
            false
        }
        CloudError::Protocol { code, .. } if code == GATEWAY_NOT_LINKED => {
            ctx.mark_accepted(false);
            ctx.set_problem(Some(P_NOT_LINKED));
            ctx.emit_state(
                ConnState::Disconnected,
                "charger is no longer linked to this UGREEN account",
            );
            false
        }
        CloudError::RateLimited { .. } => {
            ctx.set_problem(Some(P_RATE));
            let (_, line) =
                diag.note_incident(now_epoch_s(), "rate_limited", "HTTP 429 rate limited");
            ctx.emit_diag(line);
            ctx.emit_state(
                ConnState::Reconnecting,
                format!(
                    "UGREEN Cloud rate limit; pausing {} s",
                    ctx.timing.rate_limit_pause_s.round() as u64
                ),
            );
            ctx.sleep_or_wake(ctx.timing.rate_limit_pause_s).await
        }
        CloudError::Service { status, .. } => {
            // HTTP 5xx / 503 keeps the gateway session intact!
            ctx.set_problem(Some(P_SERVICE));
            let (_, line) = diag.note_incident(
                now_epoch_s(),
                &format!("http_{status}"),
                &format!("HTTP {status} from UGREEN Cloud"),
            );
            ctx.emit_diag(line);
            let idx = (*net_fail_count).min(ctx.timing.network_backoff_s.len() - 1);
            *net_fail_count += 1;
            let delay = ctx.timing.network_backoff_s[idx];
            ctx.emit_state(
                ConnState::Reconnecting,
                format!(
                    "UGREEN Cloud temporarily unavailable (HTTP {status}); retrying in {} s",
                    delay.round() as u64
                ),
            );
            ctx.sleep_or_wake(delay).await
        }
        CloudError::Network { ref kind } => {
            if online && !*quick_retry_used && *net_fail_count == 0 {
                *quick_retry_used = true;
                return ctx.sleep_or_wake(ctx.timing.quick_retry_s).await;
            }
            ctx.set_problem(Some(P_NETWORK));
            let (_, line) = diag.note_incident(now_epoch_s(), kind, &err.to_string());
            ctx.emit_diag(line);
            let idx = (*net_fail_count).min(ctx.timing.network_backoff_s.len() - 1);
            *net_fail_count += 1;
            let delay = ctx.timing.network_backoff_s[idx];
            ctx.emit_state(
                ConnState::Reconnecting,
                format!(
                    "network error reaching UGREEN Cloud; retrying in {} s",
                    delay.round() as u64
                ),
            );
            ctx.sleep_or_wake(delay).await
        }
        other => {
            ctx.set_problem(Some(P_GATEWAY));
            let (_, line) =
                diag.note_incident(now_epoch_s(), other.outcome_tag(), &other.to_string());
            ctx.emit_diag(line);
            let idx = (*net_fail_count).min(ctx.timing.network_backoff_s.len() - 1);
            *net_fail_count += 1;
            let delay = ctx.timing.network_backoff_s[idx];
            ctx.emit_state(
                ConnState::Reconnecting,
                format!(
                    "UGREEN Cloud error; retrying in {} s",
                    delay.round() as u64
                ),
            );
            ctx.sleep_or_wake(delay).await
        }
    }
}

/// Sends one change and reports exactly one final result, whatever happens on the way. An error before the command
/// left is *not sent*; after it, *not confirmed*, and nothing is sent again. The error itself goes to the caller,
/// which decides about the connection.
async fn apply_write(
    ctx: &WorkerCtx,
    gw: &Arc<GatewayClient>,
    iot_id: &str,
    run_addr: &str,
    write: PendingWrite,
) -> Result<(), CloudError> {
    let kind = write.kind().to_string();
    let mut sent = false;
    let (stage, detail, res) = match apply_write_steps(ctx, gw, iot_id, run_addr, write, &mut sent).await {
        Ok((stage, detail)) => (stage, detail, Ok(())),
        // Refused on this computer, by the rules for commands: the connection is not concerned
        Err(CloudError::Permission(why)) => (WriteOutcomeStage::Failed, format!("not sent: {why}"), Ok(())),
        Err(err) if sent => (WriteOutcomeStage::Unknown, format!("not confirmed: {}", err.reason()), Err(err)),
        Err(err) => (WriteOutcomeStage::Failed, format!("not sent: {}", err.reason()), Err(err)),
    };
    if let Err(err) = &res {
        ctx.emit_diag(format!("cloud-diag: {kind} change ended with an error ({})", err.technical()));
    }
    let _ = ctx.events.send(CloudEvent::WriteOutcome { kind, stage, detail });
    res
}

/// The settings of the charger before or after a change. It now and then leaves a query without an answer, most often
/// while changes are made, so it is asked once more: a question changes nothing. The command is never repeated.
async fn state_around_change(gw: &Arc<GatewayClient>, iot_id: &str) -> Result<Option<QueryReply>, CloudError> {
    match gw.query(iot_id, 0x01, 3).await? {
        Some(reply) => Ok(Some(reply)),
        None => gw.query(iot_id, 0x01, 3).await,
    }
}

async fn apply_write_steps(
    ctx: &WorkerCtx,
    gw: &Arc<GatewayClient>,
    iot_id: &str,
    run_addr: &str,
    write: PendingWrite,
    sent: &mut bool,
) -> Result<(WriteOutcomeStage, String), CloudError> {
    let kind = write.kind().to_string();
    if !write.target_addr().is_empty() && !run_addr.is_empty() && write.target_addr() != run_addr {
        return Ok((WriteOutcomeStage::Failed, "not sent: active charger changed".into()));
    }

    // 1. Fresh AA 01 baseline read
    let Some(base_reply) = state_around_change(gw, iot_id).await? else {
        return Ok((WriteOutcomeStage::Failed, "not sent: the charger did not answer".into()));
    };
    let before = base_reply.frame.data.clone();

    // 2. Build exact BLE frame + expected AA 01 byte offsets:
    //    d[2] = brightness, d[3] = sleep_time, d[4..40] = mode_block, d[40..49] = screensaver
    let mut expect: BTreeMap<usize, u8> = BTreeMap::new();
    let frame = match &write {
        PendingWrite::Mode {
            code,
            priority_mask,
            ..
        } => {
            let built = build_set_mode_frame(*code, *priority_mask)
                .map_err(|e| CloudError::Permission(e.to_string()))?;
            let want_payload = &built[4..built.len() - 2];
            if before.len() >= 4 + want_payload.len()
                && &before[4..4 + want_payload.len()] == want_payload
            {
                if let Ok(st) = parse_state_frame(&base_reply.frame, base_reply.reply_time_s) {
                    let _ = ctx.events.send(CloudEvent::DeviceState(st));
                }
                return Ok((WriteOutcomeStage::Confirmed, "already the active configuration; nothing sent".into()));
            }
            for (i, &b) in want_payload.iter().enumerate() {
                expect.insert(4 + i, b);
            }
            built
        }
        PendingWrite::Brightness { level, .. } => {
            expect.insert(2, *level);
            build_brightness_frame(*level, false)
                .map_err(|e| CloudError::Permission(e.to_string()))?
        }
        PendingWrite::Display { req, .. } => match req {
            DisplayWriteRequest::Timer(mins) => {
                expect.insert(3, *mins);
                build_sleep_time_frame(*mins, false)
                    .map_err(|e| CloudError::Permission(e.to_string()))?
            }
            DisplayWriteRequest::Clock(on) => {
                let Some(mut cur_ss) = parse_screensaver(&before) else {
                    return Ok((WriteOutcomeStage::Failed, "not sent: baseline state missing screensaver block".into()));
                };
                let before_block = &before[SCREENSAVER_START..SCREENSAVER_END];
                cur_ss.enabled = *on;
                let after_block = cur_ss
                    .block()
                    .map_err(|e| CloudError::Permission(e.to_string()))?;
                check_screensaver_change(before_block, &after_block, false)
                    .map_err(|e| CloudError::Permission(e.to_string()))?;
                for (i, &b) in after_block.iter().enumerate() {
                    expect.insert(SCREENSAVER_START + i, b);
                }
                build_screensaver_frame(&after_block, false)
                    .map_err(|e| CloudError::Permission(e.to_string()))?
            }
            DisplayWriteRequest::Appearance {
                time_24h,
                clock_style,
                wallpaper,
            } => {
                let Some(cur_ss) = parse_screensaver(&before) else {
                    return Ok((WriteOutcomeStage::Failed, "not sent: baseline state missing screensaver block".into()));
                };
                let before_block = &before[SCREENSAVER_START..SCREENSAVER_END];
                let next_ss = ScreensaverConfig {
                    enabled: cur_ss.enabled,
                    time_24h: *time_24h,
                    clock_style: *clock_style,
                    wallpaper: wallpaper.clone(),
                    stored: cur_ss.stored,
                };
                let after_block = next_ss
                    .block()
                    .map_err(|e| CloudError::Permission(e.to_string()))?;
                check_screensaver_change(before_block, &after_block, false)
                    .map_err(|e| CloudError::Permission(e.to_string()))?;
                for (i, &b) in after_block.iter().enumerate() {
                    expect.insert(SCREENSAVER_START + i, b);
                }
                build_screensaver_frame(&after_block, false)
                    .map_err(|e| CloudError::Permission(e.to_string()))?
            }
            DisplayWriteRequest::Time => {
                return Ok((WriteOutcomeStage::Failed, "use request_clock_sync for SET 06".into()));
            }
        },
    };

    let ports_before = ctx
        .shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .last_ports
        .clone();

    let _ = ctx.events.send(CloudEvent::WriteOutcome {
        kind: kind.clone(),
        stage: WriteOutcomeStage::Applying,
        detail: "sending command to charger via UGREEN Cloud".into(),
    });
    let _ = ctx.events.send(CloudEvent::FrameLog(format!(
        "TX SET 0x{:02X} ({}B)",
        frame[1],
        frame.len()
    )));

    // 3. Single-shot write (renew=false, NEVER retried)
    *sent = true;
    let ack = gw.write_setting(iot_id, &frame, 3).await?;
    if ack.malformed {
        return Ok((WriteOutcomeStage::Unknown, "malformed acknowledgement from charger (nothing resent)".into()));
    }
    if let Some(status) = ack.ack_status
        && status != 0
    {
        return Ok((WriteOutcomeStage::Failed, format!("charger rejected the command (status 0x{status:02X})")));
    }

    let ack_note = if ack.ack_status.is_some() {
        ""
    } else {
        "no acknowledgement seen in the cloud; "
    };
    let _ = ctx.events.send(CloudEvent::WriteOutcome {
        kind: kind.clone(),
        stage: WriteOutcomeStage::Applying,
        detail: if ack.ack_status.is_some() {
            "acknowledged; reading back charger state".into()
        } else {
            "reading back charger state".into()
        },
    });

    // 4. Fresh AA 01 read-back verification
    let Some(after_reply) = state_around_change(gw, iot_id).await? else {
        return Ok((WriteOutcomeStage::Unknown, format!("{ack_note}read-back unavailable (nothing resent)")));
    };
    let after = after_reply.frame.data.clone();
    if let Ok(st) = parse_state_frame(&after_reply.frame, after_reply.reply_time_s) {
        let _ = ctx.events.send(CloudEvent::DeviceState(st));
    }

    let (wrong, mut others) = diff_state_readback(&before, &after, &expect);
    if kind == "brightness" || kind == "mode" {
        others.clear();
    }
    if !wrong.is_empty() || !others.is_empty() {
        return Ok((WriteOutcomeStage::Failed, format_readback_mismatch(&wrong, &others, ack_note)));
    }

    let mut detail = format!("{ack_note}confirmed by read-back");
    if kind == "mode"
        && let Ok(Some(port_reply)) = gw.query(iot_id, 0x06, 2).await
        && let Ok(ports_after) = parse_port_frame(&port_reply.frame, port_reply.reply_time_s)
    {
        let note = port_snapshot_note(ports_before.as_ref(), &ports_after);
        if !note.is_empty() {
            detail = format!("{detail}; {note}");
        }
        let _ = ctx.events.send(CloudEvent::PortSnapshot {
            snapshot: ports_after,
            reply_time_s: port_reply.reply_time_s,
        });
    }

    Ok((WriteOutcomeStage::Confirmed, detail))
}

pub fn port_snapshot_note(before: Option<&PortSnapshot>, after: &PortSnapshot) -> String {
    let Some(b) = before else {
        return String::new();
    };
    let mut stopped = Vec::new();
    for (pb, pa) in b.ports.iter().zip(after.ports.iter()) {
        if pb.watts >= PORT_ACTIVE_W && pa.watts < PORT_STOPPED_W {
            stopped.push(pb.identity.label.as_str());
        }
    }
    if stopped.is_empty() {
        format!(
            "total {:.1} W -> {:.1} W (snapshots seconds apart)",
            b.total_watts, after.total_watts
        )
    } else {
        format!(
            "ports dropped after change: {} ({:.1} W -> {:.1} W)",
            stopped.join(", "),
            b.total_watts,
            after.total_watts
        )
    }
}

async fn apply_clock_init(
    ctx: &WorkerCtx,
    gw: &Arc<GatewayClient>,
    iot_id: &str,
    reason_hint: &str,
    clock_init: &mut ClockInit,
) -> Result<(), CloudError> {
    let now_s = now_epoch_s();
    let off0 = system_utc_offset_minutes(now_s);
    let reason = clock_init
        .started(now_s, off0)
        .unwrap_or_else(|| reason_hint.to_string());

    {
        ctx.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clock_sync_busy = true;
    }

    let mut sent = false;
    let res: Result<(&str, String, i32), CloudError> = async {
        let _ = gw.query(iot_id, 0x01, 2).await?;
        let now_s = now_epoch_s();
        let frac = now_s % 1.0;
        if frac > 0.05 && frac < 0.98 && ctx.timing.write_settle_s > 0.0 {
            tokio::time::sleep(Duration::from_secs_f64((1.0 - frac).min(0.95))).await;
        }
        let send_now = now_epoch_s();
        let off = system_utc_offset_minutes(send_now);
        let (frame, offset_used) =
            build_write_frame(clock_init, send_now, off).map_err(|e| CloudError::Protocol {
                code: 0,
                detail: e.to_string(),
            })?;
        sent = true;
        let ack = gw.write_setting(iot_id, &frame, 3).await?;
        let (status, detail) = match ack.ack_status {
            Some(code) => {
                let (st, msg) = interpret_ack_code(code);
                if st == CLOCK_OK {
                    (
                        CLOCK_OK,
                        format!(
                            "{msg} (UTC{:+03}:{:02}); look at screen to verify",
                            offset_used / 60,
                            (offset_used % 60).abs()
                        ),
                    )
                } else {
                    (CLOCK_FAILED, msg)
                }
            }
            None => (
                CLOCK_UNKNOWN,
                "no acknowledgement seen in cloud for clock write (not retried)".into(),
            ),
        };
        Ok((status, detail, offset_used))
    }
    .await;

    // One result in every case: without it the clock would count as being set for ever
    let (status, detail, offset, res) = match res {
        Ok((status, detail, offset)) => (status, detail, Some(offset), Ok(())),
        Err(err) if sent => (CLOCK_UNKNOWN, format!("not confirmed: {}", err.reason()), None, Err(err)),
        Err(err) => (CLOCK_FAILED, format!("not sent: {}", err.reason()), None, Err(err)),
    };
    if let Err(err) = &res {
        ctx.emit_diag(format!("cloud-diag: clock write ended with an error ({})", err.technical()));
    }
    let rec = clock_init.finished(&reason, status, &detail, offset, now_epoch_s(), "cloud");
    let _ = ctx.events.send(CloudEvent::ClockInit(rec));
    if !sent && res.is_err() && reason != REASON_MANUAL {
        clock_init.retry(&reason);
    }

    {
        ctx.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clock_sync_busy = false;
    }
    res
}
