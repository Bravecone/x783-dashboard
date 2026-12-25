//! Protocol error types.

use thiserror::Error;

/// Errors produced by frame parsing, payload decoding, or command authorization gates.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ProtocolError {
    /// Refused by an explicit safety/authorization allow-list (matches Python `PermissionError`).
    #[error("not authorized: {0}")]
    NotAuthorized(String),

    /// Malformed or truncated wire frame, bad CRC, or wrong SOF/CMD.
    #[error("invalid frame: {0}")]
    InvalidFrame(String),

    /// Out-of-range or invalid field value (matches Python `ValueError`).
    #[error("invalid value: {0}")]
    InvalidValue(String),
}
