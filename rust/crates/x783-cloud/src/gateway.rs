//! RTCX IoT Gateway client (`desktop/x783_dashboard/cloud/gateway.py`).
//!
//! Implements:
//! - Exact RTCX request envelope, `clientUniqueKey`, `Content-MD5`, and HMAC-SHA256 signing.
//! - Server `Date` header clock anchoring using monotonic elapsed time (PC clock jump immune).
//! - Single-flight refresh-token rotation (`30314` and `TOKEN_REFUSED`), `REFRESH_REFUSED`
//!   (`30326`, `30327`), transient backoff without pair loss, and write non-retransmission.
//! - Lineage + generation ordering (`session_order`) and DPAPI persistence retry handling.
//! - Allow-listed `PT_data` queries (`0x01`, `0x06`) and writes (`0x01, 0x02, 0x04, 0x05, 0x06`).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, Mac};
use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2_10::Sha256;
use x783_core::journal::require_reset_enabled;
use x783_core::logsafe;
use x783_protocol::{
    Frame, SOF_SET, build_allowed_query, build_factory_reset_frame, parse_frame,
};

use crate::account::{AccountApi, AppInfo, USER_AGENT, jwt_expiry, now_epoch_s, valid_gateway_domain};
use crate::error::CloudError;
use crate::http::{HttpRequest, HttpTransport};

type HmacSha256 = Hmac<Sha256>;

pub const GATEWAY_OK: i64 = 200;
pub const GATEWAY_NOT_LINKED: i64 = 2065;
pub const TOKEN_REFUSED: &[i64] = &[401, 403, 460, 2001, 2002, 2003, 30314];
pub const REFRESH_REFUSED: &[i64] = &[30326, 30327];
pub const RENEW_WINDOW_S: f64 = 6.0 * 3600.0;
pub const RENEW_BACKOFF_S: &[f64] = &[30.0, 60.0, 120.0, 300.0, 600.0];
pub const RATE_LIMIT_RENEW_BACKOFF_S: f64 = 120.0;
pub const WRITABLE_CMDS: &[u8] = &[0x01, 0x02, 0x04, 0x05, 0x06];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionOrder {
    Same,
    Newer,
    Stale,
}

impl SessionOrder {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Same => "same",
            Self::Newer => "newer",
            Self::Stale => "stale",
        }
    }
}

/// Serializable gateway session credentials stored under `"gateway"` inside `cloud-session.bin`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GatewaySessionState {
    pub domain: String,
    pub app_key: String,
    pub app_secret: String,
    pub auth_flag: String,
    pub client_key: String,
    pub token: String,
    pub refresh_token: String,
    pub expires: f64,
    pub expiry_source: String,
    pub lineage: String,
    pub generation: i64,
    pub issued: f64,
    pub refresh_disabled: bool,
    pub refresh_code: Option<i64>,
}

impl GatewaySessionState {
    /// Export in Python's exact `Gateway.export_session()` schema (`cloud-session.bin["gateway"]`).
    pub fn to_json_map(&self) -> Map<String, Value> {
        let mut app = Map::new();
        app.insert("appKey".into(), Value::String(self.app_key.clone()));
        app.insert("appSecret".into(), Value::String(self.app_secret.clone()));
        app.insert("appGatewayDomain".into(), Value::String(self.domain.clone()));
        if !self.auth_flag.is_empty() {
            app.insert("authFlag".into(), Value::String(self.auth_flag.clone()));
        }

        let mut m = Map::new();
        m.insert("token".into(), Value::String(self.token.clone()));
        m.insert("expires".into(), serde_json::json!(self.expires));
        m.insert("expiry_source".into(), Value::String(self.expiry_source.clone()));
        m.insert("refresh_token".into(), Value::String(self.refresh_token.clone()));
        m.insert("refresh_disabled".into(), Value::Bool(self.refresh_disabled));
        m.insert("client_key".into(), Value::String(self.client_key.clone()));
        m.insert("lineage".into(), Value::String(self.lineage.clone()));
        m.insert("generation".into(), Value::Number(self.generation.into()));
        m.insert("issued".into(), serde_json::json!(self.issued));
        m.insert("app".into(), Value::Object(app));
        if let Some(rc) = self.refresh_code {
            m.insert("refresh_code".into(), Value::Number(rc.into()));
        }
        m
    }

    /// Restore from Python's `Gateway.export_session()` schema (`app: {appKey, appSecret, appGatewayDomain}`).
    pub fn from_json_map(m: &Map<String, Value>) -> Option<Self> {
        let app = m.get("app").and_then(Value::as_object);
        let domain = app
            .and_then(|a| a.get("appGatewayDomain"))
            .or_else(|| m.get("domain"))
            .and_then(Value::as_str)?
            .to_string();
        let app_key = app
            .and_then(|a| a.get("appKey"))
            .or_else(|| m.get("app_key"))
            .and_then(Value::as_str)?
            .to_string();
        let app_secret = app
            .and_then(|a| a.get("appSecret"))
            .or_else(|| m.get("app_secret"))
            .and_then(Value::as_str)?
            .to_string();
        let auth_flag = app
            .and_then(|a| a.get("authFlag"))
            .and_then(Value::as_str)
            .unwrap_or("3C")
            .to_string();
        let token = m.get("token")?.as_str()?.to_string();
        if domain.is_empty()
            || !valid_gateway_domain(&domain)
            || app_key.is_empty()
            || app_secret.is_empty()
            || token.is_empty()
        {
            return None;
        }
        Some(Self {
            domain,
            app_key,
            app_secret,
            auth_flag,
            client_key: m
                .get("client_key")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            token,
            refresh_token: m
                .get("refresh_token")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            expires: m.get("expires").and_then(Value::as_f64).unwrap_or(0.0),
            expiry_source: m
                .get("expiry_source")
                .and_then(Value::as_str)
                .unwrap_or("assumed")
                .to_string(),
            lineage: m
                .get("lineage")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            generation: m.get("generation").and_then(Value::as_i64).unwrap_or(0),
            issued: m.get("issued").and_then(Value::as_f64).unwrap_or(0.0),
            refresh_disabled: m
                .get("refresh_disabled")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            refresh_code: m.get("refresh_code").and_then(Value::as_i64),
        })
    }

    pub fn renewable(&self) -> bool {
        !self.refresh_token.is_empty() && !self.refresh_disabled
    }
}

/// Compare two gateway session snapshots to prevent stale session replacement (`gateway.session_order`).
pub fn session_order(current: &GatewaySessionState, offered: &GatewaySessionState) -> SessionOrder {
    if current.token == offered.token
        && current.refresh_token == offered.refresh_token
        && current.generation == offered.generation
    {
        return SessionOrder::Same;
    }
    if !current.lineage.is_empty() && !offered.lineage.is_empty() {
        if current.lineage == offered.lineage {
            return if offered.generation > current.generation {
                SessionOrder::Newer
            } else {
                SessionOrder::Stale
            };
        }
        return if offered.issued > current.issued {
            SessionOrder::Newer
        } else {
            SessionOrder::Stale
        };
    }
    if offered.expires > current.expires {
        SessionOrder::Newer
    } else {
        SessionOrder::Stale
    }
}

/// Derive `clientUniqueKey = "ANDRC_" + sha256("x783-dashboard:" + (user_id or "x783-dashboard"))[:12]`.
pub fn client_unique_key(user_id: &str) -> String {
    let seed = if user_id.is_empty() {
        "x783-dashboard"
    } else {
        user_id
    };
    let mut h = Sha256::new();
    h.update(format!("x783-dashboard:{seed}").as_bytes());
    let digest = hex::encode(h.finalize());
    format!("ANDRC_{}", &digest[..12])
}

/// Build the canonical RTCX string-to-sign (`cloud/gateway.py::_sign`).
pub fn build_string_to_sign(
    accept: &str,
    content_md5: &str,
    content_type: &str,
    ca_key: &str,
    ca_nonce: &str,
    ca_timestamp: &str,
    path: &str,
) -> String {
    format!(
        "POST\n{accept}\n{content_md5}\n{content_type}\n\nx-ca-key:{ca_key}\nx-ca-nonce:{ca_nonce}\nx-ca-timestamp:{ca_timestamp}\n{path}"
    )
}

/// Compute base64-encoded HMAC-SHA256 signature for an RTCX gateway request.
pub fn sign_rtcx(app_secret: &str, string_to_sign: &str) -> String {
    let mut mac =
        HmacSha256::new_from_slice(app_secret.as_bytes()).expect("HMAC accepts any key length");
    mac.update(string_to_sign.as_bytes());
    STANDARD.encode(mac.finalize().into_bytes())
}

/// Compute base64-encoded MD5 of raw JSON request body.
pub fn content_md5_b64(raw_body: &[u8]) -> String {
    STANDARD.encode(Md5::digest(raw_body))
}

/// Parse RFC 7231 IMF-fixdate HTTP `Date` header (e.g., `Sun, 06 Nov 1994 08:49:37 GMT`) into epoch seconds.
pub fn parse_http_date(raw: &str) -> Option<f64> {
    let ts = jiff::fmt::rfc2822::parse(raw.trim()).ok()?;
    Some(ts.timestamp().as_second() as f64)
}

#[derive(Debug, Clone)]
pub struct PtDataReply {
    pub raw: Vec<u8>,
    pub frame: Option<Frame>,
    pub server_ms: i64,
    pub local_s: f64,
}

#[derive(Debug, Clone)]
pub struct QueryReply {
    pub frame: Frame,
    pub reply_time_s: f64,
}

#[derive(Debug, Clone)]
pub struct WriteAckReply {
    pub ack_status: Option<u8>,
    pub malformed: bool,
    pub raw: Option<Vec<u8>>,
}

type SessionChangedCb = Arc<dyn Fn(GatewaySessionState) -> Result<(), String> + Send + Sync>;

struct GatewayInner {
    state: GatewaySessionState,
    skew: Option<f64>,
    server_anchor: Option<(f64, Instant)>,
    refresh_failures: usize,
    retry_at: Option<Instant>,
    persistence_pending: bool,
    last_reply_time: f64,
    on_session_changed: Option<SessionChangedCb>,
}

/// Single-owner RTCX IoT Gateway client with single-flight rotation and server-clock anchoring.
pub struct GatewayClient {
    transport: Arc<dyn HttpTransport>,
    inner: Mutex<GatewayInner>,
    renew_lock: tokio::sync::Mutex<()>,
    settle_s: f64,
    /// Frames handed to the charger (count, last time). Status checks are answered by UGREEN's
    /// gateway and are not included: only these frames can wake a dark screen.
    charger_frames: Mutex<(u64, Option<f64>)>,
}

impl GatewayClient {
    pub fn from_state(
        transport: Arc<dyn HttpTransport>,
        state: GatewaySessionState,
    ) -> Result<Arc<Self>, CloudError> {
        if !valid_gateway_domain(&state.domain) {
            return Err(CloudError::Permission("invalid gateway domain".into()));
        }
        logsafe::remember(&state.token, "iot-token");
        if !state.refresh_token.is_empty() {
            logsafe::remember(&state.refresh_token, "refresh-token");
        }
        logsafe::remember(&state.app_secret, "gateway-key");
        Ok(Arc::new(Self {
            transport,
            inner: Mutex::new(GatewayInner {
                state,
                skew: None,
                server_anchor: None,
                refresh_failures: 0,
                retry_at: None,
                persistence_pending: false,
                last_reply_time: 0.0,
                on_session_changed: None,
            }),
            renew_lock: tokio::sync::Mutex::new(()),
            charger_frames: Mutex::new((0, None)),
            settle_s: 2.0,
        }))
    }

    pub fn with_settle(self: Arc<Self>, settle_s: f64) -> Arc<Self> {
        // Construct a new Arc only before sharing; helper for tests.
        match Arc::try_unwrap(self) {
            Ok(mut gw) => {
                gw.settle_s = settle_s.max(0.0);
                Arc::new(gw)
            }
            Err(arc) => arc,
        }
    }

    /// Perform full OAuth -> `/client/account/third/login` gateway sign-in via an authenticated [`AccountApi`].
    pub async fn sign_in(
        api: &AccountApi,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<Arc<Self>, CloudError> {
        let info: AppInfo = api.get_app_info().await?;
        let oauth_code = api.oauth_authorize(&info.oauth_client_id).await?;
        let user_id = api
            .session()
            .map(|s| s.user_id)
            .unwrap_or_default();
        let client_key = client_unique_key(&user_id);

        let initial_state = GatewaySessionState {
            domain: info.gateway_domain.clone(),
            app_key: info.app_key.clone(),
            app_secret: info.app_secret.clone(),
            auth_flag: info.auth_flag.clone(),
            client_key,
            token: String::new(),
            refresh_token: String::new(),
            expires: 0.0,
            expiry_source: "assumed".into(),
            lineage: String::new(),
            generation: 0,
            issued: 0.0,
            refresh_disabled: false,
            refresh_code: None,
        };
        let gw = Arc::new(Self {
            transport,
            inner: Mutex::new(GatewayInner {
                state: initial_state,
                skew: None,
                server_anchor: None,
                refresh_failures: 0,
                retry_at: None,
                persistence_pending: false,
                last_reply_time: 0.0,
                on_session_changed: None,
            }),
            renew_lock: tokio::sync::Mutex::new(()),
            charger_frames: Mutex::new((0, None)),
            settle_s: 2.0,
        });

        let params = serde_json::json!({
            "country": "CN",
            "password": oauth_code,
            "pwdType": "4",
            "accountType": "6",
            "authFlag": info.auth_flag,
            "account": "",
        });
        let (code, data) = gw
            .post_raw("/client/account/third/login", params, false)
            .await?;
        if code != GATEWAY_OK {
            return Err(CloudError::Auth(format!(
                "gateway login refused (code {code})"
            )));
        }
        gw.install_credentials(&data, false)?;
        Ok(gw)
    }

    pub fn set_on_session_changed(&self, cb: Option<SessionChangedCb>) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .on_session_changed = cb;
    }

    pub fn export_session(&self) -> GatewaySessionState {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .state
            .clone()
    }

    pub fn last_reply_time(&self) -> f64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_reply_time
    }

    pub fn has_server_anchor(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .server_anchor
            .is_some()
    }

    pub fn server_now(&self) -> f64 {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::server_now_locked(&g)
    }

    fn server_now_locked(g: &GatewayInner) -> f64 {
        if let Some((epoch, tick)) = g.server_anchor {
            epoch + tick.elapsed().as_secs_f64()
        } else {
            now_epoch_s()
        }
    }

    pub fn is_expired_by_server(&self) -> bool {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.server_anchor.is_none() || g.state.expires <= 0.0 {
            return false;
        }
        Self::server_now_locked(&g) >= g.state.expires
    }

    pub fn sign_out_local(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.on_session_changed = None;
        logsafe::forget(&g.state.token);
        logsafe::forget(&g.state.refresh_token);
        g.state.token.clear();
        g.state.refresh_token.clear();
    }

    fn update_clock_anchor(&self, date_header: Option<&str>) {
        let Some(raw) = date_header else { return };
        let Some(server_epoch) = parse_http_date(raw) else {
            return;
        };
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.skew = Some(server_epoch - now_epoch_s());
        g.server_anchor = Some((server_epoch, Instant::now()));
    }

    fn install_credentials(&self, data: &Value, rotating: bool) -> Result<(), CloudError> {
        let access = data
            .get("accessToken")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let refresh = data
            .get("refreshToken")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();

        let (exp_opt, source) = if let Some(ms) = data
            .get("accessTokenExpireTime")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
        {
            (Some(ms / 1000.0), "gateway")
        } else if let Some(jexp) = jwt_expiry(&access) {
            (Some(jexp), "token")
        } else {
            (None, "assumed")
        };

        let (snapshot, cb) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let srv_now = Self::server_now_locked(&g);
            let exp = exp_opt.unwrap_or(srv_now + 3600.0);

            if rotating {
                if access.is_empty() || refresh.is_empty() || !exp.is_finite() || exp <= 0.0 {
                    return Err(CloudError::Protocol {
                        code: 0,
                        detail: "incomplete rotated gateway credentials; keeping previous pair".into(),
                    });
                }
                if g.server_anchor.is_some() && exp <= srv_now + 60.0 {
                    return Err(CloudError::Protocol {
                        code: 0,
                        detail: "rotated gateway token already expired; keeping previous pair".into(),
                    });
                }
                g.state.generation += 1;
            } else {
                if access.is_empty() {
                    return Err(CloudError::Auth("gateway login returned empty accessToken".into()));
                }
                g.state.lineage = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
                g.state.generation = 1;
                g.state.issued = now_epoch_s();
            }

            g.state.token = access.clone();
            g.state.refresh_token = refresh.clone();
            g.state.expires = exp;
            g.state.expiry_source = source.into();
            g.state.refresh_disabled = false;
            g.state.refresh_code = None;
            g.refresh_failures = 0;
            g.retry_at = None;
            g.persistence_pending = true;

            logsafe::remember(&access, "iot-token");
            if !refresh.is_empty() {
                logsafe::remember(&refresh, "refresh-token");
            }
            (g.state.clone(), g.on_session_changed.clone())
        };

        if let Some(callback) = cb {
            if callback(snapshot).is_ok() {
                self.inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .persistence_pending = false;
            }
        } else {
            self.inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .persistence_pending = false;
        }
        Ok(())
    }

    fn flush_pending_persistence(&self) {
        let (pending, snap, cb) = {
            let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            (g.persistence_pending, g.state.clone(), g.on_session_changed.clone())
        };
        if pending
            && let Some(callback) = cb
            && callback(snap).is_ok()
        {
            self.inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .persistence_pending = false;
        }
    }

    /// Low-level signed POST to RTCX gateway.
    async fn post_raw(
        &self,
        path: &str,
        params: Value,
        include_token: bool,
    ) -> Result<(i64, Value), CloudError> {
        let (domain, app_key, app_secret, client_key, iot_token, ts_ms) = {
            let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let tok = if include_token {
                g.state.token.clone()
            } else {
                String::new()
            };
            let ts = (Self::server_now_locked(&g) * 1000.0).round() as i64;
            (
                g.state.domain.clone(),
                g.state.app_key.clone(),
                g.state.app_secret.clone(),
                g.state.client_key.clone(),
                tok,
                ts,
            )
        };

        if !valid_gateway_domain(&domain) {
            return Err(CloudError::Permission("invalid gateway domain".into()));
        }

        let envelope = serde_json::json!({
            "id": uuid::Uuid::new_v4().simple().to_string(),
            "params": params,
            "version": "1.0",
            "request": {
                "apiVer": "1.0",
                "clientUniqueKey": client_key,
                "iotToken": iot_token,
                "language": "en_US",
            }
        });
        let raw_body = serde_json::to_vec(&envelope).map_err(|_| CloudError::Protocol {
            code: 0,
            detail: "failed to encode gateway request".into(),
        })?;

        let content_type = "application/json; charset=utf-8";
        let accept = "application/json; charset=utf-8";
        let md5 = content_md5_b64(&raw_body);
        let nonce = uuid::Uuid::new_v4().to_string();
        let ts_str = ts_ms.to_string();
        let sts = build_string_to_sign(accept, &md5, content_type, &app_key, &nonce, &ts_str, path);
        let sig = sign_rtcx(&app_secret, &sts);

        let url = format!("https://{domain}{path}");
        let mut req = HttpRequest::post(url, raw_body);
        req.headers.insert("Content-Type".into(), content_type.into());
        req.headers.insert("Accept".into(), accept.into());
        req.headers.insert("Content-MD5".into(), md5);
        req.headers.insert("x-ca-key".into(), app_key);
        req.headers.insert("x-ca-timestamp".into(), ts_str);
        req.headers.insert("x-ca-nonce".into(), nonce);
        req.headers.insert("x-ca-stage".into(), "release".into());
        req.headers.insert("User-Agent".into(), USER_AGENT.into());
        req.headers.insert(
            "x-ca-signature-headers".into(),
            "x-ca-key,x-ca-nonce,x-ca-timestamp".into(),
        );
        req.headers.insert("x-ca-signature".into(), sig);

        let resp = self.transport.request(req).await?;
        self.update_clock_anchor(resp.header("date"));

        if resp.status == 429 {
            return Err(CloudError::RateLimited { code: 429 });
        }
        if resp.status != 200 {
            return Err(CloudError::Service {
                status: resp.status,
                code: 0,
                detail: "gateway HTTP error".into(),
            });
        }
        let parsed: Value = serde_json::from_slice(&resp.body).map_err(|_| CloudError::Protocol {
            code: 0,
            detail: "invalid JSON from gateway".into(),
        })?;
        let code = parsed.get("code").and_then(Value::as_i64).unwrap_or(-1);
        let data = parsed.get("data").cloned().unwrap_or(Value::Null);
        Ok((code, data))
    }

    /// Single-flight refresh-token rotation (`/client/account/token/refresh`).
    ///
    /// Returns `Ok(true)` if rotated (or already rotated by another caller),
    /// `Ok(false)` if preemptive refresh was skipped/in backoff/not needed.
    pub async fn refresh(
        &self,
        force: bool,
        rejected_token: Option<&str>,
    ) -> Result<bool, CloudError> {
        let _guard = self.renew_lock.lock().await;
        self.flush_pending_persistence();
        self.refresh_holding_lock(force, rejected_token).await
    }

    async fn refresh_holding_lock(
        &self,
        force: bool,
        rejected_token: Option<&str>,
    ) -> Result<bool, CloudError> {
        let refresh_tok = {
            let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(rej) = rejected_token
                && !rej.is_empty()
                && g.state.token != rej
                && !g.state.token.is_empty()
            {
                // Another caller already rotated the token!
                return Ok(true);
            }
            if !g.state.renewable() {
                if force {
                    return Err(CloudError::SessionExpired {
                        code: g.state.refresh_code.unwrap_or(30314),
                        detail: "gateway session is not renewable".into(),
                    });
                }
                return Ok(false);
            }
            if let Some(until) = g.retry_at
                && Instant::now() < until
            {
                if force {
                    return Err(CloudError::Protocol {
                        code: 0,
                        detail: "gateway refresh in backoff window".into(),
                    });
                }
                return Ok(false);
            }
            if !force {
                if g.server_anchor.is_none() || g.state.expires <= 0.0 {
                    return Ok(false);
                }
                let remaining = g.state.expires - Self::server_now_locked(&g);
                if remaining > RENEW_WINDOW_S {
                    return Ok(false);
                }
            }
            g.state.refresh_token.clone()
        };

        let res = self
            .post_raw(
                "/client/account/token/refresh",
                serde_json::json!({ "refreshToken": refresh_tok }),
                false,
            )
            .await;

        match res {
            Ok((code, data)) if code == GATEWAY_OK => {
                match self.install_credentials(&data, true) {
                    Ok(()) => Ok(true),
                    Err(err) => {
                        self.record_transient_refresh_backoff(false);
                        Err(err)
                    }
                }
            }
            Ok((code, _)) if REFRESH_REFUSED.contains(&code) => {
                let (snap, cb) = {
                    let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    g.state.refresh_disabled = true;
                    g.state.refresh_code = Some(code);
                    g.persistence_pending = true;
                    (g.state.clone(), g.on_session_changed.clone())
                };
                if let Some(callback) = cb
                    && callback(snap).is_ok()
                {
                    self.inner
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .persistence_pending = false;
                }
                Err(CloudError::SessionExpired {
                    code,
                    detail: format!("gateway refresh token refused (code {code})"),
                })
            }
            Ok((code, _)) => {
                self.record_transient_refresh_backoff(false);
                Err(CloudError::Protocol {
                    code,
                    detail: format!("unexpected gateway refresh code {code}"),
                })
            }
            Err(err @ CloudError::RateLimited { .. }) => {
                self.record_transient_refresh_backoff(true);
                Err(err)
            }
            Err(err) => {
                if !err.is_cancelled_or_offline() {
                    self.record_transient_refresh_backoff(false);
                }
                Err(err)
            }
        }
    }

    fn record_transient_refresh_backoff(&self, rate_limited: bool) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let delay = if rate_limited {
            RATE_LIMIT_RENEW_BACKOFF_S
        } else {
            let idx = g.refresh_failures.min(RENEW_BACKOFF_S.len() - 1);
            g.refresh_failures += 1;
            RENEW_BACKOFF_S[idx]
        };
        g.retry_at = Some(Instant::now() + Duration::from_secs_f64(delay));
    }

    /// Call an authenticated gateway endpoint with single-flight locking, preemptive renewal,
    /// reactive `TOKEN_REFUSED` (`30314`) renewal, and strict `renew=false` non-retransmission for writes.
    pub async fn call(
        &self,
        path: &str,
        params: Value,
        renew: bool,
    ) -> Result<Value, CloudError> {
        let _guard = self.renew_lock.lock().await;
        self.flush_pending_persistence();

        // Preemptive refresh (swallowed on failure so a still-valid token keeps working).
        if renew {
            let _ = self.refresh_holding_lock(false, None).await;
        }

        let used_token = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .state
            .token
            .clone();
        let (code, data) = self.post_raw(path, params.clone(), true).await?;

        if code == GATEWAY_OK {
            return Ok(data);
        }
        if code == GATEWAY_NOT_LINKED {
            return Err(CloudError::Protocol {
                code,
                detail: "charger is no longer linked to this account".into(),
            });
        }
        if TOKEN_REFUSED.contains(&code) {
            let renewable = self
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .state
                .renewable();
            if renewable {
                let renewed = self.refresh_holding_lock(true, Some(&used_token)).await?;
                if renewed {
                    if !renew {
                        // Safety invariant: NEVER replay configuration writes after token renewal!
                        return Err(CloudError::Protocol {
                            code,
                            detail: "gateway session renewed; the configuration request was not replayed".into(),
                        });
                    }
                    let (code2, data2) = self.post_raw(path, params, true).await?;
                    if code2 == GATEWAY_OK {
                        return Ok(data2);
                    }
                    if TOKEN_REFUSED.contains(&code2) {
                        return Err(CloudError::SessionExpired {
                            code: code2,
                            detail: format!("gateway token refused after renewal (code {code2})"),
                        });
                    }
                    return Err(CloudError::Protocol {
                        code: code2,
                        detail: format!("gateway error after renewal (code {code2})"),
                    });
                }
            }
            return Err(CloudError::SessionExpired {
                code,
                detail: format!("gateway token refused (code {code})"),
            });
        }

        // Security invariant: never echo arbitrary server error messages (numeric code only).
        Err(CloudError::Protocol {
            code,
            detail: format!("gateway returned code {code}"),
        })
    }

    pub async fn status(&self, iot_id: &str) -> Result<i64, CloudError> {
        let data = self
            .call(
                "/client/thing/status/get",
                serde_json::json!({ "iotId": iot_id }),
                true,
            )
            .await?;
        data.get("status")
            .and_then(Value::as_i64)
            .ok_or_else(|| CloudError::Protocol {
                code: 0,
                detail: "gateway status response missing status".into(),
            })
    }

    pub async fn pt_data(&self, iot_id: &str) -> Result<Option<PtDataReply>, CloudError> {
        let data = self
            .call(
                "/client/thing/properties/get/all",
                serde_json::json!({ "iotId": iot_id }),
                true,
            )
            .await?;
        let Some(entry) = data
            .get("propertyMap")
            .and_then(|pm| pm.get("PT_data"))
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
        else {
            return Ok(None);
        };
        let hex_val = entry.get("value").and_then(Value::as_str).unwrap_or("");
        let server_ms = entry.get("time").and_then(Value::as_i64).unwrap_or(0);
        let Ok(raw) = hex::decode(hex_val.trim()) else {
            return Ok(None);
        };
        let frame = parse_frame(&raw).ok();
        let skew = self.inner.lock().unwrap_or_else(|e| e.into_inner()).skew;
        let local_s = (server_ms as f64 / 1000.0) - skew.unwrap_or(0.0);
        Ok(Some(PtDataReply {
            raw,
            frame,
            server_ms,
            local_s,
        }))
    }

    /// Execute an allow-listed read-only `PT_data` query (`0x01` or `0x06`) with freshness verification.
    fn note_charger_frame(&self, at: f64) {
        let mut g = self.charger_frames.lock().unwrap_or_else(|e| e.into_inner());
        *g = (g.0 + 1, Some(at));
    }

    pub fn charger_frames(&self) -> (u64, Option<f64>) {
        *self.charger_frames.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub async fn query(
        &self,
        iot_id: &str,
        cmd: u8,
        tries: usize,
    ) -> Result<Option<QueryReply>, CloudError> {
        let frame_bytes = build_allowed_query(cmd)
            .map_err(|e| CloudError::Permission(e.to_string()))?;
        let sent = now_epoch_s();
        self.note_charger_frame(sent);
        let hex_upper = hex::encode_upper(&frame_bytes);
        self.call(
            "/client/thing/properties/set",
            serde_json::json!({
                "iotId": iot_id,
                "items": { "PT_data": hex_upper }
            }),
            true,
        )
        .await?;

        let margin = if self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .skew
            .is_some()
        {
            1.0
        } else {
            3.0
        };

        for _ in 0..tries.max(1) {
            if self.settle_s > 0.0 {
                tokio::time::sleep(Duration::from_secs_f64(self.settle_s)).await;
            }
            if let Some(reply) = self.pt_data(iot_id).await?
                && reply.local_s >= sent - margin
                && let Some(frame) = reply.frame
                && frame.sof == 0xAA
                && frame.cmd == cmd
            {
                let reply_time = reply.local_s.min(now_epoch_s());
                self.inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .last_reply_time = reply_time;
                return Ok(Some(QueryReply {
                    frame,
                    reply_time_s: reply_time,
                }));
            }
        }
        Ok(None)
    }

    /// Send an allow-listed `SET` command (`0x01, 0x02, 0x04, 0x05, 0x06`) with `renew = false`
    /// (never replayed) and await `11 <cmd> 0001 <status>` acknowledgement.
    pub async fn write_setting(
        &self,
        iot_id: &str,
        frame_bytes: &[u8],
        tries: usize,
    ) -> Result<WriteAckReply, CloudError> {
        let parsed = parse_frame(frame_bytes)
            .map_err(|e| CloudError::Permission(format!("invalid SET frame: {e}")))?;
        if parsed.sof != SOF_SET || !WRITABLE_CMDS.contains(&parsed.cmd) {
            return Err(CloudError::Permission(format!(
                "command 0x{:02X} is not in gateway write allow-list",
                parsed.cmd
            )));
        }

        let sent = now_epoch_s();
        self.note_charger_frame(sent);
        let hex_upper = hex::encode_upper(frame_bytes);
        self.call(
            "/client/thing/properties/set",
            serde_json::json!({
                "iotId": iot_id,
                "items": { "PT_data": hex_upper }
            }),
            false,
        )
        .await?;

        let margin = if self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .skew
            .is_some()
        {
            1.0
        } else {
            3.0
        };

        for _ in 0..tries.max(1) {
            if self.settle_s > 0.0 {
                tokio::time::sleep(Duration::from_secs_f64(self.settle_s)).await;
            }
            if let Some(reply) = self.pt_data(iot_id).await?
                && reply.local_s >= sent - margin
                && reply.raw != frame_bytes
                && let Some(ack) = reply.frame
                && ack.sof == SOF_SET
                && ack.cmd == parsed.cmd
            {
                if ack.data.len() == 1 {
                    return Ok(WriteAckReply {
                        ack_status: Some(ack.data[0]),
                        malformed: false,
                        raw: Some(reply.raw),
                    });
                }
                return Ok(WriteAckReply {
                    ack_status: None,
                    malformed: true,
                    raw: Some(reply.raw),
                });
            }
        }
        Ok(WriteAckReply {
            ack_status: None,
            malformed: false,
            raw: None,
        })
    }

    /// Push a wallpaper download instruction (`PIC_data`, `renew = false`, never replayed).
    pub async fn send_picture(
        &self,
        iot_id: &str,
        url: &str,
        size: usize,
        wid: &str,
        pic_type: u8,
    ) -> Result<(), CloudError> {
        self.call(
            "/client/thing/properties/set",
            serde_json::json!({
                "iotId": iot_id,
                "items": {
                    "PIC_data": {
                        "Type": pic_type,
                        "size": size,
                        "id": wid,
                        "version": "01",
                        "url": url,
                    }
                }
            }),
            false,
        )
        .await?;
        Ok(())
    }

    /// Feature-gated remote factory reset — hard-denied in release builds.
    pub async fn send_factory_reset<F>(
        &self,
        iot_id: &str,
        mark_sent: F,
    ) -> Result<Option<u8>, CloudError>
    where
        F: FnOnce(),
    {
        require_reset_enabled("cloud")
            .map_err(|e| CloudError::Permission(e.to_string()))?;
        let frame = build_factory_reset_frame()
            .map_err(|e| CloudError::Permission(e.to_string()))?;
        self.send_factory_reset_frame(iot_id, &frame, mark_sent).await
    }

    async fn send_factory_reset_frame<F>(
        &self,
        iot_id: &str,
        frame: &[u8],
        mark_sent: F,
    ) -> Result<Option<u8>, CloudError>
    where
        F: FnOnce(),
    {
        let hex_upper = hex::encode_upper(frame);
        let code = {
            let _guard = self.renew_lock.lock().await;
            mark_sent();
            let (code, _) = self
                .post_raw(
                    "/client/thing/properties/set",
                    serde_json::json!({
                        "iotId": iot_id,
                        "items": { "PT_data": hex_upper }
                    }),
                    true,
                )
                .await?;
            code
        };
        if code != GATEWAY_OK {
            return Err(CloudError::Protocol {
                code,
                detail: format!("factory reset write returned code {code}"),
            });
        }
        let after_ms = (self.server_now() * 1000.0).round() as i64;
        for _ in 0..3 {
            if self.settle_s > 0.0 {
                tokio::time::sleep(Duration::from_secs_f64(self.settle_s)).await;
            }
            if let Some(reply) = self.pt_data(iot_id).await?
                && reply.server_ms > after_ms
                && reply.raw != frame
                && let Some(ack) = reply.frame
                && ack.sof == SOF_SET
                && ack.cmd == 0x03
                && ack.data.len() == 1
            {
                return Ok(Some(ack.data[0]));
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::{BoxFuture, HttpRequest, HttpResponse};
    use std::sync::atomic::{AtomicBool, Ordering};

    struct ResetAckTransport;

    impl HttpTransport for ResetAckTransport {
        fn request<'a>(
            &'a self,
            req: HttpRequest,
        ) -> BoxFuture<'a, Result<HttpResponse, CloudError>> {
            Box::pin(async move {
                let body = if req.url.ends_with("/client/thing/properties/set") {
                    serde_json::json!({ "code": 200, "data": {} })
                } else {
                    let ack_hex = hex::encode_upper(
                        x783_protocol::build_frame(SOF_SET, 0x03, &[0x00]).unwrap(),
                    );
                    let now_ms = (now_epoch_s() * 1000.0).round() as i64 + 10_000;
                    serde_json::json!({
                        "code": 200,
                        "data": { "propertyMap": { "PT_data": [{ "value": ack_hex, "time": now_ms }] } }
                    })
                };
                Ok(HttpResponse {
                    status: 200,
                    headers: std::collections::BTreeMap::new(),
                    body: serde_json::to_vec(&body).unwrap(),
                })
            })
        }

        fn abort(&self) {}
        fn reset(&self) {}
        fn is_aborted(&self) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn send_factory_reset_releases_renew_lock_before_polling_pt_data() {
        let st = GatewaySessionState {
            domain: "api3.ugreeniot.com".into(),
            app_key: "ak".into(),
            app_secret: "as".into(),
            client_key: "ck".into(),
            token: "tok".into(),
            refresh_token: "ref".into(),
            expires: now_epoch_s() + 3600.0,
            generation: 1,
            ..Default::default()
        };
        let gw = GatewayClient::from_state(Arc::new(ResetAckTransport), st)
            .unwrap()
            .with_settle(0.0);
        let sent = AtomicBool::new(false);
        let frame = x783_protocol::build_frame(SOF_SET, 0x03, &[0x01]).unwrap();
        let res = tokio::time::timeout(
            Duration::from_secs(2),
            gw.send_factory_reset_frame("iot-1", &frame, || {
                sent.store(true, Ordering::SeqCst);
            }),
        )
        .await
        .expect("send_factory_reset must not deadlock on renew_lock")
        .expect("factory reset ack poll");
        assert!(sent.load(Ordering::SeqCst));
        assert_eq!(res, Some(0));
    }
}
