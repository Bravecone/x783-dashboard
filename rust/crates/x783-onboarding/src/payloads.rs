//! Bounded encodings and decoders for the recovered X783 onboarding wire payloads.

use std::fmt;

use zeroize::Zeroizing;

use crate::error::OnboardingError;
use crate::framing::{Frame, NOTIFY, SET};

pub const SERIAL_MAX_BYTES: usize = 255;
pub const PROOF_SERIAL_BYTES: usize = 17;

pub fn text_bytes(
    value: &str,
    maximum: usize,
    empty: bool,
    ascii_only: bool,
) -> Result<Vec<u8>, OnboardingError> {
    if ascii_only && !value.is_ascii() {
        return Err(OnboardingError::protocol("invalid_text_encoding"));
    }
    let raw = value.as_bytes();
    let min_len = if empty { 0 } else { 1 };
    if raw.len() < min_len || raw.len() > maximum {
        return Err(OnboardingError::protocol("invalid_text_length_or_control"));
    }
    if value.chars().any(|c| (c as u32) < 32 || (c as u32) == 127) {
        return Err(OnboardingError::protocol("invalid_text_length_or_control"));
    }
    Ok(raw.to_vec())
}

pub fn utf8(raw: &[u8], maximum: usize) -> Result<String, OnboardingError> {
    let text = std::str::from_utf8(raw).map_err(|_| OnboardingError::protocol("invalid_utf8"))?;
    text_bytes(text, maximum, false, false)?;
    Ok(text.to_string())
}

/// Normalize a 12-hex or colon-separated MAC to uppercase 12-hex; rejects all-0, all-F, and multicast.
pub fn canonical_mac(value: &str) -> Result<String, OnboardingError> {
    let bytes = value.as_bytes();
    let ok_shape = if bytes.len() == 12 {
        bytes.iter().all(|b| b.is_ascii_hexdigit())
    } else if bytes.len() == 17 {
        bytes.iter().enumerate().all(|(i, b)| {
            if i % 3 == 2 {
                *b == b':'
            } else {
                b.is_ascii_hexdigit()
            }
        })
    } else {
        false
    };
    if !ok_shape {
        return Err(OnboardingError::identity("invalid_mac"));
    }
    let compact: String = value
        .chars()
        .filter(|&c| c != ':')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if compact == "000000000000" || compact == "FFFFFFFFFFFF" {
        return Err(OnboardingError::identity("invalid_device_mac"));
    }
    let first_octet = u8::from_str_radix(&compact[..2], 16)
        .map_err(|_| OnboardingError::identity("invalid_mac"))?;
    if first_octet & 1 != 0 {
        return Err(OnboardingError::identity("invalid_device_mac"));
    }
    Ok(compact)
}

/// Format a canonical 12-hex MAC as colon-separated uppercase `AA:BB:CC:DD:EE:FF`.
pub fn format_colon_mac(compact_or_colon: &str) -> Result<String, OnboardingError> {
    let c = canonical_mac(compact_or_colon)?;
    Ok(format!(
        "{}:{}:{}:{}:{}:{}",
        &c[0..2],
        &c[2..4],
        &c[4..6],
        &c[6..8],
        &c[8..10],
        &c[10..12]
    ))
}

pub fn prefixed(raw: &[u8]) -> Result<Vec<u8>, OnboardingError> {
    if raw.len() > 255 {
        return Err(OnboardingError::protocol("field_too_large"));
    }
    let mut out = Vec::with_capacity(raw.len() + 1);
    out.push(raw.len() as u8);
    out.extend_from_slice(raw);
    Ok(out)
}

pub fn user_id_payload(user_id: &str, verify: bool) -> Result<Vec<u8>, OnboardingError> {
    let mut out = Vec::with_capacity(user_id.len() + 1);
    out.push(if verify { 0 } else { 1 });
    out.extend_from_slice(&text_bytes(user_id, 255, false, false)?);
    Ok(out)
}

pub fn parse_serial(raw: &[u8]) -> Result<String, OnboardingError> {
    if raw.is_empty() || raw.len() > SERIAL_MAX_BYTES {
        return Err(OnboardingError::protocol("invalid_serial_length"));
    }
    utf8(raw, SERIAL_MAX_BYTES)
}

pub fn parse_proof_serial(raw: &[u8]) -> Result<String, OnboardingError> {
    if raw.len() != PROOF_SERIAL_BYTES {
        return Err(OnboardingError::protocol("invalid_proof_serial_length"));
    }
    utf8(raw, PROOF_SERIAL_BYTES)
}

#[derive(Clone, PartialEq, Eq)]
pub struct WifiNetwork {
    pub ssid: String,
    pub rssi: i8,
    pub locked: bool,
}

impl fmt::Debug for WifiNetwork {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WifiNetwork")
            .field("rssi", &self.rssi)
            .field("locked", &self.locked)
            .finish()
    }
}

pub fn parse_wifi_list(data: &[u8]) -> Result<Vec<WifiNetwork>, OnboardingError> {
    if data.is_empty() {
        return Err(OnboardingError::protocol("short_wifi_list"));
    }
    let count = data[0] as usize;
    let mut offset = 1usize;
    let mut result = Vec::with_capacity(count);
    for _ in 0..count {
        if offset >= data.len() {
            return Err(OnboardingError::protocol("truncated_wifi_entry"));
        }
        let length = data[offset] as usize;
        let end = offset + 1 + length;
        if !(1..=32).contains(&length) || end + 2 > data.len() {
            return Err(OnboardingError::protocol("invalid_wifi_entry"));
        }
        let ssid = utf8(&data[offset + 1..end], 32)?;
        let rssi = data[end] as i8;
        let lock_flag = data[end + 1];
        if lock_flag > 1 {
            return Err(OnboardingError::protocol("invalid_wifi_lock_flag"));
        }
        result.push(WifiNetwork {
            ssid,
            rssi,
            locked: lock_flag == 1,
        });
        offset = end + 2;
    }
    if offset != data.len() {
        return Err(OnboardingError::protocol("trailing_wifi_data"));
    }
    Ok(result)
}

#[derive(Clone)]
pub struct WifiCredentials {
    pub ssid: Zeroizing<String>,
    pub password: Zeroizing<String>,
}

impl fmt::Debug for WifiCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<WifiCredentials redacted>")
    }
}

impl WifiCredentials {
    pub fn new(ssid: impl Into<String>, password: impl Into<String>) -> Self {
        Self {
            ssid: Zeroizing::new(ssid.into()),
            password: Zeroizing::new(password.into()),
        }
    }

    pub fn validate(&self) -> Result<(), OnboardingError> {
        text_bytes(&self.ssid, 32, false, false)?;
        text_bytes(&self.password, 255, true, false)?;
        Ok(())
    }
}

pub fn wifi_payload(
    credentials: &WifiCredentials,
    signaling_domain: &str,
    host: &str,
    ota_uri: &str,
) -> Result<Vec<u8>, OnboardingError> {
    credentials.validate()?;
    let ssid_b = text_bytes(&credentials.ssid, 32, false, false)?;
    let pass_b = text_bytes(&credentials.password, 255, true, false)?;
    let dom_b = text_bytes(signaling_domain, 255, false, true)?;
    let host_b = text_bytes(host, 255, false, true)?;
    let ota_b = text_bytes(ota_uri, 255, false, true)?;

    let mut out = Vec::new();
    out.extend_from_slice(&prefixed(&ssid_b)?);
    out.extend_from_slice(&prefixed(&pass_b)?);
    out.extend_from_slice(&prefixed(&dom_b)?);
    out.push(0x01);
    out.extend_from_slice(&prefixed(&host_b)?);
    out.extend_from_slice(&prefixed(&ota_b)?);
    out.push(0x00);
    Ok(out)
}

pub fn require_success(data: &[u8]) -> Result<(), OnboardingError> {
    if data != [0x00] {
        return Err(OnboardingError::protocol("device_command_rejected"));
    }
    Ok(())
}

/// Interpret SET 07 acknowledgement (`Ok(false)`) or NOTIFY 05 result (`Ok(true)`).
pub fn wifi_result(frame: &Frame) -> Result<bool, OnboardingError> {
    if frame.data.len() != 1 {
        return Err(OnboardingError::protocol("invalid_wifi_status_length"));
    }
    if (frame.sof, frame.cmd) == (SET, 7) {
        if frame.data != [0x00] {
            return Err(OnboardingError::wifi("wifi_configuration_rejected"));
        }
        return Ok(false);
    }
    if (frame.sof, frame.cmd) != (NOTIFY, 5) {
        return Err(OnboardingError::protocol("unexpected_wifi_response"));
    }
    match frame.data[0] {
        0 => Ok(true),
        1 => Err(OnboardingError::wifi("wifi_connect_failed")),
        2 => Err(OnboardingError::wifi("wifi_password_rejected")),
        3 => Err(OnboardingError::wifi("wifi_ap_unavailable")),
        _ => Err(OnboardingError::wifi("wifi_unknown_status")),
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct IdentityProof {
    pub serial: String,
    pub version: String,
    pub nonce: String,
    pub mac: String,
    pub product_model: String,
    pub signature: String,
    pub timestamp: String,
    pub product_model_bytes: Vec<u8>,
}

impl fmt::Debug for IdentityProof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<IdentityProof device-origin fields redacted; signature NOT locally verified>")
    }
}

impl IdentityProof {
    pub fn product_id(&self) -> Result<u32, OnboardingError> {
        if self.product_model_bytes.len() != 3 {
            return Err(OnboardingError::protocol(
                "invalid_proof_product_identifier_length",
            ));
        }
        Ok(((self.product_model_bytes[0] as u32) << 16)
            | ((self.product_model_bytes[1] as u32) << 8)
            | (self.product_model_bytes[2] as u32))
    }
}

pub fn parse_identity_proof(data: &[u8]) -> Result<IdentityProof, OnboardingError> {
    if data.len() < 55 {
        return Err(OnboardingError::protocol("short_identity_proof"));
    }
    let model_length = data[53] as usize;
    let signature_offset = 54 + model_length;
    if model_length == 0 || signature_offset >= data.len() {
        return Err(OnboardingError::protocol("invalid_proof_model_length"));
    }
    if model_length != 3 {
        return Err(OnboardingError::protocol(
            "unsupported_proof_product_identifier_length",
        ));
    }
    let signature_length = data[signature_offset] as usize;
    if signature_length == 0 || data.len() != signature_offset + 1 + signature_length {
        return Err(OnboardingError::protocol("invalid_proof_signature_length"));
    }
    let model_bytes = data[54..signature_offset].to_vec();
    let model = std::str::from_utf8(&model_bytes)
        .map_err(|_| OnboardingError::protocol("invalid_proof_product_model_encoding"))?
        .to_string();
    let serial = parse_proof_serial(&data[..17])?;
    let version = utf8(&data[17..21], 255)?;
    let nonce = utf8(&data[21..37], 255)?;
    let mut timestamp = String::new();
    for &b in &data[37..47] {
        timestamp.push_str(&b.to_string());
    }
    let mac = canonical_mac(&hex::encode(&data[47..53]))?;
    let signature = utf8(&data[signature_offset + 1..], 255)?;
    Ok(IdentityProof {
        serial,
        version,
        nonce,
        mac,
        product_model: model,
        signature,
        timestamp,
        product_model_bytes: model_bytes,
    })
}

pub fn license_payload(
    encrypted_data: &str,
    temporary_public_key: &str,
    nonce: &str,
) -> Result<Vec<u8>, OnboardingError> {
    let mut out = Vec::new();
    for v in [encrypted_data, temporary_public_key, nonce] {
        let b = text_bytes(v, 255, false, true)?;
        out.extend_from_slice(&prefixed(&b)?);
    }
    Ok(out)
}

pub fn reconcile_proof(
    proof: &IdentityProof,
    serial: &str,
    mac: &str,
    expected_product_id: u32,
) -> Result<(), OnboardingError> {
    if expected_product_id > 0xFF_FFFF
        || proof.serial != serial
        || proof.mac != canonical_mac(mac)?
        || proof.product_model.as_bytes() != proof.product_model_bytes.as_slice()
        || proof.product_id()? != expected_product_id
    {
        return Err(OnboardingError::identity("device_identity_mismatch"));
    }
    Ok(())
}
