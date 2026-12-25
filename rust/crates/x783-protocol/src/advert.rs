//! X783 BLE advertisement decoding, target identification, and presence tracking (pure logic, no Bluetooth I/O).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// UGREEN company identifier as read big-endian by the app (`0F A6` on air).
pub const UGREEN_CID: u16 = 0x0FA6;
/// UGREEN company identifier as reported little-endian by Windows/WinRT/Bleak.
pub const UGREEN_CID_LE: u16 = 0xA60F;
/// 24-bit X783 product identifier in UGREEN manufacturer data.
pub const X783_PRODUCT_ID: u32 = 0x030002;
/// X783 advertised 128-bit service UUID.
pub const X783_ADV_SERVICE: &str = "000000ee-0000-1000-8000-00805f9b34fb";
pub const NAME_HINTS: [&str; 3] = ["x783", "nexode", "ugreen"];

/// Normalize a BLE MAC address (`aa-bb-cc-dd-ee-ff` -> `AA:BB:CC:DD:EE:FF`).
pub fn norm_address(address: &str) -> String {
    address.trim().to_ascii_uppercase().replace('-', ":")
}

/// Format 6 MAC bytes as upper-case colon-separated hex.
pub fn format_mac(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// Decoded UGREEN manufacturer-specific advertisement payload (without the 2-byte CID).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UgreenAdvert {
    pub broadcast_version: u8,
    pub comm_version: u8,
    pub product_id: u32,
    pub mac: Option<String>,
    /// Position 13 in the on-air payload (unknown for X783).
    pub byte13: Option<u8>,
    pub flags: Option<u8>,
    pub extra: Vec<u8>,
    pub raw: Vec<u8>,
}

impl UgreenAdvert {
    #[inline]
    pub const fn is_x783(&self) -> bool {
        self.product_id == X783_PRODUCT_ID
    }

    fn bit(&self, n: u8) -> Option<bool> {
        self.flags.map(|f| ((f >> n) & 1) != 0)
    }

    pub fn requires_encryption(&self) -> Option<bool> {
        self.bit(0)
    }

    pub fn supports_ctkd(&self) -> Option<bool> {
        self.bit(1)
    }

    pub fn supports_spp(&self) -> Option<bool> {
        self.bit(4)
    }

    pub fn device_status(&self) -> Option<&'static str> {
        self.flags.map(|f| match (f >> 2) & 3 {
            0 => "classic BT disconnected",
            1 => "classic BT connected",
            _ => "reserved",
        })
    }

    pub fn product_id_hex(&self) -> String {
        format!("{:06X}", self.product_id)
    }
}

/// Decode a UGREEN broadcast from a `{company_id: payload_without_cid}` map (WinRT/Bleak convention).
pub fn decode_manufacturer(mfr: &BTreeMap<u16, Vec<u8>>) -> Option<UgreenAdvert> {
    let data = mfr.get(&UGREEN_CID_LE).or_else(|| mfr.get(&UGREEN_CID))?;
    if data.len() < 12 {
        return None;
    }
    let user = &data[5..];
    Some(UgreenAdvert {
        broadcast_version: data[0],
        comm_version: data[1],
        product_id: ((data[2] as u32) << 16) | ((data[3] as u32) << 8) | (data[4] as u32),
        mac: (user.len() >= 6).then(|| format_mac(&user[..6])),
        byte13: user.get(6).copied(),
        flags: user.get(7).copied(),
        extra: if user.len() > 8 {
            user[8..].to_vec()
        } else {
            Vec::new()
        },
        raw: data.clone(),
    })
}

/// Result of matching a BLE advertisement against a target charger MAC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub is_target: bool,
    pub reasons: Vec<String>,
    pub advert: Option<UgreenAdvert>,
}

impl Identity {
    pub fn is_candidate(&self) -> bool {
        !self.reasons.is_empty()
    }
}

/// Determine whether a BLE advertiser matches `target` MAC directly or via embedded X783 MAC.
pub fn identify(
    address: &str,
    name: Option<&str>,
    service_uuids: &[&str],
    mfr: &BTreeMap<u16, Vec<u8>>,
    target: &str,
) -> Identity {
    let target = norm_address(target);
    let mut reasons = Vec::new();
    let addr_match = norm_address(address) == target;
    if addr_match {
        reasons.push("address".into());
    }
    let adv = decode_manufacturer(mfr);
    let mac_match = adv
        .as_ref()
        .is_some_and(|a| a.is_x783() && a.mac.as_deref() == Some(target.as_str()));
    if let Some(a) = &adv {
        reasons.push(format!("UGREEN product {:06X}", a.product_id));
        if mac_match && !addr_match {
            reasons.push("embedded MAC".into());
        }
    }
    if let Some(n) = name {
        let lower = n.to_ascii_lowercase();
        if NAME_HINTS.iter().any(|h| lower.contains(h)) {
            reasons.push("name".into());
        }
    }
    if service_uuids
        .iter()
        .any(|u| u.eq_ignore_ascii_case(X783_ADV_SERVICE))
    {
        reasons.push("service 00EE".into());
    }
    Identity {
        is_target: addr_match || mac_match,
        reasons,
        advert: adv,
    }
}

/// Presence state for [`AdvTracker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdvState {
    Never,
    Present,
    Lost,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AdvEvent {
    Found {
        first: bool,
        gap_s: Option<f64>,
        last_seen: Option<f64>,
    },
    Lost {
        last_seen: f64,
        silent_s: f64,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdvWindow {
    pub count: u64,
    pub max_interval_s: Option<f64>,
    pub state: AdvState,
}

/// Presence state machine for one advertiser (`Never -> Present <-> Lost`).
#[derive(Debug, Clone)]
pub struct AdvTracker {
    pub gap_s: f64,
    pub state: AdvState,
    pub first: Option<f64>,
    pub last: Option<f64>,
    pub count: u64,
    pub lost_at: Option<f64>,
    w_count: u64,
    w_max_interval: f64,
}

impl AdvTracker {
    pub fn new(gap_s: f64) -> Self {
        Self {
            gap_s,
            state: AdvState::Never,
            first: None,
            last: None,
            count: 0,
            lost_at: None,
            w_count: 0,
            w_max_interval: 0.0,
        }
    }

    pub fn seen(&mut self, t: f64) -> Option<AdvEvent> {
        let event = match self.state {
            AdvState::Never => {
                self.first = Some(t);
                Some(AdvEvent::Found {
                    first: true,
                    gap_s: None,
                    last_seen: None,
                })
            }
            AdvState::Lost => {
                let prev = self.last.unwrap_or(t);
                Some(AdvEvent::Found {
                    first: false,
                    gap_s: Some(((t - prev) * 1000.0).round() / 1000.0),
                    last_seen: Some(prev),
                })
            }
            AdvState::Present => None,
        };
        if let Some(prev) = self.last
            && self.state == AdvState::Present
        {
            self.w_max_interval = self.w_max_interval.max(t - prev);
        }
        self.state = AdvState::Present;
        self.last = Some(t);
        self.count += 1;
        self.w_count += 1;
        event
    }

    pub fn check(&mut self, now: f64) -> Option<AdvEvent> {
        if self.state == AdvState::Present
            && let Some(prev) = self.last
            && now - prev > self.gap_s
        {
            self.state = AdvState::Lost;
            self.lost_at = Some(now);
            return Some(AdvEvent::Lost {
                last_seen: prev,
                silent_s: ((now - prev) * 1000.0).round() / 1000.0,
            });
        }
        None
    }

    pub fn window(&mut self, now: f64) -> AdvWindow {
        let open_gap = self.last.map(|l| now - l);
        let max_interval_s = self.last.map(|_| {
            let m = self.w_max_interval.max(open_gap.unwrap_or(0.0));
            (m * 1000.0).round() / 1000.0
        });
        let out = AdvWindow {
            count: self.w_count,
            max_interval_s,
            state: self.state,
        };
        self.w_count = 0;
        self.w_max_interval = 0.0;
        out
    }
}
