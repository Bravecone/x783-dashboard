//! Manage-devices view model and action rules (`desktop/x783_dashboard/devices.py`).

use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use x783_protocol::NETWORK_RESET_COMMAND;

use crate::journal::{enabled_reset_paths, normalize_mac, valid_ascii_id};

pub const X783_PRODUCT: &str = "030002";
pub const X783_MODEL: &str = "UGREEN Nexode Pro 300W (X783)";

pub const ACTION_DETAILS: &str = "details";
pub const ACTION_REMOVE_ACCOUNT: &str = "remove_account";
pub const ACTION_FACTORY_RESET: &str = "factory_reset";
pub const ACTION_NETWORK_RESET: &str = "network_reset";
pub const ACTION_REPAIR: &str = "repair";
pub const ACTION_REMOVE_LOCAL: &str = "remove_local";
pub const ACTION_USE_BLUETOOTH: &str = "use_bluetooth";

pub const INVENTORY_NONE: &str = "none";
pub const INVENTORY_CACHED: &str = "cached";
pub const INVENTORY_FRESH: &str = "fresh";
pub const INVENTORY_UNAVAILABLE: &str = "unavailable";
pub const INVENTORY_REMOVED: &str = "removed";

pub const CONFIGURED_ACTIONS: &[&str] = &[
    ACTION_DETAILS,
    ACTION_REMOVE_ACCOUNT,
    ACTION_FACTORY_RESET,
    ACTION_NETWORK_RESET,
    ACTION_REPAIR,
    ACTION_REMOVE_LOCAL,
];

pub const REMOVED_ACTIONS: &[&str] = &[
    ACTION_DETAILS,
    ACTION_REPAIR,
    ACTION_USE_BLUETOOTH,
    ACTION_FACTORY_RESET,
    ACTION_NETWORK_RESET,
    ACTION_REMOVE_LOCAL,
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CloudAssociationSnapshot {
    pub account: String,
    pub region: String,
    pub address: String,
    pub iot_id: String,
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CachedDeviceRecord {
    pub address: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManagedDevice {
    pub key: String,
    pub name: String,
    pub product: String,
    pub device_type: String,
    pub address: String,
    pub serial: String,
    pub iot_id: String,
    pub configured: bool,
    pub in_account: Option<bool>,
    pub account_source: String,
    pub account_note: String,
    pub cloud_online: Option<bool>,
    pub connection: String,
    pub transport: String,
    pub firmware: Option<u16>,
    pub complete: bool,
    pub removed_at: Option<f64>,
    pub actions: Vec<String>,
}

impl ManagedDevice {
    pub fn is_x783(&self) -> bool {
        self.product == X783_PRODUCT
    }

    pub fn model(&self) -> String {
        if self.is_x783() {
            X783_MODEL.to_string()
        } else {
            let dt = if self.device_type.is_empty() {
                "type not reported"
            } else {
                &self.device_type
            };
            format!("Other UGREEN device ({dt})")
        }
    }

    pub fn identifier(&self) -> String {
        if !self.address.is_empty() {
            self.address.clone()
        } else if !self.serial.is_empty() {
            format!("Serial {}", self.serial)
        } else {
            "—".to_string()
        }
    }

    pub fn status_text(&self) -> String {
        if self.configured {
            return self.connection.clone();
        }
        match self.cloud_online {
            Some(true) => "Online in UGREEN Cloud".into(),
            Some(false) => "Offline in UGREEN Cloud".into(),
            None => "Status not reported".into(),
        }
    }
}

pub fn connection_text(cloud_mode: bool, conn_state: &str, charger_status: Option<i64>) -> String {
    if conn_state == "Connected" {
        return if cloud_mode {
            "Online — connected through UGREEN Cloud"
        } else {
            "Online — connected over Bluetooth"
        }
        .to_string();
    }
    if cloud_mode && charger_status.is_some_and(|s| s != 1) {
        return "Offline in UGREEN Cloud".to_string();
    }
    if conn_state == "Disconnected" {
        return "Not connected".to_string();
    }
    "Connecting…".to_string()
}

pub fn actions_for(dev: &ManagedDevice) -> Vec<String> {
    if dev.configured && dev.is_x783() {
        if dev.in_account == Some(false) {
            return REMOVED_ACTIONS
                .iter()
                .filter(|&&a| a != ACTION_USE_BLUETOOTH || dev.transport == "cloud")
                .map(|s| s.to_string())
                .collect();
        }
        return CONFIGURED_ACTIONS.iter().map(|s| s.to_string()).collect();
    }
    vec![ACTION_DETAILS.to_string()]
}

pub const fn network_reset_supported() -> bool {
    NETWORK_RESET_COMMAND.is_some()
}

/// Transport a remote factory reset would use right now, or `None` (always `None` in release builds).
pub fn remote_reset_path(
    dev: &ManagedDevice,
    cloud_mode: bool,
    conn_state: &str,
) -> Option<&'static str> {
    if !dev.configured || !dev.is_x783() || conn_state != "Connected" {
        return None;
    }
    let path = if cloud_mode { "cloud" } else { "bluetooth" };
    if cloud_mode && dev.iot_id.is_empty() {
        return None;
    }
    let enabled = enabled_reset_paths();
    if enabled.contains(path) {
        Some(path)
    } else {
        None
    }
}

fn parse_online(raw: &serde_json::Map<String, Value>) -> Option<bool> {
    for key in ["onlineStatus", "status", "online"] {
        if let Some(v) = raw.get(key) {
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
                _ => {}
            }
        }
    }
    None
}

pub fn parse_inventory_record(raw: &serde_json::Map<String, Value>, idx: usize) -> ManagedDevice {
    let extra = raw.get("extra").and_then(Value::as_object);
    let product: String = raw
        .get("productSerialNo")
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .take(32)
        .collect();
    let serial = raw
        .get("deviceUniqueCode")
        .and_then(Value::as_str)
        .filter(|s| valid_ascii_id(s, 128))
        .unwrap_or("")
        .to_string();
    let iot = extra
        .and_then(|e| e.get("iotId"))
        .and_then(Value::as_str)
        .filter(|s| valid_ascii_id(s, 512))
        .unwrap_or("")
        .to_string();
    let mac = raw
        .get("deviceMac")
        .and_then(Value::as_str)
        .and_then(normalize_mac)
        .unwrap_or_default();
    let dtype: String = raw
        .get("deviceType")
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .take(64)
        .collect();
    let raw_name = raw
        .get("nickName")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| raw.get("deviceName").and_then(Value::as_str).filter(|s| !s.is_empty()))
        .unwrap_or(if product == X783_PRODUCT {
            "X783"
        } else {
            "UGREEN device"
        });
    let name: String = raw_name.chars().take(64).collect();
    let complete = product != X783_PRODUCT
        || (!mac.is_empty() && !serial.is_empty() && !iot.is_empty() && dtype == "smart_charger");
    let key = if !mac.is_empty() && product == X783_PRODUCT {
        mac.clone()
    } else if !serial.is_empty() {
        format!("product:{serial}")
    } else {
        format!("product:{idx}")
    };
    ManagedDevice {
        key,
        name,
        product,
        device_type: dtype,
        address: mac,
        serial,
        iot_id: iot,
        configured: false,
        in_account: Some(true),
        account_source: INVENTORY_FRESH.to_string(),
        account_note: String::new(),
        cloud_online: parse_online(raw),
        connection: String::new(),
        transport: String::new(),
        firmware: None,
        complete,
        removed_at: None,
        actions: Vec::new(),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn build_device_list(
    address: &str,
    name: &str,
    cloud_mode: bool,
    conn_state: &str,
    snapshot: Option<&CloudAssociationSnapshot>,
    cached: Option<&[CachedDeviceRecord]>,
    inventory: Option<&[serde_json::Map<String, Value>]>,
    inventory_state: &str,
    inventory_account: &str,
    charger_status: Option<i64>,
    firmware: Option<u16>,
    removed_at: Option<f64>,
    association_created: Option<f64>,
) -> Vec<ManagedDevice> {
    let mut devices: Vec<ManagedDevice> = Vec::new();
    let snap = snapshot.filter(|s| s.address == address);
    let has_configured = !address.is_empty();
    if has_configured {
        devices.push(ManagedDevice {
            key: address.to_string(),
            name: if name.is_empty() {
                "X783".into()
            } else {
                name.to_string()
            },
            product: X783_PRODUCT.to_string(),
            device_type: "smart_charger".to_string(),
            address: address.to_string(),
            serial: String::new(),
            iot_id: snap.map(|s| s.iot_id.clone()).unwrap_or_default(),
            configured: true,
            in_account: None,
            account_source: INVENTORY_NONE.to_string(),
            account_note: String::new(),
            cloud_online: if cloud_mode {
                charger_status.map(|s| s == 1)
            } else {
                None
            },
            connection: connection_text(cloud_mode, conn_state, charger_status),
            transport: if cloud_mode { "cloud" } else { "bluetooth" }.to_string(),
            firmware,
            complete: true,
            removed_at: None,
            actions: Vec::new(),
        });
    }

    let fresh = inventory_state == INVENTORY_FRESH && inventory.is_some();
    let other_account = fresh
        && snap.is_some_and(|s| !inventory_account.is_empty() && s.account != inventory_account);

    if let (true, Some(inv)) = (fresh, inventory) {
        for (idx, raw) in inv.iter().enumerate() {
            let dev = parse_inventory_record(raw, idx);
            if has_configured
                && !other_account
                && dev.is_x783()
                && dev.address == devices[0].address
            {
                let cfg = &mut devices[0];
                cfg.in_account = Some(true);
                cfg.account_source = INVENTORY_FRESH.to_string();
                cfg.serial = dev.serial;
                if cfg.iot_id.is_empty() {
                    cfg.iot_id = dev.iot_id;
                }
                cfg.complete = dev.complete;
                if cfg.cloud_online.is_none() {
                    cfg.cloud_online = dev.cloud_online;
                }
                continue;
            }
            devices.push(dev);
        }
        if has_configured && devices[0].in_account.is_none() {
            if other_account {
                devices[0].account_note =
                    "Registered to a different account than the one signed in".into();
            } else {
                devices[0].in_account = Some(false);
                devices[0].account_source = INVENTORY_FRESH.to_string();
            }
        }
    } else if let Some(cached_list) = cached {
        for c in cached_list {
            if c.address.is_empty() {
                continue;
            }
            if has_configured && c.address == devices[0].address {
                devices[0].in_account = Some(true);
                devices[0].account_source = INVENTORY_CACHED.to_string();
                continue;
            }
            devices.push(ManagedDevice {
                key: c.address.clone(),
                name: if c.name.is_empty() {
                    "X783".into()
                } else {
                    c.name.clone()
                },
                product: X783_PRODUCT.to_string(),
                device_type: "smart_charger".to_string(),
                address: c.address.clone(),
                serial: String::new(),
                iot_id: String::new(),
                configured: false,
                in_account: Some(true),
                account_source: INVENTORY_CACHED.to_string(),
                account_note: String::new(),
                cloud_online: None,
                connection: String::new(),
                transport: String::new(),
                firmware: None,
                complete: true,
                removed_at: None,
                actions: Vec::new(),
            });
        }
    }

    if has_configured {
        if let Some(rem) = removed_at
            && devices[0].account_source != INVENTORY_FRESH
            && association_created.is_none_or(|ac| rem >= ac)
        {
            devices[0].in_account = Some(false);
            devices[0].account_source = INVENTORY_REMOVED.to_string();
            devices[0].removed_at = Some(rem);
        }
        if devices[0].in_account.is_none() && devices[0].account_note.is_empty() {
            devices[0].account_note = if inventory_state == INVENTORY_UNAVAILABLE {
                "Account list could not be refreshed"
            } else if cloud_mode {
                "Account membership not checked"
            } else {
                "Not checked (Bluetooth mode is offline)"
            }
            .to_string();
        }
    }

    for d in &mut devices {
        d.actions = actions_for(d);
    }
    devices
}

pub fn inventory_summary(
    state: &str,
    cached_at: Option<f64>,
    fresh_at: Option<f64>,
    why: &str,
) -> String {
    let when = |t: Option<f64>| -> String {
        let Some(ts) = t else {
            return "an earlier sign-in".into();
        };
        let dt = TimeZone::system().to_datetime(
            Timestamp::from_second(ts.floor() as i64).unwrap_or(Timestamp::UNIX_EPOCH),
        );
        format!(
            "{:02} {:02} {:02}:{:02}",
            dt.day(),
            dt.month(),
            dt.hour(),
            dt.minute()
        )
    };
    match state {
        INVENTORY_FRESH => format!("Account list refreshed {}.", when(fresh_at)),
        INVENTORY_UNAVAILABLE => {
            let tail = if why.is_empty() {
                String::new()
            } else {
                format!(": {why}")
            };
            format!("The account list could not be refreshed{tail}. Showing what this PC knows.")
        }
        INVENTORY_CACHED => format!(
            "Account list from the Cloud sign-in on {}. Refresh to check it.",
            when(cached_at)
        ),
        _ => "Showing the charger configured on this PC. Refresh to check your UGREEN account."
            .to_string(),
    }
}
