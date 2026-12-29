//! Native Rust application core for the UGREEN Nexode Pro 300W (X783) Dashboard (Phase R1).
//!
//! Preserves 100% behavioural parity, safety invariants, and on-disk compatibility
//! (`settings.json` v1/v2, CSV exports, DPAPI credential stores, and SQLite management journals)
//! with the authoritative Python `M0`–`M2` implementation while keeping zero UI/network/BLE I/O
//! dependencies.

pub mod app_core;
pub mod brightness;
pub mod clock_init;
pub mod config;
pub mod connection_log;
pub mod connectivity;
pub mod csvlog;
pub mod devices;
pub mod display_trace;
pub mod dpapi;
pub mod history;
pub mod journal;
pub mod logsafe;
pub mod netpolicy;
pub mod night;
pub mod night_summary;
pub mod plain;
pub mod port_state;
pub mod schedule_edit;
pub mod setting_ops;
pub mod timezone;
pub mod transport;

pub use x783_protocol as protocol;
