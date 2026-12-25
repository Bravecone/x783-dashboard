//! Dedicated lazy-created Setup & Guided Enrollment controller (Phase R5.3).
//!
//! Coordinates the adaptive 3-path setup experience backed by `AuthBroker`, `x783-ble`,
//! and `x783-onboarding`:
//! - **Path A (Cloud Fast Path):** 1 sign-in -> `deviceList` -> exact match -> live Cloud monitoring
//!   (zero BLE, zero APK download, zero Wi-Fi entry).
//! - **Path B (Offline Local Bluetooth):** Passive BLE scan -> read-only `AA 01` + `AA 06` verify ->
//!   live Bluetooth monitoring (zero internet, `netpolicy` stays offline).
//! - **Path C (Guided BLE Enrollment):** Automatic cached `factor.dpapi` check + 1-click verified
//!   official CONNECT download + manual APK import fallback -> passive BLE scan -> encrypted read-only
//!   `survey` -> Wi-Fi & explicit confirmation -> proactive `<660 s` token refresh -> non-cancellable
//!   4-stage `provision_live` -> automatic late-licence Cloud proof -> live Cloud monitoring.

use std::sync::Arc;
use std::time::{Duration, Instant};

use slint::{ModelRc, VecModel};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use x783_ble::{VerifyDeviceResult, scan_devices, verify_device};
use x783_cloud::{
    AccountChargerEntry, AccountFlowCoordinator, AuthPurpose, GatewayClient, StoredCloudSession,
    account_chargers,
};
use x783_core::config::norm_address;
use x783_core::dpapi::CloudSessionStore;
use x783_core::netpolicy;
use x783_core::transport::TransportBackend;
use x783_onboarding::{
    Candidate, CloudTelemetry, GatewayCredentials, ProvisioningDir, ReqwestAccountHttp,
    ReqwestGatewayTransport, State as OnbState, SurveyResult, WifiCredentials, WifiNetwork,
    format_colon_mac, scan_x783, survey, unconfirmed_in_account, verify_completion,
};
use x783_protocol::{DeviceKind, FoundDevice};
use zeroize::Zeroizing;

use crate::state::{AppController, build_onboarding_context, now_epoch_s};
use crate::{AccountDeviceData, SetupBleDeviceData, SetupWifiNetworkData, SetupWizardWindow};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupStep {
    Welcome = 0,
    CloudSignIn = 1,
    PathACloudList = 2,
    PathBLocalBle = 3,
    PathCScanAndMaterial = 4,
    PathCWifiConfirm = 5,
    PathCProgress = 6,
    Done = 7,
}

pub enum SetupAsyncEvent {
    CloudChargersReady {
        region: String,
        chargers: Vec<AccountChargerEntry>,
    },
    CloudSignInNeeded {
        notice: String,
        resume_provisioning: bool,
    },
    CloudSignInFailed(String),
    PathAConnected {
        stored: Box<StoredCloudSession>,
        gateway: Arc<GatewayClient>,
        chargers: Vec<AccountChargerEntry>,
        address: String,
        name: String,
    },
    PathAConnectFailed(String),
    LocalBleScanDone {
        devices: Vec<FoundDevice>,
        error: Option<String>,
    },
    LocalBleVerified {
        result: Box<VerifyDeviceResult>,
        display_name: String,
    },
    LocalBleVerifyFailed(String),
    MaterialDownloadProgress {
        downloaded: u64,
        total: u64,
    },
    MaterialDownloadDone {
        ok: bool,
        message: String,
    },
    OnbBleScanDone {
        candidates: Vec<Candidate>,
        error: Option<String>,
    },
    SurveyDone(Box<SurveyResult>),
    SurveyFailed {
        message: String,
        suggest_physical_reset: bool,
    },
    ProvisionStage(OnbState),
    ProvisionComplete {
        device_name: String,
        address: String,
        confirmed_via_late_cloud: bool,
        gateway: Option<(Box<StoredCloudSession>, Arc<GatewayClient>, Vec<AccountChargerEntry>)>,
    },
    ProvisionFailed {
        message: String,
        can_retry_wifi: bool,
        needs_reconciliation: bool,
        show_physical_reset_hint: bool,
    },
    JournalVerifyDone {
        still_pending: bool,
        message: String,
    },
}

pub struct SetupFlowState {
    pub open: bool,
    pub step: SetupStep,
    pub path_choice: i32, // 0=Cloud, 1=Local BLE
    pub busy: bool,
    pub status_text: String,
    pub error_text: String,

    // Sign-in prefill
    pub prefill_region: Option<String>,
    pub prefill_email: Option<String>,
    pub resume_provisioning_after_signin: bool,

    // Path A
    pub account_chargers: Vec<AccountChargerEntry>,
    pub selected_account_idx: usize,

    // Path B (Local BLE)
    pub local_ble_devices: Vec<FoundDevice>,
    pub selected_ble_idx: usize,
    pub ble_scanning: bool,
    pub ble_scan_cancel: Option<CancellationToken>,
    pub local_verified: Option<(VerifyDeviceResult, String)>,

    // Path C (Guided Enrollment)
    pub onb_candidates: Vec<Candidate>,
    pub material_downloading: bool,
    pub material_progress: f32,
    pub material_progress_text: String,
    pub material_download_cancel: Option<CancellationToken>,
    pub survey_candidate: Option<Candidate>,
    pub survey_result: Option<SurveyResult>,
    pub selected_wifi_idx: usize,
    pub prefill_wifi_ssid: Option<String>,

    // Step 6 (Live 4-stage progress)
    pub provisioning_locked: bool,
    pub provisioning_started: Option<Instant>,
    pub stage_states: [i32; 4], // 0=waiting, 1=active, 2=done, 3=error
    pub progress_detail: String,
    pub can_retry_wifi: bool,
    pub needs_reconciliation: bool,
    pub show_physical_reset_hint: bool,

    // Step 7 (Done)
    pub done_headline: String,
    pub done_detail: String,

    pub tx: mpsc::UnboundedSender<SetupAsyncEvent>,
    pub rx: mpsc::UnboundedReceiver<SetupAsyncEvent>,
}

impl Default for SetupFlowState {
    fn default() -> Self {
        Self::new()
    }
}

impl SetupFlowState {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            open: false,
            step: SetupStep::Welcome,
            path_choice: 0,
            busy: false,
            status_text: String::new(),
            error_text: String::new(),
            prefill_region: None,
            prefill_email: None,
            resume_provisioning_after_signin: false,
            account_chargers: Vec::new(),
            selected_account_idx: 0,
            local_ble_devices: Vec::new(),
            selected_ble_idx: 0,
            ble_scanning: false,
            ble_scan_cancel: None,
            local_verified: None,
            onb_candidates: Vec::new(),
            material_downloading: false,
            material_progress: 0.0,
            material_progress_text: String::new(),
            material_download_cancel: None,
            survey_candidate: None,
            survey_result: None,
            selected_wifi_idx: 0,
            prefill_wifi_ssid: None,
            provisioning_locked: false,
            provisioning_started: None,
            stage_states: [0; 4],
            progress_detail: String::new(),
            can_retry_wifi: false,
            needs_reconciliation: false,
            show_physical_reset_hint: false,
            done_headline: "Charger Connected".into(),
            done_detail: String::new(),
            tx,
            rx,
        }
    }

    pub fn cancel_background_tasks(&mut self) {
        if let Some(tok) = self.ble_scan_cancel.take() {
            tok.cancel();
        }
        if let Some(tok) = self.material_download_cancel.take() {
            tok.cancel();
        }
        self.ble_scanning = false;
        self.material_downloading = false;
    }

    pub fn reset_for_open(&mut self, default_region: &str, saved_email: &str) {
        self.cancel_background_tasks();
        self.open = true;
        self.step = SetupStep::Welcome;
        self.path_choice = 0;
        self.busy = false;
        self.status_text.clear();
        self.error_text.clear();
        self.prefill_region = Some(if default_region.is_empty() {
            "america".into()
        } else {
            default_region.to_string()
        });
        if !saved_email.is_empty() {
            self.prefill_email = Some(saved_email.to_string());
        }
        self.resume_provisioning_after_signin = false;
        self.selected_account_idx = 0;
        self.local_ble_devices.clear();
        self.onb_candidates.clear();
        self.selected_ble_idx = 0;
        self.local_verified = None;
        self.material_progress = 0.0;
        self.material_progress_text.clear();
        self.survey_candidate = None;
        self.survey_result = None;
        self.selected_wifi_idx = 0;
        self.prefill_wifi_ssid = None;
        self.provisioning_locked = false;
        self.provisioning_started = None;
        self.stage_states = [0; 4];
        self.progress_detail.clear();
        self.can_retry_wifi = false;
        self.needs_reconciliation = false;
        self.show_physical_reset_hint = false;
        self.done_headline = "Charger Connected".into();
        self.done_detail.clear();
    }
}

fn mask_serial(serial: &str) -> String {
    let trimmed = serial.trim();
    let count = trimmed.chars().count();
    if count <= 4 {
        return "••••".into();
    }
    let tail: String = trimmed.chars().skip(count - 4).collect();
    format!("••••{tail}")
}

fn map_onb_state_to_stages(st: OnbState) -> ([i32; 4], &'static str) {
    match st {
        OnbState::New
        | OnbState::Selected
        | OnbState::Connected
        | OnbState::Authenticated
        | OnbState::UserIdConfirmed
        | OnbState::Identified
        | OnbState::BleBindPending => ([1, 0, 0, 0], "Authenticating encrypted BLE link & registering charger in UGREEN account…"),
        OnbState::BleBound => ([2, 1, 0, 0], "Charger registered in UGREEN account; preparing Wi-Fi credentials…"),
        OnbState::WifiScanned
        | OnbState::WifiConfiguring
        | OnbState::WifiConnected
        | OnbState::ProofReceived
        | OnbState::WifiBindPending => ([2, 1, 0, 0], "Sending encrypted Wi-Fi credentials & waiting for charger to join network…"),
        OnbState::WifiBound => ([2, 2, 1, 0], "Charger joined Wi-Fi; requesting Cloud license…"),
        OnbState::LicensePending => ([2, 2, 1, 0], "Installing Cloud license on charger (waiting up to 90 s for confirmation)…"),
        OnbState::LicenseInstalled => ([2, 2, 2, 1], "Cloud license installed; reconciling account inventory…"),
        OnbState::Reconciling | OnbState::WaitingTelemetry => ([2, 2, 2, 1], "Confirming charger is online in UGREEN Cloud with fresh telemetry…"),
        OnbState::Complete => ([2, 2, 2, 2], "Charger setup verified and complete."),
        OnbState::Failed | OnbState::Cancelled | OnbState::ReconciliationRequired => {
            ([2, 3, 0, 0], "Provisioning stopped before completion.")
        }
    }
}

impl AppController {
    pub fn open_setup_flow(&mut self) {
        let snap = self.auth_broker.snapshot();
        let region = if !snap.region.is_empty() {
            snap.region
        } else {
            self.settings.cloud_region.clone()
        };
        self.pending_journal_banner =
            !self.simulated() && self.provisioning_dir().unconfirmed_setup(None);
        self.setup.reset_for_open(&region, &snap.email);
    }

    pub fn close_setup_flow(&mut self) -> bool {
        if self.setup.provisioning_locked {
            return false;
        }
        self.setup.cancel_background_tasks();
        self.setup.open = false;
        true
    }

    pub fn setup_go_back(&mut self) {
        if self.setup.busy || self.setup.provisioning_locked {
            return;
        }
        self.setup.cancel_background_tasks();
        self.setup.error_text.clear();
        self.setup.status_text.clear();
        self.setup.step = match self.setup.step {
            SetupStep::Welcome => SetupStep::Welcome,
            SetupStep::CloudSignIn => SetupStep::Welcome,
            SetupStep::PathACloudList => SetupStep::Welcome,
            SetupStep::PathBLocalBle => SetupStep::Welcome,
            SetupStep::PathCScanAndMaterial => {
                if self.setup.account_chargers.is_empty() {
                    SetupStep::Welcome
                } else {
                    SetupStep::PathACloudList
                }
            }
            SetupStep::PathCWifiConfirm => SetupStep::PathCScanAndMaterial,
            SetupStep::PathCProgress => SetupStep::PathCWifiConfirm,
            SetupStep::Done => SetupStep::Welcome,
        };
    }

    pub fn setup_choose_path_continue(&mut self, choice: i32) {
        self.setup.path_choice = choice;
        self.setup.error_text.clear();
        self.setup.status_text.clear();

        if choice == 1 {
            // Path B: Local Bluetooth Only (strictly offline — zero internet!)
            self.setup.step = SetupStep::PathBLocalBle;
            self.setup.local_verified = None;
            self.setup_start_local_ble_scan();
            return;
        }

        // Path A / C: UGREEN Cloud
        if self.simulated() {
            self.setup.account_chargers = vec![AccountChargerEntry {
                address: "AA:BB:CC:DD:EE:01".into(),
                iot_id: "demo-iot-1".into(),
                name: "Demo Nexode Pro 300W".into(),
                device_code: "DEMO783001".into(),
                online: Some(true),
            }];
            self.setup.step = SetupStep::PathACloudList;
            return;
        }

        let snap = self.auth_broker.snapshot();
        if !snap.signed_in {
            self.setup.step = SetupStep::CloudSignIn;
            return;
        }

        // Already signed in -> skip Step 1 and read account device list directly!
        self.setup.busy = true;
        self.setup.status_text = "Checking your UGREEN account for existing X783 chargers…".into();
        let broker = self.auth_broker.clone();
        let region = if !snap.region.is_empty() {
            snap.region
        } else {
            self.settings.cloud_region.clone()
        };
        let tx = self.setup.tx.clone();
        netpolicy::set_cloud_allowed(true);

        self.rt.spawn(async move {
            match broker
                .ensure_account(Some(&region), AuthPurpose::AccountOperation, None)
                .await
            {
                Ok(managed) => {
                    let res = AccountFlowCoordinator::read_devices_with_retry(&managed).await;
                    let r = managed.region().to_string();
                    managed.sign_out();
                    match res {
                        Ok(list) => {
                            let _ = tx.send(SetupAsyncEvent::CloudChargersReady {
                                region: r,
                                chargers: account_chargers(&list),
                            });
                        }
                        Err(err) if err.is_session_expired() => {
                            let _ = tx.send(SetupAsyncEvent::CloudSignInNeeded {
                                notice: "Your UGREEN account session ended (e.g. phone app sign-in). Sign in once to continue.".into(),
                                resume_provisioning: false,
                            });
                        }
                        Err(e) => {
                            let _ = tx.send(SetupAsyncEvent::CloudSignInFailed(format!(
                                "Could not read UGREEN account devices: {e}"
                            )));
                        }
                    }
                }
                Err(err) if err.is_session_expired() => {
                    let _ = tx.send(SetupAsyncEvent::CloudSignInNeeded {
                        notice: "Your UGREEN account session ended (e.g. phone app sign-in). Sign in once to continue.".into(),
                        resume_provisioning: false,
                    });
                }
                Err(e) => {
                    let _ = tx.send(SetupAsyncEvent::CloudSignInFailed(format!(
                        "Could not reach UGREEN Cloud: {e}"
                    )));
                }
            }
        });
    }

    pub fn setup_submit_cloud_sign_in(&mut self, region: String, email: String, password: String) {
        let password = Zeroizing::new(password);
        if email.trim().is_empty() || password.is_empty() {
            self.setup.error_text = "Enter both your UGREEN email and password.".into();
            return;
        }
        if self.simulated() {
            self.setup.error_text = "Sign-in is simulated in demo mode.".into();
            return;
        }
        self.setup.busy = true;
        self.setup.error_text.clear();
        self.setup.status_text = "Signing in once and checking your UGREEN account…".into();
        self.settings.cloud_region = region.clone();
        self.save_settings();

        let broker = self.auth_broker.clone();
        let tx = self.setup.tx.clone();
        let gw_tr = self
            .transport
            .as_cloud()
            .map(|c| c.gateway_transport())
            .unwrap_or_else(|| self.http_transport.clone());
        let existing_gw_healthy = self.is_cloud_gateway_healthy();
        netpolicy::set_cloud_allowed(true);

        self.rt.spawn(async move {
            // Single credential entry via AuthBroker (saves account-session.bin, discards password immediately)
            match broker
                .sign_in_and_link(
                    &region,
                    email.trim(),
                    password,
                    None,
                    existing_gw_healthy,
                    false,
                    gw_tr,
                    2.0,
                )
                .await
            {
                Ok(out) => {
                    let _ = tx.send(SetupAsyncEvent::CloudChargersReady {
                        region: out.region,
                        chargers: out.chargers,
                    });
                }
                Err(e) => {
                    let _ = tx.send(SetupAsyncEvent::CloudSignInFailed(format!(
                        "Sign-in failed: {e}"
                    )));
                }
            }
        });
    }

    pub fn setup_connect_account_charger(&mut self, idx: usize) {
        let Some(charger) = self.setup.account_chargers.get(idx).cloned() else {
            return;
        };
        if self.simulated() {
            self.ensure_profile_and_select(&charger.address, &charger.name);
            self.setup.done_headline = format!("Connected to {}", charger.name);
            self.setup.done_detail =
                "Live Cloud monitoring active (demo mode · zero Bluetooth, zero Wi-Fi entry)."
                    .into();
            self.setup.step = SetupStep::Done;
            return;
        }

        self.setup.busy = true;
        self.setup.error_text.clear();
        self.setup.status_text = format!(
            "Establishing Cloud Monitoring Link for {} (no second sign-in needed)…",
            charger.name
        );

        // If the active CloudEngine already has a healthy gateway for this exact charger, reuse it!
        if self.is_cloud_mode()
            && self
                .transport
                .as_cloud()
                .is_some_and(|c| c.is_gateway_healthy_for(&charger.address))
        {
            self.ensure_profile_and_select(&charger.address, &charger.name);
            if let Some(cloud) = self.transport.as_cloud_mut() {
                cloud.merge_account_chargers(self.setup.account_chargers.clone());
                netpolicy::set_cloud_allowed(true);
                cloud.connect();
            }
            self.setup.busy = false;
            self.setup.done_headline = format!("Connected to {}", charger.name);
            self.setup.done_detail =
                "Your existing healthy Cloud Monitoring Link is active (zero Bluetooth, zero download)."
                    .into();
            self.setup.step = SetupStep::Done;
            return;
        }

        let broker = self.auth_broker.clone();
        let region = self.settings.cloud_region.clone();
        let gw_tr = self
            .transport
            .as_cloud()
            .map(|c| c.gateway_transport())
            .unwrap_or_else(|| self.http_transport.clone());
        let tx = self.setup.tx.clone();
        netpolicy::set_cloud_allowed(true);

        self.rt.spawn(async move {
            match broker
                .establish_gateway_for_charger(Some(&region), &charger.address, gw_tr, 2.0)
                .await
            {
                Ok((stored, gateway, chargers)) => {
                    let _ = tx.send(SetupAsyncEvent::PathAConnected {
                        stored: Box::new(stored),
                        gateway,
                        chargers,
                        address: charger.address,
                        name: charger.name,
                    });
                }
                Err(err) if err.is_session_expired() => {
                    let _ = tx.send(SetupAsyncEvent::CloudSignInNeeded {
                        notice: "Sign in once to link Cloud monitoring for this charger.".into(),
                        resume_provisioning: false,
                    });
                }
                Err(e) => {
                    let _ = tx.send(SetupAsyncEvent::PathAConnectFailed(format!(
                        "Could not link Cloud monitoring: {e}"
                    )));
                }
            }
        });
    }

    /// Ensure no competing BLE probe or active BLE engine connection holds the Windows radio.
    fn release_ble_for_setup(&mut self) {
        let _ = self.ble_probe.stop(5.0);
        self.ble_probe_busy = false;
        if !self.is_cloud_mode() {
            self.transport.as_backend_mut().disconnect(None);
        }
    }

    // ------------------------------------------------------------------------- Path B: Local BLE Only
    pub fn setup_start_local_ble_scan(&mut self) {
        self.setup.cancel_background_tasks();
        self.setup.local_ble_devices.clear();
        self.setup.selected_ble_idx = 0;
        self.setup.local_verified = None;
        self.setup.error_text.clear();
        self.setup.status_text.clear();

        if self.simulated() {
            let now = now_epoch_s();
            self.setup.local_ble_devices = vec![FoundDevice {
                key: "AA:BB:CC:DD:EE:01".into(),
                address: "AA:BB:CC:DD:EE:01".into(),
                kind: DeviceKind::X783,
                name: Some("UGREEN Nexode Pro 300W (Demo)".into()),
                rssi: Some(-54),
                best_rssi: Some(-54),
                product_id: Some(0x030002),
                embedded_mac: Some("AA:BB:CC:DD:EE:01".into()),
                device_status: None,
                first_seen: now,
                last_seen: now,
                count: 1,
                addresses: vec!["AA:BB:CC:DD:EE:01".into()],
            }];
            return;
        }

        // Strict offline guarantee for Local Bluetooth path!
        netpolicy::set_cloud_allowed(false);
        self.release_ble_for_setup();

        let cancel = CancellationToken::new();
        self.setup.ble_scan_cancel = Some(cancel.clone());
        self.setup.ble_scanning = true;
        let radio = self.ble_radio.clone();
        let tx = self.setup.tx.clone();

        self.rt.spawn(async move {
            match scan_devices(radio.as_ref(), Duration::from_secs(10), cancel, |_| {}).await {
                Ok(devices) => {
                    let _ = tx.send(SetupAsyncEvent::LocalBleScanDone {
                        devices,
                        error: None,
                    });
                }
                Err(e) => {
                    let _ = tx.send(SetupAsyncEvent::LocalBleScanDone {
                        devices: Vec::new(),
                        error: Some(format!("Bluetooth scan failed: {e}")),
                    });
                }
            }
        });
    }

    pub fn setup_verify_local_ble(&mut self) {
        let Some(dev) = self.setup.local_ble_devices.get(self.setup.selected_ble_idx).cloned() else {
            return;
        };
        if !dev.selectable() {
            self.setup.error_text = format!(
                "Cannot verify {}: {}.",
                dev.address,
                dev.label()
            );
            return;
        }
        let display_name = dev
            .name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "UGREEN X783".into());
        if self.simulated() {
            let dummy = VerifyDeviceResult {
                address: dev.address.clone(),
                advertising_address: dev.address.clone(),
                mtu: 517,
                state: x783_protocol::StateSnapshot {
                    timestamp: now_epoch_s(),
                    mode_code: 0,
                    mode_label: "Adaptive".into(),
                    mode_detail: "Dynamic power allocation".into(),
                    mode_block: vec![0, 0],
                    brightness: Some(80),
                    sleep_time: Some(5),
                    mcu_version: Some(58),
                    screensaver: None,
                    raw_frame: String::new(),
                },
                ports: x783_protocol::PortSnapshot {
                    timestamp: now_epoch_s(),
                    ports: Vec::new(),
                    total_watts: 42.5,
                    raw_frame: String::new(),
                    warnings: Vec::new(),
                },
            };
            self.setup.local_verified = Some((dummy, display_name));
            return;
        }

        self.setup.cancel_background_tasks();
        self.release_ble_for_setup();
        self.setup.busy = true;
        self.setup.error_text.clear();
        self.setup.status_text = "Verifying charger safely over Bluetooth (read-only check)…".into();

        let radio = self.ble_radio.clone();
        let tx = self.setup.tx.clone();
        let addr = dev.address.clone();
        let name = display_name;
        let cancel = CancellationToken::new();

        self.rt.spawn(async move {
            match verify_device(
                radio.as_ref(),
                &addr,
                Duration::from_secs(12),
                Duration::from_secs(15),
                cancel,
            )
            .await
            {
                Ok(res) => {
                    let _ = tx.send(SetupAsyncEvent::LocalBleVerified {
                        result: Box::new(res),
                        display_name: name,
                    });
                }
                Err(e) => {
                    let _ = tx.send(SetupAsyncEvent::LocalBleVerifyFailed(format!(
                        "Read-only Bluetooth verification failed: {e}"
                    )));
                }
            }
        });
    }

    pub fn setup_finish_local_ble(&mut self) {
        let Some((res, name)) = self.setup.local_verified.clone() else {
            return;
        };
        self.ensure_profile_and_select(&res.address, &name);
        if self.is_cloud_mode() {
            self.select_transport(1);
        } else {
            netpolicy::set_cloud_allowed(false);
            self.transport.as_backend_mut().connect();
        }
        self.setup.done_headline = format!("Connected to {name} via Bluetooth");
        self.setup.done_detail =
            "Direct Local Bluetooth LE monitoring is now active (zero internet access).".into();
        self.setup.step = SetupStep::Done;
    }

    // ------------------------------------------------------------------------- Path C: Guided BLE Enrollment
    pub fn setup_enter_path_c(&mut self) {
        self.setup.cancel_background_tasks();
        self.setup.step = SetupStep::PathCScanAndMaterial;
        self.setup.error_text.clear();
        self.setup.status_text.clear();
        self.setup.onb_candidates.clear();
        self.setup.selected_ble_idx = 0;
        self.setup.survey_candidate = None;
        self.setup.survey_result = None;
        self.setup_start_onboarding_ble_scan();
    }

    pub fn setup_start_onboarding_ble_scan(&mut self) {
        if let Some(tok) = self.setup.ble_scan_cancel.take() {
            tok.cancel();
        }
        self.setup.onb_candidates.clear();
        self.setup.selected_ble_idx = 0;
        self.setup.error_text.clear();

        if self.simulated() {
            self.setup.ble_scanning = false;
            return;
        }

        self.release_ble_for_setup();
        let cancel = CancellationToken::new();
        self.setup.ble_scan_cancel = Some(cancel.clone());
        self.setup.ble_scanning = true;
        let radio = self.ble_radio.clone();
        let tx = self.setup.tx.clone();

        self.rt.spawn(async move {
            match scan_x783(radio.as_ref(), 10.0, cancel).await {
                Ok(candidates) => {
                    let _ = tx.send(SetupAsyncEvent::OnbBleScanDone {
                        candidates,
                        error: None,
                    });
                }
                Err(e) => {
                    let _ = tx.send(SetupAsyncEvent::OnbBleScanDone {
                        candidates: Vec::new(),
                        error: Some(e.friendly_message()),
                    });
                }
            }
        });
    }

    pub fn setup_rescan_ble(&mut self) {
        match self.setup.step {
            SetupStep::PathBLocalBle => self.setup_start_local_ble_scan(),
            SetupStep::PathCScanAndMaterial => self.setup_start_onboarding_ble_scan(),
            _ => {}
        }
    }

    pub fn setup_download_material(&mut self) {
        if self.setup.material_downloading || self.simulated() {
            return;
        }
        let cancel = CancellationToken::new();
        self.setup.material_download_cancel = Some(cancel.clone());
        self.setup.material_downloading = true;
        self.setup.material_progress = 0.02;
        self.setup.material_progress_text = "Contacting official UGREEN CONNECT release metadata…".into();
        self.setup.error_text.clear();

        let prov = self.provisioning_dir();
        let tx = self.setup.tx.clone();
        netpolicy::set_cloud_allowed(true);

        self.rt.spawn(async move {
            let tx_prog = tx.clone();
            let mut last_sent = Instant::now() - Duration::from_secs(1);
            let mut progress_cb = move |downloaded: u64, total: u64| {
                if last_sent.elapsed() >= Duration::from_millis(120) || (total > 0 && downloaded >= total) {
                    last_sent = Instant::now();
                    let _ = tx_prog.send(SetupAsyncEvent::MaterialDownloadProgress {
                        downloaded,
                        total,
                    });
                }
            };
            match prov.download_factor(Some(&cancel), Some(&mut progress_cb)).await {
                Ok(report) => {
                    let ver = report
                        .get("version_name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("reviewed");
                    let imp = report
                        .get("implementation")
                        .and_then(|v| v.as_str())
                        .unwrap_or("verified");
                    let _ = tx.send(SetupAsyncEvent::MaterialDownloadDone {
                        ok: true,
                        message: format!(
                            "Verified official UGREEN CONNECT {ver} ({imp}) & cached encrypted for this Windows user."
                        ),
                    });
                }
                Err(e) => {
                    let _ = tx.send(SetupAsyncEvent::MaterialDownloadDone {
                        ok: false,
                        message: format!(
                            "{} You can also use \"Import APK File…\" with a reviewed CONNECT APK (e.g. 1.7.0 / 1.5.2.0).",
                            e.friendly_message()
                        ),
                    });
                }
            }
        });
    }

    pub fn setup_cancel_material_download(&mut self) {
        if let Some(tok) = self.setup.material_download_cancel.take() {
            tok.cancel();
        }
        self.setup.material_downloading = false;
        self.setup.material_progress_text.clear();
    }

    /// The APK chosen in the file dialog of the setup window.
    pub fn setup_import_material_apk(&mut self, path: &std::path::Path) {
        if self.simulated() {
            self.setup.error_text = "Not available while telemetry is simulated.".into();
            return;
        }
        self.setup.error_text.clear();
        match self.provisioning_dir().import_factor(path) {
            Ok(report) => {
                let ver = report
                    .get("version_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("reviewed");
                let imp = report
                    .get("implementation")
                    .and_then(|v| v.as_str())
                    .unwrap_or("verified");
                self.setup.status_text = format!(
                    "Imported & verified UGREEN CONNECT {ver} ({imp}) — cached encrypted for this Windows user."
                );
            }
            Err(e) => {
                self.setup.error_text = e.friendly_message();
            }
        }
    }

    pub fn setup_reset_unreadable_material(&mut self) {
        self.setup.error_text.clear();
        match self.provisioning_dir().replace_unreadable_factor() {
            Ok(kept) => {
                self.setup.status_text =
                    format!("Unreadable cache set aside ({kept}); ready to download or import.");
            }
            Err(e) => {
                self.setup.error_text = e.friendly_message();
            }
        }
    }

    pub fn setup_run_encrypted_survey(&mut self) {
        let Some(cand) = self
            .setup
            .onb_candidates
            .get(self.setup.selected_ble_idx)
            .cloned()
        else {
            return;
        };
        if !self.provisioning_dir().factor_status().ready {
            self.setup.error_text =
                "Verify or import setup material before scanning the charger's Wi-Fi.".into();
            return;
        }
        if let Some(tok) = self.setup.ble_scan_cancel.take() {
            tok.cancel();
        }
        self.setup.ble_scanning = false;
        self.release_ble_for_setup();

        self.setup.survey_candidate = Some(cand.clone());
        self.setup.busy = true;
        self.setup.error_text.clear();
        self.setup.status_text =
            "Connecting securely over Bluetooth to read nearby 2.4 GHz Wi-Fi networks…".into();

        let radio = self.ble_radio.clone();
        let provider = self.provisioning_dir().factor_provider();
        let tx = self.setup.tx.clone();

        self.rt.spawn(async move {
            match survey(radio.as_ref(), &cand, provider, 20.0).await {
                Ok(res) => {
                    let _ = tx.send(SetupAsyncEvent::SurveyDone(Box::new(res)));
                }
                Err(e) => {
                    let suggest_reset = matches!(
                        e.code,
                        "authentication_rejected" | "challenge_failed" | "handshake_failed"
                    );
                    let _ = tx.send(SetupAsyncEvent::SurveyFailed {
                        message: e.friendly_message(),
                        suggest_physical_reset: suggest_reset,
                    });
                }
            }
        });
    }

    pub fn setup_select_wifi_network(&mut self, idx: usize) {
        self.setup.selected_wifi_idx = idx;
        if let Some(sr) = &self.setup.survey_result
            && let Some(net) = sr.networks.get(idx)
        {
            self.setup.prefill_wifi_ssid = Some(net.ssid.clone());
        }
    }

    pub fn setup_start_provisioning(&mut self, ssid: String, wifi_password: String) {
        let wifi_password = Zeroizing::new(wifi_password);
        let ssid_trimmed = ssid.trim().to_string();
        if ssid_trimmed.is_empty() {
            self.setup.error_text = "Select or enter a 2.4 GHz Wi-Fi network name.".into();
            return;
        }
        let (Some(cand), Some(sr)) = (
            self.setup.survey_candidate.clone(),
            self.setup.survey_result.clone(),
        ) else {
            self.setup.error_text = "Charger survey data missing; go back and scan again.".into();
            return;
        };

        let wifi = WifiCredentials {
            ssid: Zeroizing::new(ssid_trimmed),
            password: wifi_password,
        };
        if let Err(e) = wifi.validate() {
            self.setup.error_text = e.friendly_message();
            return;
        }

        self.release_ble_for_setup();
        self.setup.step = SetupStep::PathCProgress;
        self.setup.busy = true;
        self.setup.provisioning_locked = true;
        self.setup.provisioning_started = Some(Instant::now());
        self.setup.stage_states = [1, 0, 0, 0];
        self.setup.progress_detail =
            "Refreshing UGREEN account session (>= 11 min window) and preparing encrypted provisioning…".into();
        self.setup.error_text.clear();
        self.setup.status_text.clear();
        self.setup.can_retry_wifi = false;
        self.setup.needs_reconciliation = false;
        self.setup.show_physical_reset_hint = false;

        let broker = self.auth_broker.clone();
        let region = self.settings.cloud_region.clone();
        let radio = self.ble_radio.clone();
        let prov_root = self.paths.provisioning_dir.clone();
        let settings_dir = self.paths.settings_dir.clone();
        let gw_tr = self
            .transport
            .as_cloud()
            .map(|c| c.gateway_transport())
            .unwrap_or_else(|| self.http_transport.clone());
        let tx = self.setup.tx.clone();
        let handle = self.rt.handle().clone();
        netpolicy::set_cloud_allowed(true);

        // Run on a std thread via `handle.block_on` so `!Sync` `BindJournal` handles cleanly.
        std::thread::spawn(move || {
            handle.block_on(async move {
                // 1. Proactive `< 660 s` refresh via AuthBroker so we never fail preflight!
                let managed = match broker
                    .ensure_account(Some(&region), AuthPurpose::Provisioning, None)
                    .await
                {
                    Ok(m) => m,
                    Err(err) if err.is_session_expired() => {
                        let _ = tx.send(SetupAsyncEvent::CloudSignInNeeded {
                            notice: "Your UGREEN account session needs a fresh sign-in before provisioning can begin. Your Wi-Fi & charger choices are preserved.".into(),
                            resume_provisioning: true,
                        });
                        return;
                    }
                    Err(e) => {
                        let _ = tx.send(SetupAsyncEvent::ProvisionFailed {
                            message: format!("Could not refresh UGREEN account session: {e}"),
                            can_retry_wifi: true,
                            needs_reconciliation: false,
                            show_physical_reset_hint: false,
                        });
                        return;
                    }
                };

                let ctx = match build_onboarding_context(&managed) {
                    Ok(c) => c,
                    Err(e) => {
                        managed.sign_out();
                        let _ = tx.send(SetupAsyncEvent::ProvisionFailed {
                            message: e,
                            can_retry_wifi: true,
                            needs_reconciliation: false,
                            show_physical_reset_hint: false,
                        });
                        return;
                    }
                };

                // Obtain a gateway client for CloudTelemetry verification (reusing existing or signing in once!)
                let gw_creds = if let Some(gw_map) = CloudSessionStore::load(&settings_dir)
                    && let Ok(c) = GatewayCredentials::from_state(&gw_map, &ctx.region, now_epoch_s())
                {
                    c
                } else {
                    match GatewayClient::sign_in(managed.inner(), gw_tr.clone()).await {
                        Ok(gw) => {
                            let mut wrapper = serde_json::Map::new();
                            wrapper.insert("region".into(), serde_json::Value::String(ctx.region.clone()));
                            wrapper.insert("gateway".into(), serde_json::Value::Object(gw.export_session().to_json_map()));
                            match GatewayCredentials::from_state(&wrapper, &ctx.region, now_epoch_s()) {
                                Ok(c) => c,
                                Err(e) => {
                                    managed.sign_out();
                                    let _ = tx.send(SetupAsyncEvent::ProvisionFailed {
                                        message: e.friendly_message(),
                                        can_retry_wifi: true,
                                        needs_reconciliation: false,
                                        show_physical_reset_hint: false,
                                    });
                                    return;
                                }
                            }
                        }
                        Err(e) => {
                            managed.sign_out();
                            let _ = tx.send(SetupAsyncEvent::ProvisionFailed {
                                message: format!("Could not prepare Cloud telemetry verifier: {e}"),
                                can_retry_wifi: true,
                                needs_reconciliation: false,
                                show_physical_reset_hint: false,
                            });
                            return;
                        }
                    }
                };
                managed.sign_out();

                let gw_tx = match ReqwestGatewayTransport::new(
                    &gw_creds.origin,
                    Duration::from_secs(12),
                    true,
                ) {
                    Ok(t) => Arc::new(t),
                    Err(e) => {
                        let _ = tx.send(SetupAsyncEvent::ProvisionFailed {
                            message: e.friendly_message(),
                            can_retry_wifi: true,
                            needs_reconciliation: false,
                            show_physical_reset_hint: false,
                        });
                        return;
                    }
                };
                let telemetry: Arc<dyn x783_onboarding::TelemetryChecker> =
                    match CloudTelemetry::new(
                        gw_creds,
                        &sr.serial,
                        &sr.mac,
                        gw_tx,
                        Duration::from_secs(3),
                        12,
                        None,
                    ) {
                        Ok(t) => Arc::new(t),
                        Err(e) => {
                            let _ = tx.send(SetupAsyncEvent::ProvisionFailed {
                                message: e.friendly_message(),
                                can_retry_wifi: true,
                                needs_reconciliation: false,
                                show_physical_reset_hint: false,
                            });
                            return;
                        }
                    };

                let prov = ProvisioningDir::new(prov_root);
                let tx_st = tx.clone();
                let on_state: x783_onboarding::StateCallback = Box::new(move |st: OnbState| {
                    let _ = tx_st.send(SetupAsyncEvent::ProvisionStage(st));
                });

                match prov
                    .provision_live(
                        &sr,
                        &cand,
                        radio.as_ref(),
                        &ctx,
                        wifi,
                        telemetry.clone(),
                        Some(on_state),
                    )
                    .await
                {
                    Ok(outcome) => {
                        let addr = format_colon_mac(&outcome.device.mac)
                            .unwrap_or_else(|_| sr.address.clone());
                        let gw_bundle = broker
                            .establish_gateway_for_charger(Some(&ctx.region), &addr, gw_tr, 2.0)
                            .await
                            .ok()
                            .map(|(s, g, c)| (Box::new(s), g, c));
                        let _ = tx.send(SetupAsyncEvent::ProvisionComplete {
                            device_name: outcome.device.device_name,
                            address: addr,
                            confirmed_via_late_cloud: false,
                            gateway: gw_bundle,
                        });
                    }
                    Err(err) => {
                        // Automatic read-only Cloud completion if SET 08 licence ACK was late!
                        if let Ok(journal) = prov.open_journal()
                            && let Ok(read_http) = ReqwestAccountHttp::new(
                                &ctx.region,
                                false,
                                None,
                                Duration::from_secs(15),
                                true,
                            )
                            && let Ok(dev) = verify_completion(
                                &sr.serial,
                                &sr.mac,
                                &ctx,
                                &journal,
                                telemetry.as_ref(),
                                &read_http,
                                None,
                            )
                            .await
                        {
                            prov.clear_pending_completion();
                            let addr = format_colon_mac(&dev.mac)
                                .unwrap_or_else(|_| sr.address.clone());
                            let gw_bundle = broker
                                .establish_gateway_for_charger(Some(&ctx.region), &addr, gw_tr, 2.0)
                                .await
                                .ok()
                                .map(|(s, g, c)| (Box::new(s), g, c));
                            let _ = tx.send(SetupAsyncEvent::ProvisionComplete {
                                device_name: dev.device_name,
                                address: addr,
                                confirmed_via_late_cloud: true,
                                gateway: gw_bundle,
                            });
                            return;
                        }

                        let can_retry_wifi = matches!(
                            err.code,
                            "pre_bind_wifi_unavailable"
                                | "wifi_failed"
                                | "wifi_timeout"
                                | "invalid_wifi_credentials"
                        );
                        let needs_reconciliation = prov.unconfirmed_setup(None)
                            || err.code == "previous_setup_attempt_needs_recovery";
                        let _ = tx.send(SetupAsyncEvent::ProvisionFailed {
                            message: err.friendly_message(),
                            can_retry_wifi,
                            needs_reconciliation,
                            show_physical_reset_hint: needs_reconciliation,
                        });
                    }
                }
            });
        });
    }

    pub fn setup_retry_choose_wifi(&mut self) {
        if self.setup.provisioning_locked {
            return;
        }
        self.setup.step = SetupStep::PathCWifiConfirm;
        self.setup.error_text.clear();
        self.setup.status_text.clear();
    }

    pub fn setup_verify_journal_status(&mut self) {
        if self.simulated() {
            self.pending_journal_banner = false;
            self.setup.status_text = "No pending setup entries (demo).".into();
            return;
        }
        if !self.auth_broker.snapshot().signed_in {
            self.setup.step = SetupStep::CloudSignIn;
            self.setup.status_text =
                "Sign in to check your previous setup status read-only against UGREEN Cloud.".into();
            return;
        }
        self.setup.busy = true;
        self.setup.error_text.clear();
        self.setup.status_text = "Checking previous setup status via UGREEN Cloud (read-only)…".into();

        let broker = self.auth_broker.clone();
        let region = self.settings.cloud_region.clone();
        let prov_root = self.paths.provisioning_dir.clone();
        let settings_dir = self.paths.settings_dir.clone();
        let tx = self.setup.tx.clone();
        let handle = self.rt.handle().clone();
        netpolicy::set_cloud_allowed(true);

        std::thread::spawn(move || {
            handle.block_on(async move {
                let prov = ProvisioningDir::new(prov_root);
                let managed = match broker
                    .ensure_account(Some(&region), AuthPurpose::AccountOperation, None)
                    .await
                {
                    Ok(m) => m,
                    Err(e) => {
                        let _ = tx.send(SetupAsyncEvent::JournalVerifyDone {
                            still_pending: prov.unconfirmed_setup(None),
                            message: format!("Could not check setup status: {e}"),
                        });
                        return;
                    }
                };
                let Ok(ctx) = build_onboarding_context(&managed) else {
                    managed.sign_out();
                    let _ = tx.send(SetupAsyncEvent::JournalVerifyDone {
                        still_pending: prov.unconfirmed_setup(None),
                        message: "Account session unavailable.".into(),
                    });
                    return;
                };
                managed.sign_out();

                let Ok(journal) = prov.open_journal() else {
                    let _ = tx.send(SetupAsyncEvent::JournalVerifyDone {
                        still_pending: true,
                        message: "Could not open local provisioning journal.".into(),
                    });
                    return;
                };
                let Ok(read_http) =
                    ReqwestAccountHttp::new(&ctx.region, false, None, Duration::from_secs(15), true)
                else {
                    return;
                };

                let target = if let Some(p) = prov.load_pending_completion(None) {
                    Some((p.serial, p.mac))
                } else if let Ok(list) = unconfirmed_in_account(&ctx, &journal, &read_http, None).await {
                    list.into_iter().next().map(|d| (d.serial, d.mac))
                } else {
                    None
                };

                let Some((serial, mac)) = target else {
                    let still = prov.unconfirmed_setup(None);
                    let _ = tx.send(SetupAsyncEvent::JournalVerifyDone {
                        still_pending: still,
                        message: "No pending setup charger found in your UGREEN account. If setup stopped midway, reset the charger physically before retrying.".into(),
                    });
                    return;
                };

                let Some(gw_map) = CloudSessionStore::load(&settings_dir) else {
                    let _ = tx.send(SetupAsyncEvent::JournalVerifyDone {
                        still_pending: true,
                        message: "Connect via Path A first to establish a Cloud gateway session for read-only verification.".into(),
                    });
                    return;
                };
                let Ok(gw_creds) = GatewayCredentials::from_state(&gw_map, &ctx.region, now_epoch_s()) else {
                    return;
                };
                let Ok(gw_tx) = ReqwestGatewayTransport::new(&gw_creds.origin, Duration::from_secs(12), true) else {
                    return;
                };
                let Ok(telemetry) = CloudTelemetry::new(
                    gw_creds,
                    &serial,
                    &mac,
                    Arc::new(gw_tx),
                    Duration::from_secs(2),
                    5,
                    None,
                ) else {
                    return;
                };
                let Ok(read_http2) =
                    ReqwestAccountHttp::new(&ctx.region, false, None, Duration::from_secs(15), true)
                else {
                    return;
                };
                match verify_completion(&serial, &mac, &ctx, &journal, &telemetry, &read_http2, None).await {
                    Ok(dev) => {
                        prov.clear_pending_completion();
                        let _ = tx.send(SetupAsyncEvent::JournalVerifyDone {
                            still_pending: false,
                            message: format!(
                                "Setup confirmed via UGREEN Cloud ({} is online with fresh telemetry).",
                                dev.device_name
                            ),
                        });
                    }
                    Err(e) => {
                        let _ = tx.send(SetupAsyncEvent::JournalVerifyDone {
                            still_pending: prov.unconfirmed_setup(None),
                            message: format!("Not confirmed yet: {}", e.friendly_message()),
                        });
                    }
                }
            });
        });
    }

    pub fn drain_setup_events(&mut self) {
        let mut events = Vec::new();
        while let Ok(ev) = self.setup.rx.try_recv() {
            events.push(ev);
        }
        for ev in events {
            match ev {
                SetupAsyncEvent::CloudChargersReady { region, chargers } => {
                    self.setup.busy = false;
                    self.setup.error_text.clear();
                    self.setup.status_text.clear();
                    self.settings.cloud_region = region;
                    self.save_settings();
                    self.account_devices = self.map_account_devices(&chargers);
                    self.setup.account_chargers = chargers;
                    self.setup.selected_account_idx = 0;

                    if self.setup.resume_provisioning_after_signin {
                        self.setup.resume_provisioning_after_signin = false;
                        self.setup.step = SetupStep::PathCWifiConfirm;
                        self.setup.status_text =
                            "Account refreshed — click Set Up Charger to proceed.".into();
                    } else {
                        self.setup.step = SetupStep::PathACloudList;
                    }
                }
                SetupAsyncEvent::CloudSignInNeeded {
                    notice,
                    resume_provisioning,
                } => {
                    self.setup.busy = false;
                    self.setup.provisioning_locked = false;
                    self.setup.resume_provisioning_after_signin = resume_provisioning;
                    let snap = self.auth_broker.snapshot();
                    if !snap.email.is_empty() {
                        self.setup.prefill_email = Some(snap.email);
                    }
                    self.setup.prefill_region = Some(snap.region);
                    self.setup.status_text = notice;
                    self.setup.error_text.clear();
                    self.setup.step = SetupStep::CloudSignIn;
                }
                SetupAsyncEvent::CloudSignInFailed(msg) => {
                    self.setup.busy = false;
                    self.setup.error_text = msg;
                    self.setup.status_text.clear();
                }
                SetupAsyncEvent::PathAConnected {
                    stored,
                    gateway,
                    chargers,
                    address,
                    name,
                } => {
                    self.setup.busy = false;
                    self.setup.error_text.clear();
                    self.ensure_profile_and_select(&address, &name);
                    if !self.is_cloud_mode() {
                        self.select_transport(0);
                    }
                    if let Some(cloud) = self.transport.as_cloud_mut() {
                        let _ = cloud.install_session(*stored, gateway);
                        cloud.merge_account_chargers(chargers.clone());
                        netpolicy::set_cloud_allowed(true);
                        cloud.connect();
                    }
                    self.account_devices = self.map_account_devices(&chargers);
                    self.setup.done_headline = format!("Connected to {name}");
                    self.setup.done_detail =
                        "Live UGREEN Cloud monitoring is now active (zero Bluetooth, zero Wi-Fi entry)."
                            .into();
                    self.setup.step = SetupStep::Done;
                }
                SetupAsyncEvent::PathAConnectFailed(msg) => {
                    self.setup.busy = false;
                    self.setup.error_text = msg;
                    self.setup.status_text.clear();
                }
                SetupAsyncEvent::LocalBleScanDone { devices, error } => {
                    self.setup.ble_scanning = false;
                    self.setup.ble_scan_cancel = None;
                    self.setup.local_ble_devices = devices;
                    self.setup.selected_ble_idx = 0;
                    if let Some(err) = error {
                        self.setup.error_text = err;
                    }
                }
                SetupAsyncEvent::LocalBleVerified {
                    result,
                    display_name,
                } => {
                    self.setup.busy = false;
                    self.setup.error_text.clear();
                    self.setup.status_text.clear();
                    self.setup.local_verified = Some((*result, display_name));
                }
                SetupAsyncEvent::LocalBleVerifyFailed(msg) => {
                    self.setup.busy = false;
                    self.setup.error_text = msg;
                    self.setup.status_text.clear();
                }
                SetupAsyncEvent::MaterialDownloadProgress { downloaded, total } => {
                    if total > 0 {
                        self.setup.material_progress =
                            (downloaded as f32 / total as f32).clamp(0.02, 1.0);
                        self.setup.material_progress_text = format!(
                            "Downloading official UGREEN CONNECT package… {:.1} / {:.1} MB",
                            downloaded as f64 / (1024.0 * 1024.0),
                            total as f64 / (1024.0 * 1024.0),
                        );
                    } else {
                        self.setup.material_progress = 0.5;
                        self.setup.material_progress_text = format!(
                            "Downloading official UGREEN CONNECT package… {:.1} MB",
                            downloaded as f64 / (1024.0 * 1024.0),
                        );
                    }
                }
                SetupAsyncEvent::MaterialDownloadDone { ok, message } => {
                    self.setup.material_downloading = false;
                    self.setup.material_download_cancel = None;
                    self.setup.material_progress = if ok { 1.0 } else { 0.0 };
                    self.setup.material_progress_text.clear();
                    if ok {
                        self.setup.status_text = message;
                        self.setup.error_text.clear();
                    } else {
                        self.setup.error_text = message;
                    }
                }
                SetupAsyncEvent::OnbBleScanDone { candidates, error } => {
                    self.setup.ble_scanning = false;
                    self.setup.ble_scan_cancel = None;
                    self.setup.onb_candidates = candidates;
                    self.setup.selected_ble_idx = 0;
                    if let Some(err) = error {
                        self.setup.error_text = err;
                    }
                }
                SetupAsyncEvent::SurveyDone(mut sr) => {
                    self.setup.busy = false;
                    self.setup.error_text.clear();
                    self.setup.status_text.clear();
                    sr.networks
                        .sort_by(|a, b| b.rssi.cmp(&a.rssi).then_with(|| a.ssid.cmp(&b.ssid)));
                    let first_ssid = sr.networks.first().map(|n| n.ssid.clone());
                    self.setup.survey_result = Some(*sr);
                    self.setup.selected_wifi_idx = 0;
                    self.setup.prefill_wifi_ssid = first_ssid;
                    self.setup.step = SetupStep::PathCWifiConfirm;
                }
                SetupAsyncEvent::SurveyFailed {
                    message,
                    suggest_physical_reset,
                } => {
                    self.setup.busy = false;
                    self.setup.status_text.clear();
                    self.setup.error_text = if suggest_physical_reset {
                        format!(
                            "{message} If this charger is still bound to another Wi-Fi/account, reset it from its physical screen menu first."
                        )
                    } else {
                        message
                    };
                }
                SetupAsyncEvent::ProvisionStage(st) => {
                    let (stages, detail) = map_onb_state_to_stages(st);
                    self.setup.stage_states = stages;
                    self.setup.progress_detail = detail.into();
                }
                SetupAsyncEvent::ProvisionComplete {
                    device_name,
                    address,
                    confirmed_via_late_cloud,
                    gateway,
                } => {
                    self.setup.busy = false;
                    self.setup.provisioning_locked = false;
                    self.setup.stage_states = [2, 2, 2, 2];
                    self.pending_journal_banner = false;

                    self.ensure_profile_and_select(&address, &device_name);
                    if !self.is_cloud_mode() {
                        self.select_transport(0);
                    }
                    if let Some((stored, gw, chargers)) = gateway {
                        if let Some(cloud) = self.transport.as_cloud_mut() {
                            let _ = cloud.install_session(*stored, gw);
                            cloud.merge_account_chargers(chargers.clone());
                            netpolicy::set_cloud_allowed(true);
                            cloud.connect();
                        }
                        self.account_devices = self.map_account_devices(&chargers);
                    }

                    let elapsed = self
                        .setup
                        .provisioning_started
                        .map(|t| t.elapsed().as_secs_f64())
                        .unwrap_or(0.0);
                    self.setup.done_headline = format!("{device_name} Is Ready");
                    self.setup.done_detail = if confirmed_via_late_cloud {
                        format!(
                            "Setup confirmed via UGREEN Cloud ({elapsed:.1} s). Live Cloud monitoring is now active."
                        )
                    } else {
                        format!(
                            "Encrypted BLE enrollment completed in {elapsed:.1} s. Live UGREEN Cloud monitoring is now active."
                        )
                    };
                    self.setup.step = SetupStep::Done;
                }
                SetupAsyncEvent::ProvisionFailed {
                    message,
                    can_retry_wifi,
                    needs_reconciliation,
                    show_physical_reset_hint,
                } => {
                    self.setup.busy = false;
                    self.setup.provisioning_locked = false;
                    self.setup.error_text = message;
                    self.setup.can_retry_wifi = can_retry_wifi;
                    self.setup.needs_reconciliation = needs_reconciliation;
                    self.setup.show_physical_reset_hint = show_physical_reset_hint;
                    self.pending_journal_banner =
                        self.provisioning_dir().unconfirmed_setup(None);
                    // Mark active stage as attention
                    for s in &mut self.setup.stage_states {
                        if *s == 1 {
                            *s = 3;
                        }
                    }
                }
                SetupAsyncEvent::JournalVerifyDone {
                    still_pending,
                    message,
                } => {
                    self.setup.busy = false;
                    self.pending_journal_banner = still_pending;
                    self.setup.needs_reconciliation = still_pending;
                    self.setup.status_text = message;
                }
            }
        }
    }

    pub fn sync_setup_window(&mut self, win: &SetupWizardWindow) {
        win.set_dark(self.dark);
        win.set_build_version(format!("v{}", crate::buildinfo::APP_VERSION).into());
        win.set_window_title(
            format!(
                "Connect or Set Up Charger — {} v{}{}",
                crate::buildinfo::APP_NAME,
                crate::buildinfo::APP_VERSION,
                self.paths.instance_badge
            )
            .into(),
        );
        win.set_step(self.setup.step as i32);
        win.set_path_choice(self.setup.path_choice);
        win.set_pending_journal_exists(self.pending_journal_banner);
        win.set_busy(self.setup.busy);
        win.set_status_text(self.setup.status_text.clone().into());
        win.set_error_text(self.setup.error_text.clone().into());

        let (kicker, title, subtitle) = match self.setup.step {
            SetupStep::Welcome => (
                "CONNECT OR SET UP CHARGER",
                "How would you like to connect your X783?",
                "Connect an existing Cloud charger in seconds, enroll a brand-new charger over Bluetooth, or monitor locally offline.",
            ),
            SetupStep::CloudSignIn => (
                "UGREEN CLOUD · STEP 1",
                "Sign In to Your UGREEN Account",
                "Enter your credentials once — this signs in and links Cloud monitoring automatically.",
            ),
            SetupStep::PathACloudList => (
                "UGREEN CLOUD · CHOOSE CHARGER",
                "Select Your X783 Charger",
                "Chargers already linked to your account connect directly to Cloud with zero Bluetooth or Wi-Fi steps.",
            ),
            SetupStep::PathBLocalBle => (
                "LOCAL BLUETOOTH ONLY (OFFLINE)",
                "Find & Verify Your Nearby X783",
                "Listen-only nearby discovery followed by a safe read-only charger check with zero internet access.",
            ),
            SetupStep::PathCScanAndMaterial => (
                "GUIDED BLUETOOTH ENROLLMENT · STEP 1 OF 3",
                "Find Nearby Charger & Verify Setup Material",
                "Cached setup material is checked automatically; a one-click verified download or manual APK import is available if needed.",
            ),
            SetupStep::PathCWifiConfirm => (
                "GUIDED BLUETOOTH ENROLLMENT · STEP 2 OF 3",
                "Choose 2.4 GHz Wi-Fi & Confirm Setup",
                "Select a 2.4 GHz network seen by your charger and confirm before any data is written.",
            ),
            SetupStep::PathCProgress => (
                "GUIDED BLUETOOTH ENROLLMENT · STEP 3 OF 3",
                "Setting Up Your X783 Charger",
                "Each stage is recorded in an append-only local journal so recovery never duplicates writes.",
            ),
            SetupStep::Done => (
                "SETUP COMPLETE",
                "Your X783 Charger Is Connected",
                "Live monitoring is ready. You can open the Full Dashboard or minimize cleanly to the system tray.",
            ),
        };
        win.set_step_kicker(kicker.into());
        win.set_step_title(title.into());
        win.set_step_subtitle(subtitle.into());

        // One-shot prefills
        if let Some(reg) = self.setup.prefill_region.take() {
            win.set_region(reg.into());
        }
        if let Some(em) = self.setup.prefill_email.take() {
            win.set_email_input(em.into());
        }
        if let Some(ssid) = self.setup.prefill_wifi_ssid.take() {
            win.set_wifi_ssid_input(ssid.into());
        }

        // Path A account list
        let acc_rows: Vec<AccountDeviceData> = self.map_account_devices(&self.setup.account_chargers);
        win.set_account_chargers(ModelRc::new(VecModel::from(acc_rows)));
        win.set_selected_account_idx(self.setup.selected_account_idx as i32);

        // BLE devices (Path B or Path C)
        win.set_ble_scanning(self.setup.ble_scanning);
        win.set_selected_ble_idx(self.setup.selected_ble_idx as i32);
        let ble_rows: Vec<SetupBleDeviceData> = match self.setup.step {
            SetupStep::PathBLocalBle => self
                .setup
                .local_ble_devices
                .iter()
                .enumerate()
                .map(|(i, d)| SetupBleDeviceData {
                    name: d
                        .name
                        .clone()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| d.label())
                        .into(),
                    address: d.address.clone().into(),
                    rssi_text: d
                        .rssi
                        .map(|r| format!("{r} dBm"))
                        .unwrap_or_else(|| "—".into())
                        .into(),
                    detail_text: d.label().into(),
                    selected: i == self.setup.selected_ble_idx,
                })
                .collect(),
            _ => self
                .setup
                .onb_candidates
                .iter()
                .enumerate()
                .map(|(i, c)| SetupBleDeviceData {
                    name: format!("UGREEN X783 (Product {:06X})", c.advertisement.product_id).into(),
                    address: c.advertisement.address.clone().into(),
                    rssi_text: c
                        .rssi
                        .map(|r| format!("{r} dBm"))
                        .unwrap_or_else(|| "—".into())
                        .into(),
                    detail_text: format!(
                        "BLE v{} kind {}",
                        c.advertisement.version, c.advertisement.kind
                    )
                    .into(),
                    selected: i == self.setup.selected_ble_idx,
                })
                .collect(),
        };
        win.set_ble_devices(ModelRc::new(VecModel::from(ble_rows)));

        // Path B verification summary
        if let Some((ref res, ref name)) = self.setup.local_verified {
            win.set_local_verified(true);
            win.set_local_verify_summary(
                format!(
                    "{name} · MCU {} · {:.1} W · Brightness {}% · MTU {}",
                    res.state
                        .mcu_version
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "?".into()),
                    res.ports.total_watts,
                    res.state.brightness.unwrap_or(0),
                    res.mtu,
                )
                .into(),
            );
        } else {
            win.set_local_verified(false);
            win.set_local_verify_summary(String::new().into());
        }

        // Automatic Setup Material status
        let fst = self.provisioning_dir().factor_status();
        win.set_material_ready(fst.ready);
        win.set_material_unreadable(fst.unreadable);
        win.set_material_downloading(self.setup.material_downloading);
        win.set_material_progress(self.setup.material_progress);
        if self.setup.material_downloading {
            win.set_material_headline("Downloading & verifying official UGREEN CONNECT package…".into());
            win.set_material_detail(self.setup.material_progress_text.clone().into());
        } else if fst.ready {
            let ver = fst
                .provenance
                .get("version_name")
                .and_then(|v| v.as_str())
                .unwrap_or("reviewed");
            let imp = fst
                .provenance
                .get("implementation")
                .and_then(|v| v.as_str())
                .unwrap_or("verified");
            win.set_material_headline(
                format!("✓ Verified from official UGREEN CONNECT {ver} ({imp})").into(),
            );
            win.set_material_detail(
                "Stored securely for this Windows user — ready for encrypted Bluetooth setup.".into(),
            );
        } else if fst.unreadable {
            win.set_material_headline("Cached setup file is unreadable".into());
            win.set_material_detail(
                "Click Reset Cache (sets the old file aside safely), then Download or Import a reviewed APK.".into(),
            );
        } else {
            win.set_material_headline("Official setup material required (~80 MB download)".into());
            win.set_material_detail(
                "Downloads and verifies the official UGREEN package locally, keeps only the encrypted setup key, and deletes the APK.".into(),
            );
        }

        // Step 5: Wi-Fi & Confirmation
        if let Some(ref sr) = self.setup.survey_result {
            let rssi_str = self
                .setup
                .survey_candidate
                .as_ref()
                .and_then(|c| c.rssi)
                .map(|r| format!(" · RSSI {r} dBm"))
                .unwrap_or_default();
            win.set_matched_charger_summary(
                format!(
                    "Matched X783 ({}) · Serial {}{} · {} Wi-Fi network(s) seen",
                    norm_address(&sr.address),
                    mask_serial(&sr.serial),
                    rssi_str,
                    sr.networks.len()
                )
                .into(),
            );
            let nets: Vec<SetupWifiNetworkData> = sr
                .networks
                .iter()
                .enumerate()
                .map(|(i, n): (usize, &WifiNetwork)| SetupWifiNetworkData {
                    ssid: n.ssid.clone().into(),
                    signal_text: format!("{} dBm", n.rssi).into(),
                    security_text: if n.locked { "Secured" } else { "Open" }.into(),
                    selected: i == self.setup.selected_wifi_idx,
                })
                .collect();
            win.set_wifi_networks(ModelRc::new(VecModel::from(nets)));
            win.set_selected_wifi_idx(self.setup.selected_wifi_idx as i32);
        } else {
            win.set_matched_charger_summary(String::new().into());
            win.set_wifi_networks(ModelRc::new(VecModel::from(Vec::<SetupWifiNetworkData>::new())));
        }

        // Step 6: Live 4-stage progress
        win.set_provisioning_locked(self.setup.provisioning_locked);
        win.set_stage_1_state(self.setup.stage_states[0]);
        win.set_stage_2_state(self.setup.stage_states[1]);
        win.set_stage_3_state(self.setup.stage_states[2]);
        win.set_stage_4_state(self.setup.stage_states[3]);
        let elapsed = self
            .setup
            .provisioning_started
            .map(|t| t.elapsed().as_secs_f64())
            .unwrap_or(0.0);
        win.set_elapsed_text(format!("{elapsed:.1} s").into());
        win.set_progress_detail_text(self.setup.progress_detail.clone().into());
        win.set_can_retry_wifi(self.setup.can_retry_wifi);
        win.set_needs_reconciliation(self.setup.needs_reconciliation);
        win.set_show_physical_reset_hint(self.setup.show_physical_reset_hint);

        // Step 7: Done
        win.set_done_headline(self.setup.done_headline.clone().into());
        win.set_done_detail(self.setup.done_detail.clone().into());
    }
}
