//! Narrow signed RTCX Cloud telemetry verifier for onboarding completion.
//!
//! Uses an existing gateway session only (zero login, zero refresh, zero retries, zero device SET).
//! Only the allow-listed read query `AA 06 00 01 00 CRC` may be sent to `PT_data`.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use hmac::{Hmac, Mac};
use jiff::fmt::rfc2822;
use md5::{Digest as Md5Digest, Md5};
use serde_json::{Map, Value};
use sha2_10::Sha256;
use url::Url;
use uuid::Uuid;
use x783_core::netpolicy;
use zeroize::Zeroizing;

use crate::account::{CloudDevice, TelemetryChecker};
use crate::error::OnboardingError;
use crate::framing::{Frame, QUERY};
use crate::payloads::{canonical_mac, parse_serial, text_bytes};
use crate::transport::BoxFuture;

pub const PATH_STATUS: &str = "/client/thing/status/get";
pub const PATH_READ: &str = "/client/thing/properties/get/all";
pub const PATH_QUERY: &str = "/client/thing/properties/set";

const SIGNED_HEADERS: [&str; 3] = ["x-ca-key", "x-ca-nonce", "x-ca-timestamp"];

pub fn validate_gateway_origin(domain: &str) -> Result<String, OnboardingError> {
    let lower = domain.to_ascii_lowercase();
    let candidate = format!("https://{domain}");
    let parsed =
        Url::parse(&candidate).map_err(|_| OnboardingError::state("invalid_gateway_origin"))?;
    let host = parsed.host_str().unwrap_or("");
    let ok = parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.port().is_none()
        && parsed.path() == "/"
        && parsed.query().is_none()
        && parsed.fragment().is_none()
        && host.ends_with(".ugreeniot.com")
        && host == lower
        && host
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'.'))
        && host
            .split('.')
            .all(|l| !l.is_empty() && !l.starts_with('-') && !l.ends_with('-'));
    if !ok {
        return Err(OnboardingError::state("invalid_gateway_origin"));
    }
    Ok(format!("https://{host}"))
}

#[derive(Clone)]
pub struct GatewayCredentials {
    pub region: String,
    pub origin: String,
    pub app_key: Zeroizing<String>,
    pub app_secret: Zeroizing<String>,
    pub token: Zeroizing<String>,
    pub client_key: Zeroizing<String>,
    pub expires_at: f64,
}

impl fmt::Debug for GatewayCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<GatewayCredentials existing-session; redacted>")
    }
}

impl GatewayCredentials {
    /// Of a session that was opened just now and not stored: `gateway` is the exported session alone. The stored form
    /// has a version, which `from_state` insists on; leaving it out made every registration of r5.5.0 and r5.6.0 stop
    /// before it began.
    pub fn from_new_session(
        gateway: Map<String, Value>,
        region: &str,
        now: f64,
    ) -> Result<Self, OnboardingError> {
        let state = Map::from_iter([
            ("version".to_string(), Value::from(1)),
            ("region".to_string(), Value::from(region)),
            ("gateway".to_string(), Value::Object(gateway)),
        ]);
        Self::from_state(&state, region, now)
    }

    pub fn from_state(
        state: &Map<String, Value>,
        expected_region: &str,
        now: f64,
    ) -> Result<Self, OnboardingError> {
        let err = || OnboardingError::state("gateway_snapshot_unavailable");
        if state.get("version").and_then(Value::as_i64) != Some(1)
            || state.get("region").and_then(Value::as_str) != Some(expected_region)
        {
            return Err(err());
        }
        let gw = state
            .get("gateway")
            .and_then(Value::as_object)
            .ok_or_else(err)?;
        let app = gw.get("app").and_then(Value::as_object).ok_or_else(err)?;
        let app_key = app.get("appKey").and_then(Value::as_str).ok_or_else(err)?;
        let app_secret = app
            .get("appSecret")
            .and_then(Value::as_str)
            .ok_or_else(err)?;
        let token = gw.get("token").and_then(Value::as_str).ok_or_else(err)?;
        let client_key = gw
            .get("client_key")
            .and_then(Value::as_str)
            .ok_or_else(err)?;
        let domain = app
            .get("appGatewayDomain")
            .and_then(Value::as_str)
            .ok_or_else(err)?;
        for s in [app_key, app_secret, token, client_key] {
            text_bytes(s, 16_384, false, true).map_err(|_| err())?;
        }
        let expires = gw.get("expires").and_then(Value::as_f64).ok_or_else(err)?;
        if !expires.is_finite() || expires <= now + 120.0 {
            return Err(err());
        }
        let origin = validate_gateway_origin(domain).map_err(|_| err())?;
        Ok(Self {
            region: expected_region.to_string(),
            origin,
            app_key: Zeroizing::new(app_key.to_string()),
            app_secret: Zeroizing::new(app_secret.to_string()),
            token: Zeroizing::new(token.to_string()),
            client_key: Zeroizing::new(client_key.to_string()),
            expires_at: expires,
        })
    }

    pub fn validate(&self, now: f64) -> Result<(), OnboardingError> {
        let err = || OnboardingError::state("gateway_session_unavailable_no_refresh");
        if !self.expires_at.is_finite() || self.expires_at <= now + 120.0 {
            return Err(err());
        }
        let host = self.origin.strip_prefix("https://").ok_or_else(err)?;
        if validate_gateway_origin(host).map_err(|_| err())? != self.origin {
            return Err(err());
        }
        for s in [
            self.app_key.as_str(),
            self.app_secret.as_str(),
            self.token.as_str(),
            self.client_key.as_str(),
        ] {
            text_bytes(s, 16_384, false, true).map_err(|_| err())?;
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct GatewayReply {
    pub status: u16,
    pub data: Map<String, Value>,
    pub date: String,
}

impl fmt::Debug for GatewayReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GatewayReply")
            .field("status", &self.status)
            .field("date", &self.date)
            .finish()
    }
}

pub trait GatewayTransport: Send + Sync {
    fn post(
        &self,
        url: &str,
        headers: BTreeMap<String, String>,
        raw_body: Vec<u8>,
    ) -> BoxFuture<'_, Result<GatewayReply, OnboardingError>>;
    fn close(&self);
}

pub fn expected_aa06_query_hex() -> String {
    let raw = Frame::new(QUERY, 6, vec![0x00]).encode().unwrap_or_default();
    hex::encode_upper(raw)
}

pub struct ReqwestGatewayTransport {
    origin: String,
    timeout: Duration,
    check_netpolicy: bool,
    failed: Mutex<bool>,
    client: OnceLock<reqwest::Client>,
}

impl ReqwestGatewayTransport {
    pub fn new(
        origin: &str,
        timeout: Duration,
        check_netpolicy: bool,
    ) -> Result<Self, OnboardingError> {
        let host = origin
            .strip_prefix("https://")
            .ok_or_else(|| OnboardingError::state("invalid_gateway_origin"))?;
        let origin = validate_gateway_origin(host)?;
        if timeout.is_zero() || timeout > Duration::from_secs(60) {
            return Err(OnboardingError::state("invalid_gateway_timeout"));
        }
        Ok(Self {
            origin,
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
            .map_err(|_| OnboardingError::protocol("gateway_transport_failed_no_retry"))?;
        Ok(self.client.get_or_init(|| built))
    }
}

impl GatewayTransport for ReqwestGatewayTransport {
    fn post(
        &self,
        url: &str,
        headers: BTreeMap<String, String>,
        raw_body: Vec<u8>,
    ) -> BoxFuture<'_, Result<GatewayReply, OnboardingError>> {
        let url_owned = url.to_string();
        Box::pin(async move {
            let parsed = Url::parse(&url_owned)
                .map_err(|_| OnboardingError::state("gateway_endpoint_not_permitted"))?;
            let path = parsed.path();
            if url_owned != format!("{}{}", self.origin, path)
                || !matches!(path, PATH_STATUS | PATH_READ | PATH_QUERY)
                || parsed.query().is_some()
                || parsed.fragment().is_some()
            {
                return Err(OnboardingError::state("gateway_endpoint_not_permitted"));
            }
            // Enforce strict read-only / AA06-only body allowlist.
            let body_val: Value = serde_json::from_slice(&raw_body)
                .map_err(|_| OnboardingError::state("gateway_command_not_permitted"))?;
            let params = body_val
                .get("params")
                .and_then(Value::as_object)
                .ok_or_else(|| OnboardingError::state("gateway_command_not_permitted"))?;
            if path == PATH_QUERY {
                if params.len() != 2 || !params.contains_key("iotId") {
                    return Err(OnboardingError::state("gateway_command_not_permitted"));
                }
                let items = params
                    .get("items")
                    .and_then(Value::as_object)
                    .ok_or_else(|| OnboardingError::state("gateway_command_not_permitted"))?;
                if items.len() != 1
                    || items.get("PT_data").and_then(Value::as_str)
                        != Some(expected_aa06_query_hex().as_str())
                {
                    return Err(OnboardingError::state("gateway_command_not_permitted"));
                }
            } else if params.len() != 1 || !params.contains_key("iotId") {
                return Err(OnboardingError::state("gateway_command_not_permitted"));
            }

            if *self.failed.lock().unwrap_or_else(|e| e.into_inner()) {
                return Err(OnboardingError::state("gateway_transport_stopped_no_retry"));
            }
            if self.check_netpolicy && netpolicy::check("the UGREEN device gateway").is_err() {
                return Err(OnboardingError::state("cloud_disabled"));
            }

            let res: Result<GatewayReply, OnboardingError> = async {
                let client = self.client()?;
                let mut rb = client.post(&url_owned).body(raw_body).timeout(self.timeout);
                for (k, v) in &headers {
                    rb = rb.header(k.as_str(), v.as_str());
                }
                let resp = rb
                    .send()
                    .await
                    .map_err(|_| OnboardingError::protocol("gateway_transport_failed_no_retry"))?;
                let status = resp.status().as_u16();
                let date = resp
                    .headers()
                    .get("date")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let body = resp
                    .bytes()
                    .await
                    .map_err(|_| OnboardingError::protocol("gateway_transport_failed_no_retry"))?;
                if status != 200 || body.len() > 2_000_000 {
                    return Err(OnboardingError::protocol("gateway_http_rejected"));
                }
                let val: Value = serde_json::from_slice(&body)
                    .map_err(|_| OnboardingError::protocol("gateway_transport_failed_no_retry"))?;
                let map = val
                    .as_object()
                    .cloned()
                    .ok_or_else(|| OnboardingError::protocol("gateway_transport_failed_no_retry"))?;
                Ok(GatewayReply {
                    status,
                    data: map,
                    date,
                })
            }
            .await;

            if res.is_err() {
                self.close();
            }
            res
        })
    }

    fn close(&self) {
        *self.failed.lock().unwrap_or_else(|e| e.into_inner()) = true;
    }
}

pub struct CloudTelemetry {
    pub credentials: GatewayCredentials,
    pub serial: String,
    pub mac: String,
    pub transport: Arc<dyn GatewayTransport>,
    pub settle: Duration,
    pub polls: usize,
    anchor: Mutex<Option<(f64, Instant)>>,
    clock: Box<dyn Fn() -> f64 + Send + Sync>,
}

impl CloudTelemetry {
    pub fn new(
        credentials: GatewayCredentials,
        expected_serial: &str,
        expected_mac: &str,
        transport: Arc<dyn GatewayTransport>,
        settle: Duration,
        polls: usize,
        clock: Option<Box<dyn Fn() -> f64 + Send + Sync>>,
    ) -> Result<Self, OnboardingError> {
        parse_serial(&text_bytes(expected_serial, 255, false, false)?)?;
        let mac = canonical_mac(expected_mac)?;
        if !(1..=10).contains(&polls) || settle > Duration::from_secs(10) {
            return Err(OnboardingError::state("invalid_telemetry_poll_limits"));
        }
        let clock_fn: Box<dyn Fn() -> f64 + Send + Sync> = clock.unwrap_or_else(|| {
            Box::new(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0.0, |d| d.as_secs_f64())
            })
        });
        Ok(Self {
            credentials,
            serial: expected_serial.to_string(),
            mac,
            transport,
            settle,
            polls,
            anchor: Mutex::new(None),
            clock: clock_fn,
        })
    }

    fn verify_device(&self, device: &CloudDevice) -> Result<(), OnboardingError> {
        if device.serial != self.serial
            || canonical_mac(&device.mac)? != self.mac
            || device.product_serial != "030002"
            || device.iot_id.is_empty()
            || device.product_key.is_empty()
        {
            return Err(OnboardingError::identity(
                "telemetry_device_identity_mismatch",
            ));
        }
        text_bytes(&device.iot_id, 255, false, true)?;
        Ok(())
    }

    fn server_now(&self) -> f64 {
        let guard = self.anchor.lock().unwrap_or_else(|e| e.into_inner());
        match *guard {
            None => (self.clock)(),
            Some((epoch, tick)) => epoch + tick.elapsed().as_secs_f64(),
        }
    }

    async fn call(
        &self,
        path: &str,
        device: &CloudDevice,
        query: bool,
    ) -> Result<Map<String, Value>, OnboardingError> {
        self.verify_device(device)?;
        self.credentials.validate((self.clock)())?;
        if !matches!(path, PATH_STATUS | PATH_READ | PATH_QUERY) || (path == PATH_QUERY) != query {
            return Err(OnboardingError::state("gateway_command_not_permitted"));
        }
        let mut params = Map::new();
        params.insert("iotId".into(), Value::from(device.iot_id.clone()));
        if query {
            let mut items = Map::new();
            items.insert("PT_data".into(), Value::from(expected_aa06_query_hex()));
            params.insert("items".into(), Value::Object(items));
        }
        let body = serde_json::json!({
            "id": Uuid::new_v4().simple().to_string(),
            "params": params,
            "version": "1.0",
            "request": {
                "apiVer": "1.0",
                "clientUniqueKey": self.credentials.client_key.as_str(),
                "iotToken": self.credentials.token.as_str(),
                "language": "en_US",
            }
        });
        let raw = serde_json::to_vec(&body)
            .map_err(|_| OnboardingError::protocol("invalid_gateway_response"))?;
        let content_md5 = B64.encode(Md5::digest(&raw));
        let ts_ms = format!("{}", (self.server_now() * 1000.0) as i64);
        let nonce = Uuid::new_v4().to_string();
        let content_type = "application/json; charset=utf-8";
        let accept = "application/json; charset=utf-8";

        let mut headers = BTreeMap::new();
        headers.insert("Content-Type".into(), content_type.into());
        headers.insert("Accept".into(), accept.into());
        headers.insert("Content-MD5".into(), content_md5.clone());
        headers.insert("x-ca-key".into(), self.credentials.app_key.to_string());
        headers.insert("x-ca-timestamp".into(), ts_ms.clone());
        headers.insert("x-ca-nonce".into(), nonce.clone());
        headers.insert("x-ca-stage".into(), "release".into());
        headers.insert("User-Agent".into(), "okhttp/4.12.0".into());

        let mut canonical = format!("POST\n{accept}\n{content_md5}\n{content_type}\n\n");
        for name in SIGNED_HEADERS {
            canonical.push_str(name);
            canonical.push(':');
            canonical.push_str(&headers[name]);
            canonical.push('\n');
        }
        canonical.push_str(path);

        type HmacSha256 = Hmac<Sha256>;
        let mut mac = HmacSha256::new_from_slice(self.credentials.app_secret.as_bytes())
            .map_err(|_| OnboardingError::crypto("invalid_key_material"))?;
        mac.update(canonical.as_bytes());
        let sig = B64.encode(mac.finalize().into_bytes());
        headers.insert("x-ca-signature".into(), sig);
        headers.insert("x-ca-signature-headers".into(), SIGNED_HEADERS.join(","));

        let url = format!("{}{}", self.credentials.origin, path);
        let reply = self.transport.post(&url, headers, raw).await?;
        let code = reply
            .data
            .get("code")
            .and_then(|v| if v.is_i64() || v.is_u64() { v.as_i64() } else { None })
            .ok_or_else(|| OnboardingError::protocol("invalid_gateway_response"))?;
        if reply.status != 200 {
            return Err(OnboardingError::protocol("invalid_gateway_response"));
        }
        if code != 200 {
            return Err(OnboardingError::state(
                "gateway_session_or_request_rejected_no_refresh",
            ));
        }
        if !reply.date.is_empty()
            && let Ok(dt) = rfc2822::parse(&reply.date)
        {
            let stamp = dt.timestamp().as_second() as f64;
            if stamp.is_finite() {
                *self.anchor.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some((stamp, Instant::now()));
            }
        }
        match reply.data.get("data") {
            Some(Value::Null) | None if query => Ok(Map::new()),
            Some(Value::Object(m)) => Ok(m.clone()),
            _ => Err(OnboardingError::protocol("invalid_gateway_data")),
        }
    }

    fn parse_pt_data(data: &Map<String, Value>) -> Option<(f64, Frame)> {
        let entries = data
            .get("propertyMap")
            .and_then(Value::as_object)?
            .get("PT_data")
            .and_then(Value::as_array)?;
        let first = entries.first()?.as_object()?;
        let stamp_ms = first.get("time")?.as_f64()?;
        if !stamp_ms.is_finite() {
            return None;
        }
        let val_hex = first.get("value")?.as_str()?;
        if val_hex.len() > 8204 {
            return None;
        }
        let raw = hex::decode(val_hex).ok()?;
        let frame = Frame::decode(&raw).ok()?;
        Some((stamp_ms / 1000.0, frame))
    }
}

impl TelemetryChecker for CloudTelemetry {
    fn preflight(&self, device: Option<&CloudDevice>) -> BoxFuture<'_, Result<(), OnboardingError>> {
        let dev = device.cloned();
        Box::pin(async move {
            self.credentials.validate((self.clock)())?;
            if let Some(d) = dev {
                let data = self.call(PATH_STATUS, &d, false).await?;
                if data.get("status").and_then(Value::as_i64) != Some(1) {
                    return Err(OnboardingError::state("cloud_device_not_online"));
                }
            }
            Ok(())
        })
    }

    fn confirm_telemetry(
        &self,
        device: &CloudDevice,
    ) -> BoxFuture<'_, Result<bool, OnboardingError>> {
        let dev = device.clone();
        Box::pin(async move {
            self.preflight(Some(&dev)).await?;
            let baseline = Self::parse_pt_data(&self.call(PATH_READ, &dev, false).await?)
                .map(|(ts, _)| ts);
            let sent = self.server_now();
            self.call(PATH_QUERY, &dev, true).await?;
            for _ in 0..self.polls {
                if !self.settle.is_zero() {
                    tokio::time::sleep(self.settle).await;
                }
                let read = self.call(PATH_READ, &dev, false).await?;
                let Some((stamp, frame)) = Self::parse_pt_data(&read) else {
                    continue;
                };
                if let Some(base) = baseline
                    && stamp <= base
                {
                    continue;
                }
                if stamp < sent - 1.0 || stamp > self.server_now() + 3.0 {
                    continue;
                }
                if (frame.sof, frame.cmd, frame.data.len()) != (QUERY, 6, 63) {
                    continue;
                }
                return Ok(true);
            }
            Ok(false)
        })
    }
}
