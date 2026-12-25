//! Secret-free Bluetooth LE error types and WinRT HRESULT translation.
//!
//! Mirrors the plain-language HRESULT classification in `desktop/x783_dashboard/monitor.py`.

use thiserror::Error;
use x783_protocol::ProtocolError;

/// Known WinRT / Win32 Bluetooth error HRESULTs (`monitor.py:122-143`).
pub const HR_ERROR_CANCELLED: i32 = 0x8007_04C7_u32 as i32;
pub const HR_RO_E_CLOSED: i32 = 0x8000_0013_u32 as i32;
pub const HR_DEVICE_NOT_CONNECTED: i32 = 0x8007_048F_u32 as i32;
pub const HR_DEVICE_UNREACHABLE: i32 = 0x8065_0003_u32 as i32;
pub const HR_ACCESS_DENIED: i32 = 0x8007_0005_u32 as i32;

/// Translate common Windows Bluetooth HRESULTs into user-actionable messages.
pub fn describe_hresult(hr: i32) -> Option<&'static str> {
    match hr {
        HR_ERROR_CANCELLED => {
            Some("Windows cancelled the Bluetooth operation (the device may have closed the link)")
        }
        HR_RO_E_CLOSED => {
            Some("the Windows Bluetooth session object was already closed")
        }
        HR_DEVICE_NOT_CONNECTED => {
            Some("the charger is not connected over Bluetooth")
        }
        HR_DEVICE_UNREACHABLE => {
            Some("the charger could not be reached over Bluetooth")
        }
        HR_ACCESS_DENIED => {
            Some("Windows denied Bluetooth access (check Bluetooth privacy permissions)")
        }
        _ => None,
    }
}

/// Format a link error cleanly without leaking raw device identifiers.
pub fn describe_link_error(err: &BleError) -> String {
    match err {
        BleError::Gatt {
            hresult: Some(hr),
            message,
        } => match describe_hresult(*hr) {
            Some(desc) => format!("{desc} (0x{:08X})", *hr as u32),
            None => format!("{message} (0x{:08X})", *hr as u32),
        },
        other => other.to_string(),
    }
}

#[derive(Debug, Error)]
pub enum BleError {
    #[error("Windows Bluetooth LE adapter unavailable: {0}")]
    AdapterUnavailable(String),

    #[error("charger not found: {0}")]
    NotFound(String),

    #[error("Bluetooth operation timed out: {0}")]
    Timeout(String),

    #[error("Bluetooth link lost: {0}")]
    LinkLost(String),

    #[error("Bluetooth GATT error: {message}")]
    Gatt {
        hresult: Option<i32>,
        message: String,
    },

    #[error("protocol error: {0}")]
    Protocol(#[from] ProtocolError),

    #[error("operation not authorized: {0}")]
    NotAuthorized(String),

    #[error("Bluetooth operation cancelled")]
    Cancelled,
}

impl BleError {
    pub fn gatt(message: impl Into<String>) -> Self {
        Self::Gatt {
            hresult: None,
            message: message.into(),
        }
    }

    pub fn gatt_hr(hresult: i32, message: impl Into<String>) -> Self {
        Self::Gatt {
            hresult: Some(hresult),
            message: message.into(),
        }
    }

    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout(_))
    }

    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
}
