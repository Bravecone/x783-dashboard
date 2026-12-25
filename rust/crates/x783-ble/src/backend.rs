//! Mockable async Bluetooth LE radio and GATT connection traits.
//!
//! All engine, probe, scanner, and verification logic operates exclusively through [`BleRadio`]
//! and [`BleConnection`], allowing complete offline test coverage with mocked GATT peers while
//! production binds directly to [`crate::winrt::WinRtBleRadio`].

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::error::BleError;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Advertisement scanning mode.
///
/// Listen-only passive probes and link-release verification MUST always use [`ScanMode::Passive`],
/// which sends zero packets (`SCAN_REQ` is never transmitted).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanMode {
    Passive,
    Active,
}

/// One received BLE advertisement packet.
#[derive(Debug, Clone, PartialEq)]
pub struct Advertisement {
    /// Canonical colon-separated uppercase MAC (`AA:BB:CC:DD:EE:FF`).
    pub address: String,
    /// Raw 48-bit Bluetooth address integer used by WinRT (`BluetoothLEDevice::FromBluetoothAddressAsync`).
    pub bluetooth_address: u64,
    pub name: Option<String>,
    pub rssi: Option<i16>,
    pub service_uuids: Vec<String>,
    /// Manufacturer-specific data keyed by company ID (`0xA60F` WinRT LE order or `0x0FA6` BE).
    pub manufacturer_data: BTreeMap<u16, Vec<u8>>,
    pub timestamp: f64,
}

/// Diagnostic result of querying Windows' cached connection status for a target address.
///
/// **Safety rule (`monitor.py:241-246`):** NEVER query this during disconnect link-release
/// verification or passive availability probes—creating a `BluetoothLEDevice` handle holds a
/// recently closed Windows BLE link alive for >60 s. Only use on discovery scan timeout misses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsLinkStatus {
    Connected,
    Disconnected,
    Unknown,
}

impl WindowsLinkStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Connected => "connected",
            Self::Disconnected => "disconnected",
            Self::Unknown => "unknown",
        }
    }
}

/// Parse a canonical or hyphenated BLE MAC string (`AA:BB:CC:DD:EE:FF`) into a 48-bit integer.
pub fn parse_bluetooth_address(mac: &str) -> Option<u64> {
    let cleaned = mac.trim().replace([':', '-'], "");
    if cleaned.len() != 12 {
        return None;
    }
    u64::from_str_radix(&cleaned, 16).ok()
}

/// Format a 48-bit Windows Bluetooth address as canonical uppercase `AA:BB:CC:DD:EE:FF`.
pub fn format_bluetooth_address(addr: u64) -> String {
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        (addr >> 40) & 0xFF,
        (addr >> 32) & 0xFF,
        (addr >> 24) & 0xFF,
        (addr >> 16) & 0xFF,
        (addr >> 8) & 0xFF,
        addr & 0xFF,
    )
}

/// An active GATT connection to the X783 `FFE0` / `FFE1` characteristic.
pub trait BleConnection: Send + Sync {
    /// Canonical uppercase address of the connected peripheral.
    fn address(&self) -> &str;

    /// Negotiated ATT MTU (for diagnostics only; frames are written unchunked).
    fn mtu(&self) -> u16;

    /// Current OS-reported link state.
    fn is_connected(&self) -> bool;

    /// Watch channel that transitions to `true` when the OS reports connection loss.
    fn subscribe_disconnect(&self) -> watch::Receiver<bool>;

    /// Verify `FFE1` exposes `Notify`, register notification handler, and write CCCD = Notify.
    fn start_notify(&self) -> BoxFuture<'_, Result<mpsc::UnboundedReceiver<Vec<u8>>, BleError>>;

    /// Remove notification handler and write CCCD = None.
    fn stop_notify(&self) -> BoxFuture<'_, Result<(), BleError>>;

    /// Write raw frame bytes to `FFE1` using **Write With Response** (`GattWriteOption::WriteWithResponse`).
    fn write_with_response<'a>(&'a self, data: &'a [u8]) -> BoxFuture<'a, Result<(), BleError>>;

    /// Deterministically close `GattCharacteristic`, `GattDeviceService`, `GattSession`, and
    /// `BluetoothLEDevice` and drop all COM references so Windows releases the link immediately.
    fn disconnect_and_release(&self) -> BoxFuture<'_, Result<(), BleError>>;
}

/// Abstraction over the Windows Bluetooth LE radio.
pub trait BleRadio: Send + Sync {
    /// Check whether a default Bluetooth adapter exists and supports Bluetooth Low Energy.
    fn adapter_le_supported(&self) -> BoxFuture<'_, Result<bool, BleError>>;

    /// Start an advertisement watcher. Must stop cleanly when `cancel` is triggered or the returned
    /// receiver is dropped.
    fn watch_advertisements(
        &self,
        mode: ScanMode,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<mpsc::UnboundedReceiver<Advertisement>, BleError>>;

    /// Connect to `bluetooth_address`, discover service `FFE0` and characteristic `FFE1`, verify
    /// `Notify` capability, and return the RAII connection handle.
    fn connect<'a>(
        &'a self,
        bluetooth_address: u64,
        address_str: &'a str,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<Arc<dyn BleConnection>, BleError>>;

    /// Diagnostic-only link status query after a discovery timeout (NEVER call during disconnect
    /// release checks or passive probes).
    fn windows_link_status(&self, bluetooth_address: u64) -> BoxFuture<'_, WindowsLinkStatus>;
}
