//! Account charger matching, classification, and multi-charger record extraction
//! (`desktop/x783_dashboard/cloud/upload.py` + `cloud/devices.py` + `devices.py`).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use x783_core::config::norm_address;

use crate::account::X783_PRODUCT_SERIAL;
use crate::error::CloudError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchKind {
    Exact,
    Near,
    Only,
}

impl MatchKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::Near => "near",
            Self::Only => "only",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatchedCharger {
    pub device_code: String,
    pub iot_id: String,
    pub name: String,
    pub macs: Vec<String>,
    pub online: Option<bool>,
    pub match_kind: MatchKind,
}

impl MatchedCharger {
    pub fn needs_confirmation(&self) -> bool {
        self.match_kind != MatchKind::Exact
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountChargerEntry {
    pub address: String,
    pub iot_id: String,
    pub name: String,
    pub device_code: String,
    pub online: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountClassification {
    NoDevices,
    NoX783,
    ConfiguredMissing,
    Found,
}

impl AccountClassification {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoDevices => "no_devices",
            Self::NoX783 => "no_x783",
            Self::ConfiguredMissing => "configured_missing",
            Self::Found => "found",
        }
    }
}

/// Extract normalized 12-uppercase-hex MAC addresses from any key containing `"mac"` in root or `extra`.
pub fn extract_macs(record: &Value) -> Vec<String> {
    let mut found = BTreeSet::new();
    if let Some(obj) = record.as_object() {
        collect_macs_from_map(obj, &mut found);
        if let Some(extra) = obj.get("extra").and_then(Value::as_object) {
            collect_macs_from_map(extra, &mut found);
        }
    }
    found.into_iter().collect()
}

fn collect_macs_from_map(obj: &Map<String, Value>, out: &mut BTreeSet<String>) {
    for (k, v) in obj {
        if !k.to_ascii_lowercase().contains("mac") {
            continue;
        }
        let Some(s) = v.as_str() else {
            continue;
        };
        let hex_only: String = s
            .chars()
            .filter(|c| c.is_ascii_hexdigit())
            .map(|c| c.to_ascii_uppercase())
            .collect();
        if hex_only.len() == 12 {
            out.insert(hex_only);
        }
    }
}

pub fn mac_12_hex(address: &str) -> String {
    address
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

pub fn format_colon_mac(hex12: &str) -> String {
    if hex12.len() != 12 {
        return norm_address(hex12);
    }
    format!(
        "{}:{}:{}:{}:{}:{}",
        &hex12[0..2],
        &hex12[2..4],
        &hex12[4..6],
        &hex12[6..8],
        &hex12[8..10],
        &hex12[10..12]
    )
}

fn is_x783_record(record: &Value) -> bool {
    let Some(obj) = record.as_object() else {
        return false;
    };
    obj.get("productSerialNo").and_then(Value::as_str) == Some(X783_PRODUCT_SERIAL)
}

fn record_iot_id(record: &Value) -> String {
    let Some(obj) = record.as_object() else {
        return String::new();
    };
    obj.get("extra")
        .and_then(Value::as_object)
        .and_then(|e| e.get("iotId"))
        .and_then(Value::as_str)
        .or_else(|| obj.get("iotId").and_then(Value::as_str))
        .unwrap_or("")
        .trim()
        .to_string()
}

fn record_device_code(record: &Value) -> String {
    record
        .as_object()
        .and_then(|o| o.get("deviceUniqueCode"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

fn record_name(record: &Value) -> String {
    record
        .as_object()
        .and_then(|o| {
            o.get("deviceName")
                .or_else(|| o.get("nickName"))
                .or_else(|| o.get("name"))
                .and_then(Value::as_str)
        })
        .unwrap_or("UGREEN X783")
        .trim()
        .to_string()
}

/// Parse online status from keys containing `"online"` (`True`/`1` -> online, `False`/`0`/`2`/`3` -> offline).
pub fn parse_online_flag(record: &Value) -> Option<bool> {
    let obj = record.as_object()?;
    for map in [Some(obj), obj.get("extra").and_then(Value::as_object)]
        .into_iter()
        .flatten()
    {
        for (k, v) in map {
            if !k.to_ascii_lowercase().contains("online") {
                continue;
            }
            match v {
                Value::Bool(b) => return Some(*b),
                Value::Number(n) => {
                    if let Some(i) = n.as_i64() {
                        if i == 1 {
                            return Some(true);
                        }
                        if matches!(i, 0 | 2 | 3) {
                            return Some(false);
                        }
                    }
                }
                Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                    "1" | "true" | "online" => return Some(true),
                    "0" | "2" | "3" | "false" | "offline" => return Some(false),
                    _ => {}
                },
                _ => {}
            }
        }
    }
    None
}

fn is_near_mac(a: &str, b: &str) -> bool {
    if a.len() != 12 || b.len() != 12 || a[..10] != b[..10] {
        return false;
    }
    let Ok(ba) = u8::from_str_radix(&a[10..12], 16) else {
        return false;
    };
    let Ok(bb) = u8::from_str_radix(&b[10..12], 16) else {
        return false;
    };
    ba.abs_diff(bb) <= 3
}

/// Match a configured charger BLE address against UGREEN account `deviceList`
/// (`cloud/upload.py::match_charger`).
///
/// Precedence:
/// 1. Exactly 1 `"exact"` match (`ble in macs`). Multiple -> `IdentityError`.
/// 2. Exactly 1 `"near"` match (same first 10 hex + last byte diff <= 3). Multiple -> `IdentityError`.
/// 3. `"only"` if exactly 1 X783 in account AND none report any MAC fields.
/// 4. Otherwise -> `IdentityError`.
pub fn match_charger(devices: &[Value], ble_address: &str) -> Result<MatchedCharger, CloudError> {
    let ble = mac_12_hex(ble_address);
    let x783s: Vec<&Value> = devices.iter().filter(|d| is_x783_record(d)).collect();
    if x783s.is_empty() {
        return Err(CloudError::Identity(
            "no UGREEN X783 charger found in this account".into(),
        ));
    }

    let make = |rec: &Value, kind: MatchKind| -> Result<MatchedCharger, CloudError> {
        let device_code = record_device_code(rec);
        let iot_id = record_iot_id(rec);
        if device_code.is_empty() || iot_id.is_empty() {
            return Err(CloudError::Identity(
                "matched X783 record is missing deviceUniqueCode or iotId".into(),
            ));
        }
        Ok(MatchedCharger {
            device_code,
            iot_id,
            name: record_name(rec),
            macs: extract_macs(rec),
            online: parse_online_flag(rec),
            match_kind: kind,
        })
    };

    if ble.len() == 12 {
        let exact: Vec<&Value> = x783s
            .iter()
            .copied()
            .filter(|d| extract_macs(d).iter().any(|m| m == &ble))
            .collect();
        if exact.len() == 1 {
            return make(exact[0], MatchKind::Exact);
        }
        if exact.len() > 1 {
            return Err(CloudError::Identity(
                "multiple X783 chargers matched the exact MAC address".into(),
            ));
        }

        let near: Vec<&Value> = x783s
            .iter()
            .copied()
            .filter(|d| extract_macs(d).iter().any(|m| is_near_mac(m, &ble)))
            .collect();
        if near.len() == 1 {
            return make(near[0], MatchKind::Near);
        }
        if near.len() > 1 {
            return Err(CloudError::Identity(
                "multiple X783 chargers matched nearby MAC addresses".into(),
            ));
        }
    }

    let any_reports_mac = x783s.iter().any(|d| !extract_macs(d).is_empty());
    if x783s.len() == 1 && !any_reports_mac {
        return make(x783s[0], MatchKind::Only);
    }

    Err(CloudError::Identity(
        "configured X783 charger was not matched in the UGREEN account".into(),
    ))
}

/// Extract all X783 chargers with both a MAC and an `iotId` (for shared account gateway session).
pub fn account_chargers(devices: &[Value]) -> Vec<AccountChargerEntry> {
    let mut out = Vec::new();
    for rec in devices.iter().filter(|d| is_x783_record(d)) {
        let macs = extract_macs(rec);
        let iot_id = record_iot_id(rec);
        if macs.is_empty() || iot_id.is_empty() {
            continue;
        }
        out.push(AccountChargerEntry {
            address: format_colon_mac(&macs[0]),
            iot_id,
            name: record_name(rec),
            device_code: record_device_code(rec),
            online: parse_online_flag(rec),
        });
    }
    out
}

/// Entries of a registration that did not finish, for example after a wrong Wi-Fi password: UGREEN has no Cloud
/// identifier for them, so they cannot be monitored. They only have to be seen, because they block the next
/// registration until they are removed.
pub fn unfinished_chargers(devices: &[Value]) -> Vec<AccountChargerEntry> {
    devices
        .iter()
        .filter(|d| is_x783_record(d) && record_iot_id(d).is_empty() && !record_device_code(d).is_empty())
        .map(|rec| AccountChargerEntry {
            address: extract_macs(rec).first().map(|m| format_colon_mac(m)).unwrap_or_default(),
            iot_id: String::new(),
            name: record_name(rec),
            device_code: record_device_code(rec),
            online: None,
        })
        .collect()
}

/// Everything the owner can remove from the account.
pub fn listed_chargers(devices: &[Value]) -> Vec<AccountChargerEntry> {
    let mut all = account_chargers(devices);
    all.extend(unfinished_chargers(devices));
    all
}

impl AccountChargerEntry {
    /// Registered to the end. Only such a charger can be monitored through the Cloud.
    pub fn is_finished(&self) -> bool {
        !self.iot_id.is_empty()
    }
}

/// Classify account device inventory against an optional configured BLE address.
pub fn classify_account(devices: &[Value], configured_address: &str) -> AccountClassification {
    if devices.is_empty() {
        return AccountClassification::NoDevices;
    }
    let x783s: Vec<&Value> = devices.iter().filter(|d| is_x783_record(d)).collect();
    if x783s.is_empty() {
        return AccountClassification::NoX783;
    }
    if !configured_address.is_empty() && match_charger(devices, configured_address).is_err() {
        return AccountClassification::ConfiguredMissing;
    }
    AccountClassification::Found
}
