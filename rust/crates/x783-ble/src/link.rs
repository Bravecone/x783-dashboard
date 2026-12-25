//! Frame-level X783 GATT link (`desktop/x783_dashboard/link.py`).
//!
//! Wraps a [`BleConnection`] with:
//! - Background ATT notification reassembly (`x783_protocol::Reassembler`)
//! - Strict CRC-16/MODBUS validation and discarded-byte / bad-CRC counters
//! - Single in-flight request serialization (`tokio::sync::Mutex`)
//! - Strict `(sof, cmd)` reply correlation
//! - Unsolicited `EE 01` (brightness) and `EE 07` (picture status) dispatch
//! - Release-build hard-denial of `SET 03` remote factory reset

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::task::JoinHandle;
use x783_protocol::{
    Frame, NOTIFY_BRIGHTNESS_CHANGE, NOTIFY_PIC_STATUS, Reassembler, SET_FACTORY_RESET,
    SOF_NOTIFY, SOF_QUERY, SOF_SET, build_allowed_query, parse_brightness_notify, parse_pic_status,
};

use crate::backend::BleConnection;
use crate::error::BleError;

pub const DEFAULT_QUERY_TIMEOUT: Duration = Duration::from_secs(4);
pub const DEFAULT_MODE_ACK_TIMEOUT: Duration = Duration::from_secs(5);
pub const STOP_NOTIFY_INNER_TIMEOUT: Duration = Duration::from_secs(5);

fn now_epoch_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Frame & unsolicited notifications emitted upward by [`ChargerLink`].
#[derive(Debug, Clone)]
pub enum LinkCallbackEvent {
    Frame {
        dir: &'static str,
        raw_hex: String,
        note: String,
        ts: f64,
    },
    BrightnessReport {
        level: u8,
        ts: f64,
    },
    PictureStatus {
        ok: bool,
        ts: f64,
    },
}

/// Live link telemetry counters matching `ChargerLink` diagnostics.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LinkStats {
    pub frames_rx: u64,
    pub frames_bad_crc: u64,
    pub frames_unexpected: u64,
    pub bytes_discarded: u64,
}

struct PendingWaiter {
    expected: (u8, u8),
    tx: oneshot::Sender<Result<Frame, BleError>>,
}

struct SharedLinkState {
    pending: std::sync::Mutex<Option<PendingWaiter>>,
    frames_rx: AtomicU64,
    frames_bad_crc: AtomicU64,
    frames_unexpected: AtomicU64,
    bytes_discarded: AtomicU64,
}

/// Serialized X783 frame link over a single [`BleConnection`].
pub struct ChargerLink {
    conn: Arc<dyn BleConnection>,
    io_lock: Mutex<()>,
    shared: Arc<SharedLinkState>,
    cb_tx: mpsc::UnboundedSender<LinkCallbackEvent>,
    reader_task: Mutex<Option<JoinHandle<()>>>,
}

impl ChargerLink {
    /// Start GATT notifications on `FFE1` and spawn the notification reassembler task.
    pub async fn start(
        conn: Arc<dyn BleConnection>,
        cb_tx: mpsc::UnboundedSender<LinkCallbackEvent>,
    ) -> Result<Self, BleError> {
        let mut notify_rx = conn.start_notify().await?;
        let shared = Arc::new(SharedLinkState {
            pending: std::sync::Mutex::new(None),
            frames_rx: AtomicU64::new(0),
            frames_bad_crc: AtomicU64::new(0),
            frames_unexpected: AtomicU64::new(0),
            bytes_discarded: AtomicU64::new(0),
        });
        let shared_task = shared.clone();
        let cb_task = cb_tx.clone();

        let handle = tokio::spawn(async move {
            let mut reasm = Reassembler::new();
            while let Some(chunk) = notify_rx.recv().await {
                let prev_discard = reasm.bytes_discarded();
                let frames = reasm.feed(&chunk);
                let delta_discard = reasm.bytes_discarded().saturating_sub(prev_discard);
                if delta_discard > 0 {
                    shared_task
                        .bytes_discarded
                        .fetch_add(delta_discard as u64, Ordering::Relaxed);
                }
                let ts = now_epoch_s();
                for frame in frames {
                    shared_task.frames_rx.fetch_add(1, Ordering::Relaxed);
                    if !frame.crc_ok {
                        shared_task.frames_bad_crc.fetch_add(1, Ordering::Relaxed);
                        let _ = cb_task.send(LinkCallbackEvent::Frame {
                            dir: "rx",
                            raw_hex: frame.raw_hex(),
                            note: "CRC mismatch - discarded".into(),
                            ts,
                        });
                        continue;
                    }

                    // Match strictly against single pending (sof, cmd) waiter.
                    let matched = {
                        let mut guard = shared_task
                            .pending
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if guard
                            .as_ref()
                            .is_some_and(|p| p.expected == (frame.sof, frame.cmd))
                        {
                            guard.take()
                        } else {
                            None
                        }
                    };

                    if let Some(waiter) = matched {
                        let _ = cb_task.send(LinkCallbackEvent::Frame {
                            dir: "rx",
                            raw_hex: frame.raw_hex(),
                            note: frame.summary(),
                            ts,
                        });
                        let _ = waiter.tx.send(Ok(frame));
                    } else {
                        shared_task
                            .frames_unexpected
                            .fetch_add(1, Ordering::Relaxed);
                        let _ = cb_task.send(LinkCallbackEvent::Frame {
                            dir: "rx",
                            raw_hex: frame.raw_hex(),
                            note: format!("unsolicited: {}", frame.summary()),
                            ts,
                        });
                        if frame.sof == SOF_NOTIFY {
                            if frame.cmd == NOTIFY_BRIGHTNESS_CHANGE {
                                if let Some(lvl) = parse_brightness_notify(&frame) {
                                    let _ = cb_task.send(LinkCallbackEvent::BrightnessReport {
                                        level: lvl,
                                        ts,
                                    });
                                }
                            } else if frame.cmd == NOTIFY_PIC_STATUS
                                && let Some(ok) = parse_pic_status(&frame)
                            {
                                let _ = cb_task.send(LinkCallbackEvent::PictureStatus { ok, ts });
                            }
                        }
                    }
                }
            }
            // Notification stream ended: wake any pending waiter with LinkLost.
            let mut guard = shared_task
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(waiter) = guard.take() {
                let _ = waiter
                    .tx
                    .send(Err(BleError::LinkLost("notification stream closed".into())));
            }
        });

        Ok(Self {
            conn,
            io_lock: Mutex::new(()),
            shared,
            cb_tx,
            reader_task: Mutex::new(Some(handle)),
        })
    }

    pub fn stats(&self) -> LinkStats {
        LinkStats {
            frames_rx: self.shared.frames_rx.load(Ordering::Relaxed),
            frames_bad_crc: self.shared.frames_bad_crc.load(Ordering::Relaxed),
            frames_unexpected: self.shared.frames_unexpected.load(Ordering::Relaxed),
            bytes_discarded: self.shared.bytes_discarded.load(Ordering::Relaxed),
        }
    }

    pub fn is_connected(&self) -> bool {
        self.conn.is_connected()
    }

    pub fn mtu(&self) -> u16 {
        self.conn.mtu()
    }

    /// Execute an authorized read-only query (`AA 01` or `AA 06` only).
    pub async fn query(&self, cmd: u8, timeout: Duration) -> Result<Frame, BleError> {
        let raw = build_allowed_query(cmd)?;
        self.exchange(&raw, (SOF_QUERY, cmd), format!("query 0x{cmd:02X}"), timeout)
            .await
    }

    /// Send a validated `SET` frame (refuses `SET 03` factory reset unconditionally).
    pub async fn set_raw(
        &self,
        frame: &[u8],
        cmd: u8,
        note: impl Into<String>,
        timeout: Duration,
    ) -> Result<Frame, BleError> {
        if cmd == SET_FACTORY_RESET {
            return Err(BleError::NotAuthorized(
                "SET 03 factory reset is forbidden via set_raw".into(),
            ));
        }
        self.exchange(frame, (SOF_SET, cmd), note.into(), timeout)
            .await
    }

    /// Execute `SET 03` factory reset ONLY in debug builds when explicitly enabled by
    /// `X783_RESET_TEST=bluetooth`. Release builds ALWAYS refuse before touching the link.
    pub async fn factory_reset<F>(
        &self,
        frame: &[u8],
        timeout: Duration,
        boundary: F,
    ) -> Result<Frame, BleError>
    where
        F: FnOnce() -> Result<(), BleError>,
    {
        #[cfg(not(debug_assertions))]
        {
            let _ = (frame, timeout, boundary);
            Err(BleError::NotAuthorized(
                "remote factory reset is disabled in release builds".into(),
            ))
        }

        #[cfg(debug_assertions)]
        {
            x783_core::journal::require_reset_enabled("bluetooth")
                .map_err(|e| BleError::NotAuthorized(e.to_string()))?;

            let _guard = self.io_lock.lock().await;
            if !self.conn.is_connected() {
                return Err(BleError::LinkLost(
                    "not connected before factory reset".into(),
                ));
            }
            let (tx, mut rx) = oneshot::channel();
            {
                let mut p = self
                    .shared
                    .pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                *p = Some(PendingWaiter {
                    expected: (SOF_SET, SET_FACTORY_RESET),
                    tx,
                });
            }

            // Final authorization & mark_sent boundary immediately before single write.
            if let Err(e) = boundary() {
                let mut p = self
                    .shared
                    .pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                p.take();
                return Err(e);
            }

            let _ = self.cb_tx.send(LinkCallbackEvent::Frame {
                dir: "tx",
                raw_hex: hex::encode(frame),
                note: "SET 03 factory reset".into(),
                ts: now_epoch_s(),
            });

            // Immediate charger reboot race (`link.py:129-134`): if write errors AFTER ACK
            // already arrived in `rx`, still return that ACK!
            let write_res = self.conn.write_with_response(frame).await;
            if let Err(write_err) = write_res {
                if let Ok(ack) = rx.try_recv() {
                    return ack;
                }
                let mut p = self
                    .shared
                    .pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                p.take();
                return Err(write_err);
            }

            match tokio::time::timeout(timeout, rx).await {
                Ok(Ok(res)) => res,
                Ok(Err(_)) => Err(BleError::LinkLost("waiter dropped".into())),
                Err(_) => {
                    let mut p = self
                        .shared
                        .pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    p.take();
                    Err(BleError::Timeout("factory reset ack timed out".into()))
                }
            }
        }
    }

    async fn exchange(
        &self,
        frame: &[u8],
        expected: (u8, u8),
        note: String,
        timeout: Duration,
    ) -> Result<Frame, BleError> {
        let _guard = self.io_lock.lock().await;
        if !self.conn.is_connected() {
            return Err(BleError::LinkLost("connection is not open".into()));
        }
        let (tx, rx) = oneshot::channel();
        {
            let mut p = self
                .shared
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *p = Some(PendingWaiter { expected, tx });
        }

        let _ = self.cb_tx.send(LinkCallbackEvent::Frame {
            dir: "tx",
            raw_hex: hex::encode(frame),
            note,
            ts: now_epoch_s(),
        });

        if let Err(e) = self.conn.write_with_response(frame).await {
            let mut p = self
                .shared
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            p.take();
            return Err(e);
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(BleError::LinkLost("waiter dropped".into())),
            Err(_) => {
                let mut p = self
                    .shared
                    .pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                p.take();
                Err(BleError::Timeout(format!(
                    "no {:02X} {:02X} reply within {:.1}s",
                    expected.0,
                    expected.1,
                    timeout.as_secs_f64()
                )))
            }
        }
    }

    /// Unsubscribe notifications (CCCD = `None`), stop reader task, and fail any pending request.
    pub async fn stop(&self) {
        let _ = tokio::time::timeout(STOP_NOTIFY_INNER_TIMEOUT, self.conn.stop_notify()).await;
        {
            let mut p = self
                .shared
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(waiter) = p.take() {
                let _ = waiter
                    .tx
                    .send(Err(BleError::LinkLost("link stopped".into())));
            }
        }
        if let Some(handle) = self.reader_task.lock().await.take() {
            handle.abort();
            let _ = handle.await;
        }
    }
}
