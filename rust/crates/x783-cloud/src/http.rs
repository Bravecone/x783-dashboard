//! Cancellable HTTPS-only transport with offline `netpolicy` gate, zero automatic redirects,
//! response size caps, and `RequestStats` latency/failure telemetry (`cloud/http.py` + `cloud_stats.py`).

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use reqwest::redirect::Policy;
use tokio_util::sync::CancellationToken;
use url::Url;
use x783_core::netpolicy;

use crate::error::CloudError;

pub const DEFAULT_TIMEOUT_S: f64 = 20.0;
pub const UPLOAD_TIMEOUT_S: f64 = 60.0;
pub const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_ERROR_DRAIN_BYTES: usize = 1024;
pub const LATENCY_KEEP: usize = 5000;
pub const REPORT_EVERY_S: f64 = 3600.0;

#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub body: Option<Vec<u8>>,
    pub timeout_s: f64,
    pub temporary_cloud: bool,
}

impl HttpRequest {
    pub fn get(url: impl Into<String>) -> Self {
        Self {
            method: "GET".into(),
            url: url.into(),
            headers: BTreeMap::new(),
            body: None,
            timeout_s: DEFAULT_TIMEOUT_S,
            temporary_cloud: false,
        }
    }

    pub fn post(url: impl Into<String>, body: Vec<u8>) -> Self {
        Self {
            method: "POST".into(),
            url: url.into(),
            headers: BTreeMap::new(),
            body: Some(body),
            timeout_s: DEFAULT_TIMEOUT_S,
            temporary_cloud: false,
        }
    }

    pub fn put(url: impl Into<String>, body: Vec<u8>) -> Self {
        Self {
            method: "PUT".into(),
            url: url.into(),
            headers: BTreeMap::new(),
            body: Some(body),
            timeout_s: UPLOAD_TIMEOUT_S,
            temporary_cloud: false,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        let lower = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| k.to_ascii_lowercase() == lower)
            .map(|(_, v)| v.as_str())
    }
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Async cancellable HTTP transport abstraction (mockable in tests without sockets).
pub trait HttpTransport: Send + Sync {
    fn request<'a>(&'a self, req: HttpRequest) -> BoxFuture<'a, Result<HttpResponse, CloudError>>;
    fn abort(&self);
    fn reset(&self);
    fn is_aborted(&self) -> bool;
}

/// Strip host and query from a URL; keep only known UGREEN API path prefixes (`cloud_stats.path_of`).
pub fn path_of(raw_url: &str) -> String {
    let parsed = match Url::parse(raw_url) {
        Ok(u) => u,
        Err(_) => return "other".into(),
    };
    let path = parsed.path();
    const KNOWN_PREFIXES: &[&str] = &["/client/", "/api/", "/oauth/", "/user", "/app/"];
    if KNOWN_PREFIXES.iter().any(|p| path.starts_with(p)) {
        path.to_string()
    } else {
        "other".into()
    }
}

/// Validate that a request URL is strictly HTTPS with a non-empty hostname.
pub fn validate_https_url(raw_url: &str) -> Result<Url, CloudError> {
    let parsed = Url::parse(raw_url).map_err(|_| CloudError::Network {
        kind: "InvalidUrl".into(),
    })?;
    if parsed.scheme() != "https" || parsed.host_str().is_none_or(str::is_empty) {
        return Err(CloudError::Permission("HTTPS URL with valid host required".into()));
    }
    Ok(parsed)
}

/// Production HTTPS-only `reqwest` + `rustls` (system root CAs) transport with instant
/// `CancellationToken` abort, lazy TLS client init (zero startup latency), and zero redirects.
pub struct ReqwestTransport {
    client: OnceLock<reqwest::Client>,
    token: Mutex<CancellationToken>,
}

impl ReqwestTransport {
    pub fn new() -> Result<Self, CloudError> {
        Ok(Self {
            client: OnceLock::new(),
            token: Mutex::new(CancellationToken::new()),
        })
    }

    fn client(&self) -> Result<&reqwest::Client, CloudError> {
        if let Some(c) = self.client.get() {
            return Ok(c);
        }
        let built = reqwest::Client::builder()
            .https_only(true)
            .redirect(Policy::none())
            .use_rustls_tls()
            .pool_idle_timeout(Duration::from_secs(30))
            .build()
            .map_err(|_| CloudError::Network {
                kind: "ClientBuildError".into(),
            })?;
        Ok(self.client.get_or_init(|| built))
    }

    fn current_token(&self) -> CancellationToken {
        self.token.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl HttpTransport for ReqwestTransport {
    fn request<'a>(&'a self, req: HttpRequest) -> BoxFuture<'a, Result<HttpResponse, CloudError>> {
        Box::pin(async move {
            let tok = self.current_token();
            if tok.is_cancelled() {
                return Err(CloudError::Cancelled);
            }
            if !req.temporary_cloud && !netpolicy::cloud_allowed() {
                return Err(CloudError::Offline);
            }
            let url = validate_https_url(&req.url)?;
            let method = reqwest::Method::from_bytes(req.method.as_bytes()).map_err(|_| {
                CloudError::Protocol {
                    code: 0,
                    detail: "invalid HTTP method".into(),
                }
            })?;
            let timeout = Duration::from_secs_f64(req.timeout_s.clamp(1.0, 120.0));

            let mut builder = self.client()?.request(method, url).timeout(timeout);
            for (k, v) in &req.headers {
                builder = builder.header(k.as_str(), v.as_str());
            }
            if let Some(body) = req.body {
                builder = builder.body(body);
            }

            let send_fut = builder.send();
            let mut resp = tokio::select! {
                biased;
                _ = tok.cancelled() => return Err(CloudError::Cancelled),
                res = send_fut => res.map_err(classify_reqwest_err)?,
            };

            let status = resp.status().as_u16();
            let mut headers = BTreeMap::new();
            if (200..300).contains(&status) {
                for (k, v) in resp.headers() {
                    if let Ok(val) = v.to_str() {
                        headers.insert(k.as_str().to_ascii_lowercase(), val.to_string());
                    }
                }
            } else {
                // Keep Date header on non-2xx for server clock anchoring, omit other headers/body.
                if let Some(date) = resp.headers().get("date").and_then(|v| v.to_str().ok()) {
                    headers.insert("date".into(), date.to_string());
                }
            }

            let max_bytes = if (200..300).contains(&status) {
                MAX_RESPONSE_BYTES
            } else {
                MAX_ERROR_DRAIN_BYTES
            };

            let mut buf = Vec::new();
            loop {
                let chunk_fut = resp.chunk();
                let chunk = tokio::select! {
                    biased;
                    _ = tok.cancelled() => return Err(CloudError::Cancelled),
                    res = chunk_fut => res.map_err(classify_reqwest_err)?,
                };
                let Some(bytes) = chunk else {
                    break;
                };
                if (200..300).contains(&status) {
                    if buf.len() + bytes.len() > max_bytes {
                        return Err(CloudError::Service {
                            status,
                            code: 0,
                            detail: "response exceeded size limit".into(),
                        });
                    }
                    buf.extend_from_slice(&bytes);
                } else {
                    // Drain up to MAX_ERROR_DRAIN_BYTES then drop without keeping body.
                    let remain = max_bytes.saturating_sub(buf.len());
                    if remain == 0 {
                        break;
                    }
                    let take = remain.min(bytes.len());
                    buf.extend_from_slice(&bytes[..take]);
                    if buf.len() >= max_bytes {
                        break;
                    }
                }
            }

            if !(200..300).contains(&status) {
                buf.clear();
            }

            Ok(HttpResponse {
                status,
                headers,
                body: buf,
            })
        })
    }

    fn abort(&self) {
        self.token
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancel();
    }

    fn reset(&self) {
        let mut g = self.token.lock().unwrap_or_else(|e| e.into_inner());
        *g = CancellationToken::new();
    }

    fn is_aborted(&self) -> bool {
        self.token
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_cancelled()
    }
}

fn classify_reqwest_err(e: reqwest::Error) -> CloudError {
    let kind = if e.is_timeout() {
        "Timeout"
    } else if e.is_connect() {
        "ConnectError"
    } else if e.is_body() {
        "BodyError"
    } else if e.is_decode() {
        "DecodeError"
    } else {
        "TransportError"
    };
    CloudError::Network { kind: kind.into() }
}

// ----------------------------------------------------------------------------- RequestStats
#[derive(Debug, Clone, Default)]
pub struct StatsSummary {
    pub ok_count: u64,
    pub fail_count: u64,
    pub median_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
    pub incidents: u64,
    pub longest_incident_s: f64,
    pub failures_by_outcome: BTreeMap<String, u64>,
    pub failures_by_path: BTreeMap<String, u64>,
}

#[derive(Debug)]
struct StatsInner {
    latencies_ms: VecDeque<f64>,
    ok_count: u64,
    fail_count: u64,
    failures_by_outcome: BTreeMap<String, u64>,
    failures_by_path: BTreeMap<String, u64>,
    incident_started: Option<Instant>,
    incidents: u64,
    longest_incident_s: f64,
    last_report: Instant,
}

impl Default for StatsInner {
    fn default() -> Self {
        Self {
            latencies_ms: VecDeque::with_capacity(256),
            ok_count: 0,
            fail_count: 0,
            failures_by_outcome: BTreeMap::new(),
            failures_by_path: BTreeMap::new(),
            incident_started: None,
            incidents: 0,
            longest_incident_s: 0.0,
            last_report: Instant::now(),
        }
    }
}

/// Thread-safe request latency & failure telemetry matching `cloud_stats.py`.
#[derive(Debug, Clone, Default)]
pub struct RequestStats {
    inner: Arc<Mutex<StatsInner>>,
}

impl RequestStats {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_ok(&self, duration_s: f64) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.ok_count += 1;
        let ms = (duration_s * 1000.0).max(0.0);
        if g.latencies_ms.len() >= LATENCY_KEEP {
            g.latencies_ms.pop_front();
        }
        g.latencies_ms.push_back(ms);
        if let Some(started) = g.incident_started.take() {
            let dur = started.elapsed().as_secs_f64();
            if dur > g.longest_incident_s {
                g.longest_incident_s = dur;
            }
        }
    }

    pub fn record_failure(&self, raw_url: &str, outcome: &str) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.fail_count += 1;
        *g.failures_by_outcome.entry(outcome.to_string()).or_insert(0) += 1;
        let p = path_of(raw_url);
        *g.failures_by_path.entry(p).or_insert(0) += 1;
        if outcome != "cancelled" && outcome != "offline" && g.incident_started.is_none() {
            g.incident_started = Some(Instant::now());
            g.incidents += 1;
        }
    }

    pub fn summary(&self) -> StatsSummary {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut sorted: Vec<f64> = g.latencies_ms.iter().copied().collect();
        sorted.sort_by(f64::total_cmp);
        let pct = |p: f64| -> f64 {
            if sorted.is_empty() {
                0.0
            } else {
                let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
                sorted[idx.min(sorted.len() - 1)]
            }
        };
        let mut longest = g.longest_incident_s;
        if let Some(started) = g.incident_started {
            longest = longest.max(started.elapsed().as_secs_f64());
        }
        StatsSummary {
            ok_count: g.ok_count,
            fail_count: g.fail_count,
            median_ms: pct(0.50),
            p95_ms: pct(0.95),
            max_ms: sorted.last().copied().unwrap_or(0.0),
            incidents: g.incidents,
            longest_incident_s: longest,
            failures_by_outcome: g.failures_by_outcome.clone(),
            failures_by_path: g.failures_by_path.clone(),
        }
    }

    pub fn maybe_report_line(&self, force: bool) -> Option<String> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !force && g.last_report.elapsed().as_secs_f64() < REPORT_EVERY_S {
            return None;
        }
        g.last_report = Instant::now();
        drop(g);
        let s = self.summary();
        Some(format!(
            "cloud-stats: ok={} fail={} median={:.0}ms p95={:.0}ms max={:.0}ms incidents={}",
            s.ok_count, s.fail_count, s.median_ms, s.p95_ms, s.max_ms, s.incidents
        ))
    }
}

/// Transport wrapper recording request latency and failures into [`RequestStats`].
pub struct TimedTransport {
    inner: Arc<dyn HttpTransport>,
    stats: RequestStats,
}

impl TimedTransport {
    pub fn new(inner: Arc<dyn HttpTransport>, stats: RequestStats) -> Self {
        Self { inner, stats }
    }

    pub fn stats(&self) -> &RequestStats {
        &self.stats
    }
}

impl HttpTransport for TimedTransport {
    fn request<'a>(&'a self, req: HttpRequest) -> BoxFuture<'a, Result<HttpResponse, CloudError>> {
        Box::pin(async move {
            let url = req.url.clone();
            let started = Instant::now();
            match self.inner.request(req).await {
                Ok(resp) => {
                    if (200..300).contains(&resp.status) {
                        self.stats.record_ok(started.elapsed().as_secs_f64());
                    } else if resp.status == 429 {
                        self.stats.record_failure(&url, "rate_limited");
                    } else if resp.status >= 500 {
                        self.stats.record_failure(&url, "server_5xx");
                    } else {
                        self.stats.record_failure(&url, "http_error");
                    }
                    Ok(resp)
                }
                Err(err) => {
                    self.stats.record_failure(&url, err.outcome_tag());
                    Err(err)
                }
            }
        })
    }

    fn abort(&self) {
        self.inner.abort();
    }

    fn reset(&self) {
        self.inner.reset();
    }

    fn is_aborted(&self) -> bool {
        self.inner.is_aborted()
    }
}
