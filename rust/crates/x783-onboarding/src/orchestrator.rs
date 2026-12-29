//! Single-use X783 provisioning state machine (`NEW -> COMPLETE`).
//!
//! Never sends `SET 0D` to X783 (`0x030002`); never retries any write after a terminal or
//! uncertain outcome; separates post-`COMPLETE` transport cleanup from verified completion.

use std::fmt;
use std::time::Duration;

use zeroize::Zeroizing;

use crate::account::{
    AccountApi, CatalogProduct, CloudDevice, build_bind_request, reconcile_inventory,
};
use crate::discovery::{OnboardingAdvertisement, select_device};
use crate::error::OnboardingError;
use crate::framing::{QUERY, SET};
use crate::payloads::{
    WifiCredentials, parse_identity_proof, parse_serial, parse_wifi_list, reconcile_proof,
    require_success, text_bytes, user_id_payload, wifi_payload,
};
use crate::transport::{BoxFuture, SecureChannel};

/// Official routing: only `0x030007` uses `SET 0D`. X783 (`0x030002`) skips it.
pub const USER_ID_PRODUCTS: &[u32] = &[0x030007];

pub const WIFI_RESULT_TIMEOUT_S: u64 = 60;
pub const LICENSE_RESULT_TIMEOUT_S: u64 = 90;
pub const MIN_PROVISIONING_WINDOW_S: f64 = 480.0;
pub const LATE_REPLY_WINDOW_S: u64 = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    New,
    Selected,
    Connected,
    Authenticated,
    UserIdConfirmed,
    Identified,
    BleBindPending,
    BleBound,
    WifiScanned,
    WifiConfiguring,
    WifiConnected,
    ProofReceived,
    WifiBindPending,
    WifiBound,
    LicensePending,
    LicenseInstalled,
    Reconciling,
    WaitingTelemetry,
    Complete,
    Failed,
    Cancelled,
    ReconciliationRequired,
}

impl State {
    pub const fn name(self) -> &'static str {
        match self {
            Self::New => "NEW",
            Self::Selected => "SELECTED",
            Self::Connected => "CONNECTED",
            Self::Authenticated => "AUTHENTICATED",
            Self::UserIdConfirmed => "USER_ID_CONFIRMED",
            Self::Identified => "IDENTIFIED",
            Self::BleBindPending => "BLE_BIND_PENDING",
            Self::BleBound => "BLE_BOUND",
            Self::WifiScanned => "WIFI_SCANNED",
            Self::WifiConfiguring => "WIFI_CONFIGURING",
            Self::WifiConnected => "WIFI_CONNECTED",
            Self::ProofReceived => "PROOF_RECEIVED",
            Self::WifiBindPending => "WIFI_BIND_PENDING",
            Self::WifiBound => "WIFI_BOUND",
            Self::LicensePending => "LICENSE_PENDING",
            Self::LicenseInstalled => "LICENSE_INSTALLED",
            Self::Reconciling => "RECONCILING",
            Self::WaitingTelemetry => "WAITING_TELEMETRY",
            Self::Complete => "COMPLETE",
            Self::Failed => "FAILED",
            Self::Cancelled => "CANCELLED",
            Self::ReconciliationRequired => "RECONCILIATION_REQUIRED",
        }
    }

    fn expected_next(self) -> Option<Self> {
        match self {
            Self::New => Some(Self::Selected),
            Self::Selected => Some(Self::Connected),
            Self::Connected => Some(Self::Authenticated),
            Self::Authenticated => Some(Self::UserIdConfirmed),
            Self::UserIdConfirmed => Some(Self::Identified),
            Self::Identified => Some(Self::BleBindPending),
            Self::BleBindPending => Some(Self::BleBound),
            Self::BleBound => Some(Self::WifiScanned),
            Self::WifiScanned => Some(Self::WifiConfiguring),
            Self::WifiConfiguring => Some(Self::WifiConnected),
            Self::WifiConnected => Some(Self::ProofReceived),
            Self::ProofReceived => Some(Self::WifiBindPending),
            Self::WifiBindPending => Some(Self::WifiBound),
            Self::WifiBound => Some(Self::LicensePending),
            Self::LicensePending => Some(Self::LicenseInstalled),
            Self::LicenseInstalled => Some(Self::Reconciling),
            Self::Reconciling => Some(Self::WaitingTelemetry),
            Self::WaitingTelemetry => Some(Self::Complete),
            _ => None,
        }
    }
}

#[derive(Clone)]
pub struct SetupIntent {
    pub address: String,
    pub expected_mac: String,
    pub expected_serial: String,
    pub user_id: Zeroizing<String>,
    pub verify_user_id: bool,
    pub product: CatalogProduct,
    pub wifi: WifiCredentials,
    pub signaling_domain: String,
}

impl fmt::Debug for SetupIntent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<SetupIntent redacted>")
    }
}

pub type StateCallback = Box<dyn FnMut(State) + Send>;

pub trait BeforeBindHook: Send {
    fn before_bind<'a>(
        &'a mut self,
        channel: &'a mut SecureChannel,
        serial: &'a str,
        mac: &'a str,
    ) -> BoxFuture<'a, Result<(), OnboardingError>>;
}

pub struct OnboardingOptions {
    pub step_timeout: Duration,
    pub wifi_timeout: Duration,
    pub license_timeout: Duration,
    pub journal_device_writes: bool,
    pub late_reply_window: Option<Duration>,
}

impl Default for OnboardingOptions {
    fn default() -> Self {
        Self {
            step_timeout: Duration::from_secs(30),
            wifi_timeout: Duration::from_secs(WIFI_RESULT_TIMEOUT_S),
            license_timeout: Duration::from_secs(LICENSE_RESULT_TIMEOUT_S),
            journal_device_writes: true,
            late_reply_window: Some(Duration::from_secs(LATE_REPLY_WINDOW_S)),
        }
    }
}

pub struct Onboarding {
    pub intent: SetupIntent,
    pub channel: SecureChannel,
    pub account: AccountApi,
    pub options: OnboardingOptions,
    pub state: State,
    pub history: Vec<State>,
    pub workflow: String,
    pub cleanup: &'static str,
    on_state: Option<StateCallback>,
}

impl Onboarding {
    pub fn new(
        intent: SetupIntent,
        channel: SecureChannel,
        account: AccountApi,
        options: OnboardingOptions,
        on_state: Option<StateCallback>,
    ) -> Result<Self, OnboardingError> {
        if options.step_timeout.is_zero()
            || options.wifi_timeout.is_zero()
            || options.license_timeout.is_zero()
        {
            return Err(OnboardingError::state("invalid_timeout"));
        }
        if options.journal_device_writes
            && !account
                .journal
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .durable
        {
            return Err(OnboardingError::state(
                "live_device_requires_durable_journal",
            ));
        }
        let workflow = account.workflow_id(&intent.expected_serial, &intent.expected_mac)?;
        Ok(Self {
            intent,
            channel,
            account,
            options,
            state: State::New,
            history: vec![State::New],
            workflow,
            cleanup: "ok",
            on_state,
        })
    }

    fn transition(&mut self, next: State) -> Result<(), OnboardingError> {
        if self.state.expected_next() != Some(next) {
            return Err(OnboardingError::state("invalid_onboarding_transition"));
        }
        self.state = next;
        self.history.push(next);
        if let Some(cb) = self.on_state.as_mut() {
            cb(next);
        }
        Ok(())
    }

    fn stop(&mut self, cancelled: bool) {
        let entries = self
            .account
            .journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries(&self.workflow);
        let state = if entries
            .iter()
            .any(|e| matches!(e.status.as_str(), "accepted" | "uncertain"))
        {
            State::ReconciliationRequired
        } else if cancelled {
            State::Cancelled
        } else {
            State::Failed
        };
        self.state = state;
        self.history.push(state);
    }

    async fn run_inner(
        &mut self,
        candidates: &[OnboardingAdvertisement],
        before_bind: Option<&mut dyn BeforeBindHook>,
    ) -> Result<CloudDevice, OnboardingError> {
        if !self
            .account
            .journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries(&self.workflow)
            .is_empty()
        {
            self.state = State::ReconciliationRequired;
            self.history.push(self.state);
            return Err(OnboardingError::reconciliation_required(
                "prior_bind_requires_reconciliation",
            ));
        }

        self.intent.wifi.validate()?;
        parse_serial(&text_bytes(&self.intent.expected_serial, 255, false, false)?)?;
        text_bytes(&self.intent.signaling_domain, 255, false, true)?;
        // Validate existing account session before any BLE activity.
        let _ = self.account.context.headers(self.account.now())?;

        let selected = select_device(
            candidates,
            &self.intent.address,
            &self.intent.expected_mac,
        )?
        .clone();
        let expected_serial_no = format!("{:06X}", selected.product_id);
        if self.intent.product.product_id != selected.product_id
            || !self
                .intent
                .product
                .serial_no
                .eq_ignore_ascii_case(&expected_serial_no)
        {
            return Err(OnboardingError::identity("catalog_product_mismatch"));
        }
        self.transition(State::Selected)?;

        let step_t = self.options.step_timeout;
        tokio::time::timeout(step_t, self.channel.transport.open(Some(&selected.address)))
            .await
            .map_err(|_| OnboardingError::onboarding("operation_timed_out"))??;
        self.transition(State::Connected)?;

        tokio::time::timeout(step_t, self.channel.authenticate())
            .await
            .map_err(|_| OnboardingError::onboarding("operation_timed_out"))??;
        self.transition(State::Authenticated)?;

        if USER_ID_PRODUCTS.contains(&self.intent.product.product_id) {
            let uid_payload =
                user_id_payload(&self.intent.user_id, self.intent.verify_user_id)?;
            if self.options.journal_device_writes {
                self.account
                    .journal
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .reserve(&self.workflow, "BLE_USER_ID", &uid_payload)?;
            }
            let reply = tokio::time::timeout(
                step_t,
                self.channel.request(SET, 13, &uid_payload, Some(step_t)),
            )
            .await
            .map_err(|_| OnboardingError::onboarding("operation_timed_out"))??;
            require_success(&reply)?;
            if self.options.journal_device_writes {
                self.account
                    .journal
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .record(&self.workflow, "BLE_USER_ID", "accepted")?;
            }
        }
        self.transition(State::UserIdConfirmed)?;

        let serial_raw = tokio::time::timeout(
            step_t,
            self.channel.request(QUERY, 5, &[0x00], Some(step_t)),
        )
        .await
        .map_err(|_| OnboardingError::onboarding("operation_timed_out"))??;
        let serial = parse_serial(&serial_raw)?;
        if serial != self.intent.expected_serial {
            return Err(OnboardingError::identity("selected_serial_mismatch"));
        }
        self.transition(State::Identified)?;

        if let Some(hook) = before_bind {
            tokio::time::timeout(step_t, hook.before_bind(&mut self.channel, &serial, &selected.mac))
                .await
                .map_err(|_| OnboardingError::onboarding("operation_timed_out"))??;
        }
        self.transition(State::BleBindPending)?;

        let bind1_req = build_bind_request(
            &self.intent.product,
            &serial,
            &selected.address,
            None,
        )?;
        let initial = tokio::time::timeout(step_t, self.account.bind(&self.workflow, &bind1_req))
            .await
            .map_err(|_| OnboardingError::onboarding("operation_timed_out"))??;
        self.transition(State::BleBound)?;

        // Official flow refreshes inventory after early bind (not final confirmation).
        let _ = tokio::time::timeout(step_t, self.account.inventory())
            .await
            .map_err(|_| OnboardingError::onboarding("operation_timed_out"))??;

        let networks_raw = tokio::time::timeout(
            step_t,
            self.channel.request(QUERY, 4, &[0x00], Some(step_t)),
        )
        .await
        .map_err(|_| OnboardingError::onboarding("operation_timed_out"))??;
        let networks = parse_wifi_list(&networks_raw)?;
        self.transition(State::WifiScanned)?;

        if !networks.iter().any(|v| v.ssid == *self.intent.wifi.ssid) {
            return Err(OnboardingError::wifi("selected_wifi_unavailable"));
        }
        self.transition(State::WifiConfiguring)?;

        let configuration = wifi_payload(
            &self.intent.wifi,
            &self.intent.signaling_domain,
            &initial.host,
            &initial.ota_uri,
        )?;
        let wifi_t = self.options.wifi_timeout;
        if self.options.journal_device_writes {
            self.account
                .journal
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .reserve(&self.workflow, "BLE_WIFI", &configuration)?;
        }
        tokio::time::timeout(
            wifi_t,
            self.channel.configure_wifi(&configuration, Some(wifi_t)),
        )
        .await
        .map_err(|_| OnboardingError::onboarding("operation_timed_out"))??;
        if self.options.journal_device_writes {
            self.account
                .journal
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .record(&self.workflow, "BLE_WIFI", "accepted")?;
        }
        self.transition(State::WifiConnected)?;

        let proof_raw = tokio::time::timeout(
            step_t,
            self.channel.request(QUERY, 3, &[0x00], Some(step_t)),
        )
        .await
        .map_err(|_| OnboardingError::onboarding("operation_timed_out"))??;
        let proof = parse_identity_proof(&proof_raw)?;
        reconcile_proof(&proof, &serial, &selected.mac, self.intent.product.product_id)?;
        self.transition(State::ProofReceived)?;
        self.transition(State::WifiBindPending)?;

        let bind2_req = build_bind_request(
            &self.intent.product,
            &serial,
            &proof.mac,
            Some(&proof),
        )?;
        let binding = tokio::time::timeout(step_t, self.account.bind(&self.workflow, &bind2_req))
            .await
            .map_err(|_| OnboardingError::onboarding("operation_timed_out"))??;
        if (!initial.iot_id.is_empty()
            && !binding.iot_id.is_empty()
            && initial.iot_id != binding.iot_id)
            || (!initial.product_key.is_empty()
                && !binding.product_key.is_empty()
                && initial.product_key != binding.product_key)
        {
            return Err(OnboardingError::identity("binding_identity_changed"));
        }
        self.transition(State::WifiBound)?;
        self.transition(State::LicensePending)?;

        let license_data = binding.license_payload()?;
        let lic_t = self.options.license_timeout;
        if self.options.journal_device_writes {
            self.account
                .journal
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .reserve(&self.workflow, "BLE_LICENSE", &license_data)?;
        }
        let lic_reply = tokio::time::timeout(
            lic_t,
            self.channel.request(SET, 8, &license_data, Some(lic_t)),
        )
        .await
        .map_err(|_| OnboardingError::onboarding("operation_timed_out"))??;
        // The value is kept: a charger without internet answers with an error although it keeps the licence
        require_success(&lic_reply).map_err(|mut e| {
            e.detail = format!("licence answer {}", hex::encode(&lic_reply[..lic_reply.len().min(8)]));
            e
        })?;
        if self.options.journal_device_writes {
            self.account
                .journal
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .record(&self.workflow, "BLE_LICENSE", "accepted")?;
        }
        self.transition(State::LicenseInstalled)?;
        self.transition(State::Reconciling)?;

        let inv = tokio::time::timeout(step_t, self.account.inventory())
            .await
            .map_err(|_| OnboardingError::onboarding("operation_timed_out"))??;
        let device = reconcile_inventory(
            &inv,
            &serial,
            &selected.mac,
            &self.intent.product,
            Some(&binding),
        )?;
        self.transition(State::WaitingTelemetry)?;

        let ok = tokio::time::timeout(step_t, self.account.confirm_telemetry(&device))
            .await
            .map_err(|_| OnboardingError::onboarding("operation_timed_out"))??;
        if !ok {
            return Err(OnboardingError::identity("cloud_telemetry_unconfirmed"));
        }
        self.transition(State::Complete)?;
        Ok(device)
    }

    pub async fn run(
        &mut self,
        candidates: &[OnboardingAdvertisement],
        before_bind: Option<&mut dyn BeforeBindHook>,
    ) -> Result<CloudDevice, OnboardingError> {
        if self.state != State::New {
            return Err(OnboardingError::state("onboarding_is_single_use"));
        }
        let res = self.run_inner(candidates, before_bind).await;
        let timed_out = matches!(&res, Err(e) if e.code == "operation_timed_out");
        if let Err(ref err) = res {
            if err.kind == crate::error::ErrorKind::ReconciliationRequired {
                self.state = State::ReconciliationRequired;
                if self.history.last() != Some(&self.state) {
                    self.history.push(self.state);
                }
            } else {
                self.stop(false);
            }
        }

        // Always wipe session keys immediately on exit.
        self.channel.session.close();

        // Passive late-reply diagnostic window on timeout (sends nothing).
        if timed_out
            && let Some(window) = self.options.late_reply_window
            && !window.is_zero()
        {
            self.channel.transport.observe_late_reply(window).await;
        }

        let close_res =
            tokio::time::timeout(self.options.step_timeout, self.channel.transport.close()).await;
        match close_res {
            Ok(Ok(())) => {}
            _ => {
                if self.state == State::Complete {
                    // Audit A01: notify-release failure after verified COMPLETE never demotes setup.
                    self.cleanup = "notify_release_failed";
                }
            }
        }
        res
    }
}
