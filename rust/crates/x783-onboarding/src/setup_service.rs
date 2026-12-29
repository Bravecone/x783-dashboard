//! Product-facing first-time provisioning service (`scan`, `survey`, `provision`, `recover`,
//! `verify_completion`, pending completion DPAPI note, and factor acquisition).
//!
//! Mirrors `onboarding/x783_onboarding/setup_service.py` and `desktop/x783_dashboard/pairing.py`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use x783_ble::{BleRadio, ScanMode};
use x783_core::dpapi::{FACTOR_FILE_NAME, dpapi_crypt};

use crate::account::{
    AccountApi, AccountContext, BindPhase, CatalogProduct, CloudDevice, LiveAccountBackend,
    OnboardingHttp, ReqwestAccountHttp, TelemetryChecker, common_headers, inventory_records,
    normalize_x783_inventory, preflight_account, reconcile_inventory,
};
use crate::authorization::open_user_confirmed_scope;
use crate::crypto::{EncryptedSession, FactorProvider, ImportedFactor};
use crate::discovery::{
    Candidate, TargetPin, choose_candidate, parse_ble_manufacturer_map, target_fingerprint,
};
use crate::error::{OnboardingError, ReviewIdentity};
use crate::framing::QUERY;
use crate::journal::{
    BindJournal, COMPLETION_KIND, IN_RUN_COMPLETION_KIND, LICENCE_COMPLETION_KIND,
    RECOVERY_VERIFIED_ABSENT, entries_cloud_verifiable, workflow_id_for,
};
use crate::official_download::{
    DownloadOpener, FactorStatus, ReqwestDownloadOpener, acquire_official, factor_status,
    import_package, set_aside_unreadable,
};
use crate::orchestrator::{
    BeforeBindHook, LATE_REPLY_WINDOW_S, LICENSE_RESULT_TIMEOUT_S, MIN_PROVISIONING_WINDOW_S,
    Onboarding, OnboardingOptions, SetupIntent, State, StateCallback, WIFI_RESULT_TIMEOUT_S,
};
use crate::payloads::{
    WifiCredentials, WifiNetwork, canonical_mac, format_colon_mac, parse_serial, parse_wifi_list,
    text_bytes,
};
use crate::transport::{
    GattTransport, OnboardingGattBackend, SecureChannel, TransportDiagnostics,
    WinRtOnboardingBackend,
};

pub const SCAN_SECONDS: f64 = 10.0;

#[derive(Clone)]
pub struct SurveyResult {
    pub address: String,
    pub mac: String,
    pub serial: String,
    pub networks: Vec<WifiNetwork>,
}

impl fmt::Debug for SurveyResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<SurveyResult redacted>")
    }
}

impl SurveyResult {
    pub fn pin(&self) -> TargetPin {
        TargetPin::new(&self.address, &self.mac, &self.serial)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingCompletion {
    pub serial: String,
    pub mac: String,
    pub address: String,
    pub region: String,
}

#[derive(Debug, Clone)]
pub struct ProvisionOutcome {
    pub device: CloudDevice,
    pub cleanup: &'static str,
    pub link: &'static str,
    pub finalization: String,
    pub diagnostics_path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoverOutcome {
    pub recovery_needed: bool,
    pub generation_opened: Option<i64>,
}

fn now_epoch_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

pub fn bounded_timeout(seconds: f64) -> Result<Duration, OnboardingError> {
    if !seconds.is_finite() || !(0.1..=60.0).contains(&seconds) {
        return Err(OnboardingError::state("invalid_hardware_timeout"));
    }
    Ok(Duration::from_secs_f64(seconds))
}

/// Listen-only passive BLE scan for advertising X783 chargers (never connects).
pub async fn scan_x783(
    radio: &dyn BleRadio,
    seconds: f64,
    cancel: CancellationToken,
) -> Result<Vec<Candidate>, OnboardingError> {
    let dur = bounded_timeout(seconds)?;
    let mut rx = radio
        .watch_advertisements(ScanMode::Passive, cancel.clone())
        .await
        .map_err(|_| OnboardingError::state("hardware_link_unusable"))?;

    let mut by_addr: BTreeMap<String, Candidate> = BTreeMap::new();
    let deadline = tokio::time::Instant::now() + dur;
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline || cancel.is_cancelled() {
            break;
        }
        let rem = deadline - now;
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            ev = tokio::time::timeout(rem, rx.recv()) => {
                match ev {
                    Ok(Some(adv)) => {
                        if let Ok(parsed) = parse_ble_manufacturer_map(&adv.address, &adv.manufacturer_data) {
                            let key = adv.address.to_ascii_uppercase();
                            by_addr.insert(key, Candidate {
                                bluetooth_address: adv.bluetooth_address,
                                advertisement: parsed,
                                rssi: adv.rssi,
                                observed_at: adv.timestamp,
                            });
                        }
                    }
                    _ => break,
                }
            }
        }
    }
    cancel.cancel();
    Ok(by_addr.into_values().collect())
}

/// Read-only BLE survey: connects, opens encrypted `AA FF` session, reads `AA 05` serial & `AA 04`
/// Wi-Fi list, and deterministically releases the COM BLE link. No `SET` frame can pass.
pub async fn survey(
    radio: &dyn BleRadio,
    candidate: &Candidate,
    provider: Arc<dyn FactorProvider>,
    timeout_s: f64,
) -> Result<SurveyResult, OnboardingError> {
    let timeout = bounded_timeout(timeout_s)?;
    let advert = &candidate.advertisement;
    let conn = radio
        .connect(candidate.bluetooth_address, &advert.address, timeout)
        .await
        .map_err(|_| OnboardingError::state("hardware_link_unusable"))?;

    let result: Result<SurveyResult, OnboardingError> = async {
        if !conn.is_connected() || !conn.address().eq_ignore_ascii_case(&advert.address) {
            return Err(OnboardingError::identity("connected_target_mismatch"));
        }
        let backend = Arc::new(WinRtOnboardingBackend::survey(conn.clone()));
        let transport = GattTransport::new(backend, timeout, true, None)?;
        let mut channel = SecureChannel::new(transport, EncryptedSession::new(provider));
        let total = timeout * 4;
        let run_res = tokio::time::timeout(total, async {
            channel.transport.open(Some(&advert.address)).await?;
            channel.authenticate().await?;
            let serial_raw = channel.request(QUERY, 5, &[0x00], Some(timeout)).await?;
            let serial = parse_serial(&serial_raw)?;
            let wifi_raw = channel.request(QUERY, 4, &[0x00], Some(timeout)).await?;
            let networks = parse_wifi_list(&wifi_raw)?;
            Ok::<SurveyResult, OnboardingError>(SurveyResult {
                address: advert.address.clone(),
                mac: advert.mac.clone(),
                serial,
                networks,
            })
        })
        .await;
        channel.session.close();
        let _ = tokio::time::timeout(timeout, channel.transport.close()).await;
        match run_res {
            Ok(inner) => inner,
            Err(_) => Err(OnboardingError::onboarding("operation_timed_out")),
        }
    }
    .await;

    let _ = tokio::time::timeout(timeout, conn.disconnect_and_release()).await;
    result
}

pub fn attempt_workflow(
    journal: &BindJournal,
    context: &AccountContext,
    serial: &str,
    mac: &str,
) -> Result<String, OnboardingError> {
    let base = workflow_id_for(&context.account_id, &context.region, serial, mac)?;
    Ok(journal.active_generation(&base).workflow)
}

pub fn write_diagnostics_file(
    path: &Path,
    diagnostics: &TransportDiagnostics,
    bind_replies: &[Value],
) -> Result<(), OnboardingError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|_| OnboardingError::state("diagnostics_write_failed"))?;
    }
    let mut doc = diagnostics
        .summary()
        .as_object()
        .cloned()
        .unwrap_or_default();
    doc.insert("schema".into(), Value::from(1));
    doc.insert("bind_replies".into(), Value::Array(bind_replies.to_vec()));
    let json_text = serde_json::to_string_pretty(&Value::Object(doc))
        .map_err(|_| OnboardingError::state("diagnostics_write_failed"))?;
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|_| OnboardingError::state("diagnostics_write_failed"))?;
    f.write_all(json_text.as_bytes())
        .and_then(|()| f.flush())
        .and_then(|()| f.sync_all())
        .map_err(|_| OnboardingError::state("diagnostics_write_failed"))
}

/// Makes the connection to the account servers of a region; writing needs a scope. Tests put their own servers here.
pub type AccountHttpFactory = Arc<
    dyn Fn(&str, Option<Arc<Mutex<crate::authorization::WriteScope>>>) -> Result<Arc<dyn OnboardingHttp>, OnboardingError>
        + Send
        + Sync,
>;

pub fn live_account_http() -> AccountHttpFactory {
    Arc::new(|region, scope| {
        let http = ReqwestAccountHttp::new(region, scope.is_some(), scope, Duration::from_secs(15), true)?;
        Ok(Arc::new(http) as Arc<dyn OnboardingHttp>)
    })
}

/// Execute one confirmed provisioning run using injected or live BLE/HTTP/telemetry adapters.
#[allow(clippy::too_many_arguments)]
pub async fn provision_with_adapters(
    survey_result: &SurveyResult,
    candidate: &Candidate,
    radio: &dyn BleRadio,
    provider: Arc<dyn FactorProvider>,
    context: &AccountContext,
    wifi: WifiCredentials,
    telemetry: Arc<dyn TelemetryChecker>,
    journal: Arc<Mutex<BindJournal>>,
    read_http: Arc<dyn OnboardingHttp>,
    make_bind_http: impl FnOnce(Arc<Mutex<crate::authorization::WriteScope>>) -> Result<Arc<dyn OnboardingHttp>, OnboardingError>,
    timeout_s: f64,
    wifi_timeout_s: Option<f64>,
    license_timeout_s: Option<f64>,
    late_reply_window: Option<Duration>,
    diagnostics_path: Option<PathBuf>,
    audit_path: Option<PathBuf>,
    on_state: Option<StateCallback>,
    now_override: Option<f64>,
) -> Result<ProvisionOutcome, OnboardingError> {
    let timeout = bounded_timeout(timeout_s)?;
    let pin = survey_result.pin();
    pin.validate()?;
    choose_candidate(std::slice::from_ref(candidate), &pin, now_override)?;
    wifi.validate()?;

    let (workflow, resolved_audit) = {
        let j = journal.lock().unwrap_or_else(|e| e.into_inner());
        if !j.durable {
            return Err(OnboardingError::state("durable_journal_required"));
        }
        let wf = attempt_workflow(&j, context, &survey_result.serial, &survey_result.mac)?;
        if !j.entries(&wf).is_empty() {
            return Err(OnboardingError::reconciliation_required(
                "previous_setup_attempt_needs_recovery",
            ));
        }
        let ap = audit_path.unwrap_or_else(|| {
            j.path
                .as_ref()
                .and_then(|p| p.parent())
                .unwrap_or_else(|| Path::new("."))
                .join("setup-audit.jsonl")
        });
        (wf, ap)
    };

    let now = now_override.unwrap_or_else(now_epoch_s);
    let preflight = match preflight_account(
        read_http.as_ref(),
        context,
        &pin,
        telemetry.as_ref(),
        true,
        now,
    )
    .await
    {
        Ok(p) => p,
        Err(err) => {
            read_http.close();
            return Err(err);
        }
    };
    if preflight.expires_at - now < MIN_PROVISIONING_WINDOW_S {
        read_http.close();
        return Err(OnboardingError::state(
            "account_window_too_short_for_provisioning",
        ));
    }

    // Re-check fresh advertisement right before consuming single-use scope.
    choose_candidate(std::slice::from_ref(candidate), &pin, now_override)?;
    let scope = {
        let j = journal.lock().unwrap_or_else(|e| e.into_inner());
        let clock_fn: Option<Box<dyn Fn() -> f64 + Send + Sync>> =
            now_override.map(|t| Box::new(move || t) as Box<dyn Fn() -> f64 + Send + Sync>);
        match open_user_confirmed_scope(
            &pin,
            &j,
            &workflow,
            wifi.clone(),
            &preflight.signaling_domain,
            resolved_audit,
            clock_fn,
        ) {
            Ok(s) => Arc::new(Mutex::new(s)),
            Err(err) => {
                read_http.close();
                return Err(err);
            }
        }
    };

    let bind_http = match make_bind_http(scope.clone()) {
        Ok(h) => h,
        Err(err) => {
            read_http.close();
            let _ = scope.lock().unwrap_or_else(|e| e.into_inner()).close();
            return Err(err);
        }
    };

    let ble_identified = Arc::new(Mutex::new(false));
    let accepted_phases = Arc::new(Mutex::new(BTreeSet::<BindPhase>::new()));
    let clock_fn: Option<Box<dyn Fn() -> f64 + Send + Sync>> =
        now_override.map(|t| Box::new(move || t) as Box<dyn Fn() -> f64 + Send + Sync>);
    let account_backend = Arc::new(LiveAccountBackend::new(
        bind_http.clone(),
        context.clone(),
        pin.clone(),
        preflight.clone(),
        telemetry,
        ble_identified.clone(),
        accepted_phases.clone(),
        true,
        clock_fn,
    )?);
    let clock_fn2: Option<Box<dyn Fn() -> f64 + Send + Sync>> =
        now_override.map(|t| Box::new(move || t) as Box<dyn Fn() -> f64 + Send + Sync>);
    let account_api = AccountApi::new(
        context.clone(),
        account_backend.clone(),
        journal.clone(),
        true,
        clock_fn2,
    )?;

    let diagnostics = TransportDiagnostics::new();
    let conn = match radio
        .connect(candidate.bluetooth_address, &pin.address, timeout)
        .await
    {
        Ok(c) => c,
        Err(_) => {
            read_http.close();
            bind_http.close();
            let _ = scope.lock().unwrap_or_else(|e| e.into_inner()).close();
            return Err(OnboardingError::state("hardware_link_unusable"));
        }
    };
    if !conn.is_connected() || !conn.address().eq_ignore_ascii_case(&pin.address) {
        let _ = conn.disconnect_and_release().await;
        read_http.close();
        bind_http.close();
        let _ = scope.lock().unwrap_or_else(|e| e.into_inner()).close();
        return Err(OnboardingError::identity("live_connected_target_mismatch"));
    }

    let gatt_backend: Arc<dyn OnboardingGattBackend> = Arc::new(WinRtOnboardingBackend::provisioning(
        conn.clone(),
        scope.clone(),
        ble_identified,
        accepted_phases,
    ));
    let transport = GattTransport::new(gatt_backend, timeout, true, Some(diagnostics.clone()))?;
    let channel = SecureChannel::new(transport, EncryptedSession::new(provider));

    let intent = SetupIntent {
        address: pin.address.clone(),
        expected_mac: pin.mac.clone(),
        expected_serial: pin.serial.clone(),
        user_id: context.account_id.clone(),
        verify_user_id: false,
        product: CatalogProduct::x783(),
        wifi: wifi.clone(),
        signaling_domain: preflight.signaling_domain.clone(),
    };

    let options = OnboardingOptions {
        step_timeout: timeout,
        wifi_timeout: Duration::from_secs_f64(
            wifi_timeout_s.unwrap_or((WIFI_RESULT_TIMEOUT_S as f64).max(timeout_s)),
        ),
        license_timeout: Duration::from_secs_f64(
            license_timeout_s.unwrap_or((LICENSE_RESULT_TIMEOUT_S as f64).max(timeout_s)),
        ),
        journal_device_writes: true,
        late_reply_window: late_reply_window.or(Some(Duration::from_secs(LATE_REPLY_WINDOW_S))),
    };

    struct LiveBeforeBind {
        ssid_target: String,
        timeout: Duration,
        backend: Arc<LiveAccountBackend>,
    }
    impl BeforeBindHook for LiveBeforeBind {
        fn before_bind<'a>(
            &'a mut self,
            ch: &'a mut SecureChannel,
            serial: &'a str,
            mac: &'a str,
        ) -> crate::transport::BoxFuture<'a, Result<(), OnboardingError>> {
            Box::pin(async move {
                let raw = ch.request(QUERY, 4, &[0x00], Some(self.timeout)).await?;
                let networks = parse_wifi_list(&raw)?;
                if !networks.iter().any(|n| n.ssid == self.ssid_target) {
                    return Err(OnboardingError::wifi("pre_bind_wifi_unavailable"));
                }
                self.backend.confirm_ble_identity(serial, mac)?;
                Ok(())
            })
        }
    }

    let mut engine = Onboarding::new(intent, channel, account_api, options, on_state)?;
    let mut before_bind = LiveBeforeBind {
        ssid_target: wifi.ssid.to_string(),
        timeout,
        backend: account_backend.clone(),
    };

    let run_res = engine
        .run(std::slice::from_ref(&candidate.advertisement), Some(&mut before_bind))
        .await;
    let complete = run_res.is_ok() && engine.state == State::Complete;
    let cleanup = engine.cleanup;

    // Disconnect COM handle deterministically.
    if tokio::time::timeout(timeout, conn.disconnect_and_release())
        .await
        .is_err()
    {
        let _ = diagnostics.record(
            "disconnect_failed",
            &[("error", Value::from("TimeoutError"))],
        );
    }
    let still_connected = conn.is_connected();
    let _ = diagnostics.record(
        "link_state",
        &[("connected", Value::from(still_connected))],
    );
    let link = if still_connected {
        "still_connected"
    } else {
        "closed"
    };

    // Finalization (Audit A01: never demotes a verified COMPLETE run).
    let mut failures: Vec<String> = Vec::new();
    read_http.close();
    bind_http.close();
    if scope.lock().unwrap_or_else(|e| e.into_inner()).close().is_err() {
        failures.push("scope_audit:error".to_string());
    }
    if let Some(ref diag_path) = diagnostics_path {
        let shapes = account_backend
            .reply_shapes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if write_diagnostics_file(diag_path, &diagnostics, &shapes).is_err() {
            failures.push("diagnostics:io".to_string());
        }
    }
    let finalization = if failures.is_empty() {
        "ok".to_string()
    } else {
        failures.join(", ")
    };

    let device = run_res?;
    if !complete {
        return Err(OnboardingError::state("onboarding_not_complete"));
    }

    // Record append-only in-run completion marker so unconfirmed() never asks later.
    {
        let j = journal.lock().unwrap_or_else(|e| e.into_inner());
        if j.all_accepted(&workflow) && !j.completed(&workflow) {
            let _ = j.add_reconciliation(
                &workflow,
                IN_RUN_COMPLETION_KIND,
                now_override.unwrap_or_else(now_epoch_s),
            );
        }
    }

    Ok(ProvisionOutcome {
        device,
        cleanup,
        link,
        finalization,
        diagnostics_path,
    })
}

/// Read-only recovery after an unfinished run + physical factory reset:
/// proves the charger is absent from the account, appends `verified_absent_after_reset`,
/// and opens the next attempt generation.
pub async fn recover(
    survey_result: &SurveyResult,
    context: &AccountContext,
    journal: &BindJournal,
    http: &dyn OnboardingHttp,
    now: Option<f64>,
) -> Result<RecoverOutcome, OnboardingError> {
    let t = now.unwrap_or_else(now_epoch_s);
    let workflow = attempt_workflow(journal, context, &survey_result.serial, &survey_result.mac)?;
    if journal.entries(&workflow).is_empty() {
        return Ok(RecoverOutcome {
            recovery_needed: false,
            generation_opened: None,
        });
    }
    let mut headers = common_headers(&context.language, context.country_code.as_deref())?;
    headers.extend(context.headers(t)?);
    let reply = http
        .request("GET", "/app/v1/variety/deviceList", headers, None)
        .await?;
    http.close();
    let records = inventory_records(&reply)?;
    let mac = canonical_mac(&survey_result.mac)?;
    let mut listed = false;
    for r in &records {
        if r.get("productSerialNo").and_then(Value::as_str) != Some("030002") {
            continue;
        }
        let d = normalize_x783_inventory(r)?;
        if d.serial == survey_result.serial || canonical_mac(&d.mac)? == mac {
            listed = true;
            break;
        }
    }
    if listed {
        return Err(OnboardingError::state(
            "charger_still_in_account_remove_it_first",
        ));
    }
    journal.add_reconciliation(&workflow, RECOVERY_VERIFIED_ABSENT, t)?;
    let mut retired: Vec<String> = journal
        .authorization_uses()
        .into_iter()
        .filter(|(_, w)| w == &workflow)
        .map(|(sha, _)| hex::encode(Sha256::digest(format!("{workflow}:{sha}").as_bytes())))
        .collect();
    if retired.is_empty() {
        retired.push(hex::encode(Sha256::digest(workflow.as_bytes())));
    }
    let fp = target_fingerprint(&survey_result.pin())?;
    let opened = journal.open_generation(&workflow, &fp, &retired, t + 1e-3)?;
    Ok(RecoverOutcome {
        recovery_needed: true,
        generation_opened: Some(opened.number),
    })
}

/// Read-only lookup of account X783s whose current attempt is Cloud-verifiable but unconfirmed.
pub async fn unconfirmed_in_account(
    context: &AccountContext,
    journal: &BindJournal,
    http: &dyn OnboardingHttp,
    now: Option<f64>,
) -> Result<Vec<CloudDevice>, OnboardingError> {
    let pending: BTreeSet<String> = journal.unconfirmed().into_iter().collect();
    if pending.is_empty() {
        return Ok(Vec::new());
    }
    let t = now.unwrap_or_else(now_epoch_s);
    let mut headers = common_headers(&context.language, context.country_code.as_deref())?;
    headers.extend(context.headers(t)?);
    let reply = http
        .request("GET", "/app/v1/variety/deviceList", headers, None)
        .await?;
    http.close();
    let records = inventory_records(&reply)?;
    let mut found = Vec::new();
    for r in &records {
        if r.get("productSerialNo").and_then(Value::as_str) != Some("030002") {
            continue;
        }
        if let Ok(d) = normalize_x783_inventory(r)
            && let Ok(wf) = attempt_workflow(journal, context, &d.serial, &d.mac)
            && pending.contains(&wf)
        {
            found.push(d);
        }
    }
    Ok(found)
}

/// Read-only Cloud completion of an attempt where all writes succeeded (or `BLE_LICENSE` was
/// uncertain due to late acknowledgement): proves exact single listing + online + fresh AA 06
/// telemetry, then appends `verified_complete_after_run` or `verified_complete_after_uncertain_licence`.
pub async fn verify_completion(
    serial: &str,
    mac: &str,
    context: &AccountContext,
    journal: &BindJournal,
    telemetry: &dyn TelemetryChecker,
    http: &dyn OnboardingHttp,
    now: Option<f64>,
) -> Result<CloudDevice, OnboardingError> {
    let t = now.unwrap_or_else(now_epoch_s);
    let workflow = attempt_workflow(journal, context, serial, mac)?;
    if !journal.cloud_verifiable(&workflow) {
        return Err(OnboardingError::state("setup_not_fully_written"));
    }
    let mut headers = common_headers(&context.language, context.country_code.as_deref())?;
    headers.extend(context.headers(t)?);
    let reply = http
        .request("GET", "/app/v1/variety/deviceList", headers, None)
        .await?;
    http.close();
    let records = inventory_records(&reply)?;
    let mut devices = Vec::new();
    for r in &records {
        if r.get("productSerialNo").and_then(Value::as_str) == Some("030002") {
            devices.push(normalize_x783_inventory(r)?);
        }
    }
    let device = reconcile_inventory(&devices, serial, mac, &CatalogProduct::x783(), None)?;
    if !telemetry.confirm_telemetry(&device).await? {
        return Err(OnboardingError::identity("cloud_telemetry_unconfirmed"));
    }
    if !journal.completed(&workflow) {
        let kind = if journal.all_accepted(&workflow) {
            COMPLETION_KIND
        } else {
            LICENCE_COMPLETION_KIND
        };
        journal.add_reconciliation(&workflow, kind, t)?;
    }
    Ok(device)
}

// ----------------------------------------------------------------------------- Provisioning directory helper (Dashboard service)
pub struct ProvisioningDir {
    pub root: PathBuf,
}

impl ProvisioningDir {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn factor_path(&self) -> PathBuf {
        self.root.join(FACTOR_FILE_NAME)
    }

    pub fn journal_path(&self) -> PathBuf {
        self.root.join("journal.sqlite")
    }

    pub fn pending_path(&self) -> PathBuf {
        self.root.join("pending-completion.dpapi")
    }

    pub fn review_needed_path(&self) -> PathBuf {
        self.root.join("review-needed.json")
    }

    pub fn runs_dir(&self) -> PathBuf {
        self.root.join("runs")
    }

    pub fn new_run_diagnostics_path(&self) -> PathBuf {
        let ts = jiff::Timestamp::now().strftime("%Y%m%dT%H%M%S");
        let mut rnd = [0u8; 3];
        rand::rngs::OsRng.fill_bytes(&mut rnd);
        self.runs_dir()
            .join(format!("setup-{ts}-{}.transport.json", hex::encode(rnd)))
    }

    pub fn open_journal(&self) -> Result<BindJournal, OnboardingError> {
        BindJournal::open(&self.journal_path())
    }

    pub fn factor_provider(&self) -> Arc<dyn FactorProvider> {
        Arc::new(ImportedFactor::new(self.factor_path()))
    }

    pub fn factor_status(&self) -> FactorStatus {
        factor_status(&self.factor_path())
    }

    pub fn replace_unreadable_factor(&self) -> Result<String, OnboardingError> {
        set_aside_unreadable(&self.factor_path(), None)
    }

    pub async fn download_factor(
        &self,
        cancel: Option<&CancellationToken>,
        progress: Option<&mut (dyn FnMut(u64, u64) + Send)>,
    ) -> Result<Map<String, Value>, OnboardingError> {
        let opener = ReqwestDownloadOpener::new();
        self.download_factor_with_opener(&opener, cancel, progress, true)
            .await
    }

    pub async fn download_factor_with_opener(
        &self,
        opener: &dyn DownloadOpener,
        cancel: Option<&CancellationToken>,
        progress: Option<&mut (dyn FnMut(u64, u64) + Send)>,
        check_netpolicy: bool,
    ) -> Result<Map<String, Value>, OnboardingError> {
        match acquire_official(
            &self.factor_path(),
            opener,
            None,
            cancel,
            progress,
            check_netpolicy,
        )
        .await
        {
            Ok(report) => Ok(report),
            Err(err) => {
                if let Some(ref review) = err.review {
                    let _ = self.write_review_needed(review);
                }
                Err(err)
            }
        }
    }

    pub fn import_factor(&self, package_path: &Path) -> Result<Map<String, Value>, OnboardingError> {
        match import_package(package_path, &self.factor_path(), None) {
            Ok(report) => Ok(report),
            Err(err) => {
                if let Some(ref review) = err.review {
                    let _ = self.write_review_needed(review);
                }
                Err(err)
            }
        }
    }

    pub fn write_review_needed(&self, review: &ReviewIdentity) -> Result<(), OnboardingError> {
        fs::create_dir_all(&self.root)
            .map_err(|_| OnboardingError::state("review_record_write_failed"))?;
        let mut obj = serde_json::to_value(review)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        let noted = jiff::tz::TimeZone::system()
            .to_datetime(jiff::Timestamp::now())
            .strftime("%Y-%m-%d %H:%M:%S")
            .to_string();
        obj.insert("noted".into(), Value::from(noted));
        let path = self.review_needed_path();
        let tmp = path.with_extension("json.tmp");
        let text = serde_json::to_string_pretty(&Value::Object(obj))
            .map_err(|_| OnboardingError::state("review_record_write_failed"))?;
        fs::write(&tmp, text).map_err(|_| OnboardingError::state("review_record_write_failed"))?;
        fs::rename(&tmp, &path)
            .map_err(|_| OnboardingError::state("review_record_write_failed"))?;
        Ok(())
    }

    /// Save DPAPI-protected `pending-completion.dpapi` (byte-compatible with Python `pairing.py`).
    pub fn save_pending_completion(
        &self,
        pending: &PendingCompletion,
    ) -> Result<(), OnboardingError> {
        fs::create_dir_all(&self.root)
            .map_err(|_| OnboardingError::state("pending_save_failed"))?;
        let raw = serde_json::to_vec(pending)
            .map_err(|_| OnboardingError::state("pending_save_failed"))?;
        let blob = dpapi_crypt(&raw, None, None, true)
            .map_err(|_| OnboardingError::state("pending_save_failed"))?;
        let target = self.pending_path();
        let tmp = target.with_extension("tmp");
        fs::write(&tmp, &*blob).map_err(|_| OnboardingError::state("pending_save_failed"))?;
        fs::rename(&tmp, &target).map_err(|_| OnboardingError::state("pending_save_failed"))?;
        Ok(())
    }

    pub fn load_pending_completion(
        &self,
        superseded_before: Option<f64>,
    ) -> Option<PendingCompletion> {
        let target = self.pending_path();
        let meta = fs::metadata(&target).ok()?;
        if let (Some(sup), Ok(mtime)) = (superseded_before, meta.modified())
            && let Ok(dur) = mtime.duration_since(UNIX_EPOCH)
            && dur.as_secs_f64() <= sup
        {
            return None;
        }
        let blob = fs::read(&target).ok()?;
        let plain = dpapi_crypt(&blob, None, None, false).ok()?;
        let parsed: PendingCompletion = serde_json::from_slice(&plain).ok()?;
        if parsed.serial.is_empty() || parsed.mac.is_empty() {
            return None;
        }
        Some(parsed)
    }

    pub fn clear_pending_completion(&self) {
        let _ = fs::remove_file(self.pending_path());
    }

    pub fn unconfirmed_setup(&self, superseded_before: Option<f64>) -> bool {
        if self.load_pending_completion(superseded_before).is_some() {
            return true;
        }
        let jpath = self.journal_path();
        if !jpath.exists() {
            return false;
        }
        let Ok(journal) = BindJournal::open(&jpath) else {
            return false;
        };
        journal.unconfirmed().into_iter().any(|w| {
            let consumed = journal.last_consumed_at(&w);
            !matches!((superseded_before, consumed), (Some(sup), Some(c)) if c <= sup)
        })
    }

    /// Read-only check: account X783s whose current journal attempt is not finished (never guesses).
    pub fn unfinished_in_account(
        &self,
        context: &AccountContext,
        listed_records: &[Map<String, Value>],
    ) -> BTreeMap<String, BTreeMap<String, String>> {
        let mut out = BTreeMap::new();
        let jpath = self.journal_path();
        if !jpath.exists() {
            return out;
        }
        let Ok(journal) = BindJournal::open(&jpath) else {
            return out;
        };
        for d in listed_records {
            if d.get("productSerialNo").and_then(Value::as_str) != Some("030002") {
                continue;
            }
            let Ok(sn_raw) = d
                .get("deviceUniqueCode")
                .and_then(Value::as_str)
                .ok_or(())
                .and_then(|s| text_bytes(s, 255, false, false).map_err(|_| ()))
            else {
                continue;
            };
            let Ok(serial) = parse_serial(&sn_raw) else {
                continue;
            };
            let Ok(mac) = d
                .get("deviceMac")
                .and_then(Value::as_str)
                .ok_or(())
                .and_then(|m| canonical_mac(m).map_err(|_| ()))
            else {
                continue;
            };
            let Ok(wf) = attempt_workflow(&journal, context, &serial, &mac) else {
                continue;
            };
            let entries = journal.entries_map(&wf);
            if entries.is_empty()
                || journal.completed(&wf)
                || entries.values().all(|v| v == "rejected")
            {
                continue;
            }
            if let Ok(addr) = format_colon_mac(&mac) {
                out.insert(addr, entries);
            }
        }
        out
    }

    /// Convenience live provisioning wrapper using `ReqwestAccountHttp` & `journal.sqlite`.
    #[allow(clippy::too_many_arguments)]
    pub async fn provision_live(
        &self,
        survey_result: &SurveyResult,
        candidate: &Candidate,
        radio: &dyn BleRadio,
        context: &AccountContext,
        wifi: WifiCredentials,
        telemetry: Arc<dyn TelemetryChecker>,
        on_state: Option<StateCallback>,
        http: &AccountHttpFactory,
    ) -> Result<ProvisionOutcome, OnboardingError> {
        let journal = Arc::new(Mutex::new(self.open_journal()?));
        let read_http = http(&context.region, None)?;
        let region_owned = context.region.clone();
        let diag_path = self.new_run_diagnostics_path();
        let res = provision_with_adapters(
            survey_result,
            candidate,
            radio,
            self.factor_provider(),
            context,
            wifi,
            telemetry,
            journal.clone(),
            read_http,
            move |scope| http(&region_owned, Some(scope)),
            30.0,
            None,
            None,
            None,
            Some(diag_path),
            None,
            on_state,
            None,
        )
        .await;

        if res.is_err() {
            let j = journal.lock().unwrap_or_else(|e| e.into_inner());
            if let Ok(wf) = attempt_workflow(&j, context, &survey_result.serial, &survey_result.mac)
            {
                let entries = j.entries_map(&wf);
                if entries_cloud_verifiable(&entries) {
                    let _ = self.save_pending_completion(&PendingCompletion {
                        serial: survey_result.serial.clone(),
                        mac: survey_result.mac.clone(),
                        address: survey_result.address.clone(),
                        region: context.region.clone(),
                    });
                }
            }
        } else {
            self.clear_pending_completion();
        }
        res
    }
}
