//! Append-only SQLite management & reset journals (`<settings>/management/operations.sqlite`).
//!
//! Byte-compatible schema (`PRAGMA user_version = 1`, `PRAGMA synchronous = FULL`,
//! `PRAGMA foreign_keys = ON`, `BEGIN IMMEDIATE`, append-only triggers, views `reset_pending` and
//! `pairing_pending`) with `desktop/x783_dashboard/management.py` and `device_reset.py`.
//!
//! Safety invariant: remote factory reset remains hardware-unvalidated and hard-denied in all
//! release/production builds (`enabled_reset_paths()` is always empty under release builds).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

pub const REGIONS: &[&str] = &["europe", "america", "asia", "china"];
pub const KIND_FACTORY_RESET: &str = "factory_reset";

pub const TERMINAL_STATES: &[&str] = &[
    "cancelled",
    "not_transmitted",
    "rejected",
    "confirmed_removed",
];
pub const TRANSMITTED_STATES: &[&str] = &[
    "transmission_started",
    "accepted",
    "already_removed",
    "uncertain",
    "still_listed",
    "readback_failed",
];
const ALL_STATES: &[&str] = &[
    "cancelled",
    "not_transmitted",
    "rejected",
    "confirmed_removed",
    "transmission_started",
    "accepted",
    "already_removed",
    "uncertain",
    "still_listed",
    "readback_failed",
    "intent",
    "authorized",
    "cleanup_applied",
];

const COMMAND_STATES: &[&str] = &[
    "intent",
    "authorized",
    "command_started",
    "acknowledged",
    "rejected",
    "uncertain",
    "not_transmitted",
    "cancelled",
];
const FOLLOWUP_STATES: &[&str] = &[
    "followup_started",
    "followup_accepted",
    "followup_rejected",
    "followup_uncertain",
    "followup_not_transmitted",
];
const OBSERVATIONS: &[&str] = &[
    "observed_link_lost",
    "observed_online",
    "observed_offline",
    "observed_listed",
    "observed_absent",
    "observed_unavailable",
];
const REVIEWS: &[&str] = &["review_reset_seen", "review_not_reset", "review_unsure"];
#[cfg(debug_assertions)]
const RESET_PATHS: &[&str] = &["bluetooth", "cloud", "followup"];

const BASE_SCHEMA: &str = r#"
    CREATE TABLE IF NOT EXISTS operations (
        operation_id TEXT PRIMARY KEY, target TEXT NOT NULL, created_at REAL NOT NULL);
    CREATE TABLE IF NOT EXISTS events (
        sequence INTEGER PRIMARY KEY AUTOINCREMENT,
        operation_id TEXT NOT NULL REFERENCES operations(operation_id),
        state TEXT NOT NULL, created_at REAL NOT NULL, code INTEGER);
    CREATE TABLE IF NOT EXISTS local_events (
        sequence INTEGER PRIMARY KEY AUTOINCREMENT, operation_id TEXT NOT NULL,
        address TEXT NOT NULL, state TEXT NOT NULL, created_at REAL NOT NULL);
    CREATE TRIGGER IF NOT EXISTS management_operations_no_update BEFORE UPDATE ON operations
        BEGIN SELECT RAISE(ABORT, 'append-only management journal'); END;
    CREATE TRIGGER IF NOT EXISTS management_operations_no_delete BEFORE DELETE ON operations
        BEGIN SELECT RAISE(ABORT, 'append-only management journal'); END;
    CREATE TRIGGER IF NOT EXISTS management_events_no_update BEFORE UPDATE ON events
        BEGIN SELECT RAISE(ABORT, 'append-only management journal'); END;
    CREATE TRIGGER IF NOT EXISTS management_events_no_delete BEFORE DELETE ON events
        BEGIN SELECT RAISE(ABORT, 'append-only management journal'); END;
    CREATE TRIGGER IF NOT EXISTS management_local_no_update BEFORE UPDATE ON local_events
        BEGIN SELECT RAISE(ABORT, 'append-only management journal'); END;
    CREATE TRIGGER IF NOT EXISTS management_local_no_delete BEFORE DELETE ON local_events
        BEGIN SELECT RAISE(ABORT, 'append-only management journal'); END;
    PRAGMA user_version=1;
"#;

const RESET_SCHEMA: &str = r#"
    CREATE TABLE IF NOT EXISTS device_operations (
        operation_id TEXT PRIMARY KEY, kind TEXT NOT NULL, target TEXT NOT NULL, created_at REAL NOT NULL);
    CREATE TABLE IF NOT EXISTS device_events (
        sequence INTEGER PRIMARY KEY AUTOINCREMENT,
        operation_id TEXT NOT NULL REFERENCES device_operations(operation_id),
        phase TEXT NOT NULL, state TEXT NOT NULL, created_at REAL NOT NULL, code INTEGER);
    CREATE TRIGGER IF NOT EXISTS device_operations_no_update BEFORE UPDATE ON device_operations
        BEGIN SELECT RAISE(ABORT, 'append-only management journal'); END;
    CREATE TRIGGER IF NOT EXISTS device_operations_no_delete BEFORE DELETE ON device_operations
        BEGIN SELECT RAISE(ABORT, 'append-only management journal'); END;
    CREATE TRIGGER IF NOT EXISTS device_events_no_update BEFORE UPDATE ON device_events
        BEGIN SELECT RAISE(ABORT, 'append-only management journal'); END;
    CREATE TRIGGER IF NOT EXISTS device_events_no_delete BEFORE DELETE ON device_events
        BEGIN SELECT RAISE(ABORT, 'append-only management journal'); END;
    CREATE TABLE IF NOT EXISTS pairing_events (
        sequence INTEGER PRIMARY KEY AUTOINCREMENT, operation_id TEXT NOT NULL,
        state TEXT NOT NULL CHECK(state IN ('started','finished')), created_at REAL NOT NULL);
    CREATE TRIGGER IF NOT EXISTS pairing_events_no_update BEFORE UPDATE ON pairing_events
        BEGIN SELECT RAISE(ABORT, 'append-only management journal'); END;
    CREATE TRIGGER IF NOT EXISTS pairing_events_no_delete BEFORE DELETE ON pairing_events
        BEGIN SELECT RAISE(ABORT, 'append-only management journal'); END;
    CREATE VIEW IF NOT EXISTS reset_pending AS
        SELECT operation_id FROM device_operations d WHERE
        (SELECT state FROM device_events WHERE operation_id=d.operation_id AND phase='command'
         ORDER BY sequence DESC LIMIT 1) IN ('intent','authorized','command_started') OR
        ((SELECT state FROM device_events WHERE operation_id=d.operation_id AND phase='command'
          ORDER BY sequence DESC LIMIT 1) IN ('acknowledged','uncertain') AND
         COALESCE((SELECT state FROM device_events WHERE operation_id=d.operation_id AND phase='review'
                   ORDER BY sequence DESC LIMIT 1),'') NOT IN ('review_reset_seen','review_not_reset')) OR
        (SELECT state FROM device_events WHERE operation_id=d.operation_id AND phase='followup'
         ORDER BY sequence DESC LIMIT 1)='followup_started';
    CREATE VIEW IF NOT EXISTS pairing_pending AS SELECT operation_id FROM pairing_events GROUP BY operation_id
        HAVING SUM(CASE WHEN state='started' THEN 1 ELSE -1 END)>0;
    CREATE TRIGGER IF NOT EXISTS reset_blocks_legacy_unbind BEFORE INSERT ON operations
        WHEN EXISTS(SELECT 1 FROM reset_pending) OR EXISTS(SELECT 1 FROM pairing_pending)
        BEGIN SELECT RAISE(ABORT, 'device operation pending'); END;
"#;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("{code}")]
pub struct ManagementError {
    pub code: String,
}

impl ManagementError {
    pub fn new(code: impl Into<String>) -> Self {
        Self { code: code.into() }
    }
}

/// Remote reset paths unlocked only for supervised debug/test runs; ALWAYS empty in release builds.
pub fn enabled_reset_paths() -> BTreeSet<String> {
    #[cfg(not(debug_assertions))]
    {
        BTreeSet::new()
    }
    #[cfg(debug_assertions)]
    {
        let raw = std::env::var("X783_RESET_TEST").unwrap_or_default();
        raw.split(',')
            .map(str::trim)
            .filter(|s| RESET_PATHS.contains(s))
            .map(str::to_string)
            .collect()
    }
}

pub fn require_reset_enabled(path: &str) -> Result<(), ManagementError> {
    if !enabled_reset_paths().contains(path) {
        return Err(ManagementError::new("remote_reset_not_enabled"));
    }
    Ok(())
}

pub fn valid_ascii_id(value: &str, limit: usize) -> bool {
    !value.is_empty()
        && value.len() <= limit
        && value.bytes().all(|b| (0x21..=0x7E).contains(&b))
}

pub fn normalize_mac(value: &str) -> Option<String> {
    let compact: String = value
        .chars()
        .filter(|&c| c != ':' && c != '-')
        .collect::<String>()
        .to_ascii_uppercase();
    if compact.len() != 12 || !compact.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(
        (0..12)
            .step_by(2)
            .map(|i| &compact[i..i + 2])
            .collect::<Vec<_>>()
            .join(":"),
    )
}

pub fn is_hex_len(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Token-independent 24-hex-char account tag (`sha256("{region}:{user_id}")[:24]`).
pub fn account_key(region: &str, user_id: &str) -> String {
    if user_id.is_empty() {
        return String::new();
    }
    let digest = Sha256::digest(format!("{region}:{user_id}").as_bytes());
    hex::encode(digest)[..24].to_string()
}

fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetIdentity {
    pub account_key: String,
    pub iot_id: String,
    pub mac: String,
    pub region: String,
    pub serial: String,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Target {
    pub account_key: String,
    pub region: String,
    pub serial: String,
    pub mac: String,
    pub iot_id: String,
    pub operation_id: String,
    pub name: String,
}

impl std::fmt::Debug for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<ManagementTarget identity redacted>")
    }
}

impl Target {
    pub fn identity(&self) -> TargetIdentity {
        TargetIdentity {
            account_key: self.account_key.clone(),
            iot_id: self.iot_id.clone(),
            mac: self.mac.clone(),
            region: self.region.clone(),
            serial: self.serial.clone(),
        }
    }

    pub fn validate(&self) -> Result<(), ManagementError> {
        let mac_ok = normalize_mac(&self.mac).as_deref() == Some(self.mac.as_str());
        if !is_hex_len(&self.account_key, 24)
            || !REGIONS.contains(&self.region.as_str())
            || !valid_ascii_id(&self.serial, 128)
            || !valid_ascii_id(&self.iot_id, 512)
            || !mac_ok
        {
            return Err(ManagementError::new("invalid_target"));
        }
        Ok(())
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Operation {
    pub operation_id: String,
    pub target: Target,
    pub state: String,
    pub code: Option<i64>,
    pub cleanup_applied: bool,
}

impl std::fmt::Debug for Operation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "<ManagementOperation state={}>", self.state)
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResetTargetIdentity {
    pub account_key: String,
    pub address: String,
    pub iot_id: String,
    pub region: String,
    pub serial: String,
    pub transport: String,
}

#[derive(Clone, PartialEq, Eq)]
pub struct ResetTarget {
    pub address: String,
    pub transport: String,
    pub iot_id: String,
    pub serial: String,
    pub account_key: String,
    pub region: String,
    pub operation_id: String,
    pub name: String,
}

impl std::fmt::Debug for ResetTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<ResetTarget identity redacted>")
    }
}

impl ResetTarget {
    pub fn identity(&self) -> ResetTargetIdentity {
        ResetTargetIdentity {
            account_key: self.account_key.clone(),
            address: self.address.clone(),
            iot_id: self.iot_id.clone(),
            region: self.region.clone(),
            serial: self.serial.clone(),
            transport: self.transport.clone(),
        }
    }

    pub fn validate(&self) -> Result<(), ManagementError> {
        let mac_ok = normalize_mac(&self.address).as_deref() == Some(self.address.as_str());
        if !mac_ok
            || !matches!(self.transport.as_str(), "bluetooth" | "cloud")
            || (!self.serial.is_empty() && !valid_ascii_id(&self.serial, 128))
            || (!self.iot_id.is_empty() && !valid_ascii_id(&self.iot_id, 512))
            || (!self.account_key.is_empty() && !is_hex_len(&self.account_key, 24))
            || (!self.region.is_empty() && !REGIONS.contains(&self.region.as_str()))
        {
            return Err(ManagementError::new("invalid_target"));
        }
        if self.transport == "cloud"
            && (self.iot_id.is_empty() || self.account_key.is_empty() || self.region.is_empty())
        {
            return Err(ManagementError::new("device_identity_unavailable"));
        }
        Ok(())
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct DeviceOperation {
    pub operation_id: String,
    pub kind: String,
    pub target: ResetTarget,
    pub command: String,
    pub code: Option<i64>,
    pub followup: String,
    pub followup_code: Option<i64>,
    pub observations: Vec<String>,
    pub review: String,
    pub account_verified: bool,
}

impl std::fmt::Debug for DeviceOperation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "<DeviceOperation {} command={} followup={}>",
            self.kind,
            self.command,
            if self.followup.is_empty() {
                "-"
            } else {
                &self.followup
            }
        )
    }
}

impl DeviceOperation {
    pub fn outstanding(&self) -> bool {
        matches!(self.command.as_str(), "intent" | "authorized" | "command_started")
            || (matches!(self.command.as_str(), "acknowledged" | "uncertain")
                && !matches!(self.review.as_str(), "review_reset_seen" | "review_not_reset"))
            || self.followup == "followup_started"
    }
}

fn open_connection(path: &Path) -> Result<Connection, ManagementError> {
    let conn = Connection::open(path)
        .map_err(|_| ManagementError::new("invalid_management_journal"))?;
    conn.busy_timeout(Duration::from_secs(10))
        .map_err(|_| ManagementError::new("invalid_management_journal"))?;
    conn.execute_batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;")
        .map_err(|_| ManagementError::new("invalid_management_journal"))?;
    Ok(conn)
}

fn phase_allows(phase: &str, state: &str) -> bool {
    match phase {
        "command" => COMMAND_STATES.contains(&state),
        "followup" => FOLLOWUP_STATES.contains(&state),
        "observation" => OBSERVATIONS.contains(&state),
        "review" => REVIEWS.contains(&state),
        "identity" => state == "inventory_verified",
        _ => false,
    }
}

fn load_device_op(db: &Connection, operation_id: &str) -> Result<DeviceOperation, ManagementError> {
    let row: Option<(String, String)> = db
        .query_row(
            "SELECT kind, target FROM device_operations WHERE operation_id=?",
            params![operation_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|_| ManagementError::new("invalid_management_journal"))?;
    let Some((kind, target_json)) = row else {
        return Err(ManagementError::new("unknown_operation"));
    };
    if kind != KIND_FACTORY_RESET {
        return Err(ManagementError::new("invalid_management_journal"));
    }
    let val: serde_json::Value = serde_json::from_str(&target_json)
        .map_err(|_| ManagementError::new("invalid_management_journal"))?;
    let obj = val
        .as_object()
        .ok_or_else(|| ManagementError::new("invalid_management_journal"))?;
    if obj.len() != 6 {
        return Err(ManagementError::new("invalid_management_journal"));
    }
    let ident: ResetTargetIdentity = serde_json::from_value(val)
        .map_err(|_| ManagementError::new("invalid_management_journal"))?;
    let target = ResetTarget {
        address: ident.address,
        transport: ident.transport,
        iot_id: ident.iot_id,
        serial: ident.serial,
        account_key: ident.account_key,
        region: ident.region,
        operation_id: operation_id.to_string(),
        name: "X783".to_string(),
    };
    target
        .validate()
        .map_err(|_| ManagementError::new("invalid_management_journal"))?;

    let mut stmt = db
        .prepare("SELECT phase, state, code FROM device_events WHERE operation_id=? ORDER BY sequence")
        .map_err(|_| ManagementError::new("invalid_management_journal"))?;
    let rows = stmt
        .query_map(params![operation_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ))
        })
        .map_err(|_| ManagementError::new("invalid_management_journal"))?;

    let mut command: Option<(String, Option<i64>)> = None;
    let mut followup: Option<(String, Option<i64>)> = None;
    let mut review: Option<String> = None;
    let mut observations = Vec::new();
    let mut account_verified = false;

    for r in rows {
        let (phase, state, code) =
            r.map_err(|_| ManagementError::new("invalid_management_journal"))?;
        if !phase_allows(&phase, &state) {
            return Err(ManagementError::new("invalid_management_journal"));
        }
        match phase.as_str() {
            "command" => command = Some((state, code)),
            "followup" => followup = Some((state, code)),
            "observation" => observations.push(state),
            "review" => review = Some(state),
            "identity" => account_verified = true,
            _ => {}
        }
    }
    let Some((cmd_state, cmd_code)) = command else {
        return Err(ManagementError::new("invalid_management_journal"));
    };
    let (fu_state, fu_code) = followup.unwrap_or_else(|| (String::new(), None));
    Ok(DeviceOperation {
        operation_id: operation_id.to_string(),
        kind,
        target,
        command: cmd_state,
        code: cmd_code,
        followup: fu_state,
        followup_code: fu_code,
        observations,
        review: review.unwrap_or_default(),
        account_verified,
    })
}

fn read_device_operations(db: &Connection) -> Result<Vec<DeviceOperation>, ManagementError> {
    let exists: Option<i64> = db
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='device_operations'",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(|_| ManagementError::new("invalid_management_journal"))?;
    if exists.is_none() {
        return Ok(Vec::new());
    }
    let mut stmt = db
        .prepare("SELECT operation_id FROM device_operations ORDER BY created_at, rowid")
        .map_err(|_| ManagementError::new("invalid_management_journal"))?;
    let ids: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .map_err(|_| ManagementError::new("invalid_management_journal"))?
        .collect::<Result<_, _>>()
        .map_err(|_| ManagementError::new("invalid_management_journal"))?;
    ids.into_iter().map(|id| load_device_op(db, &id)).collect()
}

fn check_device_interlock(db: &Connection) -> Result<(), ManagementError> {
    if read_device_operations(db)?.iter().any(DeviceOperation::outstanding) {
        return Err(ManagementError::new("device_operation_pending"));
    }
    let view_exists: Option<i64> = db
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE name='pairing_pending'",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(|_| ManagementError::new("invalid_management_journal"))?;
    if view_exists.is_some() {
        let held: Option<String> = db
            .query_row("SELECT operation_id FROM pairing_pending LIMIT 1", [], |r| {
                r.get(0)
            })
            .optional()
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        if held.is_some() {
            return Err(ManagementError::new("pairing_operation_pending"));
        }
    }
    Ok(())
}

/// Append-only SQLite management journal (`<settings>/management/operations.sqlite`).
#[derive(Debug, Clone)]
pub struct ManagementJournal {
    pub path: PathBuf,
}

impl ManagementJournal {
    pub fn open(settings_dir: &Path) -> Result<Self, ManagementError> {
        if settings_dir.as_os_str().is_empty() {
            return Err(ManagementError::new("settings_directory_required"));
        }
        let path = settings_dir.join("management").join("operations.sqlite");
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        }
        let db = open_connection(&path)?;
        let uv: i64 = db
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        if uv != 0 && uv != 1 {
            return Err(ManagementError::new("unsupported_management_journal"));
        }
        db.execute_batch(BASE_SCHEMA)
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        Ok(Self { path })
    }

    pub fn open_with_reset_tables(settings_dir: &Path) -> Result<Self, ManagementError> {
        let j = Self::open(settings_dir)?;
        let db = open_connection(&j.path)?;
        db.execute_batch(RESET_SCHEMA)
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        Ok(j)
    }

    fn load_op(db: &Connection, operation_id: &str) -> Result<Operation, ManagementError> {
        let row: Option<String> = db
            .query_row(
                "SELECT target FROM operations WHERE operation_id=?",
                params![operation_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        let Some(target_json) = row else {
            return Err(ManagementError::new("unknown_operation"));
        };
        let val: serde_json::Value = serde_json::from_str(&target_json)
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        let obj = val
            .as_object()
            .ok_or_else(|| ManagementError::new("invalid_management_journal"))?;
        if obj.len() != 5 {
            return Err(ManagementError::new("invalid_management_journal"));
        }
        let ident: TargetIdentity = serde_json::from_value(val)
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        let target = Target {
            account_key: ident.account_key,
            region: ident.region,
            serial: ident.serial,
            mac: ident.mac,
            iot_id: ident.iot_id,
            operation_id: operation_id.to_string(),
            name: "X783".to_string(),
        };
        target
            .validate()
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;

        let ev: Option<(String, Option<i64>)> = db
            .query_row(
                "SELECT state, code FROM events WHERE operation_id=? AND state!='cleanup_applied' ORDER BY sequence DESC LIMIT 1",
                params![operation_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        let Some((state, code)) = ev else {
            return Err(ManagementError::new("invalid_management_journal"));
        };
        if !ALL_STATES.contains(&state.as_str()) {
            return Err(ManagementError::new("invalid_management_journal"));
        }
        let clean: Option<i64> = db
            .query_row(
                "SELECT 1 FROM events WHERE operation_id=? AND state='cleanup_applied'",
                params![operation_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        Ok(Operation {
            operation_id: operation_id.to_string(),
            target,
            state,
            code,
            cleanup_applied: clean.is_some(),
        })
    }

    fn all_ops(db: &Connection) -> Result<Vec<Operation>, ManagementError> {
        let mut stmt = db
            .prepare("SELECT operation_id FROM operations ORDER BY created_at, rowid")
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        let ids: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .map_err(|_| ManagementError::new("invalid_management_journal"))?
            .collect::<Result<_, _>>()
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        ids.into_iter().map(|id| Self::load_op(db, &id)).collect()
    }

    pub fn get(&self, operation_id: &str) -> Result<Operation, ManagementError> {
        let db = open_connection(&self.path)?;
        Self::load_op(&db, operation_id)
    }

    pub fn pending(&self) -> Result<Vec<Operation>, ManagementError> {
        let db = open_connection(&self.path)?;
        check_device_interlock(&db)?;
        Ok(Self::all_ops(&db)?
            .into_iter()
            .filter(|op| !TERMINAL_STATES.contains(&op.state.as_str()))
            .collect())
    }

    pub fn all_non_terminal_without_interlock(&self) -> Result<Vec<Operation>, ManagementError> {
        let db = open_connection(&self.path)?;
        Ok(Self::all_ops(&db)?
            .into_iter()
            .filter(|op| !TERMINAL_STATES.contains(&op.state.as_str()))
            .collect())
    }

    pub fn awaiting_cleanup(&self) -> Result<Vec<Operation>, ManagementError> {
        let db = open_connection(&self.path)?;
        Ok(Self::all_ops(&db)?
            .into_iter()
            .filter(|op| op.state == "confirmed_removed" && !op.cleanup_applied)
            .collect())
    }

    pub fn last_confirmed_removal(&self, mac: &str) -> Result<Option<f64>, ManagementError> {
        let Some(mac) = normalize_mac(mac) else {
            return Ok(None);
        };
        let db = open_connection(&self.path)?;
        let mut latest: Option<f64> = None;
        for op in Self::all_ops(&db)? {
            if op.state != "confirmed_removed" || op.target.mac != mac {
                continue;
            }
            let ts: Option<f64> = db
                .query_row(
                    "SELECT MAX(created_at) FROM events WHERE operation_id=? AND state='confirmed_removed'",
                    params![op.operation_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|_| ManagementError::new("invalid_management_journal"))?
                .flatten();
            if let Some(t) = ts
                && latest.is_none_or(|prev| t > prev)
            {
                latest = Some(t);
            }
        }
        Ok(latest)
    }

    pub fn begin(&self, target: &Target, now: Option<f64>) -> Result<Target, ManagementError> {
        target.validate()?;
        let ts = now.unwrap_or_else(now_epoch);
        if !ts.is_finite() {
            return Err(ManagementError::new("invalid_management_clock"));
        }
        let mut db = open_connection(&self.path)?;
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        check_device_interlock(&tx)?;
        for op in Self::all_ops(&tx)? {
            let pending = !TERMINAL_STATES.contains(&op.state.as_str())
                || (op.state == "confirmed_removed" && !op.cleanup_applied);
            if pending {
                if op.state == "intent" && op.target.identity() == target.identity() {
                    let mut out = target.clone();
                    out.operation_id = op.operation_id;
                    return Ok(out);
                }
                return Err(ManagementError::new("operation_pending"));
            }
        }
        let op_id = uuid::Uuid::new_v4().simple().to_string();
        let target_json = serde_json::to_string(&target.identity())
            .map_err(|_| ManagementError::new("invalid_target"))?;
        tx.execute(
            "INSERT INTO operations(operation_id, target, created_at) VALUES(?,?,?)",
            params![op_id, target_json, ts],
        )
        .map_err(|_| ManagementError::new("operation_pending"))?;
        tx.execute(
            "INSERT INTO events(operation_id, state, created_at, code) VALUES(?,?,?,NULL)",
            params![op_id, "intent", ts],
        )
        .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        tx.commit()
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        let mut out = target.clone();
        out.operation_id = op_id;
        Ok(out)
    }

    pub fn transition(
        &self,
        operation_id: &str,
        state: &str,
        allowed: &[&str],
        code: Option<i64>,
        now: Option<f64>,
    ) -> Result<Operation, ManagementError> {
        if !ALL_STATES.contains(&state) {
            return Err(ManagementError::new("invalid_management_event"));
        }
        let ts = now.unwrap_or_else(now_epoch);
        if !ts.is_finite() {
            return Err(ManagementError::new("invalid_management_clock"));
        }
        let mut db = open_connection(&self.path)?;
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        let op = Self::load_op(&tx, operation_id)?;
        if !allowed.contains(&op.state.as_str()) {
            return Err(ManagementError::new("operation_already_started"));
        }
        tx.execute(
            "INSERT INTO events(operation_id, state, created_at, code) VALUES(?,?,?,?)",
            params![operation_id, state, ts, code],
        )
        .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        let updated = Self::load_op(&tx, operation_id)?;
        tx.commit()
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        Ok(updated)
    }

    pub fn mark_cleanup_applied(
        &self,
        operation_id: &str,
        now: Option<f64>,
    ) -> Result<Operation, ManagementError> {
        let ts = now.unwrap_or_else(now_epoch);
        let mut db = open_connection(&self.path)?;
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        let op = Self::load_op(&tx, operation_id)?;
        if op.state != "confirmed_removed" {
            return Err(ManagementError::new("removal_not_confirmed"));
        }
        if !op.cleanup_applied {
            tx.execute(
                "INSERT INTO events(operation_id, state, created_at, code) VALUES(?,'cleanup_applied',?,NULL)",
                params![operation_id, ts],
            )
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        }
        let updated = Self::load_op(&tx, operation_id)?;
        tx.commit()
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        Ok(updated)
    }

    pub fn record_local(
        &self,
        operation_id: &str,
        state: &str,
        address: &str,
        now: Option<f64>,
    ) -> Result<(), ManagementError> {
        if !is_hex_len(operation_id, 32)
            || normalize_mac(address).as_deref() != Some(address)
            || !matches!(state, "intent" | "authorized" | "completed" | "failed")
        {
            return Err(ManagementError::new("invalid_local_management_event"));
        }
        let ts = now.unwrap_or_else(now_epoch);
        let mut db = open_connection(&self.path)?;
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        let prev: Option<(String, String)> = tx
            .query_row(
                "SELECT state, address FROM local_events WHERE operation_id=? ORDER BY sequence DESC LIMIT 1",
                params![operation_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        let prev_state = prev.as_ref().map(|(s, _)| s.as_str());
        let allowed = match state {
            "intent" => prev_state.is_none(),
            "authorized" => prev_state == Some("intent"),
            "completed" => prev_state == Some("authorized"),
            "failed" => matches!(prev_state, Some("intent" | "authorized")),
            _ => false,
        };
        if !allowed || prev.as_ref().is_some_and(|(_, a)| a != address) {
            return Err(ManagementError::new("invalid_local_management_transition"));
        }
        tx.execute(
            "INSERT INTO local_events(operation_id, address, state, created_at) VALUES(?,?,?,?)",
            params![operation_id, address, state, ts],
        )
        .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        tx.commit()
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        Ok(())
    }

    pub fn device_operations(&self) -> Result<Vec<DeviceOperation>, ManagementError> {
        let db = open_connection(&self.path)?;
        read_device_operations(&db)
    }

    pub fn start_pairing_lease(&self, now: Option<f64>) -> Result<String, ManagementError> {
        let ts = now.unwrap_or_else(now_epoch);
        let mut db = open_connection(&self.path)?;
        db.execute_batch(RESET_SCHEMA)
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        check_device_interlock(&tx)?;
        for op in Self::all_ops(&tx)? {
            if !TERMINAL_STATES.contains(&op.state.as_str())
                || (op.state == "confirmed_removed" && !op.cleanup_applied)
            {
                return Err(ManagementError::new("operation_pending"));
            }
        }
        let op_id = uuid::Uuid::new_v4().simple().to_string();
        tx.execute(
            "INSERT INTO pairing_events(operation_id, state, created_at) VALUES(?,'started',?)",
            params![op_id, ts],
        )
        .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        tx.commit()
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        Ok(op_id)
    }

    pub fn finish_pairing_lease(
        &self,
        operation_id: &str,
        now: Option<f64>,
    ) -> Result<(), ManagementError> {
        let ts = now.unwrap_or_else(now_epoch);
        let mut db = open_connection(&self.path)?;
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        let exists: Option<String> = tx
            .query_row(
                "SELECT operation_id FROM pairing_pending WHERE operation_id=?",
                params![operation_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        if exists.is_none() {
            return Err(ManagementError::new("unknown_pairing_lease"));
        }
        tx.execute(
            "INSERT INTO pairing_events(operation_id, state, created_at) VALUES(?,'finished',?)",
            params![operation_id, ts],
        )
        .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        tx.commit()
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        Ok(())
    }

    pub fn pending_pairing_leases(&self) -> Result<Vec<String>, ManagementError> {
        let db = open_connection(&self.path)?;
        let view_exists: Option<i64> = db
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE name='pairing_pending'",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        if view_exists.is_none() {
            return Ok(Vec::new());
        }
        let mut stmt = db
            .prepare("SELECT operation_id FROM pairing_pending")
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        let ids: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .map_err(|_| ManagementError::new("invalid_management_journal"))?
            .collect::<Result<_, _>>()
            .map_err(|_| ManagementError::new("invalid_management_journal"))?;
        Ok(ids)
    }
}

/// Read-only inspection of reset records without creating tables (`[]` if DB absent).
pub fn reset_records(settings_dir: &Path) -> Result<Vec<DeviceOperation>, ManagementError> {
    let db_path = settings_dir.join("management").join("operations.sqlite");
    if !db_path.exists() {
        return Ok(Vec::new());
    }
    let db = open_connection(&db_path)?;
    read_device_operations(&db)
}

/// Read-only inspection of pending setup leases without creating tables (`[]` if DB absent).
pub fn pending_setup_leases(settings_dir: &Path) -> Result<Vec<String>, ManagementError> {
    let db_path = settings_dir.join("management").join("operations.sqlite");
    if !db_path.exists() {
        return Ok(Vec::new());
    }
    let db = open_connection(&db_path)?;
    let view_exists: Option<i64> = db
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE name='pairing_pending'",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(|_| ManagementError::new("invalid_management_journal"))?;
    if view_exists.is_none() {
        return Ok(Vec::new());
    }
    let mut stmt = db
        .prepare("SELECT operation_id FROM pairing_pending")
        .map_err(|_| ManagementError::new("invalid_management_journal"))?;
    let ids: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .map_err(|_| ManagementError::new("invalid_management_journal"))?
        .collect::<Result<_, _>>()
        .map_err(|_| ManagementError::new("invalid_management_journal"))?;
    Ok(ids)
}
