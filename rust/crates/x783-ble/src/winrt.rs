//! Native Microsoft `windows` crate WinRT Bluetooth LE implementation (`Windows.Devices.Bluetooth`).
//!
//! Deliberately bypasses `btleplug` to guarantee deterministic COM RAII lifecycle control:
//! - Listen-only `BluetoothLEAdvertisementWatcher` with `BluetoothLEScanningMode::Passive`
//! - Explicit `GattClientCharacteristicConfigurationDescriptorValue::Notify` / `None`
//! - Mandatory `GattWriteOption::WriteWithResponse` on `FFE1`
//! - Explicit removal of `ValueChanged` & `ConnectionStatusChanged` tokens followed by
//!   `GattDeviceService::Close()`, `GattSession::Close()`, `BluetoothLEDevice::Close()`, and
//!   COM pointer drop so Windows releases the BLE link immediately instead of holding it >60 s.

#![cfg(windows)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use windows::Devices::Bluetooth::Advertisement::{
    BluetoothLEAdvertisementReceivedEventArgs, BluetoothLEAdvertisementWatcher,
    BluetoothLEScanningMode,
};
use windows::Devices::Bluetooth::GenericAttributeProfile::{
    GattCharacteristic, GattCharacteristicProperties,
    GattClientCharacteristicConfigurationDescriptorValue, GattCommunicationStatus,
    GattDeviceService, GattSession, GattSessionStatus, GattSessionStatusChangedEventArgs,
    GattValueChangedEventArgs, GattWriteOption,
};
use windows::Devices::Bluetooth::{
    BluetoothAdapter, BluetoothCacheMode, BluetoothConnectionStatus, BluetoothLEDevice,
};
use windows::Foundation::TypedEventHandler;
use windows::Storage::Streams::{DataReader, DataWriter, IBuffer};
use windows::core::GUID;

use crate::backend::{
    Advertisement, BleConnection, BleRadio, BoxFuture, ScanMode, WindowsLinkStatus,
    format_bluetooth_address,
};
use crate::error::BleError;

/// `0000ffe0-0000-1000-8000-00805f9b34fb`
pub const FFE0_GUID: GUID = GUID::from_u128(0x0000ffe0_0000_1000_8000_00805f9b34fb);
/// `0000ffe1-0000-1000-8000-00805f9b34fb`
pub const FFE1_GUID: GUID = GUID::from_u128(0x0000ffe1_0000_1000_8000_00805f9b34fb);

fn now_epoch_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

fn format_guid_lower(g: &GUID) -> String {
    format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        g.data1,
        g.data2,
        g.data3,
        g.data4[0],
        g.data4[1],
        g.data4[2],
        g.data4[3],
        g.data4[4],
        g.data4[5],
        g.data4[6],
        g.data4[7],
    )
}

fn map_win_err(ctx: &str, err: windows::core::Error) -> BleError {
    BleError::gatt_hr(err.code().0, format!("{ctx}: {}", err.message()))
}

fn ibuffer_to_vec(buf: &IBuffer) -> Result<Vec<u8>, BleError> {
    let len = buf
        .Length()
        .map_err(|e| map_win_err("IBuffer::Length", e))? as usize;
    if len == 0 {
        return Ok(Vec::new());
    }
    let reader = DataReader::FromBuffer(buf).map_err(|e| map_win_err("DataReader::FromBuffer", e))?;
    let mut bytes = vec![0u8; len];
    reader
        .ReadBytes(&mut bytes)
        .map_err(|e| map_win_err("DataReader::ReadBytes", e))?;
    Ok(bytes)
}

fn vec_to_ibuffer(data: &[u8]) -> Result<IBuffer, BleError> {
    let writer = DataWriter::new().map_err(|e| map_win_err("DataWriter::new", e))?;
    writer
        .WriteBytes(data)
        .map_err(|e| map_win_err("DataWriter::WriteBytes", e))?;
    writer
        .DetachBuffer()
        .map_err(|e| map_win_err("DataWriter::DetachBuffer", e))
}

struct WinRtHandles {
    device: Option<BluetoothLEDevice>,
    session: Option<GattSession>,
    service: Option<GattDeviceService>,
    characteristic: Option<GattCharacteristic>,
    conn_token: Option<i64>,
    sess_token: Option<i64>,
    notify_token: Option<i64>,
}

/// Live WinRT GATT connection with deterministic COM teardown on `disconnect_and_release()` / `Drop`.
pub struct WinRtConnection {
    address: String,
    mtu: u16,
    connected: Arc<AtomicBool>,
    disconnect_rx: watch::Receiver<bool>,
    handles: Mutex<WinRtHandles>,
}

// WinRT agile COM objects (`BluetoothLEDevice`, `GattDeviceService`, `GattCharacteristic`,
// `GattSession`) are thread-safe (`MarshalingType.Agile`). Access to our mutable container is
// strictly serialized under `Mutex<WinRtHandles>`.
unsafe impl Send for WinRtConnection {}
unsafe impl Sync for WinRtConnection {}

impl WinRtConnection {
    fn detach_events_and_release_session(&self) {
        self.connected.store(false, Ordering::SeqCst);
        let mut h = self.handles.lock().unwrap_or_else(|e| e.into_inner());
        let notify_tok = h.notify_token.take();
        if let (Some(ch), Some(tok)) = (h.characteristic.as_ref(), notify_tok) {
            let _ = ch.RemoveValueChanged(tok);
        }
        let conn_tok = h.conn_token.take();
        if let (Some(dev), Some(tok)) = (h.device.as_ref(), conn_tok) {
            let _ = dev.RemoveConnectionStatusChanged(tok);
        }
        let sess_tok = h.sess_token.take();
        if let (Some(sess), Some(tok)) = (h.session.as_ref(), sess_tok) {
            let _ = sess.RemoveSessionStatusChanged(tok);
        }
        if let Some(sess) = h.session.as_ref() {
            let _ = sess.SetMaintainConnection(false);
        }
    }

    fn close_all_handles(&self) {
        self.detach_events_and_release_session();
        let mut h = self.handles.lock().unwrap_or_else(|e| e.into_inner());
        // Drop characteristic BEFORE closing service -> session -> device.
        h.characteristic.take();
        if let Some(svc) = h.service.take() {
            let _ = svc.Close();
        }
        if let Some(sess) = h.session.take() {
            let _ = sess.Close();
        }
        if let Some(dev) = h.device.take() {
            let _ = dev.Close();
        }
    }
}

impl Drop for WinRtConnection {
    fn drop(&mut self) {
        self.close_all_handles();
    }
}

impl BleConnection for WinRtConnection {
    fn address(&self) -> &str {
        &self.address
    }

    fn mtu(&self) -> u16 {
        self.mtu
    }

    fn is_connected(&self) -> bool {
        if !self.connected.load(Ordering::SeqCst) {
            return false;
        }
        let h = self.handles.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sess) = h.session.as_ref()
            && let Ok(st) = sess.SessionStatus()
        {
            return st == GattSessionStatus::Active;
        }
        match h.device.as_ref() {
            Some(dev) => dev
                .ConnectionStatus()
                .map(|s| s == BluetoothConnectionStatus::Connected)
                .unwrap_or(false),
            None => false,
        }
    }

    fn subscribe_disconnect(&self) -> watch::Receiver<bool> {
        self.disconnect_rx.clone()
    }

    fn start_notify(&self) -> BoxFuture<'_, Result<mpsc::UnboundedReceiver<Vec<u8>>, BleError>> {
        Box::pin(async move {
            let (rx, ch, cccd_op) = {
                let ch = {
                    let h = self.handles.lock().unwrap_or_else(|e| e.into_inner());
                    h.characteristic
                        .clone()
                        .ok_or_else(|| BleError::LinkLost("FFE1 characteristic closed".into()))?
                };

                let props = ch
                    .CharacteristicProperties()
                    .map_err(|e| map_win_err("CharacteristicProperties", e))?;
                if (props.0 & GattCharacteristicProperties::Notify.0) == 0 {
                    return Err(BleError::gatt(
                        "FFE1 characteristic missing or not notifiable",
                    ));
                }

                let (tx, rx) = mpsc::unbounded_channel();
                let handler =
                    TypedEventHandler::<GattCharacteristic, GattValueChangedEventArgs>::new(
                        move |_sender, args| {
                            if let Some(args) = args.as_ref()
                                && let Ok(buf) = args.CharacteristicValue()
                                && let Ok(bytes) = ibuffer_to_vec(&buf)
                            {
                                let _ = tx.send(bytes);
                            }
                            Ok(())
                        },
                    );
                let tok = ch
                    .ValueChanged(&handler)
                    .map_err(|e| map_win_err("FFE1::ValueChanged", e))?;
                drop(handler);
                {
                    let mut h = self.handles.lock().unwrap_or_else(|e| e.into_inner());
                    h.notify_token = Some(tok);
                }

                let cccd_op = ch
                    .WriteClientCharacteristicConfigurationDescriptorAsync(
                        GattClientCharacteristicConfigurationDescriptorValue::Notify,
                    )
                    .map_err(|e| map_win_err("WriteCCCD(Notify)", e))?;
                (rx, ch, cccd_op)
            };

            let status = cccd_op
                .await
                .map_err(|e| map_win_err("WriteCCCD(Notify).await", e))?;

            if status != GattCommunicationStatus::Success {
                let mut h = self.handles.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(t) = h.notify_token.take() {
                    let _ = ch.RemoveValueChanged(t);
                }
                return Err(BleError::gatt(format!(
                    "failed to enable FFE1 notifications (status {:?})",
                    status
                )));
            }
            Ok(rx)
        })
    }

    fn stop_notify(&self) -> BoxFuture<'_, Result<(), BleError>> {
        Box::pin(async move {
            let op = {
                let ch = {
                    let mut h = self.handles.lock().unwrap_or_else(|e| e.into_inner());
                    let tok = h.notify_token.take();
                    if let (Some(c), Some(tok)) = (h.characteristic.as_ref(), tok) {
                        let _ = c.RemoveValueChanged(tok);
                    }
                    h.characteristic.clone()
                };
                match ch {
                    Some(c) => Some(
                        c.WriteClientCharacteristicConfigurationDescriptorAsync(
                            GattClientCharacteristicConfigurationDescriptorValue::None,
                        )
                        .map_err(|e| map_win_err("WriteCCCD(None)", e))?,
                    ),
                    None => None,
                }
            };
            if let Some(op) = op {
                let _ = op.await;
            }
            Ok(())
        })
    }

    fn write_with_response<'a>(&'a self, data: &'a [u8]) -> BoxFuture<'a, Result<(), BleError>> {
        Box::pin(async move {
            let write_op = {
                let ch = {
                    let h = self.handles.lock().unwrap_or_else(|e| e.into_inner());
                    h.characteristic
                        .clone()
                        .ok_or_else(|| BleError::LinkLost("FFE1 characteristic closed".into()))?
                };
                let buf = vec_to_ibuffer(data)?;
                ch.WriteValueWithResultAndOptionAsync(&buf, GattWriteOption::WriteWithResponse)
                    .map_err(|e| map_win_err("WriteValueWithResultAndOptionAsync", e))?
            };
            let res = write_op
                .await
                .map_err(|e| map_win_err("WriteValueWithResultAndOptionAsync.await", e))?;
            let status = res
                .Status()
                .map_err(|e| map_win_err("GattWriteResult::Status", e))?;
            if status != GattCommunicationStatus::Success {
                return Err(BleError::gatt(format!(
                    "FFE1 write failed (status {:?})",
                    status
                )));
            }
            Ok(())
        })
    }

    fn disconnect_and_release(&self) -> BoxFuture<'_, Result<(), BleError>> {
        Box::pin(async move {
            self.detach_events_and_release_session();
            // Brief settle before GattDeviceService::Close() prevents rare WinRT BT stack hangs.
            tokio::time::sleep(Duration::from_millis(100)).await;
            self.close_all_handles();
            Ok(())
        })
    }
}

/// Production Windows WinRT Bluetooth LE radio backend.
///
/// Allocates zero WinRT objects at construction time so tray-resident RAM and cold startup remain
/// unaffected when running in Cloud mode or idle.
#[derive(Debug, Default, Clone)]
pub struct WinRtBleRadio;

impl WinRtBleRadio {
    pub fn new() -> Self {
        Self
    }
}

impl BleRadio for WinRtBleRadio {
    fn adapter_le_supported(&self) -> BoxFuture<'_, Result<bool, BleError>> {
        Box::pin(async move {
            let adapter = match BluetoothAdapter::GetDefaultAsync()
                .map_err(|e| map_win_err("BluetoothAdapter::GetDefaultAsync", e))?
                .await
            {
                Ok(a) => a,
                Err(_) => return Ok(false),
            };
            let le = adapter
                .IsLowEnergySupported()
                .map_err(|e| map_win_err("IsLowEnergySupported", e))?;
            Ok(le)
        })
    }

    fn watch_advertisements(
        &self,
        mode: ScanMode,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<mpsc::UnboundedReceiver<Advertisement>, BleError>> {
        Box::pin(async move {
            let watcher = BluetoothLEAdvertisementWatcher::new()
                .map_err(|e| map_win_err("BluetoothLEAdvertisementWatcher::new", e))?;
            let scan_mode = match mode {
                ScanMode::Passive => BluetoothLEScanningMode::Passive,
                ScanMode::Active => BluetoothLEScanningMode::Active,
            };
            watcher
                .SetScanningMode(scan_mode)
                .map_err(|e| map_win_err("SetScanningMode", e))?;

            let (tx, rx) = mpsc::unbounded_channel();
            let tx_cb = tx.clone();
            let handler = TypedEventHandler::<
                BluetoothLEAdvertisementWatcher,
                BluetoothLEAdvertisementReceivedEventArgs,
            >::new(move |_sender, args| {
                let Some(args) = args.as_ref() else {
                    return Ok(());
                };
                let bt_addr = args.BluetoothAddress().unwrap_or(0);
                let rssi = args.RawSignalStrengthInDBm().ok();
                let mut name: Option<String> = None;
                let mut service_uuids: Vec<String> = Vec::new();
                let mut manufacturer_data: BTreeMap<u16, Vec<u8>> = BTreeMap::new();

                if let Ok(adv) = args.Advertisement() {
                    if let Ok(local) = adv.LocalName() {
                        let s = local.to_string();
                        if !s.is_empty() {
                            name = Some(s);
                        }
                    }
                    if let Ok(uuids) = adv.ServiceUuids()
                        && let Ok(n) = uuids.Size()
                    {
                        for i in 0..n {
                            if let Ok(g) = uuids.GetAt(i) {
                                service_uuids.push(format_guid_lower(&g));
                            }
                        }
                    }
                    if let Ok(mfrs) = adv.ManufacturerData()
                        && let Ok(n) = mfrs.Size()
                    {
                        for i in 0..n {
                            if let Ok(item) = mfrs.GetAt(i)
                                && let Ok(cid) = item.CompanyId()
                                && let Ok(buf) = item.Data()
                                && let Ok(bytes) = ibuffer_to_vec(&buf)
                            {
                                manufacturer_data.insert(cid, bytes);
                            }
                        }
                    }
                }

                let _ = tx_cb.send(Advertisement {
                    address: format_bluetooth_address(bt_addr),
                    bluetooth_address: bt_addr,
                    name,
                    rssi,
                    service_uuids,
                    manufacturer_data,
                    timestamp: now_epoch_s(),
                });
                Ok(())
            });

            let token = watcher
                .Received(&handler)
                .map_err(|e| map_win_err("watcher::Received", e))?;
            watcher
                .Start()
                .map_err(|e| map_win_err("watcher::Start", e))?;

            // Spawn a lightweight watcher guard that deterministically stops & unregisters the
            // WinRT watcher as soon as `cancel` fires or the caller drops `rx`.
            tokio::spawn(async move {
                tokio::select! {
                    _ = cancel.cancelled() => {}
                    _ = tx.closed() => {}
                }
                let _ = watcher.Stop();
                let _ = watcher.RemoveReceived(token);
                drop(watcher);
            });

            Ok(rx)
        })
    }

    fn connect<'a>(
        &'a self,
        bluetooth_address: u64,
        address_str: &'a str,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<Arc<dyn BleConnection>, BleError>> {
        let addr_owned = address_str.to_ascii_uppercase();
        Box::pin(async move {
            let fut = async {
                let device = BluetoothLEDevice::FromBluetoothAddressAsync(bluetooth_address)
                    .map_err(|e| map_win_err("FromBluetoothAddressAsync", e))?
                    .await
                    .map_err(|e| map_win_err("FromBluetoothAddressAsync.await", e))?;

                // Establish GattSession with MaintainConnection = true BEFORE GATT discovery
                // (Windows WinRT owns the BLE link through GattSession, not BluetoothLEDevice alone).
                let dev_id = device
                    .BluetoothDeviceId()
                    .map_err(|e| {
                        let _ = device.Close();
                        map_win_err("BluetoothDeviceId", e)
                    })?;
                let session = GattSession::FromDeviceIdAsync(&dev_id)
                    .map_err(|e| {
                        let _ = device.Close();
                        map_win_err("GattSession::FromDeviceIdAsync", e)
                    })?
                    .await
                    .map_err(|e| {
                        let _ = device.Close();
                        map_win_err("GattSession::FromDeviceIdAsync.await", e)
                    })?;

                let connected = Arc::new(AtomicBool::new(false));
                let (disconnect_tx, disconnect_rx) = watch::channel(false);
                let (active_tx, mut active_rx) = watch::channel(
                    session
                        .SessionStatus()
                        .map(|s| s == GattSessionStatus::Active)
                        .unwrap_or(false),
                );
                let sess_token = {
                    let conn_flag = connected.clone();
                    let disc_tx = disconnect_tx.clone();
                    let sess_handler = TypedEventHandler::<
                        GattSession,
                        GattSessionStatusChangedEventArgs,
                    >::new(move |_sender, args| {
                        if let Some(args) = args.as_ref()
                            && let Ok(st) = args.Status()
                        {
                            if st == GattSessionStatus::Active {
                                let _ = active_tx.send(true);
                            } else if st == GattSessionStatus::Closed
                                && conn_flag.swap(false, Ordering::SeqCst)
                            {
                                let _ = disc_tx.send(true);
                            }
                        }
                        Ok(())
                    });
                    session.SessionStatusChanged(&sess_handler).ok()
                };

                let _ = session.SetMaintainConnection(true);

                let cleanup_sess_dev = |sess: &GattSession, tok: Option<i64>, dev: &BluetoothLEDevice| {
                    if let Some(t) = tok {
                        let _ = sess.RemoveSessionStatusChanged(t);
                    }
                    let _ = sess.SetMaintainConnection(false);
                    let _ = sess.Close();
                    let _ = dev.Close();
                };

                let svcs_res = device
                    .GetGattServicesForUuidWithCacheModeAsync(FFE0_GUID, BluetoothCacheMode::Uncached)
                    .map_err(|e| {
                        cleanup_sess_dev(&session, sess_token, &device);
                        map_win_err("GetGattServicesForUuidAsync", e)
                    })?
                    .await
                    .map_err(|e| {
                        cleanup_sess_dev(&session, sess_token, &device);
                        map_win_err("GetGattServicesForUuidAsync.await", e)
                    })?;
                let service = {
                    let st = svcs_res
                        .Status()
                        .map_err(|e| {
                            cleanup_sess_dev(&session, sess_token, &device);
                            map_win_err("Services::Status", e)
                        })?;
                    if st != GattCommunicationStatus::Success {
                        let proto_err = svcs_res.ProtocolError().ok().and_then(|v| v.Value().ok());
                        cleanup_sess_dev(&session, sess_token, &device);
                        return Err(BleError::gatt(format!(
                            "GATT service FFE0 discovery failed (status={st:?}, protocol_error={proto_err:?})"
                        )));
                    }
                    let svcs = svcs_res
                        .Services()
                        .map_err(|e| {
                            cleanup_sess_dev(&session, sess_token, &device);
                            map_win_err("Services", e)
                        })?;
                    if svcs.Size().unwrap_or(0) == 0 {
                        cleanup_sess_dev(&session, sess_token, &device);
                        return Err(BleError::gatt("FFE0 service not found on charger"));
                    }
                    svcs.GetAt(0).map_err(|e| {
                        cleanup_sess_dev(&session, sess_token, &device);
                        map_win_err("Services::GetAt(0)", e)
                    })?
                };
                drop(svcs_res);

                let chars_res = service
                    .GetCharacteristicsForUuidWithCacheModeAsync(
                        FFE1_GUID,
                        BluetoothCacheMode::Uncached,
                    )
                    .map_err(|e| {
                        let _ = service.Close();
                        cleanup_sess_dev(&session, sess_token, &device);
                        map_win_err("GetCharacteristicsForUuidAsync", e)
                    })?
                    .await
                    .map_err(|e| {
                        let _ = service.Close();
                        cleanup_sess_dev(&session, sess_token, &device);
                        map_win_err("GetCharacteristicsForUuidAsync.await", e)
                    })?;
                let characteristic = {
                    let st = chars_res
                        .Status()
                        .map_err(|e| {
                            let _ = service.Close();
                            cleanup_sess_dev(&session, sess_token, &device);
                            map_win_err("Characteristics::Status", e)
                        })?;
                    if st != GattCommunicationStatus::Success {
                        let proto_err = chars_res.ProtocolError().ok().and_then(|v| v.Value().ok());
                        let _ = service.Close();
                        cleanup_sess_dev(&session, sess_token, &device);
                        return Err(BleError::gatt(format!(
                            "FFE1 characteristic discovery failed (status={st:?}, protocol_error={proto_err:?})"
                        )));
                    }
                    let chars = chars_res
                        .Characteristics()
                        .map_err(|e| {
                            let _ = service.Close();
                            cleanup_sess_dev(&session, sess_token, &device);
                            map_win_err("Characteristics", e)
                        })?;
                    if chars.Size().unwrap_or(0) == 0 {
                        let _ = service.Close();
                        cleanup_sess_dev(&session, sess_token, &device);
                        return Err(BleError::gatt(
                            "FFE1 characteristic missing or not notifiable",
                        ));
                    }
                    let characteristic = chars.GetAt(0).map_err(|e| {
                        let _ = service.Close();
                        cleanup_sess_dev(&session, sess_token, &device);
                        map_win_err("Characteristics::GetAt(0)", e)
                    })?;
                    let props = characteristic.CharacteristicProperties().map_err(|e| {
                        let _ = service.Close();
                        cleanup_sess_dev(&session, sess_token, &device);
                        map_win_err("CharacteristicProperties", e)
                    })?;
                    if (props.0 & GattCharacteristicProperties::Notify.0) == 0 {
                        let _ = service.Close();
                        cleanup_sess_dev(&session, sess_token, &device);
                        return Err(BleError::gatt(
                            "FFE1 characteristic missing or not notifiable",
                        ));
                    }
                    characteristic
                };
                drop(chars_res);

                // Wait briefly for GattSession to report Active if it hasn't transitioned yet.
                if !*active_rx.borrow() {
                    let _ = tokio::time::timeout(Duration::from_secs(3), async {
                        while !*active_rx.borrow() {
                            if active_rx.changed().await.is_err() {
                                break;
                            }
                        }
                    })
                    .await;
                }

                let mtu = session.MaxPduSize().unwrap_or(23);
                connected.store(true, Ordering::SeqCst);

                let conn_token = {
                    let connected_cb = connected.clone();
                    let disc_tx = disconnect_tx.clone();
                    let conn_handler = TypedEventHandler::<
                        BluetoothLEDevice,
                        windows::core::IInspectable,
                    >::new(move |sender, _| {
                        if let Some(dev) = sender.as_ref()
                            && let Ok(st) = dev.ConnectionStatus()
                            && st == BluetoothConnectionStatus::Disconnected
                            && connected_cb.swap(false, Ordering::SeqCst)
                        {
                            let _ = disc_tx.send(true);
                        }
                        Ok(())
                    });
                    device.ConnectionStatusChanged(&conn_handler).ok()
                };

                let conn: Arc<dyn BleConnection> = Arc::new(WinRtConnection {
                    address: addr_owned,
                    mtu,
                    connected,
                    disconnect_rx,
                    handles: Mutex::new(WinRtHandles {
                        device: Some(device),
                        session: Some(session),
                        service: Some(service),
                        characteristic: Some(characteristic),
                        conn_token,
                        sess_token,
                        notify_token: None,
                    }),
                });
                Ok(conn)
            };

            match tokio::time::timeout(timeout, fut).await {
                Ok(res) => res,
                Err(_) => Err(BleError::Timeout(format!(
                    "Bluetooth connect timed out after {:.0} s",
                    timeout.as_secs_f64()
                ))),
            }
        })
    }

    fn windows_link_status(&self, bluetooth_address: u64) -> BoxFuture<'_, WindowsLinkStatus> {
        Box::pin(async move {
            let fut = async {
                let op = BluetoothLEDevice::FromBluetoothAddressAsync(bluetooth_address).ok()?;
                let dev = op.await.ok()?;
                let status = dev.ConnectionStatus().ok();
                let _ = dev.Close();
                drop(dev);
                status
            };
            match tokio::time::timeout(Duration::from_secs(3), fut).await {
                Ok(Some(BluetoothConnectionStatus::Connected)) => WindowsLinkStatus::Connected,
                Ok(Some(BluetoothConnectionStatus::Disconnected)) => {
                    WindowsLinkStatus::Disconnected
                }
                _ => WindowsLinkStatus::Unknown,
            }
        })
    }
}
