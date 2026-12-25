//! UGREEN Account API client (`desktop/x783_dashboard/cloud/account.py`).
//!
//! Supports the authoritative UGREEN CONNECT `app` identity (required for registration,
//! unbind, wallpapers, and gateway OAuth handoff) and `web` identity, with exact headers,
//! status-code semantics, single-use refresh tokens, and zero password persistence.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2_10::Sha256;
use url::Url;
use x783_core::journal::require_reset_enabled;
use x783_core::logsafe;

use crate::error::CloudError;
use crate::http::{HttpRequest, HttpTransport};
use crate::rsa_login::encrypt_login;

pub const CLOUD_SUFFIX: &str = ".ugreeniot.com";
pub const USER_AGENT: &str = "okhttp/4.12.0";
pub const TOKEN_MARGIN_S: f64 = 90.0;
pub const FALLBACK_TTL_S: f64 = 15.0 * 60.0;
pub const NETWORK_ATTEMPTS: usize = 3;
pub const RETRY_DELAY_S: f64 = 1.0;

pub const CODE_OK: i64 = 100000;
pub const CODE_WRONG_METHOD: i64 = 100001;
pub const CODE_NO_PERMISSION: i64 = 100003;
pub const CODE_BAD_CREDENTIALS: i64 = 200040;
pub const CODE_ALREADY_REMOVED: i64 = 200050;
pub const CODE_RATE_LIMITED: i64 = 770003;

pub const X783_PRODUCT_SERIAL: &str = "030002";

pub const REGIONS: &[(&str, &str, &str)] = &[
    ("europe", "https://api2.ugreeniot.com", "Europe"),
    ("america", "https://api3.ugreeniot.com", "Americas"),
    ("asia", "https://api1.ugreeniot.com", "Asia-Pacific"),
    ("china", "https://apicn.ugreeniot.com", "Mainland China"),
];

pub const APP_IDENTITY_HEADERS: &[(&str, &str)] = &[
    ("x-ugreen-app-system", "android"),
    ("x-ugreen-app-name", "UGREEN CONNECT"),
    ("x-ugreen-app-serialNo", "com.ugreen.iot.connect"),
    ("x-ugreen-app-versionCode", "60"),
    ("x-ugreen-app-version", "1.5.0.4(60)"),
];

pub fn region_base_url(region: &str) -> Result<&'static str, CloudError> {
    REGIONS
        .iter()
        .find(|(code, _, _)| *code == region)
        .map(|(_, url, _)| *url)
        .ok_or_else(|| CloudError::Protocol {
            code: 0,
            detail: format!("unknown cloud region: {region}"),
        })
}

pub fn region_label(region: &str) -> &'static str {
    REGIONS
        .iter()
        .find(|(code, _, _)| *code == region)
        .map_or("Americas", |(_, _, label)| *label)
}

pub fn now_epoch_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Stable non-secret account tag: `sha256("{region}:{user_id}")[:24]`.
pub fn account_tag(region: &str, user_id: &str) -> String {
    if region.is_empty() || user_id.is_empty() {
        return String::new();
    }
    let mut h = Sha256::new();
    h.update(format!("{region}:{user_id}").as_bytes());
    let digest = hex::encode(h.finalize());
    digest[..24].to_string()
}

/// Unverified JWT `exp` claim extraction (matching `cloud/account.py::jwt_expiry`).
pub fn jwt_expiry(token: &str) -> Option<f64> {
    let bare = token.strip_prefix("Bearer ").unwrap_or(token).trim();
    let mut parts = bare.split('.');
    let _header = parts.next()?;
    let payload_b64 = parts.next()?;
    let _sig = parts.next()?;
    let bytes = URL_SAFE_NO_PAD
        .decode(payload_b64.trim_end_matches('=').as_bytes())
        .ok()?;
    let val: Value = serde_json::from_slice(&bytes).ok()?;
    let exp = val.get("exp")?.as_f64()?;
    if exp.is_finite() && exp > 0.0 {
        Some(exp)
    } else {
        None
    }
}

pub fn valid_gateway_domain(domain: &str) -> bool {
    let candidate = format!("https://{}", domain.trim());
    let Ok(parsed) = Url::parse(&candidate) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let lower = host.to_ascii_lowercase();
    lower.len() > CLOUD_SUFFIX.len() && lower.ends_with(CLOUD_SUFFIX)
}

pub fn valid_presigned_upload_url(raw: &str) -> bool {
    let Ok(parsed) = Url::parse(raw) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let lower = host.to_ascii_lowercase();
    if lower.is_empty() || lower == "localhost" {
        return false;
    }
    if lower.replace('.', "").chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    true
}

pub fn valid_serial(serial: &str) -> bool {
    !serial.is_empty()
        && serial.len() <= 128
        && serial.bytes().all(|b| (33..=126).contains(&b))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountIdentity {
    App,
    Web,
}

impl AccountIdentity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::App => "app",
            Self::Web => "web",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "app" => Some(Self::App),
            "web" => Some(Self::Web),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountSession {
    pub token: String,
    pub user_id: String,
    pub country_code: String,
    pub expires_at: f64,
    pub refresh_token: String,
}

impl AccountSession {
    pub fn valid(&self, now: f64) -> bool {
        !self.token.is_empty()
            && !self.user_id.is_empty()
            && self.expires_at.is_finite()
            && self.expires_at > now + TOKEN_MARGIN_S
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppInfo {
    pub app_key: String,
    pub app_secret: String,
    pub oauth_client_id: String,
    pub gateway_domain: String,
    pub auth_flag: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadSlot {
    pub upload_url: String,
    pub file_key: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WallpaperLists {
    pub stock: Vec<Value>,
    pub custom: Vec<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnbindOutcome {
    Accepted,
    AlreadyRemoved,
}

/// Low-level UGREEN Account API client.
pub struct AccountApi {
    region: String,
    base_url: String,
    identity: AccountIdentity,
    transport: Arc<dyn HttpTransport>,
    session: Mutex<Option<AccountSession>>,
    retry_delay_s: f64,
}

impl AccountApi {
    pub fn new(
        region: impl Into<String>,
        identity: AccountIdentity,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<Self, CloudError> {
        let region = region.into();
        let base_url = region_base_url(&region)?.to_string();
        Ok(Self {
            region,
            base_url,
            identity,
            transport,
            session: Mutex::new(None),
            retry_delay_s: RETRY_DELAY_S,
        })
    }

    pub fn with_retry_delay(mut self, delay_s: f64) -> Self {
        self.retry_delay_s = delay_s.max(0.0);
        self
    }

    pub fn region(&self) -> &str {
        &self.region
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn identity(&self) -> AccountIdentity {
        self.identity
    }

    pub fn transport(&self) -> Arc<dyn HttpTransport> {
        self.transport.clone()
    }

    pub fn session(&self) -> Option<AccountSession> {
        self.session.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set_session(&self, session: Option<AccountSession>) {
        if let Some(ref s) = session {
            logsafe::remember(&s.token, "token");
            if !s.refresh_token.is_empty() {
                logsafe::remember(&s.refresh_token, "refresh-token");
            }
            logsafe::remember(&s.user_id, "user-id");
        }
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = session;
    }

    pub fn sign_out(&self) {
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn build_headers(
        &self,
        auth: bool,
        extra: Option<&[(&str, &str)]>,
    ) -> Result<BTreeMap<String, String>, CloudError> {
        let mut h = BTreeMap::new();
        h.insert("Content-Type".into(), "application/json".into());
        h.insert("Accept".into(), "application/json".into());
        h.insert("User-Agent".into(), USER_AGENT.into());
        h.insert("language".into(), "en-US".into());

        let sess = self.session();
        if self.identity == AccountIdentity::App {
            for (k, v) in APP_IDENTITY_HEADERS {
                h.insert((*k).into(), (*v).into());
            }
            if let Some(ref s) = sess
                && !s.country_code.is_empty()
            {
                h.entry("countryCode".into())
                    .or_insert_with(|| s.country_code.clone());
            }
        }
        if auth {
            let s = sess.ok_or_else(|| CloudError::SignInRequired {
                reason: "signed_out".into(),
                detail: "account session is not signed in".into(),
            })?;
            let bare = s.token.strip_prefix("Bearer ").unwrap_or(&s.token);
            h.insert("Authorization".into(), format!("Bearer {bare}"));
        }
        if let Some(ex) = extra {
            for (k, v) in ex {
                h.insert((*k).into(), (*v).into());
            }
        }
        Ok(h)
    }

    #[allow(clippy::too_many_arguments)]
    async fn call_json(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        auth: bool,
        retry: bool,
        allow_method_fallback: bool,
        extra_headers: Option<&[(&str, &str)]>,
    ) -> Result<(i64, String, Value), CloudError> {
        let mut current_method = method.to_string();
        let mut swapped_to_get = false;

        loop {
            let url = format!("{}{}", self.base_url, path);
            let headers = self.build_headers(auth, extra_headers)?;
            let body_bytes = if current_method == "GET" {
                None
            } else {
                match &body {
                    Some(v) => Some(serde_json::to_vec(v).map_err(|_| CloudError::Protocol {
                        code: 0,
                        detail: "failed to serialize request body".into(),
                    })?),
                    None => None,
                }
            };

            let attempts = if retry { NETWORK_ATTEMPTS } else { 1 };
            let mut last_err: Option<CloudError> = None;
            let mut resp_opt = None;

            for attempt in 0..attempts {
                let mut req = if current_method == "GET" {
                    HttpRequest::get(&url)
                } else {
                    HttpRequest::post(&url, body_bytes.clone().unwrap_or_default())
                };
                req.headers = headers.clone();

                match self.transport.request(req).await {
                    Ok(resp) => {
                        if resp.status == 429 {
                            return Err(CloudError::RateLimited { code: 429 });
                        }
                        if resp.status >= 500 {
                            last_err = Some(CloudError::Service {
                                status: resp.status,
                                code: 0,
                                detail: "account service unavailable".into(),
                            });
                            if attempt + 1 < attempts {
                                tokio::time::sleep(Duration::from_secs_f64(
                                    self.retry_delay_s * (attempt + 1) as f64,
                                ))
                                .await;
                                continue;
                            }
                            return Err(last_err.unwrap());
                        }
                        if resp.status != 200 {
                            return Err(CloudError::Service {
                                status: resp.status,
                                code: 0,
                                detail: "unexpected HTTP status".into(),
                            });
                        }
                        resp_opt = Some(resp);
                        break;
                    }
                    Err(err @ CloudError::Network { .. }) => {
                        last_err = Some(err);
                        if attempt + 1 < attempts {
                            tokio::time::sleep(Duration::from_secs_f64(
                                self.retry_delay_s * (attempt + 1) as f64,
                            ))
                            .await;
                            continue;
                        }
                        return Err(last_err.unwrap());
                    }
                    Err(err) => return Err(err),
                }
            }

            let resp = resp_opt.ok_or_else(|| {
                last_err.unwrap_or(CloudError::Network {
                    kind: "NoResponse".into(),
                })
            })?;
            let parsed: Value = serde_json::from_slice(&resp.body).map_err(|_| CloudError::Protocol {
                code: 0,
                detail: "invalid JSON response from account API".into(),
            })?;
            let code = parsed.get("code").and_then(Value::as_i64).unwrap_or(-1);
            let msg = parsed
                .get("msg")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let data = parsed.get("data").cloned().unwrap_or(Value::Null);

            if code == CODE_WRONG_METHOD
                && allow_method_fallback
                && !swapped_to_get
                && current_method != "GET"
                && msg.contains("[GET]")
            {
                current_method = "GET".into();
                swapped_to_get = true;
                continue;
            }
            if code == CODE_RATE_LIMITED {
                return Err(CloudError::RateLimited { code });
            }
            if code == CODE_NO_PERMISSION && auth {
                self.sign_out();
                return Err(CloudError::SessionExpired {
                    code,
                    detail: "account session refused".into(),
                });
            }
            return Ok((code, msg, data));
        }
    }

    /// Sign in with email + password (RSA-encrypted with server public key). Password is never retained.
    pub async fn sign_in(&self, email: &str, password: &str) -> Result<AccountSession, CloudError> {
        logsafe::remember(email, "email");
        logsafe::remember(password, "password");

        let res = async {
            let (code, _, sid_data) = self
                .call_json(
                    "POST",
                    "/app/v1/user/security/getSidInfo",
                    Some(serde_json::json!({})),
                    false,
                    true,
                    true,
                    None,
                )
                .await?;
            if code != CODE_OK {
                return Err(CloudError::Service {
                    status: 200,
                    code,
                    detail: "getSidInfo failed".into(),
                });
            }
            let sid = sid_data
                .get("sid")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let pub_key = sid_data
                .get("publicKey")
                .and_then(Value::as_str)
                .unwrap_or("");
            if sid.is_empty() || pub_key.is_empty() {
                return Err(CloudError::Auth("server returned incomplete login challenge".into()));
            }

            let cipher_b64 = encrypt_login(pub_key, email, password)?;
            let (lcode, _, ldata) = self
                .call_json(
                    "POST",
                    "/app/v1/user/login/emailPasswordLogin",
                    Some(serde_json::json!({ "data": cipher_b64, "sid": sid })),
                    false,
                    false,
                    false,
                    None,
                )
                .await?;
            if lcode == CODE_BAD_CREDENTIALS {
                return Err(CloudError::Auth("invalid email or password".into()));
            }
            if lcode != CODE_OK {
                return Err(CloudError::Auth(format!("sign-in refused (code {lcode})")));
            }

            let raw_token = find_str(&ldata, &["accessToken", "access_token", "token"])
                .unwrap_or_default();
            if !raw_token.is_empty() {
                logsafe::remember(&raw_token, "token");
            }
            let token = raw_token
                .strip_prefix("Bearer ")
                .unwrap_or(&raw_token)
                .trim()
                .to_string();
            let user_id = find_str(&ldata, &["userId", "user_id", "uid"]).unwrap_or_default();
            let raw_rt =
                find_str(&ldata, &["refreshToken", "refresh_token"]).unwrap_or_default();
            let refresh_token = raw_rt
                .strip_prefix("Bearer ")
                .unwrap_or(&raw_rt)
                .trim()
                .to_string();
            let country_code = find_str(&ldata, &["countryCode"])
                .map(|c| c.trim().to_ascii_uppercase())
                .filter(|c| c.len() == 2 && c.bytes().all(|b| b.is_ascii_uppercase()))
                .unwrap_or_default();

            if token.is_empty() || user_id.is_empty() {
                return Err(CloudError::Auth("sign-in response missing session credentials".into()));
            }
            let now = now_epoch_s();
            let expires_at = jwt_expiry(&token).unwrap_or(now + FALLBACK_TTL_S);
            let sess = AccountSession {
                token,
                user_id,
                country_code,
                expires_at,
                refresh_token,
            };
            self.set_session(Some(sess.clone()));
            Ok(sess)
        }
        .await;

        logsafe::forget(password);
        res
    }

    /// Consume single-use account refresh token (`app` identity only).
    pub async fn refresh_account_token(&self) -> Result<AccountSession, CloudError> {
        if self.identity != AccountIdentity::App {
            return Err(CloudError::SignInRequired {
                reason: "identity".into(),
                detail: "refresh token requires app identity".into(),
            });
        }
        let (refresh_tok, user_id, country_code) = {
            let mut g = self.session.lock().unwrap_or_else(|e| e.into_inner());
            let Some(ref mut s) = *g else {
                return Err(CloudError::SignInRequired {
                    reason: "signed_out".into(),
                    detail: "no session to refresh".into(),
                });
            };
            if s.refresh_token.is_empty() {
                return Err(CloudError::SignInRequired {
                    reason: "no_refresh_token".into(),
                    detail: "no account refresh token available".into(),
                });
            }
            // Refresh token is consumed once before sending the request.
            let rt = std::mem::take(&mut s.refresh_token);
            (rt, s.user_id.clone(), s.country_code.clone())
        };

        let encoded = url::form_urlencoded::byte_serialize(refresh_tok.as_bytes()).collect::<String>();
        let path = format!("/app/v1/user/security/refreshToken?refreshToken={encoded}");
        let (code, _, data) = self
            .call_json("GET", &path, None, false, false, false, None)
            .await?;

        if code != CODE_OK {
            return Err(CloudError::SessionExpired {
                code,
                detail: "account refresh token refused".into(),
            });
        }
        let raw_tok = data
            .get("token")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !raw_tok.is_empty() {
            logsafe::remember(raw_tok, "token");
        }
        let new_tok = raw_tok
            .strip_prefix("Bearer ")
            .unwrap_or(raw_tok)
            .trim()
            .to_string();
        let raw_rt = data
            .get("refreshToken")
            .and_then(Value::as_str)
            .unwrap_or("");
        let new_rt = raw_rt
            .strip_prefix("Bearer ")
            .unwrap_or(raw_rt)
            .trim()
            .to_string();
        let now = now_epoch_s();
        let Some(exp) = jwt_expiry(&new_tok) else {
            return Err(CloudError::SessionExpired {
                code: 0,
                detail: "refreshed account token missing expiry".into(),
            });
        };
        if new_tok.is_empty() || new_rt.is_empty() || exp <= now + TOKEN_MARGIN_S {
            return Err(CloudError::SessionExpired {
                code: 0,
                detail: "refreshed account token invalid or already expired".into(),
            });
        }
        let sess = AccountSession {
            token: new_tok,
            user_id,
            country_code,
            expires_at: exp,
            refresh_token: new_rt,
        };
        self.set_session(Some(sess.clone()));
        Ok(sess)
    }

    pub async fn devices(&self) -> Result<Vec<Value>, CloudError> {
        let (code, _, data) = self
            .call_json("GET", "/app/v1/variety/deviceList", None, true, true, true, None)
            .await?;
        if code != CODE_OK {
            return Err(CloudError::Protocol {
                code,
                detail: "deviceList request failed".into(),
            });
        }
        if let Value::Array(arr) = data {
            return Ok(arr);
        }
        if let Value::Object(map) = data {
            for key in ["list", "records", "devices", "data"] {
                if let Some(Value::Array(arr)) = map.get(key) {
                    return Ok(arr.clone());
                }
            }
        }
        Ok(Vec::new())
    }

    /// Strict inventory read matching `cloud/devices.py::read_inventory()` (`list` and `<= 10_000`).
    pub async fn read_inventory_strict(&self) -> Result<Vec<Value>, CloudError> {
        let (code, _, data) = self
            .call_json("GET", "/app/v1/variety/deviceList", None, true, true, true, None)
            .await?;
        if code != CODE_OK {
            return Err(CloudError::Protocol {
                code,
                detail: "deviceList rejected".into(),
            });
        }
        match data {
            Value::Array(arr) if arr.len() <= 10_000 => Ok(arr),
            _ => Err(CloudError::Protocol {
                code: 0,
                detail: "invalid inventory format".into(),
            }),
        }
    }

    pub async fn wallpapers(
        &self,
        product_serial: &str,
        device_unique_code: &str,
    ) -> Result<WallpaperLists, CloudError> {
        let qs = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("productSerialNo", product_serial)
            .append_pair("deviceUniqueCode", device_unique_code)
            .finish();
        let path = format!("/app/v1/charger/file/getWallPapers?{qs}");
        let (code, _, data) = self
            .call_json("GET", &path, None, true, true, true, None)
            .await?;
        if code != CODE_OK {
            return Err(CloudError::Protocol {
                code,
                detail: "getWallPapers failed".into(),
            });
        }
        let stock = data
            .get("resourceWallpaperList")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let custom = data
            .get("customerWallpaperList")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(WallpaperLists { stock, custom })
    }

    pub async fn get_app_info(&self) -> Result<AppInfo, CloudError> {
        let (code, _, data) = self
            .call_json(
                "GET",
                "/app/v1/variety/getAppInfo?platform=rtcx",
                None,
                true,
                true,
                true,
                Some(&[("x-ugreen-app-system", "android")]),
            )
            .await?;
        if code != CODE_OK {
            return Err(CloudError::Protocol {
                code,
                detail: "getAppInfo failed".into(),
            });
        }
        let app_key = data.get("appKey").and_then(Value::as_str).unwrap_or("").to_string();
        let app_secret = data.get("appSecret").and_then(Value::as_str).unwrap_or("").to_string();
        let oauth_client_id = data
            .get("oauthClientId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let gateway_domain = data
            .get("appGatewayDomain")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let auth_flag = data
            .get("authFlag")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("3C")
            .to_string();
        if app_key.is_empty()
            || app_secret.is_empty()
            || oauth_client_id.is_empty()
            || !valid_gateway_domain(&gateway_domain)
        {
            return Err(CloudError::Protocol {
                code: 0,
                detail: "invalid gateway app info".into(),
            });
        }
        logsafe::remember(&app_secret, "gateway-key");
        Ok(AppInfo {
            app_key,
            app_secret,
            oauth_client_id,
            gateway_domain,
            auth_flag,
        })
    }

    pub async fn oauth_authorize(&self, client_id: &str) -> Result<String, CloudError> {
        let state = uuid::Uuid::new_v4().to_string();
        let (code, _, data) = self
            .call_json(
                "POST",
                "/app/v1/oauth/authorize",
                Some(serde_json::json!({
                    "client_id": client_id,
                    "response_type": "code",
                    "state": state,
                })),
                true,
                false,
                false,
                Some(&[
                    ("serverNodeCode", self.region.as_str()),
                    ("x-ugreen-app-system", "android"),
                ]),
            )
            .await?;
        if code != CODE_OK {
            return Err(CloudError::Protocol {
                code,
                detail: "oauth authorize failed".into(),
            });
        }
        let oauth_code = data
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if oauth_code.is_empty() {
            return Err(CloudError::Protocol {
                code: 0,
                detail: "oauth authorize returned empty code".into(),
            });
        }
        logsafe::remember(&oauth_code, "oauth-code");
        Ok(oauth_code)
    }

    pub async fn upload_slot(
        &self,
        file_name: &str,
        jpeg_bytes: &[u8],
    ) -> Result<UploadSlot, CloudError> {
        let md5_hex = hex::encode(Md5::digest(jpeg_bytes));
        let (code, _, data) = self
            .call_json(
                "POST",
                "/app/v1/system/file/upload-pre-info",
                Some(serde_json::json!({
                    "bizType": 100,
                    "fileMd5": md5_hex,
                    "fileName": file_name,
                    "fileSize": jpeg_bytes.len(),
                })),
                true,
                false,
                false,
                None,
            )
            .await?;
        if code != CODE_OK {
            return Err(CloudError::Protocol {
                code,
                detail: "upload-pre-info failed".into(),
            });
        }
        let upload_url = data
            .get("uploadUrl")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let file_key = data
            .get("fileKey")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if file_key.is_empty() || !valid_presigned_upload_url(&upload_url) {
            return Err(CloudError::Permission("rejected presigned upload URL".into()));
        }
        logsafe::remember(&upload_url, "signed-url");
        Ok(UploadSlot {
            upload_url,
            file_key,
        })
    }

    pub async fn put_file(&self, upload_url: &str, jpeg_bytes: &[u8]) -> Result<(), CloudError> {
        if !valid_presigned_upload_url(upload_url) {
            return Err(CloudError::Permission("rejected presigned upload URL".into()));
        }
        let md5_b64 = STANDARD.encode(Md5::digest(jpeg_bytes));
        let mut req = HttpRequest::put(upload_url, jpeg_bytes.to_vec());
        req.headers.insert("Content-MD5".into(), md5_b64);
        req.headers.insert("Content-Type".into(), "image/jpeg".into());
        let resp = self.transport.request(req).await?;
        if !matches!(resp.status, 200 | 201 | 204) {
            return Err(CloudError::Service {
                status: resp.status,
                code: 0,
                detail: "presigned file upload failed".into(),
            });
        }
        Ok(())
    }

    pub async fn register_wallpaper(
        &self,
        file_key: &str,
        file_name: &str,
        device_unique_code: &str,
        jpeg_bytes: &[u8],
    ) -> Result<Value, CloudError> {
        let md5_b64 = STANDARD.encode(Md5::digest(jpeg_bytes));
        let (code, _, data) = self
            .call_json(
                "POST",
                "/app/v1/charger/file/wallPaper/save",
                Some(serde_json::json!({
                    "contentMD5": md5_b64,
                    "objectKey": file_key,
                    "fileName": file_name,
                    "deviceUniqueCode": device_unique_code,
                    "fileSize": jpeg_bytes.len(),
                    "productSerialNo": X783_PRODUCT_SERIAL,
                })),
                true,
                false,
                false,
                None,
            )
            .await?;
        if code != CODE_OK {
            return Err(CloudError::Protocol {
                code,
                detail: "wallPaper/save failed".into(),
            });
        }
        Ok(data)
    }

    /// Unbind charger from UGREEN account (`app` identity required, never retried, no GET fallback).
    pub async fn unbind(&self, serial: &str) -> Result<UnbindOutcome, CloudError> {
        if self.identity != AccountIdentity::App {
            return Err(CloudError::Permission("unbind requires app identity".into()));
        }
        if !valid_serial(serial) {
            return Err(CloudError::Identity("invalid device serial for unbind".into()));
        }
        let (code, _, data) = self
            .call_json(
                "POST",
                "/app/v1/variety/unbind",
                Some(serde_json::json!({
                    "deviceUniqueCode": serial,
                    "productSerialNo": X783_PRODUCT_SERIAL,
                    "deviceType": "smart_charger",
                })),
                true,
                false,
                false,
                None,
            )
            .await?;
        if code == CODE_ALREADY_REMOVED {
            return Ok(UnbindOutcome::AlreadyRemoved);
        }
        if code == CODE_OK && data == Value::Bool(true) {
            return Ok(UnbindOutcome::Accepted);
        }
        Err(CloudError::Protocol {
            code,
            detail: "unbind request rejected".into(),
        })
    }

    /// Feature-gated remote device reset follow-up — hard-denied in release builds.
    pub async fn reset_device(&self, serial: &str) -> Result<(), CloudError> {
        require_reset_enabled("followup")
            .map_err(|e| CloudError::Permission(e.to_string()))?;
        if self.identity != AccountIdentity::App {
            return Err(CloudError::Permission("reset requires app identity".into()));
        }
        if !valid_serial(serial) {
            return Err(CloudError::Identity("invalid device serial".into()));
        }
        let (code, _, data) = self
            .call_json(
                "POST",
                "/app/v1/variety/device/reset",
                Some(serde_json::json!({
                    "productSerialNo": X783_PRODUCT_SERIAL,
                    "deviceUniqueCode": serial,
                    "deviceType": "smart_charger",
                    "subDeviceType": "desktop_charger",
                })),
                true,
                false,
                false,
                None,
            )
            .await?;
        if code == CODE_OK && data == Value::Bool(true) {
            Ok(())
        } else {
            Err(CloudError::Protocol {
                code,
                detail: "reset followup rejected".into(),
            })
        }
    }
}

fn find_str(val: &Value, keys: &[&str]) -> Option<String> {
    match val {
        Value::Object(map) => {
            for k in keys {
                if let Some(s) = map.get(*k).and_then(Value::as_str)
                    && !s.is_empty()
                {
                    return Some(s.to_string());
                }
            }
            for v in map.values() {
                if let Some(found) = find_str(v, keys) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(arr) => {
            for v in arr {
                if let Some(found) = find_str(v, keys) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

pub fn session_to_record(
    identity: AccountIdentity,
    region: &str,
    email: &str,
    session: Option<&AccountSession>,
    ended: &str,
    serial: i64,
) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("version".into(), Value::Number(1.into()));
    map.insert("identity".into(), Value::String(identity.as_str().into()));
    map.insert("region".into(), Value::String(region.into()));
    map.insert(
        "user_id".into(),
        Value::String(session.map_or_else(String::new, |s| s.user_id.clone())),
    );
    map.insert(
        "country".into(),
        Value::String(session.map_or_else(String::new, |s| s.country_code.clone())),
    );
    map.insert("email".into(), Value::String(email.into()));
    map.insert(
        "token".into(),
        Value::String(session.map_or_else(String::new, |s| s.token.clone())),
    );
    map.insert(
        "refresh_token".into(),
        Value::String(session.map_or_else(String::new, |s| s.refresh_token.clone())),
    );
    map.insert(
        "expires_at".into(),
        serde_json::json!(session.map_or(0.0, |s| s.expires_at)),
    );
    map.insert("ended".into(), Value::String(ended.into()));
    map.insert("serial".into(), Value::Number(serial.into()));
    map
}
