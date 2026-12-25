//! Listen-only passive BLE availability probe, setup discovery scanner, and read-only device verifier.
//!
//! Authoritative behavioural reference:
//! - `desktop/x783_dashboard/ble_probe.py`
//! - `desktop/x783_dashboard/discovery.py`
//! - `desktop/x783_dashboard/monitor.py` (`scan_devices`, `verify_device`, `advert_seen`)

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use x783_core::connectivity::BleProbeSnapshot;
use x783_protocol::advert::{identify, norm_address};
use x783_protocol::{
    DiscoveryCollector, FoundDevice, PortSnapshot, QUERY_PORTS, QUERY_STATE, StateSnapshot,
    parse_port_frame, parse_state_frame,
};

use crate::backend::{BleRadio, ScanMode, parse_bluetooth_address};
use crate::error::BleError;
use crate::link::{ChargerLink, DEFAULT_QUERY_TIMEOUT};

pub const DEFAULT_WINDOW_S: f64 = 12.0;
pub const MIN_WINDOW_S: f64 = 1.0;
pub const MAX_WINDOW_S: f64 = 30.0;
pub const STOP_TIMEOUT_S: f64 = 5.0;
pub const SCAN_PUSH_THROTTLE_S: f64 = 0.5;
pub const MAX_OTHERS_HEARD: usize = 10_000;
pub const VERIFY_DISCONNECT_TIMEOUT_S: f64 = 8.0;

fn now_epoch_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Structured outcome of a listen-only passive BLE availability probe (`ble_probe.py`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbeResult {
    /// One of `"found"`, `"not_found"`, `"adapter"`, `"cancelled"`, `"error"`.
    pub outcome: String,
    pub started: f64,
    pub finished: f64,
    pub window_s: f64,
    pub seen_at: Option<f64>,
    pub rssi: Option<i16>,
    pub matched_by: Vec<String>,
    pub advertising_address: Option<String>,
    pub adverts: u64,
    pub others_heard: u32,
    pub detail: String,
}

impl ProbeResult {
    /// Project into the shared `x783_core::connectivity::BleProbeSnapshot` used by `ConnectionCoordinator`.
    pub fn to_snapshot(&self) -> BleProbeSnapshot {
        BleProbeSnapshot {
            outcome: self.outcome.clone(),
            finished: self.finished,
            seen_at: self.seen_at,
            rssi: self.rssi,
            window_s: self.window_s,
            others_heard: self.others_heard,
            detail: self.detail.clone(),
        }
    }
}

/// Run a single listen-only passive BLE availability probe for `target_address`.
///
/// Safety guarantees:
/// - Always uses `ScanMode::Passive` (zero `SCAN_REQ` packets transmitted).
/// - NEVER connects (`radio.connect`) and NEVER queries `radio.windows_link_status`.
/// - Explicitly rejects another UGREEN product even if its MAC matched.
/// - Always cancels and tears down the watcher cleanly before returning.
pub async fn run_passive_probe(
    radio: &dyn BleRadio,
    target_address: &str,
    window_s: f64,
    cancel: CancellationToken,
) -> ProbeResult {
    let started = now_epoch_s();
    let window = window_s.clamp(MIN_WINDOW_S, MAX_WINDOW_S);
    let target = norm_address(target_address);
    if target.is_empty() {
        return ProbeResult {
            outcome: "error".into(),
            started,
            finished: now_epoch_s(),
            window_s: window,
            seen_at: None,
            rssi: None,
            matched_by: Vec::new(),
            advertising_address: None,
            adverts: 0,
            others_heard: 0,
            detail: "no charger address configured".into(),
        };
    }

    match radio.adapter_le_supported().await {
        Ok(true) => {}
        Ok(false) => {
            return ProbeResult {
                outcome: "adapter".into(),
                started,
                finished: now_epoch_s(),
                window_s: window,
                seen_at: None,
                rssi: None,
                matched_by: Vec::new(),
                advertising_address: None,
                adverts: 0,
                others_heard: 0,
                detail: "Windows Bluetooth LE adapter is off or unavailable".into(),
            };
        }
        Err(e) => {
            return ProbeResult {
                outcome: "adapter".into(),
                started,
                finished: now_epoch_s(),
                window_s: window,
                seen_at: None,
                rssi: None,
                matched_by: Vec::new(),
                advertising_address: None,
                adverts: 0,
                others_heard: 0,
                detail: e.to_string(),
            };
        }
    }

    let watch_cancel = cancel.child_token();
    let mut rx = match radio
        .watch_advertisements(ScanMode::Passive, watch_cancel.clone())
        .await
    {
        Ok(rx) => rx,
        Err(e) => {
            watch_cancel.cancel();
            return ProbeResult {
                outcome: "error".into(),
                started,
                finished: now_epoch_s(),
                window_s: window,
                seen_at: None,
                rssi: None,
                matched_by: Vec::new(),
                advertising_address: None,
                adverts: 0,
                others_heard: 0,
                detail: e.to_string(),
            };
        }
    };

    let deadline = tokio::time::Instant::now() + Duration::from_secs_f64(window);
    let mut adverts: u64 = 0;
    let mut others: BTreeSet<String> = BTreeSet::new();
    let mut outcome = "not_found".to_string();
    let mut seen_at: Option<f64> = None;
    let mut rssi: Option<i16> = None;
    let mut matched_by: Vec<String> = Vec::new();
    let mut advertising_address: Option<String> = None;
    let mut detail = String::new();

    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                outcome = "cancelled".into();
                detail = "passive Bluetooth check cancelled".into();
                break;
            }
            _ = tokio::time::sleep_until(deadline) => {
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
                    &target,
                );
                // Reject another UGREEN product even if address matched (`test_connectivity.py:194-197`).
                let wrong_ugreen = ident.advert.as_ref().is_some_and(|a| !a.is_x783());
                if ident.is_target && !wrong_ugreen {
                    outcome = "found".into();
                    seen_at = Some(now_epoch_s());
                    rssi = adv.rssi;
                    advertising_address = Some(adv.address);
                    matched_by = ident
                        .reasons
                        .into_iter()
                        .filter(|r| {
                            r == "address"
                                || r == "embedded MAC"
                                || r.starts_with("UGREEN product ")
                        })
                        .collect();
                    detail = "charger advertisement heard nearby (listen-only)".into();
                    break;
                }
                if others.len() < MAX_OTHERS_HEARD {
                    others.insert(adv.address);
                }
            }
        }
    }

    watch_cancel.cancel();
    drop(rx);

    ProbeResult {
        outcome,
        started,
        finished: now_epoch_s(),
        window_s: window,
        seen_at,
        rssi,
        matched_by,
        advertising_address,
        adverts,
        others_heard: others.len() as u32,
        detail,
    }
}

type ActiveProbeHandle = Option<(CancellationToken, JoinHandle<()>)>;

/// Single-instance asynchronous controller for the manual listen-only passive BLE availability probe.
///
/// Mirrors `desktop/x783_dashboard/ble_probe.py::AvailabilityProbe`:
/// - `is_busy()` feeds `control.busy_reason()` so installer shutdown refuses while probing.
/// - `stop()` cancels and joins cleanly before transport switch, pairing, or app exit.
pub struct AvailabilityProbe {
    rt: tokio::runtime::Handle,
    radio: Arc<dyn BleRadio>,
    busy: Arc<AtomicBool>,
    state: Arc<Mutex<ActiveProbeHandle>>,
}

impl AvailabilityProbe {
    pub fn new(rt: tokio::runtime::Handle, radio: Arc<dyn BleRadio>) -> Self {
        Self {
            rt,
            radio,
            busy: Arc::new(AtomicBool::new(false)),
            state: Arc::new(Mutex::new(None)),
        }
    }

    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    /// Start a passive availability check if not already busy and `target_address` is non-empty.
    ///
    /// Returns `true` if started, `false` if already busy or address empty.
    pub fn start_check<F>(&self, target_address: String, window_s: f64, on_done: F) -> bool
    where
        F: FnOnce(ProbeResult) + Send + 'static,
    {
        if target_address.trim().is_empty() {
            return false;
        }
        if self
            .busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return false;
        }
        let radio = self.radio.clone();
        let busy = self.busy.clone();
        let cancel = CancellationToken::new();
        let cancel_task = cancel.clone();
        let state = self.state.clone();

        let handle = self.rt.spawn(async move {
            let res = run_passive_probe(radio.as_ref(), &target_address, window_s, cancel_task).await;
            busy.store(false, Ordering::SeqCst);
            on_done(res);
        });

        // Store cancel token + join handle so `stop()` can abort and join cleanly.
        let rt = self.rt.clone();
        rt.spawn(async move {
            let mut g = state.lock().await;
            *g = Some((cancel, handle));
        });
        true
    }

    /// Cancel any active passive probe and wait up to `timeout_s` for clean stop.
    pub async fn stop_async(&self, timeout_s: f64) -> bool {
        let entry = {
            let mut g = self.state.lock().await;
            g.take()
        };
        if let Some((cancel, handle)) = entry {
            cancel.cancel();
            let ok = tokio::time::timeout(Duration::from_secs_f64(timeout_s.max(0.1)), handle)
                .await
                .is_ok();
            self.busy.store(false, Ordering::SeqCst);
            return ok;
        }
        !self.is_busy()
    }

    /// Blocking wrapper around [`Self::stop_async`] for synchronous UI / shutdown paths.
    pub fn stop(&self, timeout_s: f64) -> bool {
        if !self.is_busy() {
            return true;
        }
        let state = self.state.clone();
        let busy = self.busy.clone();
        let dur = Duration::from_secs_f64(timeout_s.max(0.1));
        let rt = self.rt.clone();
        std::thread::spawn(move || {
            rt.block_on(async move {
                let entry = {
                    let mut g = state.lock().await;
                    g.take()
                };
                if let Some((cancel, handle)) = entry {
                    cancel.cancel();
                    let ok = tokio::time::timeout(dur, handle).await.is_ok();
                    busy.store(false, Ordering::SeqCst);
                    ok
                } else {
                    !busy.load(Ordering::SeqCst)
                }
            })
        })
        .join()
        .unwrap_or(false)
    }
}

/// Passive advertisement check used ONLY after a clean BLE disconnect during transport switch
/// (`monitor.py:842-855`).
///
/// Returns:
/// - `Some(true)` if the charger is heard advertising again within `wait` (confirmed link release).
/// - `None` on timeout or error (NEVER `Some(false)`, because a Cloud-connected charger does not
///   advertise).
pub async fn passive_advert_seen(
    radio: &dyn BleRadio,
    target_address: &str,
    wait: Duration,
    cancel: CancellationToken,
) -> Option<bool> {
    let target = norm_address(target_address);
    if target.is_empty() {
        return None;
    }
    let watch_cancel = cancel.child_token();
    let mut rx = radio
        .watch_advertisements(ScanMode::Passive, watch_cancel.clone())
        .await
        .ok()?;
    let deadline = tokio::time::Instant::now() + wait;
    let mut seen = None;

    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep_until(deadline) => break,
            maybe = rx.recv() => {
                let Some(adv) = maybe else { break };
                let uuids: Vec<&str> = adv.service_uuids.iter().map(String::as_str).collect();
                let ident = identify(
                    &adv.address,
                    adv.name.as_deref(),
                    &uuids,
                    &adv.manufacturer_data,
                    &target,
                );
                let wrong_ugreen = ident.advert.as_ref().is_some_and(|a| !a.is_x783());
                if ident.is_target && !wrong_ugreen {
                    seen = Some(true);
                    break;
                }
            }
        }
    }

    watch_cancel.cancel();
    drop(rx);
    seen
}

/// Passive setup discovery scanner feeding [`x783_protocol::DiscoveryCollector`].
pub async fn scan_devices<F>(
    radio: &dyn BleRadio,
    duration: Duration,
    cancel: CancellationToken,
    mut on_progress: F,
) -> Result<Vec<FoundDevice>, BleError>
where
    F: FnMut(&[FoundDevice]),
{
    if !radio.adapter_le_supported().await? {
        return Err(BleError::AdapterUnavailable(
            "Windows Bluetooth LE adapter is off or unavailable".into(),
        ));
    }
    let watch_cancel = cancel.child_token();
    let mut rx = radio
        .watch_advertisements(ScanMode::Passive, watch_cancel.clone())
        .await?;
    let mut collector = DiscoveryCollector::new();
    let deadline = tokio::time::Instant::now() + duration;
    let mut last_push = Instant::now() - Duration::from_secs(10);

    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep_until(deadline) => break,
            maybe = rx.recv() => {
                let Some(adv) = maybe else { break };
                let uuids: Vec<&str> = adv.service_uuids.iter().map(String::as_str).collect();
                let changed = collector.add(
                    &adv.address,
                    adv.name.as_deref(),
                    adv.rssi,
                    &uuids,
                    &adv.manufacturer_data,
                    adv.timestamp,
                );
                if changed && last_push.elapsed().as_secs_f64() >= SCAN_PUSH_THROTTLE_S {
                    last_push = Instant::now();
                    let list = collector.devices();
                    on_progress(&list);
                }
            }
        }
    }

    watch_cancel.cancel();
    drop(rx);
    let final_list = collector.devices();
    on_progress(&final_list);
    Ok(final_list)
}

/// Output of strictly read-only setup device verification (`monitor.py:1454-1519`).
#[derive(Debug, Clone)]
pub struct VerifyDeviceResult {
    pub address: String,
    pub advertising_address: String,
    pub mtu: u16,
    pub state: StateSnapshot,
    pub ports: PortSnapshot,
}

/// Strictly read-only setup verification:
/// Find (reject non-X783 UGREEN product IDs) -> Connect -> FFE1 notify -> `AA 01` -> `AA 06` ->
/// stop notify + disconnect (`8 s` timeout). Never writes to the charger.
pub async fn verify_device(
    radio: &dyn BleRadio,
    target_address: &str,
    find_timeout: Duration,
    connect_timeout: Duration,
    cancel: CancellationToken,
) -> Result<VerifyDeviceResult, BleError> {
    let target = norm_address(target_address);
    if target.is_empty() {
        return Err(BleError::NotFound("empty Bluetooth address".into()));
    }
    let watch_cancel = cancel.child_token();
    let mut rx = radio
        .watch_advertisements(ScanMode::Passive, watch_cancel.clone())
        .await?;
    let deadline = tokio::time::Instant::now() + find_timeout;
    let mut found: Option<(u64, String)> = None;

    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                watch_cancel.cancel();
                return Err(BleError::Cancelled);
            }
            _ = tokio::time::sleep_until(deadline) => break,
            maybe = rx.recv() => {
                let Some(adv) = maybe else { break };
                let uuids: Vec<&str> = adv.service_uuids.iter().map(String::as_str).collect();
                let ident = identify(
                    &adv.address,
                    adv.name.as_deref(),
                    &uuids,
                    &adv.manufacturer_data,
                    &target,
                );
                if let Some(a) = &ident.advert
                    && !a.is_x783()
                    && ident.is_target
                {
                    watch_cancel.cancel();
                    return Err(BleError::NotAuthorized(format!(
                        "refused non-X783 UGREEN product {:06X}",
                        a.product_id
                    )));
                }
                if ident.is_target {
                    found = Some((adv.bluetooth_address, adv.address));
                    break;
                }
            }
        }
    }
    watch_cancel.cancel();
    drop(rx);

    let (bt_addr, adv_addr) = match found {
        Some(f) => f,
        None => {
            // Fallback direct connect if MAC parses cleanly and scan didn't hear it? No — Python
            // `verify_device` fails if not found in scan to avoid non-X783 connections.
            let _ = parse_bluetooth_address(&target);
            return Err(BleError::NotFound(
                "charger not heard advertising during verification".into(),
            ));
        }
    };

    let conn = radio.connect(bt_addr, &adv_addr, connect_timeout).await?;
    let (cb_tx, _cb_rx) = tokio::sync::mpsc::unbounded_channel();
    let link = match ChargerLink::start(conn.clone(), cb_tx).await {
        Ok(l) => l,
        Err(e) => {
            let _ = tokio::time::timeout(
                Duration::from_secs_f64(VERIFY_DISCONNECT_TIMEOUT_S),
                conn.disconnect_and_release(),
            )
            .await;
            return Err(e);
        }
    };

    let res = async {
        let st_frame = link.query(QUERY_STATE, DEFAULT_QUERY_TIMEOUT).await?;
        let state = parse_state_frame(&st_frame, now_epoch_s())?;
        let pt_frame = link.query(QUERY_PORTS, DEFAULT_QUERY_TIMEOUT).await?;
        let ports = parse_port_frame(&pt_frame, now_epoch_s())?;
        Ok::<_, BleError>((state, ports))
    }
    .await;

    let mtu = link.mtu();
    link.stop().await;
    let _ = tokio::time::timeout(
        Duration::from_secs_f64(VERIFY_DISCONNECT_TIMEOUT_S),
        conn.disconnect_and_release(),
    )
    .await;

    let (state, ports) = res?;
    Ok(VerifyDeviceResult {
        address: target,
        advertising_address: adv_addr,
        mtu,
        state,
        ports,
    })
}
