//! Pure BLE advertisement parsers, target pinning, and GATT profile validation for onboarding.

use std::collections::BTreeMap;
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use crate::error::OnboardingError;
use crate::payloads::{canonical_mac, parse_serial};

pub const COMPANY: u16 = 0x0FA6;
pub const X783_PRODUCT: u32 = 0x030002;
pub const SERVICE_UUID: &str = "0000ffe0-0000-1000-8000-00805f9b34fb";
pub const CHARACTERISTIC_UUID: &str = "0000ffe1-0000-1000-8000-00805f9b34fb";
pub const FRESH_ADVERTISEMENT_MAX_AGE_S: f64 = 60.0;

#[derive(Clone, PartialEq, Eq)]
pub struct OnboardingAdvertisement {
    pub address: String,
    pub product_id: u32,
    pub mac: String,
    pub version: u8,
    pub kind: u8,
    pub user_data: Vec<u8>,
}

impl fmt::Debug for OnboardingAdvertisement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OnboardingAdvertisement")
            .field("product_id", &format_args!("0x{:06X}", self.product_id))
            .field("version", &self.version)
            .field("kind", &self.kind)
            .finish()
    }
}

pub fn parse_manufacturer(
    address: &str,
    raw: &[u8],
) -> Result<OnboardingAdvertisement, OnboardingError> {
    if !(14..=254).contains(&raw.len()) {
        return Err(OnboardingError::protocol("invalid_manufacturer_data"));
    }
    let company = u16::from_be_bytes([raw[0], raw[1]]);
    if company != COMPANY {
        return Err(OnboardingError::protocol("invalid_manufacturer_data"));
    }
    let product = ((raw[4] as u32) << 16) | ((raw[5] as u32) << 8) | (raw[6] as u32);
    if product != X783_PRODUCT {
        return Err(OnboardingError::identity("not_x783"));
    }
    let user = &raw[7..];
    let mac = canonical_mac(&hex::encode(&user[..6]))?;
    Ok(OnboardingAdvertisement {
        address: address.to_string(),
        product_id: product,
        mac,
        version: raw[2],
        kind: raw[3],
        user_data: user.to_vec(),
    })
}

/// Parse WinRT/Bleak manufacturer data map (company ID stored as LE u16 on Windows).
pub fn parse_ble_manufacturer_map(
    address: &str,
    manufacturer_data: &BTreeMap<u16, Vec<u8>>,
) -> Result<OnboardingAdvertisement, OnboardingError> {
    let mut matches = Vec::new();
    for (&company, value) in manufacturer_data {
        let mut raw = Vec::with_capacity(2 + value.len());
        raw.extend_from_slice(&company.to_le_bytes());
        raw.extend_from_slice(value);
        if u16::from_be_bytes([raw[0], raw[1]]) == COMPANY {
            matches.push(parse_manufacturer(address, &raw)?);
        }
    }
    if matches.len() != 1 {
        return Err(OnboardingError::identity("missing_or_ambiguous_x783"));
    }
    Ok(matches.remove(0))
}

/// Parse a raw BLE AD record list (length-type-value sequence).
pub fn parse_ad_record(
    address: &str,
    raw: &[u8],
) -> Result<OnboardingAdvertisement, OnboardingError> {
    if raw.is_empty() || raw.len() > 1650 {
        return Err(OnboardingError::protocol("invalid_ad_record_length"));
    }
    let mut offset = 0usize;
    let mut matches = Vec::new();
    while offset < raw.len() {
        let size = raw[offset] as usize;
        if size == 0 {
            if raw[offset..].iter().any(|&b| b != 0) {
                return Err(OnboardingError::protocol("invalid_ad_padding"));
            }
            break;
        }
        let end = offset + size + 1;
        if size < 1 || end > raw.len() {
            return Err(OnboardingError::protocol("truncated_ad_record"));
        }
        if raw[offset + 1] == 0xFF {
            let value = &raw[offset + 2..end];
            if value.len() >= 2 && value[..2] == COMPANY.to_be_bytes() {
                matches.push(parse_manufacturer(address, value)?);
            }
        }
        offset = end;
    }
    if matches.len() != 1 {
        return Err(OnboardingError::identity("missing_or_ambiguous_x783"));
    }
    Ok(matches.remove(0))
}

pub fn select_device<'a>(
    candidates: &'a [OnboardingAdvertisement],
    address: &str,
    expected_mac: &str,
) -> Result<&'a OnboardingAdvertisement, OnboardingError> {
    let target_mac = canonical_mac(expected_mac)?;
    let matches: Vec<&OnboardingAdvertisement> = candidates
        .iter()
        .filter(|v| v.address.eq_ignore_ascii_case(address))
        .collect();
    if matches.len() != 1
        || matches[0].product_id != X783_PRODUCT
        || matches[0].mac != target_mac
    {
        return Err(OnboardingError::identity("device_selection_mismatch"));
    }
    Ok(matches[0])
}

#[derive(Clone, PartialEq, Eq)]
pub struct TargetPin {
    pub address: String,
    pub mac: String,
    pub serial: String,
    pub model: String,
    pub product_id: u32,
}

impl fmt::Debug for TargetPin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<TargetPin redacted>")
    }
}

impl TargetPin {
    pub fn new(address: impl Into<String>, mac: impl Into<String>, serial: impl Into<String>) -> Self {
        Self {
            address: address.into(),
            mac: mac.into(),
            serial: serial.into(),
            model: "X783".to_string(),
            product_id: X783_PRODUCT,
        }
    }

    pub fn validate(&self) -> Result<(), OnboardingError> {
        canonical_mac(&self.address)?;
        canonical_mac(&self.mac)?;
        if !self.serial.is_ascii() {
            return Err(OnboardingError::identity("invalid_target_serial"));
        }
        parse_serial(self.serial.as_bytes())
            .map_err(|_| OnboardingError::identity("invalid_target_serial"))?;
        if self.model != "X783" || self.product_id != X783_PRODUCT {
            return Err(OnboardingError::identity("unsupported_target"));
        }
        Ok(())
    }

    pub fn fingerprint(&self) -> Result<String, OnboardingError> {
        target_fingerprint(self)
    }
}

/// Byte-identical SHA-256 target fingerprint matching Python `hardware.target_fingerprint(pin)`.
pub fn target_fingerprint(pin: &TargetPin) -> Result<String, OnboardingError> {
    pin.validate()?;
    let val = serde_json::json!([
        canonical_mac(&pin.address)?,
        canonical_mac(&pin.mac)?,
        pin.serial,
        pin.model,
        pin.product_id
    ]);
    let raw = serde_json::to_vec(&val).map_err(|_| OnboardingError::state("invalid_target"))?;
    Ok(hex::encode(Sha256::digest(&raw)))
}

#[derive(Clone)]
pub struct Candidate {
    pub bluetooth_address: u64,
    pub advertisement: OnboardingAdvertisement,
    pub rssi: Option<i16>,
    pub observed_at: f64,
}

impl fmt::Debug for Candidate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Candidate")
            .field("rssi", &self.rssi)
            .field("observed_at", &self.observed_at)
            .finish()
    }
}

fn now_epoch_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

pub fn choose_candidate<'a>(
    candidates: &'a [Candidate],
    pin: &TargetPin,
    now: Option<f64>,
) -> Result<&'a Candidate, OnboardingError> {
    pin.validate()?;
    let advs: Vec<OnboardingAdvertisement> = candidates
        .iter()
        .map(|c| c.advertisement.clone())
        .collect();
    let selected = select_device(&advs, &pin.address, &pin.mac)?;
    let candidate = candidates
        .iter()
        .find(|c| &c.advertisement == selected)
        .ok_or_else(|| OnboardingError::identity("device_selection_mismatch"))?;
    let current = now.unwrap_or_else(now_epoch_s);
    let age = current - candidate.observed_at;
    if !age.is_finite() || !(0.0..=FRESH_ADVERTISEMENT_MAX_AGE_S).contains(&age) {
        return Err(OnboardingError::state(
            "fresh_target_advertisement_required",
        ));
    }
    Ok(candidate)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GattProfile {
    pub write_response: bool,
    pub fragment_size: usize,
}

impl GattProfile {
    pub fn from_mtu(mtu: u16, write_response: bool) -> Result<Self, OnboardingError> {
        if mtu < 23 {
            return Err(OnboardingError::protocol("invalid_mtu"));
        }
        let limit = ((mtu as usize).saturating_sub(3)).min(512);
        if limit < 1 {
            return Err(OnboardingError::protocol("invalid_mtu"));
        }
        Ok(Self {
            write_response,
            fragment_size: limit,
        })
    }
}
