//! Provisioning account HTTP client, RTCX signaling domain lookup, bind request/response codecs,
//! and strict inventory reconciliation.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::de::{self, Deserializer, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use url::Url;
use x783_core::netpolicy;
use zeroize::Zeroizing;

use crate::authorization::WriteScope;
use crate::discovery::TargetPin;
use crate::error::OnboardingError;
use crate::journal::{BindJournal, workflow_id_for};
use crate::payloads::{
    IdentityProof, canonical_mac, license_payload, parse_serial, reconcile_proof, text_bytes,
};
use crate::transport::BoxFuture;

pub const X783_CATALOG_NAME: &str = "UGREEN Nexode Pro X783";
pub const MAX_ACCOUNT_RESPONSE: usize = 1024 * 1024;

/// Fixed official UGREEN CONNECT app-identity headers required on every account request.
pub const APP_IDENTITY_HEADERS: [(&str, &str); 5] = [
    ("x-ugreen-app-system", "android"),
    ("x-ugreen-app-name", "UGREEN CONNECT"),
    ("x-ugreen-app-serialNo", "com.ugreen.iot.connect"),
    ("x-ugreen-app-versionCode", "60"),
    ("x-ugreen-app-version", "1.5.0.4(60)"),
];

pub fn region_host(region: &str) -> Option<&'static str> {
    match region {
        "asia" => Some("https://api1.ugreeniot.com"),
        "europe" => Some("https://api2.ugreeniot.com"),
        "america" => Some("https://api3.ugreeniot.com"),
        "china" => Some("https://apicn.ugreeniot.com"),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BindPhase {
    Bluetooth = 1,
    Wifi = 2,
}

impl BindPhase {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Bluetooth => "BLUETOOTH",
            Self::Wifi => "WIFI",
        }
    }
}

#[derive(Clone)]
pub struct AccountContext {
    pub region: String,
    pub country_code: Option<String>,
    pub language: String,
    pub account_id: Zeroizing<String>,
    pub access_token: Zeroizing<String>,
    pub expires_at: f64,
    pub profile_country_code: Option<String>,
    pub refresh_token: Option<Zeroizing<String>>,
}

impl fmt::Debug for AccountContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<AccountContext redacted; independent of gateway>")
    }
}

impl AccountContext {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        region: impl Into<String>,
        country_code: Option<String>,
        language: impl Into<String>,
        account_id: impl Into<String>,
        access_token: impl Into<String>,
        expires_at: f64,
        profile_country_code: Option<String>,
        refresh_token: Option<String>,
    ) -> Self {
        Self {
            region: region.into(),
            country_code,
            language: language.into(),
            account_id: Zeroizing::new(account_id.into()),
            access_token: Zeroizing::new(access_token.into()),
            expires_at,
            profile_country_code,
            refresh_token: refresh_token.map(Zeroizing::new),
        }
    }

    pub fn headers(&self, now: f64) -> Result<BTreeMap<String, String>, OnboardingError> {
        if region_host(&self.region).is_none() || now >= self.expires_at {
            return Err(OnboardingError::state("account_session_unavailable"));
        }
        text_bytes(&self.language, 8192, false, true)?;
        text_bytes(&self.access_token, 8192, false, true)?;
        let token = self.access_token.as_str();
        if token.starts_with("Bearer ") || token.chars().any(char::is_whitespace) {
            return Err(OnboardingError::state("raw_account_oauth_token_required"));
        }
        let mut h = BTreeMap::new();
        h.insert("Authorization".into(), format!("Bearer {token}"));
        h.insert("language".into(), self.language.clone());
        if let Some(cc) = &self.country_code
            && !cc.is_empty()
        {
            text_bytes(cc, 64, false, true)?;
            h.insert("countryCode".into(), cc.clone());
        }
        Ok(h)
    }

    pub fn validate(&self, now: f64) -> Result<(), OnboardingError> {
        if !self.expires_at.is_finite() || self.expires_at <= now {
            return Err(OnboardingError::state("account_session_unavailable"));
        }
        text_bytes(&self.account_id, 255, false, true)?;
        let _ = self.headers(now)?;
        Ok(())
    }
}

pub fn common_headers(
    language: &str,
    country_code: Option<&str>,
) -> Result<BTreeMap<String, String>, OnboardingError> {
    text_bytes(language, 64, false, true)?;
    let mut h = BTreeMap::new();
    h.insert("User-Agent".into(), "okhttp/4.12.0".into());
    h.insert("Content-Type".into(), "application/json".into());
    h.insert("Accept".into(), "application/json".into());
    h.insert("language".into(), language.to_string());
    h.insert("x-ugreen-app-system".into(), "android".into());
    if let Some(cc) = country_code
        && !cc.is_empty()
    {
        text_bytes(cc, 64, false, true)?;
        h.insert("countryCode".into(), cc.to_string());
    }
    Ok(h)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogProduct {
    pub serial_no: String,
    pub name: String,
    pub product_id: u32,
}

impl CatalogProduct {
    pub fn x783() -> Self {
        Self {
            serial_no: "030002".to_string(),
            name: X783_CATALOG_NAME.to_string(),
            product_id: 0x030002,
        }
    }
}

#[derive(Clone)]
pub struct BindRequest {
    pub phase: BindPhase,
    pub body_bytes: Vec<u8>,
}

impl fmt::Debug for BindRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_fmt(format_args!(
            "<BindRequest phase={} body=redacted>",
            self.phase.name()
        ))
    }
}

impl BindRequest {
    pub fn as_map(&self) -> Result<Map<String, Value>, OnboardingError> {
        let val: Value = serde_json::from_slice(&self.body_bytes)
            .map_err(|_| OnboardingError::protocol("invalid_bind_request"))?;
        val.as_object()
            .cloned()
            .ok_or_else(|| OnboardingError::protocol("invalid_bind_request"))
    }

    pub fn validate(&self) -> Result<(), OnboardingError> {
        let body = self.as_map()?;
        let expected_keys = [
            "productSerialNo",
            "deviceUniqueCode",
            "deviceType",
            "deviceName",
            "deviceMac",
            "extra",
        ];
        if body.len() != expected_keys.len()
            || !expected_keys.iter().all(|k| body.contains_key(*k))
        {
            return Err(OnboardingError::protocol("invalid_bind_request"));
        }
        if body.get("deviceType").and_then(Value::as_str) != Some("smart_charger")
            || body.get("productSerialNo").and_then(Value::as_str) != Some("030002")
        {
            return Err(OnboardingError::protocol("invalid_bind_product"));
        }
        let serial = body
            .get("deviceUniqueCode")
            .and_then(Value::as_str)
            .ok_or_else(|| OnboardingError::protocol("invalid_bind_request"))?;
        parse_serial(&text_bytes(serial, 255, false, false)?)?;
        let name = body
            .get("deviceName")
            .and_then(Value::as_str)
            .ok_or_else(|| OnboardingError::protocol("invalid_bind_request"))?;
        text_bytes(name, 255, false, false)?;
        let mac_str = body
            .get("deviceMac")
            .and_then(Value::as_str)
            .ok_or_else(|| OnboardingError::protocol("invalid_bind_request"))?;
        let mac = canonical_mac(mac_str)?;
        let extra = body
            .get("extra")
            .and_then(Value::as_object)
            .ok_or_else(|| OnboardingError::protocol("invalid_bind_extra"))?;
        let connect_type = extra
            .get("connectType")
            .and_then(|v| {
                if v.is_i64() || v.is_u64() {
                    v.as_i64()
                } else {
                    None
                }
            })
            .ok_or_else(|| OnboardingError::protocol("invalid_bind_extra"))?;
        if connect_type != self.phase as i64 {
            return Err(OnboardingError::protocol("bind_phase_mismatch"));
        }
        match self.phase {
            BindPhase::Bluetooth => {
                if extra.len() != 1 {
                    return Err(OnboardingError::protocol("invalid_bind_extra"));
                }
            }
            BindPhase::Wifi => {
                let wifi_keys = [
                    "connectType",
                    "nonce",
                    "sn",
                    "version",
                    "mac",
                    "timestamp",
                    "sign",
                ];
                if extra.len() != wifi_keys.len()
                    || !wifi_keys.iter().all(|k| extra.contains_key(*k))
                {
                    return Err(OnboardingError::protocol("invalid_bind_extra"));
                }
                let ex_sn = extra
                    .get("sn")
                    .and_then(Value::as_str)
                    .ok_or_else(|| OnboardingError::protocol("invalid_bind_extra"))?;
                let ex_mac = extra
                    .get("mac")
                    .and_then(Value::as_str)
                    .ok_or_else(|| OnboardingError::protocol("invalid_bind_extra"))?;
                if ex_sn != serial || ex_mac != mac {
                    return Err(OnboardingError::identity("bind_identity_mismatch"));
                }
                let nonce = extra
                    .get("nonce")
                    .and_then(Value::as_str)
                    .ok_or_else(|| OnboardingError::protocol("invalid_bind_proof_fields"))?;
                let version = extra
                    .get("version")
                    .and_then(Value::as_str)
                    .ok_or_else(|| OnboardingError::protocol("invalid_bind_proof_fields"))?;
                if text_bytes(nonce, 255, false, false)?.len() != 16
                    || text_bytes(version, 255, false, false)?.len() != 4
                {
                    return Err(OnboardingError::protocol("invalid_bind_proof_fields"));
                }
                let ts = extra
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .ok_or_else(|| OnboardingError::protocol("invalid_bind_timestamp"))?;
                let ts_b = text_bytes(ts, 30, false, true)?;
                if !ts_b.iter().all(|b| b.is_ascii_digit()) {
                    return Err(OnboardingError::protocol("invalid_bind_timestamp"));
                }
                let sig = extra
                    .get("sign")
                    .and_then(Value::as_str)
                    .ok_or_else(|| OnboardingError::protocol("invalid_bind_proof_fields"))?;
                text_bytes(sig, 255, false, false)?;
            }
        }
        Ok(())
    }
}

pub fn build_bind_request(
    product: &CatalogProduct,
    serial: &str,
    device_mac: &str,
    proof: Option<&IdentityProof>,
) -> Result<BindRequest, OnboardingError> {
    text_bytes(&product.serial_no, 255, false, true)?;
    text_bytes(&product.name, 255, false, false)?;
    parse_serial(&text_bytes(serial, 255, false, false)?)?;
    canonical_mac(device_mac)?;
    let phase = if proof.is_none() {
        BindPhase::Bluetooth
    } else {
        BindPhase::Wifi
    };
    let mut extra = Map::new();
    extra.insert("connectType".into(), Value::from(phase as i64));
    if let Some(p) = proof {
        reconcile_proof(p, serial, device_mac, product.product_id)?;
        extra.insert("nonce".into(), Value::from(p.nonce.clone()));
        extra.insert("sn".into(), Value::from(p.serial.clone()));
        extra.insert("version".into(), Value::from(p.version.clone()));
        extra.insert("mac".into(), Value::from(p.mac.clone()));
        extra.insert("timestamp".into(), Value::from(p.timestamp.clone()));
        extra.insert("sign".into(), Value::from(p.signature.clone()));
    }
    let mut body = Map::new();
    body.insert("productSerialNo".into(), Value::from(product.serial_no.clone()));
    body.insert("deviceUniqueCode".into(), Value::from(serial));
    body.insert("deviceType".into(), Value::from("smart_charger"));
    body.insert("deviceName".into(), Value::from(product.name.clone()));
    body.insert("deviceMac".into(), Value::from(device_mac));
    body.insert("extra".into(), Value::Object(extra));

    let body_bytes = serde_json::to_vec(&Value::Object(body))
        .map_err(|_| OnboardingError::protocol("invalid_bind_request"))?;
    let req = BindRequest { phase, body_bytes };
    req.validate()?;
    Ok(req)
}

#[derive(Clone, Default)]
pub struct BindResponse {
    pub iot_id: String,
    pub product_key: String,
    pub device_name: String,
    pub host: String,
    pub ota_uri: String,
    pub encrypted_data: String,
    pub temporary_public_key: String,
    pub nonce: String,
}

impl fmt::Debug for BindResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<BindResponse redacted>")
    }
}

impl BindResponse {
    pub fn parse(value: Option<&Value>, phase: BindPhase) -> Result<Self, OnboardingError> {
        let err = || OnboardingError::protocol("invalid_bind_response");
        let obj = value.and_then(Value::as_object).ok_or_else(err)?;
        let read_nullable = |key: &str, ascii_only: bool| -> Result<String, OnboardingError> {
            match obj.get(key) {
                None | Some(Value::Null) => Ok(String::new()),
                Some(Value::String(s)) => {
                    text_bytes(s, 255, true, ascii_only).map_err(|_| err())?;
                    Ok(s.clone())
                }
                Some(_) => Err(err()),
            }
        };
        let iot_id = read_nullable("iotId", true)?;
        let product_key = read_nullable("productKey", true)?;
        let device_name = read_nullable("deviceName", false)?;
        let host = read_nullable("ugreenHost", true)?;
        let ota_uri = read_nullable("otaUri", true)?;

        if phase == BindPhase::Bluetooth {
            text_bytes(&host, 255, false, true).map_err(|_| err())?;
            text_bytes(&ota_uri, 255, false, true).map_err(|_| err())?;
        }

        let read_env = |key: &str| -> Result<String, OnboardingError> {
            match obj.get(key) {
                None | Some(Value::Null) => Ok(String::new()),
                Some(Value::String(s)) => Ok(s.clone()),
                Some(_) => Err(err()),
            }
        };
        let encrypted_data = read_env("encryptData")?;
        let temporary_public_key = read_env("tempPublicKey")?;
        let nonce = read_env("nonce")?;
        if phase == BindPhase::Wifi {
            license_payload(&encrypted_data, &temporary_public_key, &nonce).map_err(|_| err())?;
        }
        Ok(Self {
            iot_id,
            product_key,
            device_name,
            host,
            ota_uri,
            encrypted_data,
            temporary_public_key,
            nonce,
        })
    }

    pub fn license_payload(&self) -> Result<Vec<u8>, OnboardingError> {
        license_payload(&self.encrypted_data, &self.temporary_public_key, &self.nonce)
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudDevice {
    pub serial: String,
    pub mac: String,
    pub product_serial: String,
    pub iot_id: String,
    pub product_key: String,
    pub device_name: String,
}

impl fmt::Debug for CloudDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<CloudDevice redacted>")
    }
}

pub fn normalize_x783_inventory(value: &Map<String, Value>) -> Result<CloudDevice, OnboardingError> {
    let device_type = value
        .get("deviceType")
        .and_then(Value::as_str)
        .ok_or_else(|| OnboardingError::protocol("invalid_inventory_record"))?;
    let product_serial = value
        .get("productSerialNo")
        .and_then(Value::as_str)
        .ok_or_else(|| OnboardingError::protocol("invalid_inventory_record"))?;
    if device_type != "smart_charger" || product_serial != "030002" {
        return Err(OnboardingError::protocol("inventory_not_x783"));
    }
    let raw_sn = value
        .get("deviceUniqueCode")
        .and_then(Value::as_str)
        .ok_or_else(|| OnboardingError::protocol("invalid_inventory_record"))?;
    let serial = parse_serial(&text_bytes(raw_sn, 255, false, false)?)?;
    let raw_mac = value
        .get("deviceMac")
        .and_then(Value::as_str)
        .ok_or_else(|| OnboardingError::protocol("invalid_inventory_record"))?;
    let mac = canonical_mac(raw_mac)?;
    let name = match value.get("deviceName") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => {
            text_bytes(s, 255, true, false)?;
            s.clone()
        }
        Some(_) => return Err(OnboardingError::protocol("invalid_inventory_record")),
    };
    let extra_val = value.get("extra");
    let (iot_id, product_key) = match extra_val {
        None | Some(Value::Null) => (String::new(), String::new()),
        Some(Value::Object(ex)) => {
            let iot = match ex.get("iotId") {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(s)) => {
                    text_bytes(s, 255, true, true)?;
                    s.clone()
                }
                Some(_) => return Err(OnboardingError::protocol("invalid_inventory_record")),
            };
            let pk = match ex.get("productKey") {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(s)) => {
                    text_bytes(s, 255, true, true)?;
                    s.clone()
                }
                Some(_) => return Err(OnboardingError::protocol("invalid_inventory_record")),
            };
            (iot, pk)
        }
        Some(_) => return Err(OnboardingError::protocol("invalid_inventory_extra")),
    };
    Ok(CloudDevice {
        serial,
        mac,
        product_serial: "030002".to_string(),
        iot_id,
        product_key,
        device_name: name,
    })
}

pub fn reconcile_inventory(
    devices: &[CloudDevice],
    serial: &str,
    mac: &str,
    product: &CatalogProduct,
    binding: Option<&BindResponse>,
) -> Result<CloudDevice, OnboardingError> {
    let canonical = canonical_mac(mac)?;
    let bind_iot = binding.map(|b| b.iot_id.as_str()).unwrap_or("");
    let bind_pk = binding.map(|b| b.product_key.as_str()).unwrap_or("");

    let candidates: Vec<&CloudDevice> = devices
        .iter()
        .filter(|d| {
            d.serial == serial
                || canonical_mac(&d.mac).ok().as_deref() == Some(canonical.as_str())
                || (!bind_iot.is_empty() && d.iot_id == bind_iot)
        })
        .collect();
    if candidates.len() != 1 {
        return Err(OnboardingError::identity(
            "cloud_identity_missing_or_ambiguous",
        ));
    }
    let device = candidates[0];
    if device.serial != serial
        || canonical_mac(&device.mac)? != canonical
        || device.product_serial != product.serial_no
    {
        return Err(OnboardingError::identity("cloud_identity_mismatch"));
    }
    if device.iot_id.is_empty() || device.product_key.is_empty() {
        return Err(OnboardingError::identity("cloud_registration_unresolved"));
    }
    if (!bind_iot.is_empty() && device.iot_id != bind_iot)
        || (!bind_pk.is_empty() && device.product_key != bind_pk)
    {
        return Err(OnboardingError::identity("cloud_identity_mismatch"));
    }
    Ok(device.clone())
}

pub fn require_account_ok(reply: &Value) -> Result<Option<&Value>, OnboardingError> {
    let obj = reply
        .as_object()
        .ok_or_else(|| OnboardingError::protocol("invalid_account_response"))?;
    let code = obj
        .get("code")
        .and_then(|v| if v.is_i64() || v.is_u64() { v.as_i64() } else { None })
        .ok_or_else(|| OnboardingError::protocol("invalid_account_response"))?;
    if code != 100000 {
        return Err(OnboardingError::state(
            "account_preflight_rejected_no_relogin",
        ));
    }
    Ok(obj.get("data"))
}

pub fn inventory_records(reply: &Value) -> Result<Vec<Map<String, Value>>, OnboardingError> {
    let data = require_account_ok(reply)?;
    let list_val = match data {
        Some(Value::Array(arr)) => arr,
        Some(Value::Object(map)) => {
            let candidates: Vec<&Vec<Value>> = ["list", "records", "devices", "data"]
                .iter()
                .filter_map(|k| map.get(*k).and_then(Value::as_array))
                .collect();
            if candidates.len() != 1 {
                return Err(OnboardingError::protocol("invalid_account_inventory"));
            }
            candidates[0]
        }
        _ => return Err(OnboardingError::protocol("invalid_account_inventory")),
    };
    if list_val.len() > 10_000 {
        return Err(OnboardingError::protocol("invalid_account_inventory"));
    }
    let mut out = Vec::with_capacity(list_val.len());
    for item in list_val {
        let obj = item
            .as_object()
            .ok_or_else(|| OnboardingError::protocol("invalid_account_inventory_record"))?;
        out.push(obj.clone());
    }
    Ok(out)
}

pub fn parse_x783_inventory(reply: &Value) -> Result<Vec<CloudDevice>, OnboardingError> {
    let records = inventory_records(reply)?;
    let mut out = Vec::new();
    for r in &records {
        if r.get("productSerialNo").and_then(Value::as_str) == Some("030002") {
            out.push(normalize_x783_inventory(r)?);
        }
    }
    Ok(out)
}

/// Validate an RTCX `sigDomain` (strict DNS hostname with optional decimal port, no schemes/paths).
pub fn validate_rtcx_domain(domain: &str) -> Result<String, OnboardingError> {
    text_bytes(domain, 255, false, true)?;
    let (host, port_opt) = match domain.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (domain, None),
    };
    if let Some(port) = port_opt
        && (port.is_empty()
            || port.len() > 5
            || port.starts_with('0')
            || !port.bytes().all(|b| b.is_ascii_digit())
            || port.parse::<u32>().ok().is_none_or(|p| p == 0 || p > 65535))
    {
        return Err(OnboardingError::protocol(
            "unsupported_rtcx_signaling_domain",
        ));
    }
    let host_ok = host.len() <= 253
        && host.contains('.')
        && host.starts_with(|c: char| c.is_ascii_alphanumeric())
        && host.ends_with(|c: char| c.is_ascii_alphanumeric())
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
        });
    if !host_ok {
        return Err(OnboardingError::protocol(
            "unsupported_rtcx_signaling_domain",
        ));
    }
    Ok(domain.to_string())
}

// ----------------------------------------------------------------------------- Duplicate-key-rejecting JSON parser
struct UniqueValue(Value);

impl<'de> Deserialize<'de> for UniqueValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct UniqueVisitor;
        impl<'de> Visitor<'de> for UniqueVisitor {
            type Value = UniqueValue;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("JSON value without duplicate object keys")
            }
            fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::Bool(v)))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::from(v)))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::from(v)))
            }
            fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::from(v)))
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::String(v.to_string())))
            }
            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::String(v)))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::Null))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::Null))
            }
            fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut vec = Vec::new();
                while let Some(elem) = seq.next_element::<UniqueValue>()? {
                    vec.push(elem.0);
                }
                Ok(UniqueValue(Value::Array(vec)))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut out = Map::new();
                while let Some((k, v)) = map.next_entry::<String, UniqueValue>()? {
                    if out.contains_key(&k) {
                        return Err(de::Error::custom("duplicate_account_json_key"));
                    }
                    out.insert(k, v.0);
                }
                Ok(UniqueValue(Value::Object(out)))
            }
        }
        deserializer.deserialize_any(UniqueVisitor)
    }
}

pub fn parse_unique_json(bytes: &[u8]) -> Result<Value, OnboardingError> {
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let parsed = UniqueValue::deserialize(&mut de).map_err(|e| {
        if e.to_string().contains("duplicate_account_json_key") {
            OnboardingError::protocol("duplicate_account_json_key")
        } else {
            OnboardingError::protocol("invalid_account_response")
        }
    })?;
    de.end()
        .map_err(|_| OnboardingError::protocol("invalid_account_response"))?;
    Ok(parsed.0)
}

// ----------------------------------------------------------------------------- Secret-free bind reply shape
fn host_only(val: Option<&Value>) -> Value {
    let Some(s) = val.and_then(Value::as_str) else {
        return Value::Null;
    };
    let candidate = if s.contains("://") {
        s.to_string()
    } else {
        format!("https://{s}")
    };
    match Url::parse(&candidate) {
        Ok(u) if u.username().is_empty() && u.password().is_none() => {
            if let Some(host) = u.host_str() {
                let formatted = match u.port() {
                    Some(p) => format!("{host}:{p}"),
                    None => host.to_string(),
                };
                Value::String(formatted)
            } else {
                Value::String("unparsed".into())
            }
        }
        _ => Value::String("unparsed".into()),
    }
}

pub fn bind_reply_shape(phase: BindPhase, reply: &Value) -> Value {
    const BIND_FIELDS: [&str; 8] = [
        "iotId",
        "productKey",
        "deviceName",
        "ugreenHost",
        "otaUri",
        "encryptData",
        "tempPublicKey",
        "nonce",
    ];
    let code = reply.get("code").cloned().unwrap_or(Value::Null);
    let data = reply.get("data");
    let data_type = match data {
        None | Some(Value::Null) => "NoneType",
        Some(Value::Object(_)) => "dict",
        Some(Value::Array(_)) => "list",
        Some(Value::String(_)) => "str",
        Some(Value::Bool(_)) => "bool",
        Some(Value::Number(_)) => "number",
    };
    let mut shape = Map::new();
    shape.insert("phase".into(), Value::from(phase.name()));
    shape.insert("code".into(), code);
    shape.insert("data".into(), Value::from(data_type));
    if let Some(obj) = data.and_then(Value::as_object) {
        let mut fields = Map::new();
        for name in BIND_FIELDS {
            let desc = match obj.get(name) {
                None => "absent".to_string(),
                Some(Value::Null) => "null".to_string(),
                Some(Value::String(s)) => {
                    if s.is_ascii() {
                        format!("str[{}]", s.len())
                    } else {
                        format!("str[{}] non-ascii", s.chars().count())
                    }
                }
                Some(Value::Bool(_)) => "bool".to_string(),
                Some(Value::Number(_)) => "number".to_string(),
                Some(Value::Array(_)) => "list".to_string(),
                Some(Value::Object(_)) => "dict".to_string(),
            };
            fields.insert(name.into(), Value::String(desc));
        }
        let known: BTreeSet<&str> = BIND_FIELDS.into_iter().collect();
        let other_keys: Vec<Value> = obj
            .keys()
            .filter(|k| !known.contains(k.as_str()))
            .map(|k| Value::String(k.clone()))
            .collect();
        shape.insert("fields".into(), Value::Object(fields));
        shape.insert("other_keys".into(), Value::Array(other_keys));
        shape.insert("ugreenHost_host".into(), host_only(obj.get("ugreenHost")));
        shape.insert("otaUri_host".into(), host_only(obj.get("otaUri")));
    }
    Value::Object(shape)
}

// ----------------------------------------------------------------------------- Account HTTP & Backend traits
pub trait OnboardingHttp: Send + Sync {
    fn region(&self) -> &str;
    fn request(
        &self,
        method: &str,
        path: &str,
        headers: BTreeMap<String, String>,
        body: Option<Map<String, Value>>,
    ) -> BoxFuture<'_, Result<Value, OnboardingError>>;
    fn close(&self);
}

/// Production single-shot account HTTP client (zero redirects, zero retries, netpolicy gated,
/// duplicate JSON key rejection, optional `WriteScope` enforcement on `/app/v1/variety/bind`).
pub struct ReqwestAccountHttp {
    region: String,
    base: &'static str,
    allow_binding: bool,
    scope: Option<Arc<Mutex<WriteScope>>>,
    timeout: Duration,
    check_netpolicy: bool,
    failed: Mutex<bool>,
    client: OnceLock<reqwest::Client>,
}

impl ReqwestAccountHttp {
    pub fn new(
        region: &str,
        allow_binding: bool,
        scope: Option<Arc<Mutex<WriteScope>>>,
        timeout: Duration,
        check_netpolicy: bool,
    ) -> Result<Self, OnboardingError> {
        let base = region_host(region)
            .ok_or_else(|| OnboardingError::state("invalid_account_http_configuration"))?;
        if timeout < Duration::from_millis(100) || timeout > Duration::from_secs(60) {
            return Err(OnboardingError::state("invalid_account_http_configuration"));
        }
        if allow_binding && scope.is_none() {
            return Err(OnboardingError::offline_only("live_write_requires_scope"));
        }
        if !allow_binding && scope.is_some() {
            return Err(OnboardingError::state(
                "write_scope_requires_binding_client",
            ));
        }
        Ok(Self {
            region: region.to_string(),
            base,
            allow_binding,
            scope,
            timeout,
            check_netpolicy,
            failed: Mutex::new(false),
            client: OnceLock::new(),
        })
    }

    fn client(&self) -> Result<&reqwest::Client, OnboardingError> {
        if let Some(c) = self.client.get() {
            return Ok(c);
        }
        let built = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("okhttp/4.12.0")
            .build()
            .map_err(|_| OnboardingError::protocol("account_transport_failed"))?;
        Ok(self.client.get_or_init(|| built))
    }

    fn validate_route(
        &self,
        method: &str,
        path: &str,
        headers: &BTreeMap<String, String>,
    ) -> Result<(), OnboardingError> {
        let is_read = matches!(
            (method, path),
            ("GET", "/app/v1/system/country/list")
                | ("GET", "/app/v1/variety/getAppInfo")
                | ("GET", "/app/v1/variety/deviceList")
        );
        let is_bind = (method, path) == ("POST", "/app/v1/variety/bind");
        if is_bind && (!self.allow_binding || self.scope.is_none()) {
            return Err(OnboardingError::offline_only("live_write_requires_scope"));
        }
        if !is_read && !is_bind {
            return Err(OnboardingError::state("account_http_route_not_permitted"));
        }
        let forbidden = [
            "host",
            "content-length",
            "transfer-encoding",
            "connection",
            "content-encoding",
        ];
        for (k, v) in headers {
            if k.chars().any(|c| matches!(c, '\r' | '\n' | '\0'))
                || v.chars().any(|c| matches!(c, '\r' | '\n' | '\0'))
                || forbidden.contains(&k.to_ascii_lowercase().as_str())
            {
                return Err(OnboardingError::protocol("invalid_account_http_headers"));
            }
        }
        Ok(())
    }
}

impl OnboardingHttp for ReqwestAccountHttp {
    fn region(&self) -> &str {
        &self.region
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        headers: BTreeMap<String, String>,
        body: Option<Map<String, Value>>,
    ) -> BoxFuture<'_, Result<Value, OnboardingError>> {
        let method = method.to_string();
        let path = path.to_string();
        Box::pin(async move {
            self.validate_route(&method, &path, &headers)?;
            if *self.failed.lock().unwrap_or_else(|e| e.into_inner()) {
                return Err(OnboardingError::state(
                    "account_http_requires_reconciliation",
                ));
            }
            if self.check_netpolicy && netpolicy::check("UGREEN account servers").is_err() {
                return Err(OnboardingError::state("cloud_disabled"));
            }

            let is_bind = method == "POST" && path == "/app/v1/variety/bind";
            if is_bind {
                let body_map = body
                    .as_ref()
                    .ok_or_else(|| OnboardingError::protocol("invalid_account_http_body"))?;
                if let Some(ref sc) = self.scope {
                    sc.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .consume_bind(body_map)?;
                }
            }

            let send_res: Result<Value, OnboardingError> = async {
                let client = self.client()?;
                let mut url = format!("{}{}", self.base, path);
                let mut req_builder = if method == "GET" {
                    if let Some(ref q) = body {
                        let mut parsed = Url::parse(&url)
                            .map_err(|_| OnboardingError::protocol("invalid_account_query"))?;
                        {
                            let mut qp = parsed.query_pairs_mut();
                            for (k, v) in q {
                                let val_s = match v {
                                    Value::String(s) => s.clone(),
                                    Value::Bool(b) => b.to_string(),
                                    Value::Number(n) => n.to_string(),
                                    _ => {
                                        return Err(OnboardingError::protocol(
                                            "invalid_account_query",
                                        ));
                                    }
                                };
                                qp.append_pair(k, &val_s);
                            }
                        }
                        url = parsed.into();
                    }
                    client.get(&url)
                } else {
                    let raw = serde_json::to_vec(&Value::Object(body.clone().unwrap_or_default()))
                        .map_err(|_| OnboardingError::protocol("invalid_account_http_body"))?;
                    if raw.len() > MAX_ACCOUNT_RESPONSE {
                        return Err(OnboardingError::protocol("account_request_too_large"));
                    }
                    client.post(&url).body(raw)
                };

                req_builder = req_builder
                    .header("Content-Type", "application/json")
                    .header("Accept", "application/json")
                    .header("Accept-Encoding", "identity")
                    .header("User-Agent", "okhttp/4.12.0")
                    .timeout(self.timeout);
                for (k, v) in &headers {
                    req_builder = req_builder.header(k.as_str(), v.as_str());
                }
                for (k, v) in APP_IDENTITY_HEADERS {
                    req_builder = req_builder.header(k, v);
                }

                let resp = req_builder
                    .send()
                    .await
                    .map_err(|_| OnboardingError::protocol("account_transport_failed"))?;
                if resp.status().as_u16() != 200 {
                    return Err(OnboardingError::protocol("account_http_response_rejected"));
                }
                if let Some(ce) = resp.headers().get("content-encoding")
                    && !ce.to_str().unwrap_or("").eq_ignore_ascii_case("identity")
                {
                    return Err(OnboardingError::protocol(
                        "account_content_encoding_rejected",
                    ));
                }
                if let Some(cl) = resp.headers().get("content-length") {
                    let n = cl
                        .to_str()
                        .ok()
                        .and_then(|s| s.parse::<usize>().ok())
                        .ok_or_else(|| OnboardingError::protocol("account_response_too_large"))?;
                    if n > MAX_ACCOUNT_RESPONSE {
                        return Err(OnboardingError::protocol("account_response_too_large"));
                    }
                }
                let bytes = resp
                    .bytes()
                    .await
                    .map_err(|_| OnboardingError::protocol("account_transport_failed"))?;
                if bytes.len() > MAX_ACCOUNT_RESPONSE {
                    return Err(OnboardingError::protocol("account_response_too_large"));
                }
                let value = parse_unique_json(&bytes)?;
                let code_ok = value
                    .as_object()
                    .and_then(|o| o.get("code"))
                    .is_some_and(|c| c.is_i64() || c.is_u64());
                if !code_ok {
                    return Err(OnboardingError::protocol("invalid_account_response"));
                }
                Ok(value)
            }
            .await;

            match send_res {
                Ok(reply) => {
                    if is_bind && let Some(ref sc) = self.scope {
                        sc.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .record_bind_response(&reply);
                    }
                    Ok(reply)
                }
                Err(err) => {
                    if is_bind && let Some(ref sc) = self.scope {
                        sc.lock().unwrap_or_else(|e| e.into_inner()).bind_failed();
                    }
                    self.close();
                    Err(err)
                }
            }
        })
    }

    fn close(&self) {
        *self.failed.lock().unwrap_or_else(|e| e.into_inner()) = true;
    }
}

pub async fn lookup_rtcx_domain(
    http: &dyn OnboardingHttp,
    context: &AccountContext,
    now: f64,
) -> Result<String, OnboardingError> {
    context.validate(now)?;
    if http.region() != context.region {
        return Err(OnboardingError::identity("account_transport_region_mismatch"));
    }
    let mut headers = common_headers(&context.language, context.country_code.as_deref())?;
    headers.extend(context.headers(now)?);
    let mut q = Map::new();
    q.insert("platform".into(), Value::from("rtcx"));
    let reply = http
        .request("GET", "/app/v1/variety/getAppInfo", headers, Some(q))
        .await?;
    let data = require_account_ok(&reply)?
        .and_then(Value::as_object)
        .ok_or_else(|| OnboardingError::protocol("invalid_rtcx_app_info"))?;
    let domain = data
        .get("sigDomain")
        .and_then(Value::as_str)
        .ok_or_else(|| OnboardingError::protocol("invalid_rtcx_app_info"))?;
    validate_rtcx_domain(domain)
}

#[derive(Clone)]
pub struct AccountPreflight {
    pub region: String,
    pub serial: String,
    pub mac: String,
    pub signaling_domain: String,
    pub created_at: f64,
    pub expires_at: f64,
    pub unbound_verified: bool,
}

impl fmt::Debug for AccountPreflight {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccountPreflight")
            .field("region", &self.region)
            .field("unbound_verified", &self.unbound_verified)
            .finish()
    }
}

pub trait TelemetryChecker: Send + Sync {
    fn preflight(&self, device: Option<&CloudDevice>) -> BoxFuture<'_, Result<(), OnboardingError>>;
    fn confirm_telemetry(&self, device: &CloudDevice) -> BoxFuture<'_, Result<bool, OnboardingError>>;
}

pub async fn preflight_account(
    http: &dyn OnboardingHttp,
    context: &AccountContext,
    pin: &TargetPin,
    telemetry: &dyn TelemetryChecker,
    require_unbound: bool,
    now: f64,
) -> Result<AccountPreflight, OnboardingError> {
    pin.validate()?;
    context.validate(now)?;
    if http.region() != context.region || now + 90.0 >= context.expires_at {
        return Err(OnboardingError::state(
            "account_context_too_close_to_expiry",
        ));
    }
    let domain = lookup_rtcx_domain(http, context, now).await?;
    let records = inventory_records(
        &http
            .request("GET", "/app/v1/variety/deviceList", context.headers(now)?, None)
            .await?,
    )?;
    let mac = canonical_mac(&pin.mac)?;
    let foreign = records.iter().any(|r| {
        r.get("productSerialNo").and_then(Value::as_str) != Some("030002")
            && (r.get("deviceUniqueCode").and_then(Value::as_str) == Some(pin.serial.as_str())
                || r.get("deviceMac")
                    .and_then(Value::as_str)
                    .and_then(|m| canonical_mac(m).ok())
                    .as_deref()
                    == Some(mac.as_str()))
    });
    if foreign {
        return Err(OnboardingError::identity(
            "target_identity_listed_under_other_product",
        ));
    }
    let mut devices = Vec::new();
    for r in &records {
        if r.get("productSerialNo").and_then(Value::as_str) == Some("030002") {
            devices.push(normalize_x783_inventory(r)?);
        }
    }
    let matches: Vec<&CloudDevice> = devices
        .iter()
        .filter(|d| {
            d.serial == pin.serial
                || canonical_mac(&d.mac).ok().as_deref() == Some(mac.as_str())
        })
        .collect();
    if require_unbound {
        if !matches.is_empty() {
            return Err(OnboardingError::identity(
                "target_still_bound_before_first_time_test",
            ));
        }
        telemetry.preflight(None).await?;
    } else {
        if matches.len() != 1
            || matches[0].serial != pin.serial
            || canonical_mac(&matches[0].mac)? != mac
        {
            return Err(OnboardingError::identity(
                "pre_reset_account_target_mismatch",
            ));
        }
        telemetry.preflight(Some(matches[0])).await?;
    }
    Ok(AccountPreflight {
        region: context.region.clone(),
        serial: pin.serial.clone(),
        mac,
        signaling_domain: domain,
        created_at: now,
        expires_at: (context.expires_at - 90.0).min(now + 600.0),
        unbound_verified: require_unbound,
    })
}

/// Abstract account backend used by `Onboarding` orchestrator.
pub trait AccountBackend: Send + Sync {
    fn is_offline_fixture(&self) -> bool;
    fn has_write_scope(&self) -> bool;
    fn submit_bind(&self, request: &BindRequest, headers: BTreeMap<String, String>)
    -> BoxFuture<'_, Result<Value, OnboardingError>>;
    fn fetch_inventory(
        &self,
        headers: BTreeMap<String, String>,
    ) -> BoxFuture<'_, Result<Vec<CloudDevice>, OnboardingError>>;
    fn confirm_telemetry(
        &self,
        device: &CloudDevice,
    ) -> BoxFuture<'_, Result<bool, OnboardingError>>;
}

pub struct LiveAccountBackend {
    http: Arc<dyn OnboardingHttp>,
    context: AccountContext,
    pin: TargetPin,
    preflight: AccountPreflight,
    telemetry: Arc<dyn TelemetryChecker>,
    pub ble_identified: Arc<Mutex<bool>>,
    pub accepted_phases: Arc<Mutex<BTreeSet<BindPhase>>>,
    next_phase: Mutex<Option<BindPhase>>,
    failed: Mutex<bool>,
    pub reply_shapes: Mutex<Vec<Value>>,
    clock: Box<dyn Fn() -> f64 + Send + Sync>,
    has_scope: bool,
}

impl LiveAccountBackend {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        http: Arc<dyn OnboardingHttp>,
        context: AccountContext,
        pin: TargetPin,
        preflight: AccountPreflight,
        telemetry: Arc<dyn TelemetryChecker>,
        ble_identified: Arc<Mutex<bool>>,
        accepted_phases: Arc<Mutex<BTreeSet<BindPhase>>>,
        has_scope: bool,
        clock: Option<Box<dyn Fn() -> f64 + Send + Sync>>,
    ) -> Result<Self, OnboardingError> {
        let clock_fn: Box<dyn Fn() -> f64 + Send + Sync> = clock.unwrap_or_else(|| {
            Box::new(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0.0, |d| d.as_secs_f64())
            })
        });
        let now = (clock_fn)();
        context.validate(now)?;
        if http.region() != context.region
            || preflight.region != context.region
            || preflight.serial != pin.serial
            || preflight.mac != canonical_mac(&pin.mac)?
            || !(preflight.created_at <= now && now < preflight.expires_at)
            || !preflight.unbound_verified
        {
            return Err(OnboardingError::state(
                "account_preflight_missing_stale_or_mismatched",
            ));
        }
        Ok(Self {
            http,
            context,
            pin,
            preflight,
            telemetry,
            ble_identified,
            accepted_phases,
            next_phase: Mutex::new(Some(BindPhase::Bluetooth)),
            failed: Mutex::new(false),
            reply_shapes: Mutex::new(Vec::new()),
            clock: clock_fn,
            has_scope,
        })
    }

    pub fn confirm_ble_identity(&self, serial: &str, mac: &str) -> Result<(), OnboardingError> {
        if serial != self.pin.serial || canonical_mac(mac)? != canonical_mac(&self.pin.mac)? {
            *self.failed.lock().unwrap_or_else(|e| e.into_inner()) = true;
            return Err(OnboardingError::identity("live_bind_ble_identity_mismatch"));
        }
        *self.ble_identified.lock().unwrap_or_else(|e| e.into_inner()) = true;
        Ok(())
    }

    fn check_preflight_valid(&self) -> Result<(), OnboardingError> {
        let now = (self.clock)();
        self.context.validate(now)?;
        if *self.failed.lock().unwrap_or_else(|e| e.into_inner())
            || !(self.preflight.created_at <= now && now < self.preflight.expires_at)
        {
            return Err(OnboardingError::state("live_account_plan_not_permitted"));
        }
        Ok(())
    }
}

impl AccountBackend for LiveAccountBackend {
    fn is_offline_fixture(&self) -> bool {
        false
    }

    fn has_write_scope(&self) -> bool {
        self.has_scope
    }

    fn submit_bind(
        &self,
        request: &BindRequest,
        mut headers: BTreeMap<String, String>,
    ) -> BoxFuture<'_, Result<Value, OnboardingError>> {
        let req = request.clone();
        Box::pin(async move {
            self.check_preflight_valid()?;
            if !*self.ble_identified.lock().unwrap_or_else(|e| e.into_inner()) {
                return Err(OnboardingError::state("live_bind_ble_preflight_required"));
            }
            let phase = {
                let mut next = self.next_phase.lock().unwrap_or_else(|e| e.into_inner());
                next.take()
                    .ok_or_else(|| OnboardingError::state("live_bind_ble_preflight_required"))?
            };
            if phase != req.phase {
                *self.failed.lock().unwrap_or_else(|e| e.into_inner()) = true;
                return Err(OnboardingError::protocol("bind_phase_mismatch"));
            }
            req.validate()?;
            let body = req.as_map()?;
            if body.get("deviceUniqueCode").and_then(Value::as_str) != Some(self.pin.serial.as_str())
                || body
                    .get("deviceMac")
                    .and_then(Value::as_str)
                    .and_then(|m| canonical_mac(m).ok())
                    .as_deref()
                    != Some(canonical_mac(&self.pin.mac)?.as_str())
            {
                return Err(OnboardingError::identity("live_bind_target_mismatch"));
            }
            for (k, v) in APP_IDENTITY_HEADERS {
                headers.insert(k.to_string(), v.to_string());
            }
            match self
                .http
                .request("POST", "/app/v1/variety/bind", headers, Some(body))
                .await
            {
                Ok(reply) => {
                    self.reply_shapes
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(bind_reply_shape(phase, &reply));
                    if reply.get("code").and_then(Value::as_i64) == Some(100000) {
                        BindResponse::parse(reply.get("data"), phase)?;
                        self.accepted_phases
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(phase);
                        if phase == BindPhase::Bluetooth {
                            *self.next_phase.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some(BindPhase::Wifi);
                        }
                    } else {
                        *self.failed.lock().unwrap_or_else(|e| e.into_inner()) = true;
                    }
                    Ok(reply)
                }
                Err(err) => {
                    *self.failed.lock().unwrap_or_else(|e| e.into_inner()) = true;
                    Err(err)
                }
            }
        })
    }

    fn fetch_inventory(
        &self,
        headers: BTreeMap<String, String>,
    ) -> BoxFuture<'_, Result<Vec<CloudDevice>, OnboardingError>> {
        Box::pin(async move {
            self.check_preflight_valid()?;
            let reply = self
                .http
                .request("GET", "/app/v1/variety/deviceList", headers, None)
                .await?;
            parse_x783_inventory(&reply)
        })
    }

    fn confirm_telemetry(
        &self,
        device: &CloudDevice,
    ) -> BoxFuture<'_, Result<bool, OnboardingError>> {
        let dev = device.clone();
        Box::pin(async move {
            if dev.serial != self.pin.serial
                || canonical_mac(&dev.mac)? != canonical_mac(&self.pin.mac)?
                || dev.iot_id.is_empty()
                || dev.product_key.is_empty()
            {
                return Err(OnboardingError::identity(
                    "live_telemetry_identity_mismatch",
                ));
            }
            self.telemetry.confirm_telemetry(&dev).await
        })
    }
}

/// Journal-guarded account API facade (reserves `'uncertain'` BEFORE HTTP bind, records `'accepted'`/`'rejected'`).
pub struct AccountApi {
    pub context: AccountContext,
    pub backend: Arc<dyn AccountBackend>,
    pub journal: Arc<Mutex<BindJournal>>,
    clock: Box<dyn Fn() -> f64 + Send + Sync>,
}

impl AccountApi {
    pub fn new(
        context: AccountContext,
        backend: Arc<dyn AccountBackend>,
        journal: Arc<Mutex<BindJournal>>,
        allow_live: bool,
        clock: Option<Box<dyn Fn() -> f64 + Send + Sync>>,
    ) -> Result<Self, OnboardingError> {
        if !backend.is_offline_fixture() && !allow_live {
            return Err(OnboardingError::offline_only("live_account_http_disabled"));
        }
        if !backend.is_offline_fixture() && !journal.lock().unwrap_or_else(|e| e.into_inner()).durable
        {
            return Err(OnboardingError::state(
                "live_account_requires_durable_journal",
            ));
        }
        let clock_fn: Box<dyn Fn() -> f64 + Send + Sync> = clock.unwrap_or_else(|| {
            Box::new(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0.0, |d| d.as_secs_f64())
            })
        });
        Ok(Self {
            context,
            backend,
            journal,
            clock: clock_fn,
        })
    }

    pub fn now(&self) -> f64 {
        (self.clock)()
    }

    pub fn workflow_id(&self, serial: &str, mac: &str) -> Result<String, OnboardingError> {
        let base = workflow_id_for(&self.context.account_id, &self.context.region, serial, mac)?;
        Ok(self
            .journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_generation(&base)
            .workflow)
    }

    pub async fn bind(
        &self,
        workflow: &str,
        request: &BindRequest,
    ) -> Result<BindResponse, OnboardingError> {
        if !self.backend.is_offline_fixture() && !self.backend.has_write_scope() {
            return Err(OnboardingError::offline_only("live_write_requires_scope"));
        }
        request.validate()?;
        let headers = self.context.headers(self.now())?;
        let phase_name = request.phase.name();
        {
            let j = self.journal.lock().unwrap_or_else(|e| e.into_inner());
            j.reserve(workflow, phase_name, &request.body_bytes)?;
        }
        // Zero retries, zero token refresh on timeout or refusal.
        let reply = self.backend.submit_bind(request, headers).await?;
        let code = reply
            .as_object()
            .and_then(|o| o.get("code"))
            .and_then(|v| if v.is_i64() || v.is_u64() { v.as_i64() } else { None })
            .ok_or_else(|| OnboardingError::protocol("invalid_account_response"))?;
        if code != 100000 {
            let j = self.journal.lock().unwrap_or_else(|e| e.into_inner());
            j.record(workflow, phase_name, "rejected")?;
            return Err(OnboardingError::bind_rejected(
                "account_bind_rejected",
                Some(code),
            ));
        }
        let parsed = BindResponse::parse(reply.get("data"), request.phase)?;
        {
            let j = self.journal.lock().unwrap_or_else(|e| e.into_inner());
            j.record(workflow, phase_name, "accepted")?;
        }
        Ok(parsed)
    }

    pub async fn inventory(&self) -> Result<Vec<CloudDevice>, OnboardingError> {
        let headers = self.context.headers(self.now())?;
        self.backend.fetch_inventory(headers).await
    }

    pub async fn confirm_telemetry(&self, device: &CloudDevice) -> Result<bool, OnboardingError> {
        self.backend.confirm_telemetry(device).await
    }
}
