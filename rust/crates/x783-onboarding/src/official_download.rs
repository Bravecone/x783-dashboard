//! Official UGREEN setup-material acquisition, local package import, and DPAPI factor store management.
//!
//! Preserves 1.5.4 release-compatibility & A08/A09 security policies:
//! - Readable cached `factor.dpapi` is reused without any network request.
//! - Unreadable `factor.dpapi` fails with `stored_factor_unreadable`; explicit user recovery
//!   (`set_aside_unreadable`) renames it aside (never deletes).
//! - Fresh public metadata from `api3.ugreeniot.com` (`versionCode >= 60`, bounded size, MD5).
//! - Download strictly from reviewed UGREEN overseas download hosts (`dl-us.ugreeniot.com`,
//!   `static-aiot-us.ugreeniot.com`; HTTPS port 443, max 3 same-host redirects, exact
//!   Content-Length & byte count, streaming MD5+SHA-256, cancellable, 15 min deadline).
//! - APK Signature Scheme v2 with pinned `SIGNER_DIRECT`, reviewed ARM64 library registry check,
//!   KAT crypto self-test, create-only A09 DPAPI store (`FactorStore`), and non-secret `factor.json`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jiff::Timestamp;
use jiff::tz::TimeZone;
use md5::{Digest as Md5Digest, Md5};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio_util::sync::CancellationToken;
use url::Url;
use x783_core::dpapi::FactorStore;
use x783_core::netpolicy;

use crate::compatibility::{self, crypto_self_test, ct_eq_hex};
use crate::error::OnboardingError;
use crate::package_review::{
    MAX_APK, PackageReview, ReviewPolicy, review_package_bytes_with_policy,
    review_package_file_with_policy,
};

pub const METADATA_URL: &str =
    "https://api3.ugreeniot.com/app/v1/software/version/latest_issued?serialNo=com.ugreen.iot.connect";
pub const METADATA_HOSTS: &[&str] = &["api3.ugreeniot.com"];
pub const DOWNLOAD_HOSTS: &[&str] = &["dl-us.ugreeniot.com", "static-aiot-us.ugreeniot.com"];
pub const OVERSEAS_PACKAGE: &str = "com.ugreen.aiot.connect";
pub const MIN_VERSION_CODE: i64 = 60;
pub const MIN_PACKAGE: u64 = 64 * 1024;
pub const MAX_REDIRECTS: usize = 3;
pub const MAX_METADATA: usize = 64 * 1024;
pub const READ_TIMEOUT_S: u64 = 30;
pub const DEADLINE_S: u64 = 15 * 60;
pub const USER_AGENT: &str = "UGREEN-X783-Dashboard (setup material)";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedRelease {
    pub version_code: i64,
    pub version_name: String,
    pub file_size: u64,
    pub md5: String,
    pub url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FactorStoreState {
    Missing,
    Ready,
    Unreadable,
}

impl FactorStoreState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Ready => "ready",
            Self::Unreadable => "unreadable",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FactorStatus {
    pub ready: bool,
    pub unreadable: bool,
    pub provenance: Map<String, Value>,
}

/// Abstract HTTP getter for official metadata & APK download (mockable in offline tests).
pub trait DownloadOpener: Send + Sync {
    fn get_once(
        &self,
        url: &str,
        timeout: Duration,
    ) -> crate::transport::BoxFuture<'_, Result<DownloadHttpResponse, OnboardingError>>;
}

pub struct DownloadHttpResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: DownloadBody,
}

pub enum DownloadBody {
    Bytes(Vec<u8>),
    Reqwest(reqwest::Response),
}

impl DownloadHttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        let lower = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(&lower))
            .map(|(_, v)| v.as_str())
    }
}

/// Production reqwest opener with lazy TLS client init and zero automatic redirects.
#[derive(Default)]
pub struct ReqwestDownloadOpener {
    client: OnceLock<reqwest::Client>,
}

impl ReqwestDownloadOpener {
    pub fn new() -> Self {
        Self::default()
    }

    fn client(&self) -> Result<&reqwest::Client, OnboardingError> {
        if let Some(c) = self.client.get() {
            return Ok(c);
        }
        let built = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(USER_AGENT)
            .build()
            .map_err(|_| OnboardingError::download("download_failed", ""))?;
        Ok(self.client.get_or_init(|| built))
    }
}

impl DownloadOpener for ReqwestDownloadOpener {
    fn get_once(
        &self,
        url: &str,
        timeout: Duration,
    ) -> crate::transport::BoxFuture<'_, Result<DownloadHttpResponse, OnboardingError>> {
        let url_owned = url.to_string();
        Box::pin(async move {
            let client = self.client()?;
            let resp = client
                .get(&url_owned)
                .header("Accept-Encoding", "identity")
                .timeout(timeout)
                .send()
                .await
                .map_err(|_| OnboardingError::download("download_failed", ""))?;
            let status = resp.status().as_u16();
            let mut headers = BTreeMap::new();
            for (k, v) in resp.headers() {
                if let Ok(s) = v.to_str() {
                    headers.insert(k.as_str().to_ascii_lowercase(), s.to_string());
                }
            }
            Ok(DownloadHttpResponse {
                status,
                headers,
                body: DownloadBody::Reqwest(resp),
            })
        })
    }
}

/// Validate HTTPS URL scheme, host allowlist, port 443, no userinfo, and `/` path.
pub fn checked_url(raw: &str, allowed_hosts: &[&str]) -> Result<String, OnboardingError> {
    let parsed = Url::parse(raw)
        .map_err(|_| OnboardingError::download("download_redirect_refused", ""))?;
    let host_ok = parsed
        .host_str()
        .is_some_and(|h| allowed_hosts.iter().any(|&a| a.eq_ignore_ascii_case(h)));
    let port_ok = matches!(parsed.port(), None | Some(443));
    let ok = parsed.scheme() == "https"
        && host_ok
        && port_ok
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.path().starts_with('/');
    if !ok {
        return Err(OnboardingError::download("download_redirect_refused", ""));
    }
    Ok(raw.to_string())
}

async fn open_with_redirects(
    initial_url: &str,
    allowed_hosts: &[&str],
    opener: &dyn DownloadOpener,
    timeout: Duration,
    check_netpolicy: bool,
) -> Result<DownloadHttpResponse, OnboardingError> {
    let mut url = initial_url.to_string();
    for _hop in 0..=MAX_REDIRECTS {
        checked_url(&url, allowed_hosts)?;
        if check_netpolicy && netpolicy::check("the UGREEN download service").is_err() {
            return Err(OnboardingError::download("cloud_disabled", ""));
        }
        let resp = opener.get_once(&url, timeout).await?;
        if matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
            let location = resp.header("location").unwrap_or("").to_string();
            url = location;
            continue;
        }
        return Ok(resp);
    }
    Err(OnboardingError::download("download_redirect_refused", ""))
}

pub async fn fetch_release(
    opener: &dyn DownloadOpener,
    timeout: Duration,
    check_netpolicy: bool,
) -> Result<PublishedRelease, OnboardingError> {
    let resp = open_with_redirects(METADATA_URL, METADATA_HOSTS, opener, timeout, check_netpolicy)
        .await?;
    if resp.status != 200 {
        return Err(OnboardingError::download("download_failed", ""));
    }
    let body = match resp.body {
        DownloadBody::Bytes(b) => {
            if b.len() > MAX_METADATA {
                return Err(OnboardingError::download("download_failed", ""));
            }
            b
        }
        DownloadBody::Reqwest(mut r) => {
            let mut buf = Vec::new();
            while let Some(chunk) = r
                .chunk()
                .await
                .map_err(|_| OnboardingError::download("download_failed", ""))?
            {
                if buf.len() + chunk.len() > MAX_METADATA {
                    return Err(OnboardingError::download("download_failed", ""));
                }
                buf.extend_from_slice(&chunk);
            }
            buf
        }
    };
    let doc: Value = serde_json::from_slice(&body)
        .map_err(|_| OnboardingError::download("download_failed", ""))?;
    if doc.get("success").and_then(Value::as_bool) == Some(false) {
        return Err(OnboardingError::download("download_failed", ""));
    }
    let data = doc
        .get("data")
        .and_then(Value::as_object)
        .ok_or_else(|| OnboardingError::download("download_failed", ""))?;

    let version_code = data
        .get("versionCode")
        .and_then(Value::as_i64)
        .ok_or_else(|| OnboardingError::download("download_failed", ""))?;
    let version_name = data
        .get("versionName")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let file_size = data
        .get("fileSize")
        .and_then(Value::as_u64)
        .ok_or_else(|| OnboardingError::download("download_failed", ""))?;
    let md5 = data
        .get("fileMd5")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let url = data
        .get("fileUrl")
        .and_then(Value::as_str)
        .ok_or_else(|| OnboardingError::download("download_failed", ""))?
        .to_string();

    if md5.len() != 32 || !md5.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(OnboardingError::download("download_failed", ""));
    }
    let clean_name = version_name.trim_start_matches(['V', 'v']);
    if version_code < MIN_VERSION_CODE || !(MIN_PACKAGE..=MAX_APK as u64).contains(&file_size) {
        return Err(OnboardingError::download(
            "official_release_not_reviewed",
            clean_name,
        ));
    }
    Ok(PublishedRelease {
        version_code,
        version_name,
        file_size,
        md5,
        url,
    })
}

pub async fn download_release(
    release: &PublishedRelease,
    opener: &dyn DownloadOpener,
    cancel: Option<&CancellationToken>,
    mut progress: Option<&mut (dyn FnMut(u64, u64) + Send)>,
    deadline: Duration,
    check_netpolicy: bool,
) -> Result<(Vec<u8>, String), OnboardingError> {
    let expected = release.file_size as usize;
    let started = Instant::now();
    let resp = open_with_redirects(
        &release.url,
        DOWNLOAD_HOSTS,
        opener,
        Duration::from_secs(READ_TIMEOUT_S),
        check_netpolicy,
    )
    .await?;
    if matches!(resp.status, 401 | 403 | 404 | 410) {
        return Err(OnboardingError::download("download_link_expired", ""));
    }
    if resp.status != 200 {
        return Err(OnboardingError::download("download_failed", ""));
    }
    if let Some(cl) = resp.header("content-length") {
        let parsed = cl
            .parse::<u64>()
            .map_err(|_| OnboardingError::download("official_package_changed", ""))?;
        if parsed != release.file_size {
            return Err(OnboardingError::download("official_package_changed", ""));
        }
    }

    let mut data = Vec::with_capacity(expected.min(4 * 1024 * 1024));
    let mut sha = Sha256::new();
    let mut md5 = Md5::new();

    match resp.body {
        DownloadBody::Bytes(bytes) => {
            for chunk in bytes.chunks(256 * 1024) {
                if cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(OnboardingError::download_cancelled());
                }
                if started.elapsed() > deadline {
                    return Err(OnboardingError::download("download_failed", ""));
                }
                if data.len() + chunk.len() > expected {
                    return Err(OnboardingError::download("official_package_changed", ""));
                }
                data.extend_from_slice(chunk);
                sha.update(chunk);
                md5.update(chunk);
                if let Some(cb) = progress.as_mut() {
                    cb(data.len() as u64, release.file_size);
                }
            }
        }
        DownloadBody::Reqwest(mut r) => loop {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(OnboardingError::download_cancelled());
            }
            if started.elapsed() > deadline {
                return Err(OnboardingError::download("download_failed", ""));
            }
            let next = if let Some(tok) = cancel {
                tokio::select! {
                    biased;
                    _ = tok.cancelled() => return Err(OnboardingError::download_cancelled()),
                    res = r.chunk() => res.map_err(|_| OnboardingError::download("download_failed", ""))?,
                }
            } else {
                r.chunk()
                    .await
                    .map_err(|_| OnboardingError::download("download_failed", ""))?
            };
            let Some(chunk) = next else {
                break;
            };
            if data.len() + chunk.len() > expected {
                return Err(OnboardingError::download("official_package_changed", ""));
            }
            data.extend_from_slice(&chunk);
            sha.update(&chunk);
            md5.update(&chunk);
            if let Some(cb) = progress.as_mut() {
                cb(data.len() as u64, release.file_size);
            }
        },
    }

    if data.len() != expected {
        return Err(OnboardingError::download("download_failed", ""));
    }
    let got_md5 = hex::encode(md5.finalize());
    if !ct_eq_hex(&got_md5, &release.md5) {
        return Err(OnboardingError::download("official_package_changed", ""));
    }
    Ok((data, hex::encode(sha.finalize())))
}

// ----------------------------------------------------------------------------- DPAPI factor store & provenance
pub fn provenance_path(store_path: &Path) -> PathBuf {
    store_path.with_extension("json")
}

pub fn check_store(store_path: &Path) -> FactorStoreState {
    if !store_path.exists() {
        return FactorStoreState::Missing;
    }
    match FactorStore::new(store_path).load() {
        Ok(_) => FactorStoreState::Ready,
        Err(_) => FactorStoreState::Unreadable,
    }
}

pub fn factor_status(store_path: &Path) -> FactorStatus {
    let state = check_store(store_path);
    if state != FactorStoreState::Ready {
        return FactorStatus {
            ready: false,
            unreadable: state == FactorStoreState::Unreadable,
            provenance: Map::new(),
        };
    }
    let prov = fs::read_to_string(provenance_path(store_path))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_else(|| {
            let mut m = Map::new();
            m.insert("source".into(), Value::from("import"));
            m
        });
    FactorStatus {
        ready: true,
        unreadable: false,
        provenance: prov,
    }
}

fn local_timestamp_string(epoch_s: f64, format: &str) -> String {
    let secs = epoch_s.trunc() as i64;
    let ts = Timestamp::from_second(secs).unwrap_or(Timestamp::UNIX_EPOCH);
    let dt = TimeZone::system().to_datetime(ts);
    dt.strftime(format).to_string()
}

fn now_epoch_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Explicit user recovery: rename an unreadable `factor.dpapi` (and its `factor.json`) aside so
/// a fresh acquisition can create a new one. Never deletes; never touches a readable store.
pub fn set_aside_unreadable(store_path: &Path, now: Option<f64>) -> Result<String, OnboardingError> {
    if check_store(store_path) != FactorStoreState::Unreadable {
        return Err(OnboardingError::crypto("stored_factor_not_unreadable"));
    }
    let stamp = local_timestamp_string(now.unwrap_or_else(now_epoch_s), "%Y%m%d-%H%M%S");
    let fname = store_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "factor.dpapi".to_string());
    let target = store_path.with_file_name(format!("{fname}.unreadable-{stamp}"));
    fs::rename(store_path, &target)
        .map_err(|_| OnboardingError::crypto("material_store_failed"))?;
    let prov = provenance_path(store_path);
    if prov.exists() {
        let p_name = prov
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "factor.json".to_string());
        let _ = fs::rename(&prov, prov.with_file_name(format!("{p_name}.unreadable-{stamp}")));
    }
    Ok(target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default())
}

pub fn save_factor(
    review: &mut PackageReview,
    store_path: &Path,
    source: &str,
    extra: Option<Map<String, Value>>,
    now: Option<f64>,
) -> Result<Map<String, Value>, OnboardingError> {
    let expected = review
        .factor
        .take()
        .ok_or_else(|| OnboardingError::crypto("invalid_factor_length"))?;
    let store = FactorStore::new(store_path);
    let created = !store_path.exists();
    if created {
        store
            .store(&*expected)
            .map_err(|_| OnboardingError::crypto("material_store_failed"))?;
    }
    let actual = store
        .load()
        .map_err(|_| OnboardingError::crypto("material_load_failed"))?;
    if actual.len() != expected.len() || !bool::from(actual.as_slice().ct_eq(&expected[..])) {
        return Err(OnboardingError::crypto(
            "stored_factor_does_not_match_reviewed_artifact",
        ));
    }

    let mut record = serde_json::to_value(review.provenance())
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    if let Some(ex) = extra {
        for (k, v) in ex {
            record.insert(k, v);
        }
    }
    record.insert("source".into(), Value::from(source));
    record.insert(
        "stored".into(),
        Value::from(local_timestamp_string(
            now.unwrap_or_else(now_epoch_s),
            "%Y-%m-%d %H:%M:%S",
        )),
    );
    record.insert("storage".into(), Value::from("windows-current-user-dpapi"));
    record.insert("factor_value".into(), Value::from("withheld"));

    let path = provenance_path(store_path);
    let tmp = path.with_extension("json.tmp");
    let json_text = serde_json::to_string_pretty(&record)
        .map_err(|_| OnboardingError::crypto("material_store_failed"))?;
    fs::write(&tmp, json_text).map_err(|_| OnboardingError::crypto("material_store_failed"))?;
    fs::rename(&tmp, &path).map_err(|_| OnboardingError::crypto("material_store_failed"))?;

    let mut report = record;
    report.insert("created".into(), Value::from(created));
    Ok(report)
}

/// User action "Download from UGREEN" with full compatibility/authenticity policy.
pub async fn acquire_official(
    store_path: &Path,
    opener: &dyn DownloadOpener,
    policy: Option<&ReviewPolicy<'_>>,
    cancel: Option<&CancellationToken>,
    progress: Option<&mut (dyn FnMut(u64, u64) + Send)>,
    check_netpolicy: bool,
) -> Result<Map<String, Value>, OnboardingError> {
    match check_store(store_path) {
        FactorStoreState::Ready => {
            let mut st = factor_status(store_path).provenance;
            st.insert("ready".into(), Value::from(true));
            st.insert("created".into(), Value::from(false));
            st.insert("cached".into(), Value::from(true));
            return Ok(st);
        }
        FactorStoreState::Unreadable => {
            return Err(OnboardingError::crypto("stored_factor_unreadable"));
        }
        FactorStoreState::Missing => {}
    }

    if check_netpolicy && netpolicy::check("the UGREEN download service").is_err() {
        return Err(OnboardingError::download("cloud_disabled", ""));
    }

    let release = fetch_release(opener, Duration::from_secs(20), check_netpolicy).await?;
    let (data, apk_sha256) = download_release(
        &release,
        opener,
        cancel,
        progress,
        Duration::from_secs(DEADLINE_S),
        check_netpolicy,
    )
    .await?;

    let default_policy = ReviewPolicy::direct_download_only();
    let active_policy = policy.unwrap_or(&default_policy);
    let mut review = review_package_bytes_with_policy(&data, active_policy)?;
    drop(data);

    if review.package != OVERSEAS_PACKAGE || review.version_code != Some(release.version_code) {
        return Err(OnboardingError::download("official_package_changed", ""));
    }
    crypto_self_test()?;

    let known = compatibility::known_release(&review.package, review.version_code, &apk_sha256);
    let mut extra = Map::new();
    extra.insert(
        "published_version".into(),
        Value::from(release.version_name.trim_start_matches(['V', 'v'])),
    );
    extra.insert(
        "release".into(),
        Value::from(if known.is_some() {
            "reviewed release"
        } else {
            "newer release, reviewed implementation"
        }),
    );
    let mut report = save_factor(&mut review, store_path, "download", Some(extra), None)?;
    report.insert("cached".into(), Value::from(false));
    Ok(report)
}

/// User action "Import package manually" (offline fallback).
pub fn import_package(
    package_path: &Path,
    store_path: &Path,
    policy: Option<&ReviewPolicy<'_>>,
) -> Result<Map<String, Value>, OnboardingError> {
    let default_policy = ReviewPolicy::reviewed_all();
    let active_policy = policy.unwrap_or(&default_policy);
    let mut review = review_package_file_with_policy(package_path, active_policy)?;
    crypto_self_test()?;
    save_factor(&mut review, store_path, "import", None, None)
}
