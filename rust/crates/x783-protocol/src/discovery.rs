//! Charger discovery classifier & deduplicator for BLE advertisements (pure logic, no Bluetooth I/O).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::advert::{
    NAME_HINTS, UgreenAdvert, X783_ADV_SERVICE, decode_manufacturer, norm_address,
};

/// Classification of a discovered BLE advertiser.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceKind {
    X783,
    Possible,
    Ugreen,
}

impl DeviceKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::X783 => "x783",
            Self::Possible => "possible",
            Self::Ugreen => "ugreen",
        }
    }

    pub const fn sort_rank(self) -> u8 {
        match self {
            Self::X783 => 0,
            Self::Possible => 1,
            Self::Ugreen => 2,
        }
    }
}

/// Deduplicated advertiser record accumulated during a discovery scan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FoundDevice {
    pub key: String,
    pub address: String,
    pub kind: DeviceKind,
    pub name: Option<String>,
    pub rssi: Option<i16>,
    pub best_rssi: Option<i16>,
    pub product_id: Option<u32>,
    pub embedded_mac: Option<String>,
    pub device_status: Option<String>,
    pub first_seen: f64,
    pub last_seen: f64,
    pub count: u64,
    pub addresses: Vec<String>,
}

/// Flat scalar identity summary stored with a profile after the connection test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceIdentitySummary {
    pub product_id: Option<String>,
    pub embedded_mac: Option<String>,
    pub advertised_name: Option<String>,
    pub kind: String,
}

impl FoundDevice {
    pub const fn selectable(&self) -> bool {
        matches!(self.kind, DeviceKind::X783 | DeviceKind::Possible)
    }

    pub fn label(&self) -> String {
        match self.kind {
            DeviceKind::X783 => "UGREEN Nexode Pro 300W X783".into(),
            DeviceKind::Possible => "possibly a UGREEN charger (not identified)".into(),
            DeviceKind::Ugreen => match self.product_id {
                Some(pid) => format!("other UGREEN product {pid:06X} (not supported)"),
                None => "other UGREEN product (not supported)".into(),
            },
        }
    }

    /// What the advertisement proved (stored with the profile after the connection test).
    pub fn identity(&self) -> DeviceIdentitySummary {
        DeviceIdentitySummary {
            product_id: self.product_id.map(|pid| format!("{pid:06X}")),
            embedded_mac: self.embedded_mac.clone(),
            advertised_name: self.name.clone(),
            kind: self.kind.as_str().to_string(),
        }
    }
}

/// Classify a BLE advertisement without writing to any device.
pub fn classify(
    name: Option<&str>,
    service_uuids: &[&str],
    mfr: &BTreeMap<u16, Vec<u8>>,
) -> (Option<DeviceKind>, Option<UgreenAdvert>) {
    if let Some(adv) = decode_manufacturer(mfr) {
        let kind = if adv.is_x783() {
            DeviceKind::X783
        } else {
            DeviceKind::Ugreen
        };
        return (Some(kind), Some(adv));
    }
    let has_service = service_uuids
        .iter()
        .any(|u| u.eq_ignore_ascii_case(X783_ADV_SERVICE));
    let has_name = name.is_some_and(|n| {
        let lower = n.to_ascii_lowercase();
        NAME_HINTS.iter().any(|h| lower.contains(h))
    });
    if has_service || has_name {
        return (Some(DeviceKind::Possible), None);
    }
    (None, None)
}

/// Accumulates BLE advertisements during a scan.
///
/// Entries are deduplicated by embedded MAC when present, listed in first-seen order (never sorted
/// by RSSI), and never preselected when more than one X783 is heard.
#[derive(Debug, Default, Clone)]
pub struct DiscoveryCollector {
    by_key: BTreeMap<String, FoundDevice>,
    by_address: BTreeMap<String, String>,
    pub adverts: u64,
    pub others: BTreeSet<String>,
}

impl DiscoveryCollector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(
        &mut self,
        address: &str,
        name: Option<&str>,
        rssi: Option<i16>,
        service_uuids: &[&str],
        mfr: &BTreeMap<u16, Vec<u8>>,
        t: f64,
    ) -> bool {
        self.adverts += 1;
        let address = norm_address(address);
        let (mut kind_opt, adv) = classify(name, service_uuids, mfr);
        if kind_opt.is_none() {
            if let Some(existing_key) = self.by_address.get(&address) {
                if let Some(existing) = self.by_key.get(existing_key) {
                    kind_opt = Some(existing.kind);
                }
            } else {
                if self.others.len() < 10_000 {
                    self.others.insert(address);
                }
                return false;
            }
        }
        let kind = kind_opt.expect("kind resolved");
        let mut key = adv
            .as_ref()
            .and_then(|a| a.mac.clone())
            .unwrap_or_else(|| address.clone());
        if !self.by_key.contains_key(&key)
            && let Some(mapped) = self.by_address.get(&address)
        {
            key = mapped.clone();
        }
        let is_new = !self.by_key.contains_key(&key);
        let dev = self.by_key.entry(key.clone()).or_insert_with(|| FoundDevice {
            key: key.clone(),
            address: address.clone(),
            kind,
            name: None,
            rssi: None,
            best_rssi: None,
            product_id: None,
            embedded_mac: None,
            device_status: None,
            first_seen: t,
            last_seen: t,
            count: 0,
            addresses: Vec::new(),
        });
        if !is_new && kind != DeviceKind::Possible && dev.kind == DeviceKind::Possible {
            dev.kind = kind;
        }
        if let Some(a) = adv {
            dev.device_status = a.device_status().map(str::to_string);
            dev.product_id = Some(a.product_id);
            dev.embedded_mac = a.mac;
        }
        if let Some(n) = name
            && !n.is_empty()
        {
            dev.name = Some(n.to_string());
        }
        dev.address = address.clone();
        if !dev.addresses.contains(&address) {
            dev.addresses.push(address.clone());
        }
        self.by_address.insert(address.clone(), key);
        let changed = is_new || rssi != dev.rssi;
        dev.rssi = rssi;
        if let Some(r) = rssi
            && dev.best_rssi.is_none_or(|b| r > b)
        {
            dev.best_rssi = Some(r);
        }
        dev.last_seen = t;
        dev.count += 1;
        self.others.remove(&address);
        changed
    }

    /// Return discovered devices grouped by kind (`x783`, `possible`, `ugreen`) and first-seen order.
    pub fn devices(&self) -> Vec<FoundDevice> {
        let mut list: Vec<FoundDevice> = self.by_key.values().cloned().collect();
        list.sort_by(|a, b| {
            a.kind
                .sort_rank()
                .cmp(&b.kind.sort_rank())
                .then_with(|| a.first_seen.total_cmp(&b.first_seen))
        });
        list
    }

    pub fn supported(&self) -> Vec<FoundDevice> {
        self.devices()
            .into_iter()
            .filter(|d| d.kind == DeviceKind::X783)
            .collect()
    }

    /// Only an unambiguous single supported X783 is pre-selected (never strongest RSSI of several).
    pub fn preselect(&self) -> Option<FoundDevice> {
        let mut sup = self.supported();
        if sup.len() == 1 {
            sup.pop()
        } else {
            None
        }
    }
}

/// Format RSSI into bar-meter text (`▂▄▆█ -52 dBm` or `—`).
pub fn signal_text(rssi: Option<i16>) -> String {
    let Some(r) = rssi else {
        return "—".into();
    };
    let bars_count = ((i32::from(r) + 100) / 12).clamp(1, 4) as usize;
    let bars: String = ['▂', '▄', '▆', '█'].into_iter().take(bars_count).collect();
    format!("{bars} {r} dBm")
}
