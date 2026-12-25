//! Native Windows WinRT Bluetooth LE engine for the UGREEN Nexode Pro 300W (X783).
//!
//! Built directly on Microsoft's official `windows` crate (`Windows.Devices.Bluetooth`) rather
//! than `btleplug` to guarantee deterministic CCCD notification cleanup (`None`), `GattSession` /
//! `GattDeviceService` / `BluetoothLEDevice` closing, COM reference drop, and listen-only passive
//! advertisement probing (`BluetoothLEScanningMode::Passive`).

pub mod backend;
pub mod engine;
pub mod error;
pub mod link;
pub mod probe;

#[cfg(windows)]
pub mod winrt;

pub use backend::{
    Advertisement, BleConnection, BleRadio, BoxFuture, ScanMode, WindowsLinkStatus,
    format_bluetooth_address, parse_bluetooth_address,
};
pub use engine::{
    BACKOFF_STEPS_S, BleEngine, BleEvent, BleTiming, BleWriteStage, DEFAULT_CONNECT_TIMEOUT_S,
    DEFAULT_DISCOVERY_TIMEOUT_S, DEFAULT_MODE_ACK_TIMEOUT_S, DEFAULT_POLL_INTERVAL_S,
    DEFAULT_QUERY_TIMEOUT_S, DEFAULT_STATE_INTERVAL_S, DISCONNECT_TIMEOUT_S, DISCOVERY_GRACE_S,
    DISCOVERY_RETRY_STEPS_S, HOLD_POLLING_MAX_S, LINK_RELEASE_WAIT_S, MAX_CONSECUTIVE_TIMEOUTS,
    MAX_TIMEOUTS_LINK_UP, MIN_POLL_INTERVAL_S, QUIET_LOG_LIMIT, ResetSnapshot, SAMPLE_BURST_S,
    SAMPLE_MIN_INTERVAL_S, UNSUBSCRIBE_TIMEOUT_S,
};
pub use error::{
    BleError, HR_ACCESS_DENIED, HR_DEVICE_NOT_CONNECTED, HR_DEVICE_UNREACHABLE, HR_ERROR_CANCELLED,
    HR_RO_E_CLOSED, describe_hresult, describe_link_error,
};
pub use link::{ChargerLink, LinkCallbackEvent, LinkStats};
pub use probe::{
    AvailabilityProbe, DEFAULT_WINDOW_S, MAX_WINDOW_S, MIN_WINDOW_S, ProbeResult, STOP_TIMEOUT_S,
    VerifyDeviceResult, passive_advert_seen, run_passive_probe, scan_devices, verify_device,
};

#[cfg(windows)]
pub use winrt::{FFE0_GUID, FFE1_GUID, WinRtBleRadio, WinRtConnection};
