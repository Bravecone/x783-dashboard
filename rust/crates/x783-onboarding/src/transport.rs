//! Framed GATT transport, secret-free transport diagnostics, and `SecureChannel` with stray `EE` discard.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{mpsc, watch};
use x783_ble::BleConnection;

use crate::discovery::GattProfile;
use crate::error::OnboardingError;
use crate::framing::{Frame, FrameStream, NOTIFY, QUERY, SET};
use crate::packetization::{PacketAssembler, packetize};
use crate::payloads::wifi_result;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Secret-free BLE timing and phase attribution record.
///
/// Never stores payloads, frames, user IDs, credentials, tokens, or license material.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticFailure {
    pub kind: String,
    pub phase: String,
    pub buffered: usize,
    pub error: String,
}

#[derive(Debug, Clone)]
pub struct TransportDiagnostics {
    inner: Arc<Mutex<DiagnosticsInner>>,
}

#[derive(Debug)]
struct DiagnosticsInner {
    t0: Instant,
    events: Vec<BTreeMap<String, Value>>,
    failure: Option<DiagnosticFailure>,
}

const ALLOWED_DIAG_FIELDS: &[&str] = &[
    "bytes",
    "fragments",
    "sof",
    "cmd",
    "phase",
    "buffered",
    "kind",
    "error",
    "connected",
];

impl Default for TransportDiagnostics {
    fn default() -> Self {
        Self::new()
    }
}

impl TransportDiagnostics {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(DiagnosticsInner {
                t0: Instant::now(),
                events: Vec::new(),
                failure: None,
            })),
        }
    }

    pub fn record(
        &self,
        event: &str,
        fields: &[(&str, Value)],
    ) -> Result<(), OnboardingError> {
        for (k, v) in fields {
            if !ALLOWED_DIAG_FIELDS.contains(k) {
                return Err(OnboardingError::state("unsafe_transport_diagnostic"));
            }
            if !(v.is_i64() || v.is_u64() || v.is_boolean() || v.is_string()) {
                return Err(OnboardingError::state("unsafe_transport_diagnostic"));
            }
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let t_ms = (guard.t0.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0;
        let mut entry = BTreeMap::new();
        entry.insert("t_ms".into(), Value::from(t_ms));
        entry.insert("event".into(), Value::from(event));
        for (k, v) in fields {
            entry.insert((*k).to_string(), v.clone());
        }
        guard.events.push(entry);
        Ok(())
    }

    pub fn fail(&self, kind: &str, phase: &str, buffered: usize, error: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.failure.is_none() {
            guard.failure = Some(DiagnosticFailure {
                kind: kind.to_string(),
                phase: phase.to_string(),
                buffered,
                error: error.to_string(),
            });
            let t_ms = (guard.t0.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0;
            let mut entry = BTreeMap::new();
            entry.insert("t_ms".into(), Value::from(t_ms));
            entry.insert("event".into(), Value::from("failure"));
            entry.insert("kind".into(), Value::from(kind));
            entry.insert("phase".into(), Value::from(phase));
            entry.insert("buffered".into(), Value::from(buffered as u64));
            entry.insert("error".into(), Value::from(error));
            guard.events.push(entry);
        }
    }

    pub fn failure(&self) -> Option<DiagnosticFailure> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .failure
            .clone()
    }

    pub fn summary(&self) -> Value {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        serde_json::json!({
            "failure": guard.failure,
            "events": guard.events,
        })
    }
}

/// Abstract GATT I/O backend for onboarding (`OfflineGattBackend` for tests or `WinRtOnboardingBackend` for live).
pub trait OnboardingGattBackend: Send + Sync {
    fn is_offline_fixture(&self) -> bool;
    fn address(&self) -> &str;
    fn profile(&self) -> Result<GattProfile, OnboardingError>;
    fn is_connected(&self) -> bool;
    fn subscribe_disconnect(&self) -> Option<watch::Receiver<bool>>;
    fn has_write_scope(&self) -> bool;

    /// Called by `SecureChannel` while plaintext still exists to bind plaintext -> exact wire bytes.
    fn approve_set(
        &self,
        _sof: u8,
        _cmd: u8,
        _plaintext: &[u8],
        _wire_frame: &[u8],
    ) -> Result<(), OnboardingError> {
        Ok(())
    }

    /// Called immediately before writing the first packet of a frame to the BLE stack.
    fn check_and_authorize_frame(&self, _frame: &Frame, _wire_frame: &[u8]) -> Result<(), OnboardingError> {
        Ok(())
    }

    fn start_notify(&self) -> BoxFuture<'_, Result<mpsc::UnboundedReceiver<Vec<u8>>, OnboardingError>>;
    fn write_chunk<'a>(&'a self, chunk: &'a [u8], response: bool) -> BoxFuture<'a, Result<(), OnboardingError>>;
    fn stop_notify(&self) -> BoxFuture<'_, Result<(), OnboardingError>>;
    fn disconnect(&self) -> BoxFuture<'_, Result<(), OnboardingError>>;
}

/// Scheduled WinRT BLE backend enforcing either read-only survey or exact generation-6 live schedule.
pub enum LiveSchedule {
    /// Read-only survey: `AA FF -> AA 05 -> AA 04` (never permits any SET frame).
    Survey,
    /// Full provisioning: `AA FF -> AA 05 -> AA 04 -> AA 04 -> SET 07 -> AA 03 -> SET 08` (no SET 0D).
    Provisioning {
        scope: Arc<Mutex<crate::authorization::WriteScope>>,
        ble_identified: Arc<Mutex<bool>>,
        accepted_bind_phases: Arc<Mutex<std::collections::BTreeSet<crate::account::BindPhase>>>,
    },
}

pub struct WinRtOnboardingBackend {
    conn: Arc<dyn BleConnection>,
    schedule: LiveSchedule,
    stage: Mutex<usize>,
}

impl WinRtOnboardingBackend {
    pub fn survey(conn: Arc<dyn BleConnection>) -> Self {
        Self {
            conn,
            schedule: LiveSchedule::Survey,
            stage: Mutex::new(0),
        }
    }

    pub fn provisioning(
        conn: Arc<dyn BleConnection>,
        scope: Arc<Mutex<crate::authorization::WriteScope>>,
        ble_identified: Arc<Mutex<bool>>,
        accepted_bind_phases: Arc<Mutex<std::collections::BTreeSet<crate::account::BindPhase>>>,
    ) -> Self {
        Self {
            conn,
            schedule: LiveSchedule::Provisioning {
                scope,
                ble_identified,
                accepted_bind_phases,
            },
            stage: Mutex::new(0),
        }
    }
}

impl OnboardingGattBackend for WinRtOnboardingBackend {
    fn is_offline_fixture(&self) -> bool {
        false
    }

    fn address(&self) -> &str {
        self.conn.address()
    }

    fn profile(&self) -> Result<GattProfile, OnboardingError> {
        GattProfile::from_mtu(self.conn.mtu(), true)
    }

    fn is_connected(&self) -> bool {
        self.conn.is_connected()
    }

    fn subscribe_disconnect(&self) -> Option<watch::Receiver<bool>> {
        Some(self.conn.subscribe_disconnect())
    }

    fn has_write_scope(&self) -> bool {
        matches!(self.schedule, LiveSchedule::Provisioning { .. })
    }

    fn approve_set(
        &self,
        sof: u8,
        cmd: u8,
        plaintext: &[u8],
        wire_frame: &[u8],
    ) -> Result<(), OnboardingError> {
        if sof != SET {
            return Ok(());
        }
        match &self.schedule {
            LiveSchedule::Survey => Err(OnboardingError::state("live_ble_write_disabled")),
            LiveSchedule::Provisioning { scope, .. } => {
                let mut guard = scope.lock().unwrap_or_else(|e| e.into_inner());
                guard.approve_ble(sof, cmd, plaintext, wire_frame)
            }
        }
    }

    fn check_and_authorize_frame(
        &self,
        frame: &Frame,
        wire_frame: &[u8],
    ) -> Result<(), OnboardingError> {
        let mut stage = self.stage.lock().unwrap_or_else(|e| e.into_inner());
        match &self.schedule {
            LiveSchedule::Survey => {
                if frame.sof == SET {
                    return Err(OnboardingError::state("live_ble_write_disabled"));
                }
                let seq: [(u8, u8); 3] = [(QUERY, 0xFF), (QUERY, 5), (QUERY, 4)];
                if *stage >= seq.len() || (frame.sof, frame.cmd) != seq[*stage] {
                    return Err(OnboardingError::state(
                        "live_probe_command_not_permitted",
                    ));
                }
                let valid = if *stage == 0 {
                    frame.data.len() == 16
                } else {
                    !frame.data.is_empty() && frame.data.len().is_multiple_of(16)
                };
                if !valid {
                    return Err(OnboardingError::protocol("unencrypted_live_probe_command"));
                }
                *stage += 1;
                Ok(())
            }
            LiveSchedule::Provisioning {
                scope,
                ble_identified,
                accepted_bind_phases,
            } => {
                let seq: [(u8, u8); 7] = [
                    (QUERY, 0xFF),
                    (QUERY, 5),
                    (QUERY, 4),
                    (QUERY, 4),
                    (SET, 7),
                    (QUERY, 3),
                    (SET, 8),
                ];
                if *stage >= seq.len() || (frame.sof, frame.cmd) != seq[*stage] {
                    return Err(OnboardingError::state(
                        "live_provisioning_command_not_permitted",
                    ));
                }
                let valid = if *stage == 0 {
                    frame.data.len() == 16
                } else {
                    !frame.data.is_empty() && frame.data.len().is_multiple_of(16)
                };
                if !valid {
                    return Err(OnboardingError::protocol(
                        "unencrypted_live_provisioning_command",
                    ));
                }
                {
                    let accepted = accepted_bind_phases
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if *stage >= 3 && !accepted.contains(&crate::account::BindPhase::Bluetooth) {
                        return Err(OnboardingError::state("early_cloud_bind_required"));
                    }
                    if *stage == 6 && !accepted.contains(&crate::account::BindPhase::Wifi) {
                        return Err(OnboardingError::state("final_cloud_bind_required"));
                    }
                }
                if matches!(*stage, 3..=5)
                    && !*ble_identified.lock().unwrap_or_else(|e| e.into_inner())
                {
                    return Err(OnboardingError::state("live_ble_identity_not_verified"));
                }
                if frame.sof == SET {
                    let mut sc = scope.lock().unwrap_or_else(|e| e.into_inner());
                    sc.transmit_ble(wire_frame)?;
                }
                *stage += 1;
                Ok(())
            }
        }
    }

    fn start_notify(&self) -> BoxFuture<'_, Result<mpsc::UnboundedReceiver<Vec<u8>>, OnboardingError>> {
        Box::pin(async move {
            self.conn
                .start_notify()
                .await
                .map_err(|_| OnboardingError::state("hardware_link_unusable"))
        })
    }

    fn write_chunk<'a>(&'a self, chunk: &'a [u8], _response: bool) -> BoxFuture<'a, Result<(), OnboardingError>> {
        Box::pin(async move {
            self.conn
                .write_with_response(chunk)
                .await
                .map_err(|_| OnboardingError::state("hardware_link_unusable"))
        })
    }

    fn stop_notify(&self) -> BoxFuture<'_, Result<(), OnboardingError>> {
        Box::pin(async move {
            self.conn
                .stop_notify()
                .await
                .map_err(|_| OnboardingError::state("transport_cleanup_failed"))
        })
    }

    fn disconnect(&self) -> BoxFuture<'_, Result<(), OnboardingError>> {
        Box::pin(async move {
            self.conn
                .disconnect_and_release()
                .await
                .map_err(|_| OnboardingError::state("live_disconnect_unconfirmed"))
        })
    }
}

enum QueueItem {
    Frame(Frame),
    Error(OnboardingError),
}

pub struct GattTransport {
    pub backend: Arc<dyn OnboardingGattBackend>,
    pub timeout: Duration,
    pub diagnostics: TransportDiagnostics,
    profile: Option<GattProfile>,
    opened: bool,
    notify_rx: Option<mpsc::UnboundedReceiver<Vec<u8>>>,
    disconnect_rx: Option<watch::Receiver<bool>>,
    packets: PacketAssembler,
    stream: FrameStream,
    queue: VecDeque<QueueItem>,
    fault: Option<OnboardingError>,
    fragments_in_frame: usize,
}

impl GattTransport {
    pub fn new(
        backend: Arc<dyn OnboardingGattBackend>,
        timeout: Duration,
        allow_live: bool,
        diagnostics: Option<TransportDiagnostics>,
    ) -> Result<Self, OnboardingError> {
        if !backend.is_offline_fixture() && !allow_live {
            return Err(OnboardingError::offline_only("live_ble_disabled"));
        }
        if timeout.is_zero() {
            return Err(OnboardingError::state("invalid_timeout"));
        }
        let disconnect_rx = backend.subscribe_disconnect();
        Ok(Self {
            backend,
            timeout,
            diagnostics: diagnostics.unwrap_or_default(),
            profile: None,
            opened: false,
            notify_rx: None,
            disconnect_rx,
            packets: PacketAssembler::new(),
            stream: FrameStream::new(),
            queue: VecDeque::new(),
            fault: None,
            fragments_in_frame: 0,
        })
    }

    fn buffered(&self) -> usize {
        self.packets.buffered_len() + self.stream.buffered_len()
    }

    fn is_disconnected(&self) -> bool {
        self.disconnect_rx
            .as_ref()
            .map(|rx| *rx.borrow())
            .unwrap_or(false)
    }

    pub async fn open(&mut self, expected_address: Option<&str>) -> Result<(), OnboardingError> {
        if self.opened {
            return Err(OnboardingError::state("transport_already_open"));
        }
        if let Some(addr) = expected_address
            && !self.backend.address().eq_ignore_ascii_case(addr)
        {
            return Err(OnboardingError::identity("transport_peer_mismatch"));
        }
        let profile = self.backend.profile()?;
        self.stream.reset();
        self.packets.reset();
        self.queue.clear();
        self.fault = None;
        self.fragments_in_frame = 0;

        let rx = match tokio::time::timeout(self.timeout, self.backend.start_notify()).await {
            Ok(Ok(rx)) => rx,
            Ok(Err(err)) => {
                let _ = self
                    .diagnostics
                    .record("notify_subscribe_failed", &[("error", Value::from(err.code))]);
                return Err(err);
            }
            Err(_) => {
                let _ = self.diagnostics.record(
                    "notify_subscribe_failed",
                    &[("error", Value::from("TimeoutError"))],
                );
                return Err(OnboardingError::onboarding("operation_timed_out"));
            }
        };
        let _ = self.diagnostics.record(
            "notify_subscribed",
            &[("bytes", Value::from(profile.fragment_size as u64))],
        );
        self.profile = Some(profile);
        self.notify_rx = Some(rx);
        self.opened = true;
        Ok(())
    }

    fn ingest_packet(&mut self, data: Vec<u8>) {
        self.fragments_in_frame += 1;
        let _ = self
            .diagnostics
            .record("notification", &[("bytes", Value::from(data.len() as u64))]);
        if self.fault.is_some() {
            return;
        }
        match self.packets.feed(&data) {
            Ok(None) => {}
            Ok(Some(raw)) => match self.stream.feed(&raw) {
                Ok(frames) => {
                    for frame in frames {
                        let _ = self.diagnostics.record(
                            "frame_complete",
                            &[
                                ("sof", Value::from(frame.sof as u64)),
                                ("cmd", Value::from(frame.cmd as u64)),
                                ("fragments", Value::from(self.fragments_in_frame as u64)),
                            ],
                        );
                        self.fragments_in_frame = 0;
                        if self.queue.len() >= 64 {
                            self.fault = Some(OnboardingError::protocol("response_buffer_limit"));
                            return;
                        }
                        self.queue.push_back(QueueItem::Frame(frame));
                    }
                }
                Err(err) => {
                    let _ = self
                        .diagnostics
                        .record("reassembly_error", &[("error", Value::from(err.code))]);
                    let code = err.code;
                    self.fault = Some(err);
                    if self.queue.len() < 64 {
                        self.queue
                            .push_back(QueueItem::Error(OnboardingError::protocol(code)));
                    }
                }
            },
            Err(err) => {
                let _ = self
                    .diagnostics
                    .record("reassembly_error", &[("error", Value::from(err.code))]);
                let code = err.code;
                self.fault = Some(err);
                if self.queue.len() < 64 {
                    self.queue
                        .push_back(QueueItem::Error(OnboardingError::protocol(code)));
                }
            }
        }
    }

    fn drain_available_notifications(&mut self) {
        let mut pending = Vec::new();
        if let Some(rx) = self.notify_rx.as_mut() {
            while let Ok(pkt) = rx.try_recv() {
                pending.push(pkt);
            }
        }
        for pkt in pending {
            self.ingest_packet(pkt);
        }
    }

    pub async fn send(&mut self, frame: &Frame) -> Result<(), OnboardingError> {
        if !self.backend.is_offline_fixture() && frame.sof == SET && !self.backend.has_write_scope()
        {
            return Err(OnboardingError::offline_only("live_write_requires_scope"));
        }
        if !self.opened {
            return Err(OnboardingError::state("transport_not_open"));
        }
        self.assert_idle()?;
        let profile = self
            .profile
            .ok_or_else(|| OnboardingError::state("transport_not_open"))?;
        let wire = frame.encode()?;
        self.backend.check_and_authorize_frame(frame, &wire)?;
        let chunks = packetize(&wire, profile.fragment_size)?;
        let _ = self.diagnostics.record(
            "write_start",
            &[
                ("sof", Value::from(frame.sof as u64)),
                ("cmd", Value::from(frame.cmd as u64)),
                ("fragments", Value::from(chunks.len() as u64)),
            ],
        );

        let write_fut = async {
            for (index, chunk) in chunks.iter().enumerate() {
                self.backend.write_chunk(chunk, profile.write_response).await?;
                let _ = self.diagnostics.record(
                    "write_fragment_done",
                    &[("fragments", Value::from((index + 1) as u64))],
                );
            }
            Ok::<(), OnboardingError>(())
        };

        match tokio::time::timeout(self.timeout, write_fut).await {
            Ok(Ok(())) => {
                let _ = self.diagnostics.record(
                    "write_done",
                    &[
                        ("sof", Value::from(frame.sof as u64)),
                        ("cmd", Value::from(frame.cmd as u64)),
                    ],
                );
                Ok(())
            }
            Ok(Err(err)) => {
                self.diagnostics
                    .fail("write_error", "write", self.buffered(), err.code);
                Err(err)
            }
            Err(_) => {
                self.diagnostics
                    .fail("timeout", "write", self.buffered(), "");
                Err(OnboardingError::onboarding("operation_timed_out"))
            }
        }
    }

    pub async fn receive(&mut self, timeout: Option<Duration>) -> Result<Frame, OnboardingError> {
        if !self.opened {
            return Err(OnboardingError::state("transport_not_open"));
        }
        let limit = timeout.unwrap_or(self.timeout);
        let _ = self.diagnostics.record("receive_wait", &[]);

        let deadline = tokio::time::Instant::now() + limit;
        loop {
            self.drain_available_notifications();
            if let Some(item) = self.queue.pop_front() {
                match item {
                    QueueItem::Frame(frame) => {
                        if let Some(ref f) = self.fault {
                            self.diagnostics.fail(
                                "protocol_error",
                                "reassembly",
                                self.buffered(),
                                f.code,
                            );
                            return Err(OnboardingError::protocol(f.code));
                        }
                        let _ = self.diagnostics.record(
                            "frame_received",
                            &[
                                ("sof", Value::from(frame.sof as u64)),
                                ("cmd", Value::from(frame.cmd as u64)),
                            ],
                        );
                        return Ok(frame);
                    }
                    QueueItem::Error(err) => {
                        self.diagnostics.fail(
                            "protocol_error",
                            "reassembly",
                            self.buffered(),
                            err.code,
                        );
                        return Err(err);
                    }
                }
            }
            if let Some(ref f) = self.fault {
                self.diagnostics
                    .fail("protocol_error", "reassembly", self.buffered(), f.code);
                return Err(OnboardingError::protocol(f.code));
            }
            if self.is_disconnected() {
                self.diagnostics.fail(
                    "disconnected",
                    "receive",
                    self.buffered(),
                    "hardware_disconnected",
                );
                return Err(OnboardingError::state("hardware_disconnected"));
            }

            let now = tokio::time::Instant::now();
            if now >= deadline {
                let phase = if self.buffered() > 0 {
                    "reassembly"
                } else {
                    "receive"
                };
                self.diagnostics
                    .fail("timeout", phase, self.buffered(), "");
                return Err(OnboardingError::onboarding("operation_timed_out"));
            }
            let remaining = deadline - now;

            let pkt = if let Some(ref mut disc_rx) = self.disconnect_rx {
                let rx = self
                    .notify_rx
                    .as_mut()
                    .ok_or_else(|| OnboardingError::state("transport_not_open"))?;
                tokio::select! {
                    biased;
                    res = disc_rx.changed() => {
                        if res.is_ok() && *disc_rx.borrow() {
                            self.diagnostics.fail("disconnected", "receive", self.buffered(), "hardware_disconnected");
                            return Err(OnboardingError::state("hardware_disconnected"));
                        }
                        continue;
                    }
                    maybe_pkt = tokio::time::timeout(remaining, rx.recv()) => {
                        match maybe_pkt {
                            Ok(Some(p)) => p,
                            Ok(None) => {
                                self.diagnostics.fail("disconnected", "receive", self.buffered(), "hardware_disconnected");
                                return Err(OnboardingError::state("hardware_disconnected"));
                            }
                            Err(_) => {
                                let phase = if self.buffered() > 0 { "reassembly" } else { "receive" };
                                self.diagnostics.fail("timeout", phase, self.buffered(), "");
                                return Err(OnboardingError::onboarding("operation_timed_out"));
                            }
                        }
                    }
                }
            } else {
                let rx = self
                    .notify_rx
                    .as_mut()
                    .ok_or_else(|| OnboardingError::state("transport_not_open"))?;
                match tokio::time::timeout(remaining, rx.recv()).await {
                    Ok(Some(p)) => p,
                    Ok(None) => {
                        self.diagnostics.fail(
                            "disconnected",
                            "receive",
                            self.buffered(),
                            "hardware_disconnected",
                        );
                        return Err(OnboardingError::state("hardware_disconnected"));
                    }
                    Err(_) => {
                        let phase = if self.buffered() > 0 {
                            "reassembly"
                        } else {
                            "receive"
                        };
                        self.diagnostics
                            .fail("timeout", phase, self.buffered(), "");
                        return Err(OnboardingError::onboarding("operation_timed_out"));
                    }
                }
            };
            self.ingest_packet(pkt);
        }
    }

    pub fn take_notifications(&mut self) -> Vec<Frame> {
        self.drain_available_notifications();
        let mut taken = Vec::new();
        while let Some(QueueItem::Frame(f)) = self.queue.front() {
            if f.sof == NOTIFY {
                if let Some(QueueItem::Frame(frame)) = self.queue.pop_front() {
                    taken.push(frame);
                }
            } else {
                break;
            }
        }
        taken
    }

    pub fn assert_idle(&mut self) -> Result<(), OnboardingError> {
        self.drain_available_notifications();
        if let Some(ref f) = self.fault {
            return Err(OnboardingError::protocol(f.code));
        }
        if !self.queue.is_empty() {
            return Err(OnboardingError::protocol("unsolicited_response"));
        }
        self.stream.finish()?;
        self.packets.finish()?;
        Ok(())
    }

    /// Passive diagnostic observation after a timed-out step (records any late notification bytes).
    pub async fn observe_late_reply(&mut self, window: Duration) {
        if self.is_disconnected() {
            return;
        }
        let _ = self.diagnostics.record("late_window_start", &[]);
        let deadline = tokio::time::Instant::now() + window;
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline || self.is_disconnected() {
                break;
            }
            let remaining = deadline - now;
            if let Some(ref mut disc_rx) = self.disconnect_rx {
                if let Some(ref mut rx) = self.notify_rx {
                    tokio::select! {
                        biased;
                        res = disc_rx.changed() => {
                            if res.is_err() || *disc_rx.borrow() {
                                break;
                            }
                        }
                        pkt = tokio::time::timeout(remaining, rx.recv()) => {
                            match pkt {
                                Ok(Some(p)) => self.ingest_packet(p),
                                _ => break,
                            }
                        }
                    }
                } else {
                    break;
                }
            } else if let Some(ref mut rx) = self.notify_rx {
                match tokio::time::timeout(remaining, rx.recv()).await {
                    Ok(Some(p)) => self.ingest_packet(p),
                    _ => break,
                }
            } else {
                break;
            }
        }
        let _ = self.diagnostics.record("late_window_end", &[]);
    }

    pub async fn close(&mut self) -> Result<(), OnboardingError> {
        if !self.opened {
            return Ok(());
        }
        self.opened = false;
        let res = if self.is_disconnected() {
            let _ = self.diagnostics.record(
                "notify_release_skipped",
                &[("kind", Value::from("link_closed"))],
            );
            Ok(())
        } else {
            match tokio::time::timeout(self.timeout, self.backend.stop_notify()).await {
                Ok(Ok(())) => {
                    let _ = self.diagnostics.record("notify_released", &[]);
                    Ok(())
                }
                Ok(Err(err)) => {
                    let kind = if self.is_disconnected() {
                        "link_closed"
                    } else {
                        "link_open"
                    };
                    let _ = self.diagnostics.record(
                        "notify_release_failed",
                        &[
                            ("error", Value::from(err.code)),
                            ("kind", Value::from(kind)),
                        ],
                    );
                    Err(err)
                }
                Err(_) => {
                    let _ = self.diagnostics.record(
                        "notify_release_failed",
                        &[
                            ("error", Value::from("TimeoutError")),
                            ("kind", Value::from("link_open")),
                        ],
                    );
                    Err(OnboardingError::state("transport_cleanup_failed"))
                }
            }
        };
        self.notify_rx = None;
        self.stream.reset();
        self.packets.reset();
        self.queue.clear();
        self.fault = None;
        res
    }
}

pub const MAX_STRAY_NOTIFICATIONS: usize = 4;

pub struct SecureChannel {
    pub transport: GattTransport,
    pub session: crate::crypto::EncryptedSession,
}

impl SecureChannel {
    pub fn new(transport: GattTransport, session: crate::crypto::EncryptedSession) -> Self {
        Self { transport, session }
    }

    pub async fn authenticate(&mut self) -> Result<(), OnboardingError> {
        let res: Result<(), OnboardingError> = async {
            let challenge = self.session.begin()?;
            self.transport.send(&challenge).await?;
            let reply = self.transport.receive(None).await?;
            self.session.accept(&reply)?;
            self.transport.assert_idle()?;
            Ok(())
        }
        .await;
        if res.is_err() {
            self.session.close();
        }
        res
    }

    fn discard(&mut self, frames: Vec<Frame>) -> Result<(), OnboardingError> {
        for frame in frames {
            self.session.decrypt(&frame)?;
            let _ = self.transport.diagnostics.record(
                "notification_discarded",
                &[
                    ("sof", Value::from(frame.sof as u64)),
                    ("cmd", Value::from(frame.cmd as u64)),
                ],
            );
        }
        Ok(())
    }

    fn drain_then_assert_idle(&mut self) -> Result<(), OnboardingError> {
        let stray = self.transport.take_notifications();
        self.discard(stray)?;
        self.transport.assert_idle()
    }

    pub async fn request(
        &mut self,
        sof: u8,
        cmd: u8,
        data: &[u8],
        timeout: Option<Duration>,
    ) -> Result<Vec<u8>, OnboardingError> {
        let res: Result<Vec<u8>, OnboardingError> = async {
            let pre_stray = self.transport.take_notifications();
            self.discard(pre_stray)?;
            let plain_frame = Frame::new(sof, cmd, data.to_vec());
            let enc_frame = self.session.encrypt(&plain_frame)?;
            if sof == SET {
                let wire = enc_frame.encode()?;
                self.transport.backend.approve_set(sof, cmd, data, &wire)?;
            }
            self.transport.send(&enc_frame).await?;
            let mut raw = self.transport.receive(timeout).await?;
            for _ in 0..MAX_STRAY_NOTIFICATIONS {
                if raw.sof != NOTIFY || sof == NOTIFY {
                    break;
                }
                self.discard(vec![raw])?;
                raw = self.transport.receive(timeout).await?;
            }
            let reply = self.session.decrypt(&raw)?;
            if (reply.sof, reply.cmd) != (sof, cmd) {
                return Err(OnboardingError::protocol("unexpected_command_response"));
            }
            self.drain_then_assert_idle()?;
            Ok(reply.data)
        }
        .await;
        if res.is_err() {
            self.session.close();
        }
        res
    }

    pub async fn configure_wifi(
        &mut self,
        data: &[u8],
        timeout: Option<Duration>,
    ) -> Result<(), OnboardingError> {
        let res: Result<(), OnboardingError> = async {
            let pre_stray = self.transport.take_notifications();
            self.discard(pre_stray)?;
            let plain_frame = Frame::new(SET, 7, data.to_vec());
            let enc_frame = self.session.encrypt(&plain_frame)?;
            let wire = enc_frame.encode()?;
            self.transport.backend.approve_set(SET, 7, data, &wire)?;
            self.transport.send(&enc_frame).await?;
            let first_raw = self.transport.receive(timeout).await?;
            let first = self.session.decrypt(&first_raw)?;
            if !wifi_result(&first)? {
                let second_raw = self.transport.receive(timeout).await?;
                let second = self.session.decrypt(&second_raw)?;
                if !wifi_result(&second)? {
                    return Err(OnboardingError::protocol("wifi_final_result_required"));
                }
            }
            self.drain_then_assert_idle()?;
            Ok(())
        }
        .await;
        if res.is_err() {
            self.session.close();
        }
        res
    }

    pub async fn close(&mut self) -> Result<(), OnboardingError> {
        self.session.close();
        self.transport.close().await
    }
}
