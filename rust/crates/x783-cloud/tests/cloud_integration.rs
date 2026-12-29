//! Comprehensive mocked Cloud integration suite (Phase R2 Verification Gate).
//!
//! Zero real network sockets, zero live UGREEN endpoints, isolated temp directories only.
//! Covers:
//! - Single-flight 30314 refresh-token rotation + replay on reads & non-retransmission on writes
//! - HTTP 503 / 429 session retention
//! - Status-3 charger offline resilience & recovery
//! - Stay Dark zero-query guarantee (0 PT_data writes while status/get keeps gateway alive)
//! - Sub-second CancellationToken shutdown (< 1 s)
//! - Bounded automatic gateway recovery (2 cycles / 6 h, pending write cancelled as not sent)
//! - A17 redirect-checked HTTPS-only wallpaper downloader
//! - Offline `netpolicy` isolation + scoped temporary-cloud registration check
//! - 560x170 -> 170x560 wallpaper prep & 8-step upload stage honesty
//! - Release-build remote factory reset hard-denial

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use image::{ImageBuffer, Rgb};
use serde_json::Value;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use x783_cloud::http::BoxFuture;
use x783_cloud::{
    AccountApi, AccountEndedReason, AccountFlowCoordinator, AccountIdentity, AccountSession,
    AccountSessionManager, AuthBroker, AuthPurpose, CloudEngine, CloudError, CloudEvent,
    CloudTiming, GatewayClient, GatewayLinkOutcome, GatewaySessionState, HttpRequest, HttpResponse,
    HttpTransport, MatchKind, MatchedCharger, RegistrationCheck, ReqwestTransport,
    StoredCloudSession, UploadStage, WallpaperAdjust, WriteOutcomeStage, account_tag, as_screen,
    as_stored, download_checked_ugreen, prepare_wallpaper, run_wallpaper_upload,
};
use x783_core::connectivity::P_OFFLINE;
use x783_core::dpapi::CloudSessionStore;
use x783_core::netpolicy;
use x783_core::transport::{ConnState, QuietMode, TransportBackend};
use x783_protocol::{SOF_NOTIFY, SOF_QUERY, SOF_SET, build_brightness_frame, build_frame};

type HandlerFn = dyn Fn(&HttpRequest) -> Result<HttpResponse, CloudError> + Send + Sync;

struct MockTransport {
    handler: Arc<HandlerFn>,
    requests: Mutex<Vec<HttpRequest>>,
    aborted: AtomicBool,
    cancel: Mutex<CancellationToken>,
    delay: Duration,
}

impl MockTransport {
    fn new(handler: impl Fn(&HttpRequest) -> Result<HttpResponse, CloudError> + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            handler: Arc::new(handler),
            requests: Mutex::new(Vec::new()),
            aborted: AtomicBool::new(false),
            cancel: Mutex::new(CancellationToken::new()),
            delay: Duration::ZERO,
        })
    }

    fn with_delay(
        delay: Duration,
        handler: impl Fn(&HttpRequest) -> Result<HttpResponse, CloudError> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            handler: Arc::new(handler),
            requests: Mutex::new(Vec::new()),
            aborted: AtomicBool::new(false),
            cancel: Mutex::new(CancellationToken::new()),
            delay,
        })
    }

    fn recorded(&self) -> Vec<HttpRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl HttpTransport for MockTransport {
    fn request<'a>(&'a self, req: HttpRequest) -> BoxFuture<'a, Result<HttpResponse, CloudError>> {
        Box::pin(async move {
            let tok = self.cancel.lock().unwrap().clone();
            if tok.is_cancelled() || self.aborted.load(Ordering::SeqCst) {
                return Err(CloudError::Cancelled);
            }
            if !self.delay.is_zero() {
                tokio::select! {
                    biased;
                    _ = tok.cancelled() => return Err(CloudError::Cancelled),
                    _ = tokio::time::sleep(self.delay) => {}
                }
            }
            self.requests.lock().unwrap().push(req.clone());
            (self.handler)(&req)
        })
    }

    fn abort(&self) {
        self.aborted.store(true, Ordering::SeqCst);
        self.cancel.lock().unwrap().cancel();
    }

    fn reset(&self) {
        self.aborted.store(false, Ordering::SeqCst);
        *self.cancel.lock().unwrap() = CancellationToken::new();
    }

    fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::SeqCst)
    }
}

fn json_ok(val: Value) -> HttpResponse {
    let mut headers = BTreeMap::new();
    headers.insert("date".into(), "Sat, 19 Dec 2026 12:00:00 GMT".into());
    HttpResponse {
        status: 200,
        headers,
        body: serde_json::to_vec(&val).unwrap(),
    }
}

fn make_jwt(exp: i64) -> String {
    let h = URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
    let p = URL_SAFE_NO_PAD.encode(format!(r#"{{"exp":{exp}}}"#).as_bytes());
    format!("{h}.{p}.sig")
}

fn sample_gw_state(token: &str, refresh: &str, generation: i64) -> GatewaySessionState {
    GatewaySessionState {
        domain: "iot-test.ugreeniot.com".into(),
        app_key: "app_key_1".into(),
        app_secret: "app_secret_1".into(),
        auth_flag: "3C".into(),
        client_key: "ANDRC_0123456789ab".into(),
        token: token.into(),
        refresh_token: refresh.into(),
        expires: 2_000_000_000.0,
        expiry_source: "gateway".into(),
        lineage: "lin00001".into(),
        generation,
        issued: 1_760_000_000.0,
        refresh_disabled: false,
        refresh_code: None,
    }
}

fn sample_aa01_hex(brightness: u8, stored_wids: &[&str]) -> String {
    let mut data = vec![0u8; 50 + stored_wids.len() * 6];
    data[0] = 0x00;
    data[1] = 58; // MCU 58
    data[2] = brightness;
    data[3] = 5; // 5 min timer
    data[40] = 1; // clock on
    data[41] = 1; // 24h
    data[42] = 0; // centered
    data[43..49].copy_from_slice(b"FCA4BD");
    data[49] = stored_wids.len() as u8;
    for (i, wid) in stored_wids.iter().enumerate() {
        data[50 + i * 6..56 + i * 6].copy_from_slice(wid.as_bytes());
    }
    hex::encode_upper(build_frame(SOF_QUERY, 0x01, &data).unwrap())
}

fn sample_aa06_hex(c1_watts_x10: u16) -> String {
    let mut data = vec![0u8; 63];
    // Port 0 (C1): 20.0V (200), 4.7A (47), watts_x10, flag=1
    data[0..2].copy_from_slice(&200u16.to_be_bytes());
    data[2..4].copy_from_slice(&47u16.to_be_bytes());
    data[4..6].copy_from_slice(&c1_watts_x10.to_be_bytes());
    data[6] = 1;
    data[56] = 5; // PD
    hex::encode_upper(build_frame(SOF_QUERY, 0x06, &data).unwrap())
}

fn fast_timing() -> CloudTiming {
    CloudTiming {
        min_poll_s: 0.05,
        state_every_s: 0.15,
        status_every_s: 0.06,
        offline_recheck_s: 0.06,
        quick_retry_s: 0.03,
        rate_limit_pause_s: 0.06,
        sample_min_interval_s: 0.12,
        sample_burst_s: 0.06,
        night_pending_s: 0.2,
        recovery_backoff_s: vec![0.0, 0.02, 0.02],
        network_backoff_s: vec![0.04, 0.05],
        write_settle_s: 0.0,
    }
}

#[tokio::test]
async fn gateway_30314_single_flight_rotation_and_write_no_replay() {
    let refresh_calls = Arc::new(AtomicUsize::new(0));
    let rf_clone = refresh_calls.clone();
    let tr = MockTransport::new(move |req| {
        let body: Value = serde_json::from_slice(req.body.as_deref().unwrap_or(&[])).unwrap();
        if req.url.ends_with("/client/account/token/refresh") {
            let n = rf_clone.fetch_add(1, Ordering::SeqCst) + 1;
            return Ok(json_ok(serde_json::json!({
                "code": 200,
                "data": {
                    "accessToken": format!("tok_v{}", n + 1),
                    "refreshToken": format!("ref_v{}", n + 1),
                    "accessTokenExpireTime": 2_100_000_000_000i64,
                }
            })));
        }
        let tok = body["request"]["iotToken"].as_str().unwrap_or("");
        if tok == "tok_v1" {
            return Ok(json_ok(serde_json::json!({ "code": 30314, "data": {} })));
        }
        Ok(json_ok(serde_json::json!({ "code": 200, "data": { "status": 1 } })))
    });

    let gw = GatewayClient::from_state(tr.clone(), sample_gw_state("tok_v1", "ref_v1", 1))
        .unwrap()
        .with_settle(0.0);

    // 4 concurrent status() reads hit 30314 simultaneously -> MUST issue exactly ONE refresh!
    let (r1, r2, r3, r4) = tokio::join!(
        gw.status("iot-1"),
        gw.status("iot-1"),
        gw.status("iot-1"),
        gw.status("iot-1"),
    );
    assert_eq!(r1.unwrap(), 1);
    assert_eq!(r2.unwrap(), 1);
    assert_eq!(r3.unwrap(), 1);
    assert_eq!(r4.unwrap(), 1);
    assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
    assert_eq!(gw.export_session().generation, 2);
    assert_eq!(gw.export_session().token, "tok_v2");

    // Now test write_setting (renew=false) hitting 30314: rotates token but MUST NOT replay write!
    let gw2 = GatewayClient::from_state(tr.clone(), sample_gw_state("tok_v1", "ref_v1", 1))
        .unwrap()
        .with_settle(0.0);
    let br_frame = build_brightness_frame(80, false).unwrap();
    let err = gw2.write_setting("iot-1", &br_frame, 1).await.unwrap_err();
    assert!(
        err.to_string().contains("not replayed"),
        "expected non-replay error, got {err}"
    );
    assert_eq!(gw2.export_session().generation, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cloud_engine_stay_dark_zero_routine_queries_while_keeping_gateway_alive() {
    let tmp = TempDir::new().unwrap();
    let pt_writes = Arc::new(AtomicUsize::new(0));
    let status_calls = Arc::new(AtomicUsize::new(0));
    let pt_w = pt_writes.clone();
    let st_c = status_calls.clone();

    let tr = MockTransport::new(move |req| {
        if req.url.ends_with("/client/thing/status/get") {
            st_c.fetch_add(1, Ordering::SeqCst);
            return Ok(json_ok(serde_json::json!({ "code": 200, "data": { "status": 1 } })));
        }
        if req.url.ends_with("/client/thing/properties/set") {
            pt_w.fetch_add(1, Ordering::SeqCst);
            return Ok(json_ok(serde_json::json!({ "code": 200, "data": {} })));
        }
        Ok(json_ok(serde_json::json!({ "code": 200, "data": {} })))
    });

    let stored = StoredCloudSession {
        region: "america".into(),
        account: account_tag("america", "user1"),
        address: "AA:BB:CC:DD:EE:01".into(),
        iot_id: "iot-1".into(),
        name: "Desk X783".into(),
        device_code: "SN001".into(),
        chargers: vec![],
        gateway: sample_gw_state("tok_ok", "ref_ok", 1),
    };
    CloudSessionStore::save(tmp.path(), &stored.to_json_map()).unwrap();

    let (mut engine, mut rx) = CloudEngine::new(
        tokio::runtime::Handle::current(),
        tmp.path(),
        tr.clone(),
        None,
        "AA:BB:CC:DD:EE:01",
        fast_timing(),
    );
    // Enter Stay Dark BEFORE connecting
    engine.set_quiet(Some(QuietMode::Dark), 300.0);
    engine.connect();

    tokio::time::sleep(Duration::from_millis(260)).await;
    assert!(engine.disconnect(Some(2.0)));

    // Multiple gateway status/get maintenance polls ran, yet ZERO PT_data queries were sent!
    assert!(
        status_calls.load(Ordering::SeqCst) >= 2,
        "expected >= 2 gateway status checks in Stay Dark, got {}",
        status_calls.load(Ordering::SeqCst)
    );
    assert_eq!(
        pt_writes.load(Ordering::SeqCst),
        0,
        "Stay Dark MUST send zero routine PT_data queries"
    );
    assert!(engine.health().unwrap().quiet);
    let _ = rx.try_recv();
}

/// Starting during a Screen off night costs exactly one charger query, and the log shows it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_at_night_reads_the_state_once_logs_it_and_stays_dark() {
    let tmp = TempDir::new().unwrap();
    let queries = Arc::new(AtomicUsize::new(0));
    let q = queries.clone();
    let now_ms = (x783_cloud::account::now_epoch_s() * 1000.0) as i64 + 5000;
    let aa01 = sample_aa01_hex(20, &["FCA4BD"]);
    let tr = MockTransport::new(move |req| {
        if req.url.ends_with("/client/thing/status/get") {
            return Ok(json_ok(serde_json::json!({ "code": 200, "data": { "status": 1 } })));
        }
        if req.url.ends_with("/client/thing/properties/set") {
            q.fetch_add(1, Ordering::SeqCst);
        }
        Ok(json_ok(serde_json::json!({
            "code": 200,
            "data": { "propertyMap": { "PT_data": [{ "value": aa01, "time": now_ms }] } }
        })))
    });
    let stored = StoredCloudSession {
        region: "america".into(),
        account: account_tag("america", "user1"),
        address: "AA:BB:CC:DD:EE:01".into(),
        iot_id: "iot-1".into(),
        name: "Desk X783".into(),
        device_code: "SN001".into(),
        chargers: vec![],
        gateway: sample_gw_state("tok_ok", "ref_ok", 1),
    };
    CloudSessionStore::save(tmp.path(), &stored.to_json_map()).unwrap();
    let timing = CloudTiming { night_pending_s: 5.0, ..fast_timing() };
    let (mut engine, mut rx) = CloudEngine::new(
        tokio::runtime::Handle::current(),
        tmp.path(),
        tr,
        None,
        "AA:BB:CC:DD:EE:01",
        timing,
    );
    engine.expect_quiet(true);
    engine.connect();

    let mut logged = Vec::new();
    let mut got_state = false;
    while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(900), rx.recv()).await {
        match ev {
            // The application confirms Screen off from this reading and suspends the rest.
            CloudEvent::DeviceState(_) => {
                got_state = true;
                engine.set_quiet(Some(QuietMode::Dark), 300.0);
            }
            CloudEvent::FrameLog(line) => logged.push(line),
            _ => {}
        }
    }
    assert!(engine.disconnect(Some(2.0)));
    assert!(got_state);
    assert_eq!(queries.load(Ordering::SeqCst), 1, "one state read, then nothing");
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert!(logged[0].starts_with("RX AA 01") && logged[0].contains("confirm Screen off"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cloud_engine_retains_session_on_http_503_429_and_status_3_offline() {
    let tmp = TempDir::new().unwrap();
    let step = Arc::new(AtomicUsize::new(0));
    let step_c = step.clone();
    let now_ms = (x783_cloud::account::now_epoch_s() * 1000.0) as i64 + 5000;
    let aa01 = sample_aa01_hex(80, &["FCA4BD"]);
    let aa06 = sample_aa06_hex(940);

    let tr = MockTransport::new(move |req| {
        if req.url.ends_with("/client/thing/status/get") {
            let n = step_c.fetch_add(1, Ordering::SeqCst);
            return match n {
                0 => Ok(HttpResponse {
                    status: 503,
                    headers: BTreeMap::new(),
                    body: vec![],
                }),
                1 => Ok(HttpResponse {
                    status: 429,
                    headers: BTreeMap::new(),
                    body: vec![],
                }),
                2 => Ok(json_ok(serde_json::json!({ "code": 200, "data": { "status": 3 } }))),
                _ => Ok(json_ok(serde_json::json!({ "code": 200, "data": { "status": 1 } }))),
            };
        }
        if req.url.ends_with("/client/thing/properties/set") {
            return Ok(json_ok(serde_json::json!({ "code": 200, "data": {} })));
        }
        if req.url.ends_with("/client/thing/properties/get/all") {
            let val = if req.url.contains("01") { &aa01 } else { &aa06 };
            return Ok(json_ok(serde_json::json!({
                "code": 200,
                "data": { "propertyMap": { "PT_data": [{ "value": val, "time": now_ms }] } }
            })));
        }
        Ok(json_ok(serde_json::json!({ "code": 200, "data": {} })))
    });

    let stored = StoredCloudSession {
        region: "america".into(),
        account: account_tag("america", "user1"),
        address: "AA:BB:CC:DD:EE:01".into(),
        iot_id: "iot-1".into(),
        name: "Desk X783".into(),
        device_code: "SN001".into(),
        chargers: vec![],
        gateway: sample_gw_state("tok_ok", "ref_ok", 1),
    };
    CloudSessionStore::save(tmp.path(), &stored.to_json_map()).unwrap();

    let (mut engine, mut rx) = CloudEngine::new(
        tokio::runtime::Handle::current(),
        tmp.path(),
        tr.clone(),
        None,
        "AA:BB:CC:DD:EE:01",
        fast_timing(),
    );
    engine.connect();

    // Wait through 503 -> 429 -> status 3 -> status 1 recovery
    let mut saw_offline = false;
    let mut saw_connected = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !(saw_offline && saw_connected) {
        if let Ok(Some(CloudEvent::StateChanged { state, detail })) =
            tokio::time::timeout(Duration::from_millis(80), rx.recv()).await
        {
            if detail.contains("status 3") {
                saw_offline = true;
                assert_eq!(
                    engine
                        .health()
                        .unwrap()
                        .problem
                        .as_ref()
                        .map(|p| p.kind.as_str()),
                    Some(P_OFFLINE)
                );
            }
            if state == ConnState::Connected {
                saw_connected = true;
            }
        }
    }
    assert!(engine.shutdown(2.0, false));
    assert!(saw_offline, "expected status-3 charger offline transition");
    assert!(saw_connected, "expected recovery back to Connected");
    // Session MUST still exist on disk after 503, 429, and status-3!
    assert!(engine.has_session());
    assert!(CloudSessionStore::load(tmp.path()).is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cloud_engine_cancels_hanging_request_under_1s() {
    let tmp = TempDir::new().unwrap();
    // Simulated hanging network request (10 s delay)
    let tr = MockTransport::with_delay(Duration::from_secs(10), |_| {
        Ok(json_ok(serde_json::json!({ "code": 200, "data": { "status": 1 } })))
    });

    let stored = StoredCloudSession {
        region: "america".into(),
        account: account_tag("america", "user1"),
        address: "AA:BB:CC:DD:EE:01".into(),
        iot_id: "iot-1".into(),
        name: "Desk X783".into(),
        device_code: "SN001".into(),
        chargers: vec![],
        gateway: sample_gw_state("tok_ok", "ref_ok", 1),
    };
    CloudSessionStore::save(tmp.path(), &stored.to_json_map()).unwrap();

    let (mut engine, _rx) = CloudEngine::new(
        tokio::runtime::Handle::current(),
        tmp.path(),
        tr.clone(),
        None,
        "AA:BB:CC:DD:EE:01",
        fast_timing(),
    );
    engine.connect();
    tokio::time::sleep(Duration::from_millis(40)).await;

    let t0 = Instant::now();
    assert!(engine.shutdown(2.0, false));
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_secs(1),
        "cancellation took {:?} (>= 1 s)",
        elapsed
    );
    assert_eq!(engine.state(), ConnState::Disconnected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cloud_engine_bounded_automatic_gateway_recovery_and_write_cancellation() {
    let tmp = TempDir::new().unwrap();
    let gw_logins = Arc::new(AtomicUsize::new(0));
    let gw_logins_c = gw_logins.clone();

    let tr = MockTransport::new(move |req| {
        if req.url.ends_with("/app/v1/variety/deviceList") {
            return Ok(json_ok(serde_json::json!({
                "code": 100000,
                "msg": "ok",
                "data": [{
                    "productSerialNo": "030002",
                    "deviceUniqueCode": "SN001",
                    "deviceName": "Desk X783",
                    "extra": { "iotId": "iot-1", "btMac": "AA:BB:CC:DD:EE:01" }
                }]
            })));
        }
        if req.url.contains("/app/v1/variety/getAppInfo") {
            return Ok(json_ok(serde_json::json!({
                "code": 100000,
                "data": {
                    "appKey": "k1",
                    "appSecret": "s1",
                    "oauthClientId": "cid1",
                    "appGatewayDomain": "iot-test.ugreeniot.com",
                    "authFlag": "3C"
                }
            })));
        }
        if req.url.ends_with("/app/v1/oauth/authorize") {
            return Ok(json_ok(serde_json::json!({
                "code": 100000,
                "data": { "code": "oauth_code_1" }
            })));
        }
        if req.url.ends_with("/client/account/third/login") {
            let n = gw_logins_c.fetch_add(1, Ordering::SeqCst) + 1;
            return Ok(json_ok(serde_json::json!({
                "code": 200,
                "data": {
                    "accessToken": format!("recovered_tok_{n}"),
                    "refreshToken": "",
                    "accessTokenExpireTime": 2_100_000_000_000i64
                }
            })));
        }
        if req.url.ends_with("/client/thing/status/get") {
            let body: Value = serde_json::from_slice(req.body.as_deref().unwrap_or(&[])).unwrap();
            let tok = body["request"]["iotToken"].as_str().unwrap_or("");
            if tok == "dead_tok" {
                return Ok(json_ok(serde_json::json!({ "code": 30314, "data": {} })));
            }
            return Ok(json_ok(serde_json::json!({ "code": 200, "data": { "status": 1 } })));
        }
        Ok(json_ok(serde_json::json!({ "code": 200, "data": {} })))
    });

    // Seed kept AccountSessionManager via DPAPI
    let rec = x783_cloud::account::session_to_record(
        AccountIdentity::App,
        "america",
        "owner@example.com",
        Some(&AccountSession {
            token: make_jwt(2_100_000_000),
            user_id: "user1".into(),
            country_code: "US".into(),
            expires_at: 2_100_000_000.0,
            refresh_token: "acc_ref_1".into(),
        }),
        "",
        1,
    );
    x783_core::dpapi::AccountSessionStore::save(tmp.path(), &rec).unwrap();
    let accounts = AccountSessionManager::with_retry_delay(tmp.path(), tr.clone(), 0.0);
    assert!(accounts.status().signed_in);

    // Seed non-renewable refused gateway session
    let mut bad_gw = sample_gw_state("dead_tok", "", 1);
    bad_gw.refresh_disabled = true;
    let stored = StoredCloudSession {
        region: "america".into(),
        account: account_tag("america", "user1"),
        address: "AA:BB:CC:DD:EE:01".into(),
        iot_id: "iot-1".into(),
        name: "Desk X783".into(),
        device_code: "SN001".into(),
        chargers: vec![],
        gateway: bad_gw,
    };
    CloudSessionStore::save(tmp.path(), &stored.to_json_map()).unwrap();

    let (mut engine, mut rx) = CloudEngine::new(
        tokio::runtime::Handle::current(),
        tmp.path(),
        tr.clone(),
        Some(accounts),
        "AA:BB:CC:DD:EE:01",
        fast_timing(),
    );
    // Queue a brightness write BEFORE refusal triggers recovery -> MUST be cancelled as "not sent"
    engine.request_brightness(60);
    engine.connect();

    let mut write_cancelled = false;
    let mut recovered_connected = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !(write_cancelled && recovered_connected) {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(80), rx.recv()).await {
            match ev {
                CloudEvent::WriteOutcome { stage, detail, .. } => {
                    if stage == WriteOutcomeStage::Failed && detail.contains("not sent") {
                        write_cancelled = true;
                    }
                }
                CloudEvent::StateChanged {
                    state: ConnState::Connected,
                    ..
                } => {
                    recovered_connected = true;
                }
                _ => {}
            }
        }
    }
    assert!(engine.shutdown(2.0, false));
    assert_eq!(gw_logins.load(Ordering::SeqCst), 1);
    assert!(write_cancelled, "queued write MUST be cancelled during gateway recovery");
    assert!(recovered_connected, "engine MUST reconnect on recovered gateway");
}

#[tokio::test]
async fn a17_redirect_checked_wallpaper_download_and_offline_policy() {
    netpolicy::set_cloud_allowed(true);

    // 1. Valid HTTPS .ugreeniot.com redirect succeeds
    let tr_ok: Arc<dyn HttpTransport> = MockTransport::new(|req| {
        if req.url.ends_with("/start.jpg") {
            let mut headers = BTreeMap::new();
            headers.insert(
                "location".into(),
                "https://cdn2.ugreeniot.com/final.jpg".into(),
            );
            return Ok(HttpResponse {
                status: 302,
                headers,
                body: vec![],
            });
        }
        Ok(HttpResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: vec![0xFF, 0xD8, 0xFF, 0xD9],
        })
    });
    let bytes = download_checked_ugreen(&tr_ok, "https://cdn1.ugreeniot.com/start.jpg", 64_000)
        .await
        .unwrap();
    assert_eq!(bytes, vec![0xFF, 0xD8, 0xFF, 0xD9]);

    // 2. Redirect to HTTP downgrade or foreign host is hard-rejected
    let tr_evil: Arc<dyn HttpTransport> = MockTransport::new(|_| {
        let mut headers = BTreeMap::new();
        headers.insert("location".into(), "https://evil.example.com/steal.jpg".into());
        Ok(HttpResponse {
            status: 302,
            headers,
            body: vec![],
        })
    });
    let err = download_checked_ugreen(&tr_evil, "https://cdn1.ugreeniot.com/start.jpg", 64_000)
        .await
        .unwrap_err();
    assert!(matches!(err, CloudError::Permission(_)));

    // 3. Offline mode blocks ReqwestTransport before any socket open
    netpolicy::set_cloud_allowed(false);
    let real_tr = ReqwestTransport::new().unwrap();
    let offline_err = real_tr
        .request(HttpRequest::get("https://api3.ugreeniot.com/app/v1/variety/deviceList"))
        .await
        .unwrap_err();
    assert!(matches!(offline_err, CloudError::Offline));

    // 4. AccountFlowCoordinator::check_registration uses scoped TemporaryCloudTransport without opening global policy
    let tmp = TempDir::new().unwrap();
    let rec = x783_cloud::account::session_to_record(
        AccountIdentity::App,
        "america",
        "owner@example.com",
        Some(&AccountSession {
            token: make_jwt(2_100_000_000),
            user_id: "user1".into(),
            country_code: "US".into(),
            expires_at: 2_100_000_000.0,
            refresh_token: "acc_ref_1".into(),
        }),
        "",
        1,
    );
    x783_core::dpapi::AccountSessionStore::save(tmp.path(), &rec).unwrap();
    let mock_reg: Arc<dyn HttpTransport> = MockTransport::new(|req| {
        assert!(req.temporary_cloud, "registration precheck must set temporary_cloud");
        assert!(
            !netpolicy::cloud_allowed(),
            "global offline policy must remain false"
        );
        Ok(json_ok(serde_json::json!({
            "code": 100000,
            "data": [{
                "productSerialNo": "030002",
                "deviceUniqueCode": "SN001",
                "deviceName": "Desk X783",
                "extra": { "iotId": "iot-1", "btMac": "AA:BB:CC:DD:EE:01" }
            }]
        })))
    });
    let accounts = AccountSessionManager::with_retry_delay(tmp.path(), mock_reg.clone(), 0.0);
    let check = AccountFlowCoordinator::check_registration(
        &accounts,
        "america",
        "AA:BB:CC:DD:EE:01",
        Some(mock_reg),
    )
    .await;
    assert!(matches!(check, RegistrationCheck::Registered(_)));
    assert!(!netpolicy::cloud_allowed());
}

#[tokio::test]
async fn wallpaper_orientation_and_upload_stage_honesty() {
    // 1. Verify 560x170 -> -90 deg -> 170x560 corner mapping and round-trip
    let mut img = ImageBuffer::from_pixel(560, 170, Rgb([10, 20, 30]));
    img.put_pixel(559, 0, Rgb([255, 0, 0])); // top-right red -> stored top-left (0, 0)
    img.put_pixel(0, 0, Rgb([0, 255, 0])); // top-left green -> stored bottom-left (0, 559)
    let stored = as_stored(&img);
    assert_eq!(stored.dimensions(), (170, 560));
    assert_eq!(stored.get_pixel(0, 0).0, [255, 0, 0]);
    assert_eq!(stored.get_pixel(0, 559).0, [0, 255, 0]);
    let back = as_screen(&stored);
    assert_eq!(back.dimensions(), (560, 170));
    assert_eq!(back.get_pixel(559, 0).0, [255, 0, 0]);

    let prep = prepare_wallpaper(&img, WallpaperAdjust::default(), true).unwrap();
    assert!(!prep.over_declared);
    assert!(prep.stored_jpeg.len() <= 64 * 1024);

    // 2. Upload workflow: EE 07 ack WITHOUT AA 01 stored list -> Acknowledged (NOT Installed)
    let now_ms = (x783_cloud::account::now_epoch_s() * 1000.0) as i64 + 5000;
    let ee07_ok = hex::encode_upper(build_frame(SOF_NOTIFY, 0x07, &[0x00]).unwrap());
    let aa01_without = sample_aa01_hex(80, &["FCA4BD"]);
    let pt_reads = Arc::new(AtomicUsize::new(0));
    let pt_reads_c = pt_reads.clone();
    let last_fname = Arc::new(Mutex::new(String::new()));
    let last_fname_c = last_fname.clone();

    let tr = MockTransport::new(move |req| {
        if req.url.ends_with("/app/v1/system/file/upload-pre-info") {
            let body: Value = serde_json::from_slice(req.body.as_deref().unwrap()).unwrap();
            *last_fname_c.lock().unwrap() = body["fileName"].as_str().unwrap().to_string();
            return Ok(json_ok(serde_json::json!({
                "code": 100000,
                "data": { "uploadUrl": "https://oss.example.com/slot.jpg", "fileKey": "k/slot.jpg" }
            })));
        }
        if req.method == "PUT" {
            return Ok(HttpResponse {
                status: 200,
                headers: BTreeMap::new(),
                body: vec![],
            });
        }
        if req.url.ends_with("/app/v1/charger/file/wallPaper/save") {
            return Ok(json_ok(serde_json::json!({ "code": 100000, "data": true })));
        }
        if req.url.contains("/app/v1/charger/file/getWallPapers") {
            let fname = last_fname_c.lock().unwrap().clone();
            return Ok(json_ok(serde_json::json!({
                "code": 100000,
                "data": {
                    "resourceWallpaperList": [{ "fileNameMd5": "FCA4BD" }],
                    "customerWallpaperList": [{
                        "fileName": fname,
                        "fileNameMd5": "A1B2C3",
                        "fileUrl": "https://cdn.ugreeniot.com/custom/A1B2C3.jpg"
                    }]
                }
            })));
        }
        if req.url.ends_with("/app/v1/variety/deviceList") {
            return Ok(json_ok(serde_json::json!({
                "code": 100000,
                "data": [{
                    "productSerialNo": "030002",
                    "deviceUniqueCode": "SN001",
                    "deviceName": "Desk X783",
                    "extra": { "iotId": "iot-1", "btMac": "AA:BB:CC:DD:EE:01" }
                }]
            })));
        }
        if req.url.ends_with("/client/thing/properties/set") {
            return Ok(json_ok(serde_json::json!({ "code": 200, "data": {} })));
        }
        if req.url.ends_with("/client/thing/properties/get/all") {
            let n = pt_reads_c.fetch_add(1, Ordering::SeqCst);
            let val = if n == 0 { &ee07_ok } else { &aa01_without };
            return Ok(json_ok(serde_json::json!({
                "code": 200,
                "data": { "propertyMap": { "PT_data": [{ "value": val, "time": now_ms }] } }
            })));
        }
        Ok(json_ok(serde_json::json!({ "code": 200, "data": {} })))
    });

    let api = AccountApi::new("america", AccountIdentity::App, tr.clone()).unwrap();
    api.set_session(Some(AccountSession {
        token: make_jwt(2_100_000_000),
        user_id: "user1".into(),
        country_code: "US".into(),
        expires_at: 2_100_000_000.0,
        refresh_token: "r1".into(),
    }));
    let gw = GatewayClient::from_state(tr.clone(), sample_gw_state("t1", "r1", 1))
        .unwrap()
        .with_settle(0.0);
    let charger = MatchedCharger {
        device_code: "SN001".into(),
        iot_id: "iot-1".into(),
        name: "Desk X783".into(),
        macs: vec!["AABBCCDDEE01".into()],
        online: Some(true),
        match_kind: MatchKind::Exact,
    };

    let outcome = run_wallpaper_upload(
        &api,
        &gw,
        "AA:BB:CC:DD:EE:01",
        &charger,
        &prep.stored_jpeg,
        0.0,
        0.0,
    )
    .await
    .unwrap();
    assert_eq!(outcome.wid, "A1B2C3");
    assert_eq!(outcome.stage, UploadStage::Acknowledged);
    assert!(outcome.acknowledged);
    assert!(!outcome.installed);
    assert!(outcome.error.is_empty());

    // Confirm SET 05 (apply) was NEVER sent during upload!
    let sent_set05 = tr.recorded().iter().any(|r| {
        r.body
            .as_deref()
            .and_then(|b| std::str::from_utf8(b).ok())
            .is_some_and(|s| s.contains("\"PT_data\":\"1105"))
    });
    assert!(!sent_set05, "upload must never auto-apply SET 05");

    // Ensure SOF_SET constant used cleanly in assertions
    let _ = SOF_SET;
}

#[tokio::test]
async fn account_refresh_strips_bearer_prefix_and_persists_valid_dpapi() {
    let tmp = tempfile::tempdir().unwrap();
    let fresh_jwt = make_jwt(2_100_000_000);
    let fresh_jwt_c = fresh_jwt.clone();
    let tr: Arc<dyn HttpTransport> = MockTransport::new(move |req| {
        if req.url.contains("/app/v1/user/security/refreshToken") {
            return Ok(json_ok(serde_json::json!({
                "code": 100000,
                "data": {
                    "token": format!("Bearer {fresh_jwt_c}"),
                    "refreshToken": "new_refresh_tok_2"
                }
            })));
        }
        Ok(json_ok(serde_json::json!({ "code": 100000, "data": {} })))
    });

    // Seed an expired app session so `AccountSessionManager::ensure` forces a refresh.
    let expired_rec = x783_cloud::account::session_to_record(
        AccountIdentity::App,
        "america",
        "owner@example.com",
        Some(&AccountSession {
            token: make_jwt(1_000_000_000),
            user_id: "user1".into(),
            country_code: "US".into(),
            expires_at: 1_000_000_000.0,
            refresh_token: "old_refresh_tok_1".into(),
        }),
        "",
        1,
    );
    x783_core::dpapi::AccountSessionStore::save(tmp.path(), &expired_rec).unwrap();

    let mgr = AccountSessionManager::with_retry_delay(tmp.path(), tr.clone(), 0.0);
    let managed = mgr
        .ensure(None, None, AccountIdentity::App, None)
        .await
        .expect("ensure must refresh cleanly when server returns Bearer-prefixed token");
    let sess = managed.session().expect("refreshed session");
    assert_eq!(sess.token, fresh_jwt, "Bearer prefix must be stripped");
    assert!(!sess.token.contains(' '), "stored token must not contain spaces");

    // Reload from disk with a brand-new manager: DPAPI accountstore.valid() MUST accept it!
    let reloaded = AccountSessionManager::with_retry_delay(tmp.path(), tr, 0.0);
    assert!(
        reloaded.status().signed_in,
        "persisted account-session.bin must reload cleanly without being quarantined as .unreadable"
    );
    assert!(
        !tmp.path().join("account-session.bin.unreadable").exists(),
        "valid refreshed account-session.bin must never be quarantined"
    );
}

#[tokio::test]
async fn auth_broker_proactively_refreshes_under_660s_and_isolates_eviction_from_gateway() {
    let tmp = tempfile::tempdir().unwrap();

    // Seed a valid Cloud Monitoring Link (cloud-session.bin) that must stay untouched.
    let stored_gw = StoredCloudSession {
        region: "america".into(),
        account: account_tag("america", "user1"),
        address: "AA:BB:CC:DD:EE:01".into(),
        iot_id: "iot-1".into(),
        name: "Desk X783".into(),
        device_code: "SN001".into(),
        chargers: Vec::new(),
        gateway: sample_gw_state("gw_tok_live", "gw_ref_live", 7),
    };
    CloudSessionStore::save(tmp.path(), &stored_gw.to_json_map()).unwrap();

    let now = 1_800_000_000.0;
    let short_exp = now + 400.0; // Valid (>60s) for normal ops, but < 660s for provisioning!
    let long_exp = now + 1800.0;
    let long_jwt = make_jwt(long_exp as i64);

    let seed_rec = x783_cloud::account::session_to_record(
        AccountIdentity::App,
        "america",
        "owner@example.com",
        Some(&AccountSession {
            token: make_jwt(short_exp as i64),
            user_id: "user1".into(),
            country_code: "US".into(),
            expires_at: short_exp,
            refresh_token: "acc_ref_1".into(),
        }),
        "",
        1,
    );
    x783_core::dpapi::AccountSessionStore::save(tmp.path(), &seed_rec).unwrap();

    let refresh_calls = Arc::new(AtomicUsize::new(0));
    let fail_with_100009 = Arc::new(AtomicBool::new(false));
    let rc_c = refresh_calls.clone();
    let evict_c = fail_with_100009.clone();
    let lj_c = long_jwt.clone();
    let tr: Arc<dyn HttpTransport> = MockTransport::new(move |req| {
        if req.url.contains("/app/v1/user/security/refreshToken") {
            rc_c.fetch_add(1, Ordering::SeqCst);
            if evict_c.load(Ordering::SeqCst) {
                return Ok(json_ok(serde_json::json!({
                    "code": 100009,
                    "msg": "session evicted by phone app",
                    "data": null
                })));
            }
            return Ok(json_ok(serde_json::json!({
                "code": 100000,
                "data": {
                    "token": lj_c,
                    "refreshToken": "acc_ref_2"
                }
            })));
        }
        Ok(json_ok(serde_json::json!({ "code": 100000, "data": {} })))
    });

    let mgr = AccountSessionManager::with_retry_delay(tmp.path(), tr, 0.0);
    let broker = AuthBroker::new(mgr);

    // 1. Standard AccountOperation accepts 400 s window without extra refresh.
    let m1 = broker
        .ensure_account_at(Some("america"), AuthPurpose::AccountOperation, None, now)
        .await
        .expect("400 s window is valid for AccountOperation");
    m1.sign_out();
    assert_eq!(refresh_calls.load(Ordering::SeqCst), 0);

    // 2. Provisioning proactively refreshes under 660 s so provision_live never fails preflight!
    let m2 = broker
        .ensure_account_at(Some("america"), AuthPurpose::Provisioning, None, now)
        .await
        .expect("Provisioning must proactively refresh < 660 s");
    assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
    assert!(m2.session().unwrap().expires_at - now >= 660.0);
    m2.sign_out();

    // 3. Phone-app eviction (code 100009) ends account session, keeps email hint, leaves cloud-session.bin untouched!
    fail_with_100009.store(true, Ordering::SeqCst);
    let err = broker
        .ensure_account_at(Some("america"), AuthPurpose::Provisioning, None, now + 1300.0)
        .await
        .err()
        .expect("evicted refresh must return SignInRequired");
    assert!(matches!(err, CloudError::SignInRequired { .. }));

    let snap = broker.snapshot();
    assert!(!snap.signed_in);
    assert_eq!(snap.ended, AccountEndedReason::EvictedByOtherSignIn);
    assert_eq!(snap.email, "owner@example.com");
    assert_eq!(snap.region, "america");

    // Verify Cloud Monitoring Link (cloud-session.bin) was NEVER disturbed!
    let gw_on_disk = CloudSessionStore::load(tmp.path())
        .and_then(|m| StoredCloudSession::from_json_map(&m))
        .expect("cloud-session.bin must remain intact");
    assert_eq!(gw_on_disk.gateway.token, "gw_tok_live");
    assert_eq!(gw_on_disk.gateway.generation, 7);
}

#[tokio::test]
async fn auth_broker_single_credential_sign_in_derives_gateway_and_preserves_healthy_monitoring() {
    use base64::engine::general_purpose::STANDARD;
    use rsa::pkcs8::EncodePublicKey;
    use rsa::{Pkcs1v15Encrypt, RsaPrivateKey};
    use zeroize::Zeroizing;

    let tmp = tempfile::tempdir().unwrap();

    // Real 2048-bit ephemeral RSA keypair to verify full RSA PKCS#1 v1.5 single-entry login!
    let priv_key = RsaPrivateKey::new(&mut rand::rngs::OsRng, 2048).unwrap();
    let pub_der = priv_key.to_public_key().to_public_key_der().unwrap();
    let pub_b64 = STANDARD.encode(pub_der.as_bytes());
    let priv_arc = Arc::new(priv_key);

    let login_calls = Arc::new(AtomicUsize::new(0));
    let gw_login_calls = Arc::new(AtomicUsize::new(0));
    let login_c = login_calls.clone();
    let gw_c = gw_login_calls.clone();
    let fresh_jwt = make_jwt(2_100_000_000);
    let jwt_c = fresh_jwt.clone();
    let pub_c = pub_b64.clone();

    let tr: Arc<dyn HttpTransport> = MockTransport::new(move |req| {
        if req.url.contains("/app/v1/user/security/getSidInfo") {
            return Ok(json_ok(serde_json::json!({
                "code": 100000,
                "data": { "sid": "sid-123", "publicKey": pub_c }
            })));
        }
        if req.url.contains("/app/v1/user/login/emailPasswordLogin") {
            login_c.fetch_add(1, Ordering::SeqCst);
            let body: Value = serde_json::from_slice(req.body.as_deref().unwrap()).unwrap();
            let cipher = STANDARD.decode(body["data"].as_str().unwrap()).unwrap();
            let plain = priv_arc.decrypt(Pkcs1v15Encrypt, &cipher).unwrap();
            let creds: Value = serde_json::from_slice(&plain).unwrap();
            assert_eq!(creds["email"].as_str().unwrap(), "tester@example.com");
            assert_eq!(creds["password"].as_str().unwrap(), "s3cr3t-pass!");
            return Ok(json_ok(serde_json::json!({
                "code": 100000,
                "data": {
                    "accessToken": jwt_c,
                    "refreshToken": "acc_ref_fresh",
                    "userId": "u42",
                    "countryCode": "US"
                }
            })));
        }
        if req.url.contains("/app/v1/variety/deviceList") {
            return Ok(json_ok(serde_json::json!({
                "code": 100000,
                "data": [{
                    "productSerialNo": "030002",
                    "deviceName": "Bench X783",
                    "deviceUniqueCode": "SN783001",
                    "deviceMac": "AABBCCDDEE01",
                    "iotId": "iot-bench-01",
                    "online": 1
                }]
            })));
        }
        if req.url.contains("/app/v1/variety/getAppInfo") {
            return Ok(json_ok(serde_json::json!({
                "code": 100000,
                "data": {
                    "appKey": "ak_test",
                    "appSecret": "as_test",
                    "oauthClientId": "cid_test",
                    "appGatewayDomain": "iot-test.ugreeniot.com",
                    "authFlag": "3C"
                }
            })));
        }
        if req.url.contains("/app/v1/oauth/authorize") {
            return Ok(json_ok(serde_json::json!({
                "code": 100000,
                "data": { "code": "oauth-code-99" }
            })));
        }
        if req.url.contains("/client/account/third/login") {
            gw_c.fetch_add(1, Ordering::SeqCst);
            return Ok(json_ok(serde_json::json!({
                "code": 200,
                "data": {
                    "accessToken": "iot_tok_derived_1",
                    "refreshToken": "iot_ref_derived_1",
                    "expireTime": 86400
                }
            })));
        }
        Ok(json_ok(serde_json::json!({ "code": 100000, "data": {} })))
    });

    let mgr = AccountSessionManager::with_retry_delay(tmp.path(), tr.clone(), 0.0);
    let broker = AuthBroker::new(mgr);

    // Case A: First-run (no healthy gateway) -> ONE sign-in establishes BOTH account + gateway!
    let out = broker
        .sign_in_and_link(
            "america",
            "tester@example.com",
            Zeroizing::new("s3cr3t-pass!".into()),
            None,
            false,
            true,
            tr.clone(),
            0.0,
        )
        .await
        .expect("single-entry sign_in_and_link must succeed");

    assert_eq!(login_calls.load(Ordering::SeqCst), 1);
    assert_eq!(gw_login_calls.load(Ordering::SeqCst), 1);
    assert_eq!(out.chargers.len(), 1);
    match out.gateway {
        GatewayLinkOutcome::Established { stored, .. } => {
            assert_eq!(stored.address, "AA:BB:CC:DD:EE:01");
            assert_eq!(stored.iot_id, "iot-bench-01");
            assert_eq!(stored.gateway.token, "iot_tok_derived_1");
        }
        other => panic!("expected Established gateway, got {other:?}"),
    }

    // Case B: Re-signing in for account management while Cloud Monitoring Link is ALREADY healthy
    // must NOT re-login to the gateway or disturb monitoring!
    let out2 = broker
        .sign_in_and_link(
            "america",
            "tester@example.com",
            Zeroizing::new("s3cr3t-pass!".into()),
            Some("AA:BB:CC:DD:EE:01"),
            true,
            true,
            tr.clone(),
            0.0,
        )
        .await
        .expect("re-sign-in with healthy gateway");

    assert_eq!(login_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        gw_login_calls.load(Ordering::SeqCst),
        1,
        "healthy gateway MUST NOT be re-created when re-signing into account"
    );
    assert!(matches!(out2.gateway, GatewayLinkOutcome::PreservedHealthy));
}

#[cfg(not(debug_assertions))]
#[tokio::test]
async fn release_build_hard_denies_cloud_remote_reset() {
    let tr = MockTransport::new(|_| panic!("release build must never contact network for reset"));
    let api = AccountApi::new("america", AccountIdentity::App, tr.clone()).unwrap();
    assert!(matches!(
        api.reset_device("SN001").await,
        Err(CloudError::Permission(_))
    ));
    let gw = GatewayClient::from_state(tr, sample_gw_state("t1", "r1", 1)).unwrap();
    assert!(matches!(
        gw.send_factory_reset("iot-1", || panic!("mark_sent must not fire")).await,
        Err(CloudError::Permission(_))
    ));
}

/// A write accepted while the link is up must not survive its loss: after reconnecting it may no longer be wanted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cloud_engine_never_sends_a_write_kept_over_a_connection_loss() {
    let tmp = TempDir::new().unwrap();
    let statuses = Arc::new(AtomicUsize::new(0));
    let checking = Arc::new(AtomicBool::new(false));
    let sets = Arc::new(AtomicUsize::new(0));
    let (statuses_c, checking_c, sets_c) = (statuses.clone(), checking.clone(), sets.clone());
    let now_ms = (x783_cloud::account::now_epoch_s() * 1000.0) as i64 + 5000;
    let (aa01, aa06) = (sample_aa01_hex(80, &["FCA4BD"]), sample_aa06_hex(940));
    let tr = MockTransport::new(move |req| {
        if req.url.ends_with("/client/thing/status/get") {
            // Connected, then a slow check that finds the charger offline, then connected again
            let second = statuses_c.fetch_add(1, Ordering::SeqCst) == 1;
            if second {
                checking_c.store(true, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(250));
            }
            let status = if second { 3 } else { 1 };
            return Ok(json_ok(serde_json::json!({ "code": 200, "data": { "status": status } })));
        }
        if req.url.ends_with("/client/thing/properties/set") {
            // The brightness frame for 40 %
            let frame = x783_protocol::build_brightness_frame(40, false).unwrap();
            let hex: String = frame.iter().map(|b| format!("{b:02X}")).collect();
            if String::from_utf8_lossy(req.body.as_deref().unwrap_or(&[])).to_uppercase().contains(&hex) {
                sets_c.fetch_add(1, Ordering::SeqCst);
            }
        }
        if req.url.ends_with("/client/thing/properties/get/all") {
            let val = if req.url.contains("01") { &aa01 } else { &aa06 };
            return Ok(json_ok(serde_json::json!({
                "code": 200,
                "data": { "propertyMap": { "PT_data": [{ "value": val, "time": now_ms }] } }
            })));
        }
        Ok(json_ok(serde_json::json!({ "code": 200, "data": {} })))
    });
    let stored = StoredCloudSession {
        region: "america".into(),
        account: account_tag("america", "user1"),
        address: "AA:BB:CC:DD:EE:01".into(),
        iot_id: "iot-1".into(),
        name: "Desk X783".into(),
        device_code: "SN001".into(),
        chargers: vec![],
        gateway: sample_gw_state("tok_ok", "ref_ok", 1),
    };
    CloudSessionStore::save(tmp.path(), &stored.to_json_map()).unwrap();
    let (mut engine, mut rx) = CloudEngine::new(
        tokio::runtime::Handle::current(),
        tmp.path(),
        tr,
        None,
        "AA:BB:CC:DD:EE:01",
        CloudTiming { status_every_s: 0.1, ..fast_timing() },
    );

    // Before the first connection: refused with the reason
    engine.request_brightness(60);
    let first = rx.recv().await;
    assert!(
        matches!(&first, Some(CloudEvent::WriteOutcome { stage: WriteOutcomeStage::Failed, detail, .. })
            if detail == "not sent: the charger is not connected"),
        "{first:?}"
    );
    assert!(engine.request_clock_sync().is_err());

    engine.connect();
    let (mut requested, mut lost, mut back, mut outcomes, mut clocks) = (false, false, false, Vec::new(), Vec::new());
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline && !back {
        if checking.load(Ordering::SeqCst) && !requested {
            // Still connected as far as anybody knows, so both are accepted
            requested = true;
            assert_eq!(engine.state(), ConnState::Connected);
            engine.request_brightness(40);
            assert!(engine.request_clock_sync().is_ok());
        }
        // Not a timer of the runtime: the slow check above blocks one of its two threads
        std::thread::sleep(Duration::from_millis(5));
        match rx.try_recv() {
            Ok(CloudEvent::StateChanged { state, .. }) => {
                back = lost && state == ConnState::Connected;
                lost |= requested && state == ConnState::Reconnecting;
            }
            Ok(CloudEvent::WriteOutcome { stage, detail, .. }) => outcomes.push((stage, detail)),
            Ok(CloudEvent::ClockInit(rec)) if rec.reason == "manual" => clocks.push(format!("{}: {}", rec.status, rec.detail)),
            _ => {}
        }
    }
    // Time for a kept request to be sent after all
    tokio::time::sleep(Duration::from_millis(400)).await;
    while let Ok(ev) = rx.try_recv() {
        match ev {
            CloudEvent::WriteOutcome { stage, detail, .. } => outcomes.push((stage, detail)),
            CloudEvent::ClockInit(rec) if rec.reason == "manual" => clocks.push(format!("{}: {}", rec.status, rec.detail)),
            _ => {}
        }
    }
    assert!(engine.shutdown(2.0, false));
    assert!(lost && back, "lost {lost}, back {back}");
    let expected = (WriteOutcomeStage::Failed, "not sent: the connection was interrupted".to_string());
    // The first one is the engine's own "sending" message, if it reports one
    outcomes.retain(|(stage, _)| *stage != WriteOutcomeStage::Applying);
    assert_eq!(outcomes, [expected]);
    assert_eq!(sets.load(Ordering::SeqCst), 0, "nothing was written after reconnecting");
    assert_eq!(clocks, ["failed: not sent: the connection was interrupted"], "one result, also for the clock");
}

// ----------------------------------------------------------------- Every accepted change ends in one result

/// What reaches the simulated charger, in order.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Wire {
    Status,
    Query(u8),
    Set(u8),
}

/// Decides per request, with everything that happened before it, whether it fails.
type Fault = dyn Fn(Wire, &[Wire]) -> Option<CloudError> + Send + Sync;

/// A connected engine and a charger that acknowledges and applies brightness and mode.
struct Bench {
    engine: CloudEngine,
    rx: tokio::sync::mpsc::UnboundedReceiver<CloudEvent>,
    wire: Arc<Mutex<Vec<Wire>>>,
    _tmp: TempDir,
}

impl Bench {
    async fn new(fault: impl Fn(Wire, &[Wire]) -> Option<CloudError> + Send + Sync + 'static) -> Self {
        Self::timed(fast_timing(), fault).await
    }

    async fn timed(timing: CloudTiming, fault: impl Fn(Wire, &[Wire]) -> Option<CloudError> + Send + Sync + 'static) -> Self {
        let fault: Box<Fault> = Box::new(fault);
        let wire = Arc::new(Mutex::new(Vec::new()));
        let log = wire.clone();
        let state = Mutex::new((hex::decode(sample_aa01_hex(80, &["FCA4BD"])).unwrap(), String::new()));
        let now_ms = (x783_cloud::account::now_epoch_s() * 1000.0) as i64 + 60_000;
        let tr = MockTransport::new(move |req| {
            let body: Value = serde_json::from_slice(req.body.as_deref().unwrap_or(b"{}")).unwrap_or_default();
            let mut st = state.lock().unwrap();
            let step = if req.url.ends_with("/client/thing/status/get") {
                Some(Wire::Status)
            } else if req.url.ends_with("/client/thing/properties/set") {
                let sent = hex::decode(body["params"]["items"]["PT_data"].as_str().unwrap()).unwrap();
                Some(if sent[0] == SOF_SET { Wire::Set(sent[1]) } else { Wire::Query(sent[1]) })
            } else {
                None
            };
            if let Some(step) = step {
                let mut log = log.lock().unwrap();
                let failed = fault(step, &log);
                log.push(step);
                match failed {
                    // The charger does not answer: the place for replies keeps nothing that fits
                    Some(CloudError::Busy(_)) => {
                        st.1.clear();
                        return Ok(json_ok(serde_json::json!({ "code": 200, "data": {} })));
                    }
                    Some(err) => return Err(err),
                    None => {}
                }
            }
            match step {
                Some(Wire::Status) => {
                    return Ok(json_ok(serde_json::json!({ "code": 200, "data": { "status": 1 } })));
                }
                Some(Wire::Query(cmd)) => {
                    st.1 = if cmd == 0x01 { hex::encode_upper(&st.0) } else { sample_aa06_hex(940) };
                }
                Some(Wire::Set(cmd)) => {
                    let sent = hex::decode(body["params"]["items"]["PT_data"].as_str().unwrap()).unwrap();
                    let mut data = st.0[4..st.0.len() - 2].to_vec();
                    let payload = &sent[4..sent.len() - 2];
                    match cmd {
                        0x04 => data[4..4 + payload.len()].copy_from_slice(payload),
                        0x01 => data[2] = payload[0],
                        _ => {}
                    }
                    st.0 = build_frame(SOF_QUERY, 0x01, &data).unwrap();
                    st.1 = hex::encode_upper(build_frame(SOF_SET, cmd, &[0]).unwrap());
                }
                None => {}
            }
            Ok(json_ok(serde_json::json!({
                "code": 200,
                "data": { "propertyMap": { "PT_data": [{ "value": st.1, "time": now_ms }] } }
            })))
        });
        let tmp = TempDir::new().unwrap();
        let stored = StoredCloudSession {
            region: "america".into(),
            account: account_tag("america", "user1"),
            address: "AA:BB:CC:DD:EE:01".into(),
            iot_id: "iot-1".into(),
            name: "Desk X783".into(),
            device_code: "SN001".into(),
            chargers: vec![],
            gateway: sample_gw_state("tok_ok", "ref_ok", 1),
        };
        CloudSessionStore::save(tmp.path(), &stored.to_json_map()).unwrap();
        let (mut engine, rx) = CloudEngine::new(
            tokio::runtime::Handle::current(),
            tmp.path(),
            tr,
            None,
            "AA:BB:CC:DD:EE:01",
            timing,
        );
        engine.set_cloud_mode_control_enabled(true);
        engine.connect();
        Self { engine, rx, wire, _tmp: tmp }
    }

    /// Events until one fits, and whether it came in time.
    async fn until(&mut self, mut fits: impl FnMut(&CloudEvent) -> bool) -> (Vec<CloudEvent>, bool) {
        let mut seen = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while let Ok(Some(ev)) = tokio::time::timeout_at(deadline, self.rx.recv()).await {
            seen.push(ev);
            if fits(seen.last().unwrap()) {
                return (seen, true);
            }
        }
        (seen, false)
    }

    /// Connected, and the automatic clock of the connection is done.
    async fn settled(&mut self) {
        let (seen, ok) = self.until(|e| matches!(e, CloudEvent::ClockInit(r) if r.status == "accepted")).await;
        assert!(ok, "never settled: {seen:?}");
    }

    /// Results of a change that are final, seen for a while so that a second one would be noticed.
    async fn results(&mut self) -> Vec<(String, WriteOutcomeStage, String)> {
        let mut out = Vec::new();
        let is_final = |e: &CloudEvent| matches!(e, CloudEvent::WriteOutcome { stage, .. } if *stage != WriteOutcomeStage::Applying);
        let (mut seen, _) = self.until(is_final).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        while let Ok(ev) = self.rx.try_recv() {
            seen.push(ev);
        }
        for ev in seen {
            if let CloudEvent::WriteOutcome { kind, stage, detail } = ev
                && stage != WriteOutcomeStage::Applying
            {
                out.push((kind, stage, detail));
            }
        }
        out
    }

    fn sets(&self, cmd: u8) -> usize {
        self.wire.lock().unwrap().iter().filter(|w| **w == Wire::Set(cmd)).count()
    }
}

fn errors() -> Vec<CloudError> {
    vec![
        CloudError::Network { kind: "ConnectError".into() },
        CloudError::Service { status: 503, code: 0, detail: String::new() },
        CloudError::RateLimited { code: 429 },
    ]
}

/// F11: an error at the query before a change. Nothing was sent, and that is the one result.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_error_before_a_change_ends_it_as_not_sent() {
    for err in errors() {
        let armed = Arc::new(AtomicBool::new(false));
        let (gate, what) = (armed.clone(), err.clone());
        let mut b = Bench::new(move |w, _| {
            (w == Wire::Query(0x01) && gate.swap(false, Ordering::SeqCst)).then(|| what.clone())
        })
        .await;
        b.settled().await;
        // The routine query of the state would take the fault; the engine is held while both are set
        b.engine.set_quiet(Some(QuietMode::Dark), 300.0);
        tokio::time::sleep(Duration::from_millis(200)).await;
        armed.store(true, Ordering::SeqCst);
        b.engine.request_mode_change(1, None);
        let got = b.results().await;
        assert_eq!(got.len(), 1, "{err:?}: {got:?}");
        assert_eq!((got[0].0.as_str(), got[0].1), ("mode", WriteOutcomeStage::Failed), "{got:?}");
        assert!(got[0].2.starts_with("not sent: "), "{got:?}");
        assert_eq!(b.sets(0x04), 0);
        assert!(b.engine.shutdown(2.0, false));
    }
}

/// F11: an error at the read-back. The charger may have changed, nothing is sent again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_error_after_a_change_ends_it_as_not_confirmed() {
    for err in errors() {
        for (cmd, kind) in [(0x04u8, "mode"), (0x01, "brightness")] {
            let used = AtomicBool::new(false);
            let what = err.clone();
            let mut b = Bench::new(move |w, before| {
                (w == Wire::Query(0x01) && before.contains(&Wire::Set(cmd)) && !used.swap(true, Ordering::SeqCst))
                    .then(|| what.clone())
            })
            .await;
            b.settled().await;
            if kind == "mode" {
                b.engine.request_mode_change(1, None);
            } else {
                b.engine.request_brightness(40);
            }
            let got = b.results().await;
            assert_eq!(got.len(), 1, "{err:?}: {got:?}");
            assert_eq!((got[0].0.as_str(), got[0].1), (kind, WriteOutcomeStage::Unknown), "{got:?}");
            assert!(got[0].2.starts_with("not confirmed: "), "{got:?}");
            assert_eq!(b.sets(cmd), 1, "never sent again");
            assert!(b.engine.shutdown(2.0, false));
        }
    }
}

/// F17: after an error the connection is reported again, and changes work again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_connection_is_reported_again_after_an_error() {
    for err in errors() {
        let faults = Arc::new(AtomicUsize::new(0));
        let (left, what) = (faults.clone(), err.clone());
        let mut b = Bench::new(move |_, _| {
            left.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_ok().then(|| what.clone())
        })
        .await;
        b.settled().await;
        // Two in a row: the first network error alone is a quick retry without a change of state
        faults.store(2, Ordering::SeqCst);
        let (seen, ok) = b.until(|e| matches!(e, CloudEvent::StateChanged { state: ConnState::Reconnecting, .. })).await;
        assert!(ok, "{err:?}: {seen:?}");
        let (seen, ok) = b.until(|e| matches!(e, CloudEvent::StateChanged { state: ConnState::Connected, .. })).await;
        assert!(ok, "{err:?}: never connected again, although {} events followed", seen.len());
        b.engine.request_brightness(40);
        let got = b.results().await;
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].1, WriteOutcomeStage::Confirmed, "{got:?}");
        assert_eq!(b.sets(0x06), 1, "the clock was accepted before; an error of the service is no reason to set it again");
        assert!(b.engine.shutdown(2.0, false));
    }
}

/// F16: an error while the clock is set, before it and at the sending. One result, and it is set later.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_clock_is_set_after_an_error_and_every_attempt_has_a_result() {
    for err in errors() {
        // Before: the query of the clock is the second one for the state, after the one of the connection
        let what = err.clone();
        let mut b = Bench::new(move |w, before| {
            (w == Wire::Query(0x01) && before.iter().filter(|x| **x == Wire::Query(0x01)).count() == 1).then(|| what.clone())
        })
        .await;
        let (seen, ok) = b.until(|e| matches!(e, CloudEvent::ClockInit(_))).await;
        assert!(ok, "{err:?}: no result for the clock: {seen:?}");
        let Some(CloudEvent::ClockInit(rec)) = seen.last() else { unreachable!() };
        assert_eq!(rec.status, "failed", "{rec:?}");
        assert!(rec.detail.starts_with("not sent: "), "{rec:?}");
        b.settled().await;
        assert_eq!(b.sets(0x06), 1);
        assert!(b.engine.shutdown(2.0, false));

        // At the sending: it may have arrived
        let what = err.clone();
        let mut b = Bench::new(move |w, before| {
            (w == Wire::Set(0x06) && !before.contains(&w)).then(|| what.clone())
        })
        .await;
        let (seen, ok) = b.until(|e| matches!(e, CloudEvent::ClockInit(_))).await;
        assert!(ok, "{err:?}: no result for the clock: {seen:?}");
        let Some(CloudEvent::ClockInit(rec)) = seen.last() else { unreachable!() };
        assert_eq!(rec.status, "unknown", "{rec:?}");
        assert!(rec.detail.starts_with("not confirmed: "), "{rec:?}");
        assert!(!b.engine.clock_sync_busy());
        // The connection may be interrupted by the error at any moment from here: then the request is
        // refused, or ends as not sent, and is made again as a person would
        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        loop {
            assert!(tokio::time::Instant::now() < deadline, "{err:?}: the clock is blocked");
            if b.engine.request_clock_sync().is_err() {
                tokio::time::sleep(Duration::from_millis(5)).await;
                continue;
            }
            let (seen, ok) = b.until(|e| matches!(e, CloudEvent::ClockInit(_))).await;
            assert!(ok, "{err:?}: no result for the clock: {seen:?}");
            let Some(CloudEvent::ClockInit(rec)) = seen.last() else { unreachable!() };
            if rec.status == "accepted" {
                break;
            }
            assert_eq!(rec.detail, "not sent: the connection was interrupted", "{rec:?}");
        }
        assert_eq!(b.sets(0x06), 2, "the one that was not confirmed, and the one asked for");
        assert!(b.engine.shutdown(2.0, false));
    }
}

/// Ending the connection while a change is on its way: one result, not silence.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ending_the_connection_ends_a_change_with_one_result() {
    for before_sending in [true, false] {
        let hold = Arc::new(AtomicBool::new(false));
        let held = hold.clone();
        let mut b = Bench::new(move |w, _| {
            let here = if before_sending { Wire::Query(0x01) } else { Wire::Set(0x04) };
            if w == here && held.swap(false, Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(250));
                return Some(CloudError::Cancelled);
            }
            None
        })
        .await;
        b.settled().await;
        b.engine.set_quiet(Some(QuietMode::Dark), 300.0);
        tokio::time::sleep(Duration::from_millis(200)).await;
        hold.store(true, Ordering::SeqCst);
        b.engine.request_mode_change(1, None);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(b.engine.stop_worker_async(2.0).await);
        let got = b.results().await;
        assert_eq!(got.len(), 1, "{got:?}");
        let want = if before_sending { WriteOutcomeStage::Failed } else { WriteOutcomeStage::Unknown };
        assert_eq!(got[0].1, want, "{got:?}");
    }
}

/// F13
#[tokio::test]
async fn a_session_that_cannot_be_saved_is_known_and_saved_later() {
    let tmp = tempfile::tempdir().unwrap();
    let fresh_jwt = make_jwt(2_100_000_000);
    let fresh_jwt_c = fresh_jwt.clone();
    let tr: Arc<dyn HttpTransport> = MockTransport::new(move |req| {
        if req.url.contains("/app/v1/user/security/refreshToken") {
            return Ok(json_ok(serde_json::json!({
                "code": 100000,
                "data": {
                    "token": format!("Bearer {fresh_jwt_c}"),
                    "refreshToken": "new_refresh_tok_2"
                }
            })));
        }
        Ok(json_ok(serde_json::json!({ "code": 100000, "data": {} })))
    });

    // Seed an expired app session so `AccountSessionManager::ensure` forces a refresh.
    let expired_rec = x783_cloud::account::session_to_record(
        AccountIdentity::App,
        "america",
        "owner@example.com",
        Some(&AccountSession {
            token: make_jwt(1_000_000_000),
            user_id: "user1".into(),
            country_code: "US".into(),
            expires_at: 1_000_000_000.0,
            refresh_token: "old_refresh_tok_1".into(),
        }),
        "",
        1,
    );
    x783_core::dpapi::AccountSessionStore::save(tmp.path(), &expired_rec).unwrap();

    // A folder in the place of the temporary file: nothing can be saved until it is gone
    let blocker = tmp.path().join("account-session.bin.tmp");
    std::fs::create_dir(&blocker).unwrap();
    let mgr = AccountSessionManager::with_retry_delay(tmp.path(), tr.clone(), 0.0);
    assert!(!mgr.unsaved());
    mgr.ensure(None, None, AccountIdentity::App, None).await.expect("signed in all the same");
    assert!(mgr.unsaved());
    mgr.retry_saving();
    assert!(mgr.unsaved());
    std::fs::remove_dir(&blocker).unwrap();
    mgr.retry_saving();
    assert!(!mgr.unsaved());
    let again = AccountSessionManager::with_retry_delay(tmp.path(), tr, 0.0);
    assert_eq!(again.status().expires_at, mgr.status().expires_at, "the renewed one was saved");

    // The Cloud session
    let mut b = Bench::new(|_, _| None).await;
    b.settled().await;
    let blocker = b._tmp.path().join("cloud-session.bin.tmp");
    std::fs::create_dir(&blocker).unwrap();
    b.engine.merge_account_chargers(vec![]);
    assert!(b.engine.session_unsaved());
    std::fs::remove_dir(&blocker).unwrap();
    b.engine.retry_saving_session();
    assert!(!b.engine.session_unsaved());
    assert!(b.engine.stop_worker_async(2.0).await);
}

/// The charger now and then does not answer a query (3 of 24 changes on 29 December). A question may be asked again:
/// it changes nothing. The command itself is sent once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_query_without_an_answer_is_asked_once_more_around_a_change() {
    for after_the_command in [false, true] {
        let armed = Arc::new(AtomicBool::new(false));
        let gate = armed.clone();
        let mut b = Bench::new(move |w, before| {
            let here = w == Wire::Query(0x01) && before.contains(&Wire::Set(0x01)) == after_the_command;
            (here && gate.swap(false, Ordering::SeqCst)).then(|| CloudError::Busy("silent".into()))
        })
        .await;
        b.settled().await;
        b.engine.set_quiet(Some(QuietMode::Dark), 300.0);
        tokio::time::sleep(Duration::from_millis(200)).await;
        armed.store(true, Ordering::SeqCst);
        b.engine.request_brightness(40);
        let got = b.results().await;
        assert!(!armed.load(Ordering::SeqCst), "the silence came");
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].1, WriteOutcomeStage::Confirmed, "after the command: {after_the_command}, {got:?}");
        assert_eq!(b.sets(0x01), 1, "the command is never repeated");
        assert!(b.engine.shutdown(2.0, false));
    }
}

/// A change asked for while the engine is talking must not wait until the next reading is due.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_asked_for_during_a_query_is_sent_at_once() {
    let (armed, talking) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
    let (gate, seen) = (armed.clone(), talking.clone());
    let timing = CloudTiming { state_every_s: 60.0, status_every_s: 60.0, ..fast_timing() };
    let mut b = Bench::timed(timing, move |w, _| {
        if w == Wire::Query(0x06) && gate.swap(false, Ordering::SeqCst) {
            seen.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(150));
        }
        None
    })
    .await;
    b.settled().await;
    b.engine.set_poll_interval(2.0);
    tokio::time::sleep(Duration::from_millis(300)).await;
    armed.store(true, Ordering::SeqCst);
    while !talking.load(Ordering::SeqCst) {
        // Not a timer of the runtime: the slow answer blocks one of its two threads
        std::thread::sleep(Duration::from_millis(5));
    }
    let asked = Instant::now();
    b.engine.request_brightness(40);
    let (seen, ok) = b.until(|e| matches!(e, CloudEvent::WriteOutcome { stage: WriteOutcomeStage::Confirmed, .. })).await;
    assert!(ok, "{seen:?}");
    assert!(asked.elapsed() < Duration::from_millis(1200), "it waited {:?}", asked.elapsed());
    assert!(b.engine.shutdown(2.0, false));
}
