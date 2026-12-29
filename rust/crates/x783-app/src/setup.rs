//! Controller of the setup window.
//!
//! Three journeys, chosen by the owner and never recommended:
//! - **Account:** the charger is already registered: sign in, choose it, Cloud monitoring. No Bluetooth, no Wi-Fi
//!   details, no setup component.
//! - **New charger:** find it over Bluetooth, check it (read only), then choose Bluetooth or Cloud. A registration
//!   happens only after the choice of the Cloud *and* the confirmation on the Wi-Fi page.
//! - **Bluetooth:** the same search and check, then the connection. Bluetooth is not asked for a second time.
//!
//! The controller owns every choice. The window reports clicks and shows what the controller holds; it keeps nothing
//! of its own, because [`AppController::sync_setup_window`] runs four times a second and would overwrite it.

mod jobs;
mod view;

pub use view::{COMPARISON, wire_setup};

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use x783_ble::{BleError, VerifyDeviceResult, scan_devices, verify_device};
use x783_cloud::{AccountChargerEntry, AccountFlowCoordinator, AuthPurpose, GatewayClient, StoredCloudSession, listed_chargers};
use x783_core::config::norm_address;
use x783_core::netpolicy;
use x783_core::transport::ConnState;
use x783_onboarding::{
    AccountHttpFactory, Candidate, FactorStatus, GatewayTransport, OnboardingError, ReqwestGatewayTransport, State as OnbState,
    SurveyResult, WifiCredentials, entries_cloud_verifiable, live_account_http,
};
use x783_protocol::{DeviceKind, FoundDevice};
use zeroize::Zeroizing;

use crate::state::{told, AppController, now_epoch_s};

/// How long the last page waits before it says that no reading has come yet. It keeps waiting afterwards.
pub const FIRST_READING_BLUETOOTH_S: f64 = 45.0;
pub const FIRST_READING_CLOUD_S: f64 = 90.0;

const SCAN_S: u64 = 10;
const SESSION_ENDED: &str =
    "UGREEN signed this PC out. This happens when the UGREEN app signs in on a phone. Sign in again to continue.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupStep {
    Welcome = 0,
    SignIn = 1,
    AccountList = 2,
    Find = 3,
    Connection = 4,
    Prepare = 5,
    Wifi = 6,
    Progress = 7,
    Done = 8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Journey {
    Account = 0,
    NewCharger = 1,
    Bluetooth = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Connection {
    Bluetooth = 0,
    Cloud = 1,
}

/// Where the flow goes on after a sign-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterSignIn {
    AccountList,
    Prepare,
    Wifi,
    CheckEarlier,
}

/// How far a registration got that did not finish. The journal decides, not the error text: every write is entered
/// there before it is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// The journal is empty: nothing was sent to the account or to the charger.
    NotAttempted,
    /// UGREEN refused; the charger was not changed.
    AccountRejected,
    /// The request was sent and no answer came: UGREEN may have accepted it.
    AccountUnknown,
    /// UGREEN accepted; the Wi-Fi details were not sent.
    WifiNotAttempted,
    /// The Wi-Fi details were sent, but the charger did not get onto the network and registered there.
    WifiFailed,
    /// Account and Wi-Fi are done, the licence is not.
    LicenceFailed,
    /// The licence was sent, but the charger did not confirm it. It may have it all the same.
    LicenceUnclear,
    /// Every step was accepted. Only the confirmation through the Cloud is missing.
    ConfirmationPending,
    /// The journal could not be read or holds something unexpected.
    Unknown,
}

impl FailureKind {
    /// The charger or the account may have been changed, and only a reset opens the way for a new registration.
    pub fn is_partial(self) -> bool {
        !matches!(self, Self::NotAttempted | Self::AccountRejected | Self::LicenceUnclear | Self::ConfirmationPending)
    }

    /// The stage of the progress list where it stopped.
    fn stage(self) -> Option<usize> {
        match self {
            Self::NotAttempted => Some(0),
            Self::AccountRejected | Self::AccountUnknown => Some(1),
            Self::WifiNotAttempted | Self::WifiFailed => Some(2),
            Self::LicenceFailed | Self::LicenceUnclear => Some(3),
            Self::ConfirmationPending => Some(4),
            Self::Unknown => None,
        }
    }
}

pub fn classify_failure(entries: &BTreeMap<String, String>) -> FailureKind {
    let is = |phase: &str| entries.get(phase).map(String::as_str);
    if entries.is_empty() {
        return FailureKind::NotAttempted;
    }
    if entries_cloud_verifiable(entries) {
        return if is("BLE_LICENSE") == Some("accepted") { FailureKind::ConfirmationPending } else { FailureKind::LicenceUnclear };
    }
    match (is("BLUETOOTH"), is("BLE_WIFI"), is("WIFI"), is("BLE_LICENSE")) {
        (Some("rejected"), None, None, None) => FailureKind::AccountRejected,
        (Some("uncertain"), None, None, None) => FailureKind::AccountUnknown,
        (Some("accepted"), None, None, None) => FailureKind::WifiNotAttempted,
        (Some("accepted"), Some("accepted"), Some("accepted"), _) => FailureKind::LicenceFailed,
        (Some("accepted"), Some(_), _, None) => FailureKind::WifiFailed,
        _ => FailureKind::Unknown,
    }
}

/// Where a registration that was not attempted can go on, by the reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Remedy {
    /// The same again: nothing was sent and nothing has to be entered
    TryAgain,
    Wifi,
    Prepare,
}

pub fn remedy_for(code: &str) -> Remedy {
    match code {
        "pre_bind_wifi_unavailable" | "selected_wifi_unavailable" => Remedy::Wifi,
        "stored_factor_unreadable" | "material_load_failed" | "previous_setup_attempt_needs_recovery" => Remedy::Prepare,
        c if c.starts_with("target_") => Remedy::Prepare,
        _ => Remedy::TryAgain,
    }
}

/// Where a registration sends and asks. Tests put their own servers here.
#[derive(Clone)]
pub struct SetupServers {
    pub account: AccountHttpFactory,
    #[allow(clippy::type_complexity)]
    pub gateway: Arc<dyn Fn(&str) -> Result<Arc<dyn GatewayTransport>, OnboardingError> + Send + Sync>,
    /// Between two looks for the first answer of the charger through the Cloud
    pub settle: Duration,
}

impl Default for SetupServers {
    fn default() -> Self {
        Self {
            account: live_account_http(),
            gateway: Arc::new(|origin| {
                Ok(Arc::new(ReqwestGatewayTransport::new(origin, Duration::from_secs(12), true)?) as Arc<dyn GatewayTransport>)
            }),
            settle: Duration::from_secs(3),
        }
    }
}

/// The last page. "Connected" is only said after a reading that is newer than the connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstReading {
    Waiting = 0,
    Received = 1,
    Overdue = 2,
}

pub struct GatewayBundle {
    pub stored: Box<StoredCloudSession>,
    pub gateway: Arc<GatewayClient>,
    pub chargers: Vec<AccountChargerEntry>,
}

pub enum SetupEvent {
    AccountRead { region: String, chargers: Vec<AccountChargerEntry> },
    SignInNeeded { notice: String, then: AfterSignIn },
    /// An operation failed that changed nothing. The page stays. The code goes to the log.
    Failed { message: String, code: &'static str },
    AccountLinked { link: GatewayBundle, address: String, name: String },
    ScanDone { devices: Vec<FoundDevice>, error: Option<String> },
    Checked(Box<VerifyDeviceResult>),
    MaterialProgress { downloaded: u64, total: u64 },
    MaterialDone { ok: bool, message: String },
    WifiRead(Box<SurveyResult>),
    /// This PC has registered the charger before; it has to be reset before that can be repeated.
    ResetNeeded,
    Stage(OnbState),
    Registered { name: String, address: String, link: Option<GatewayBundle> },
    RegistrationFailed { kind: FailureKind, code: String, message: String, journal: String },
    EarlierChecked { still_pending: bool, message: String },
}

/// Results of an operation that was cancelled arrive with an old number and are dropped. 0 is always accepted.
#[derive(Clone)]
pub struct Reply {
    op: u64,
    tx: mpsc::UnboundedSender<(u64, SetupEvent)>,
}

impl Reply {
    pub fn send(&self, ev: SetupEvent) {
        let _ = self.tx.send((self.op, ev));
    }
}

pub struct SetupFlowState {
    pub open: bool,
    pub step: SetupStep,
    pub journey: Option<Journey>,
    pub connection: Option<Connection>,
    pub busy: bool,
    /// Leaving the running operation is harmless.
    pub can_cancel: bool,
    pub status_text: String,
    pub error_text: String,

    pub prefill_region: Option<String>,
    pub prefill_email: Option<String>,
    pub after_sign_in: AfterSignIn,

    pub account_read: bool,
    /// The e-mail address is only shown when the owner asks for it: pictures of the window get around.
    pub show_account: bool,
    pub account_chargers: Vec<AccountChargerEntry>,
    pub selected_account: Option<usize>,

    pub found: Vec<FoundDevice>,
    pub selected_found: Option<usize>,
    pub scanning: bool,
    pub scan_done: bool,
    /// The charger answered the read-only check.
    pub checked: Option<(VerifyDeviceResult, String)>,

    /// Read when the page opens and after a change, not at every refresh: it reads the disk and decrypts.
    pub material: Option<FactorStatus>,
    pub material_busy: bool,
    pub material_progress: f32,
    pub material_text: String,
    pub reset_needed: bool,
    pub reset_confirmed: bool,

    pub survey: Option<SurveyResult>,
    pub selected_wifi: Option<usize>,
    pub prefill_ssid: Option<String>,

    /// The charger is being changed: neither closing nor going back.
    pub provisioning_locked: bool,
    pub provisioning_started: Option<Instant>,
    pub elapsed_s: f64,
    /// 0 waiting, 1 under way, 2 done, 3 stopped here
    pub stages: [i32; 5],
    pub progress_text: String,
    pub failure: Option<FailureKind>,
    pub failure_code: String,
    /// What *Copy diagnostics* hands out: no names, addresses, account or network
    pub report: String,
    /// Kept only until the registration sends something, so that a failure before that can be repeated at once
    wifi: Option<WifiCredentials>,

    pub waiting_since: f64,
    pub first_reading: FirstReading,
    pub done_name: String,

    /// Bluetooth monitoring was stopped for the search and has to come back when setup is left.
    monitoring_stopped: bool,
    cancel: Option<CancellationToken>,
    material_cancel: Option<CancellationToken>,
    op: u64,
    tx: mpsc::UnboundedSender<(u64, SetupEvent)>,
    rx: mpsc::UnboundedReceiver<(u64, SetupEvent)>,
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
            journey: None,
            connection: None,
            busy: false,
            can_cancel: false,
            status_text: String::new(),
            error_text: String::new(),
            prefill_region: None,
            prefill_email: None,
            after_sign_in: AfterSignIn::AccountList,
            account_read: false,
            show_account: false,
            account_chargers: Vec::new(),
            selected_account: None,
            found: Vec::new(),
            selected_found: None,
            scanning: false,
            scan_done: false,
            checked: None,
            material: None,
            material_busy: false,
            material_progress: 0.0,
            material_text: String::new(),
            reset_needed: false,
            reset_confirmed: false,
            survey: None,
            selected_wifi: None,
            prefill_ssid: None,
            provisioning_locked: false,
            provisioning_started: None,
            elapsed_s: 0.0,
            stages: [0; 5],
            progress_text: String::new(),
            failure: None,
            failure_code: String::new(),
            report: String::new(),
            wifi: None,
            waiting_since: 0.0,
            first_reading: FirstReading::Waiting,
            done_name: String::new(),
            monitoring_stopped: false,
            cancel: None,
            material_cancel: None,
            op: 0,
            tx,
            rx,
        }
    }

    /// Forget everything of the last visit except the channel and the number of the last operation.
    fn restart(&mut self) {
        self.leave_operation();
        self.stop_download();
        let op = self.op;
        let stopped = self.monitoring_stopped;
        *self = Self { op, monitoring_stopped: stopped, ..Self::new() };
    }

    /// Start an operation: results of earlier ones no longer count.
    fn begin(&mut self, text: &str, can_cancel: bool) -> Reply {
        self.leave_operation();
        self.busy = true;
        self.can_cancel = can_cancel;
        self.error_text.clear();
        self.status_text = text.into();
        Reply { op: self.op, tx: self.tx.clone() }
    }

    fn leave_operation(&mut self) {
        self.op += 1;
        if let Some(t) = self.cancel.take() {
            t.cancel();
        }
        self.busy = false;
        self.can_cancel = false;
        self.scanning = false;
        self.status_text.clear();
    }

    fn stop_download(&mut self) {
        if let Some(t) = self.material_cancel.take() {
            t.cancel();
        }
        self.material_busy = false;
        self.material_text.clear();
    }

    /// The application ends.
    pub fn stop_all(&mut self) {
        self.leave_operation();
        self.stop_download();
    }

    /// The way back into this controller, for tests that play the part of UGREEN or of the charger.
    pub fn reply(&self) -> Reply {
        Reply { op: self.op, tx: self.tx.clone() }
    }

    fn go(&mut self, step: SetupStep) {
        if step != SetupStep::Progress {
            self.wifi = None;
        }
        self.step = step;
        self.show_account = false;
        self.error_text.clear();
        self.status_text.clear();
    }

    /// The checked charger as listed in the account that was read.
    pub fn listed(&self) -> Option<usize> {
        let (checked, _) = self.checked.as_ref()?;
        let near = [norm_address(&checked.address), norm_address(&checked.advertising_address)];
        self.account_chargers.iter().position(|c| near.contains(&norm_address(&c.address)))
    }

    /// What the main button does after a registration that was not attempted.
    pub fn remedy(&self) -> Remedy {
        match remedy_for(&self.failure_code) {
            Remedy::TryAgain if self.wifi.is_none() => Remedy::Wifi,
            r => r,
        }
    }

    /// Everything the read-only Wi-Fi list needs, and nothing that makes a registration pointless.
    pub fn prepared(&self, signed_in: bool) -> bool {
        signed_in
            && self.account_read
            && self.listed().is_none()
            && !self.material_busy
            && self.material.as_ref().is_some_and(|m| m.ready)
            && (!self.reset_needed || self.reset_confirmed)
    }

    /// The last check before anything is written: the owner chose the Cloud, on the page that confirms it, for the
    /// charger that was checked.
    pub fn may_register(&self) -> Result<(), &'static str> {
        let again = self.step == SetupStep::Progress && self.failure == Some(FailureKind::NotAttempted) && self.wifi.is_some();
        if self.connection != Some(Connection::Cloud) || !(self.step == SetupStep::Wifi || again) {
            return Err("The charger is only registered after you chose UGREEN Cloud for it.");
        }
        let (Some((checked, _)), Some(survey)) = (&self.checked, &self.survey) else {
            return Err("Find and check the charger first.");
        };
        let near = [norm_address(&checked.address), norm_address(&checked.advertising_address)];
        if !near.contains(&norm_address(&survey.address)) && !near.contains(&norm_address(&survey.mac)) {
            return Err("A different charger answered. Search again.");
        }
        Ok(())
    }
}

fn describe_ble(e: &BleError) -> String {
    match e {
        BleError::AdapterUnavailable(_) => "Bluetooth is off or not available on this PC. Switch it on in Windows, then search again.".into(),
        BleError::NotFound(_) => "The charger could no longer be heard. Move closer and search again.".into(),
        BleError::Timeout(_) | BleError::LinkLost(_) => {
            "The charger did not answer over Bluetooth. Close the UGREEN app on your phone, move closer and try again.".into()
        }
        other => format!("Bluetooth reported a problem: {}.", x783_ble::describe_link_error(other)),
    }
}

impl AppController {
    // ------------------------------------------------------------------------------------------ open, close, back

    pub fn open_setup_flow(&mut self) {
        self.pending_journal_banner = !self.simulated() && self.provisioning_dir().unconfirmed_setup(None);
        self.setup.restart();
        self.setup.open = true;
        self.prefill_sign_in();
    }

    fn prefill_sign_in(&mut self) {
        let snap = self.auth_broker.snapshot();
        let region = if snap.region.is_empty() { self.settings.cloud_region.clone() } else { snap.region };
        self.setup.prefill_region = Some(if region.is_empty() { "america".into() } else { region });
        self.setup.prefill_email = (!snap.email.is_empty()).then_some(snap.email);
    }

    /// `false` while the charger is being changed.
    pub fn close_setup_flow(&mut self) -> bool {
        if self.setup.provisioning_locked {
            return false;
        }
        let finished = self.setup.step == SetupStep::Done;
        self.setup.restart();
        self.setup.open = false;
        if !finished {
            self.restore_monitoring();
        }
        true
    }

    /// Setup was left without a new connection: everything as before.
    fn restore_monitoring(&mut self) {
        if self.simulated() {
            return;
        }
        netpolicy::set_cloud_allowed(self.is_cloud_mode());
        if std::mem::take(&mut self.setup.monitoring_stopped) && !self.settings.active_data.address.is_empty() {
            self.connect_backend();
        }
    }

    /// Leave a running operation that changes nothing.
    pub fn setup_cancel(&mut self) {
        if self.setup.busy && self.setup.can_cancel || self.setup.scanning {
            self.setup.leave_operation();
            self.setup.status_text = "Cancelled. Nothing was changed.".into();
        }
    }

    pub fn setup_go_back(&mut self) {
        if self.setup.provisioning_locked || (self.setup.busy && !self.setup.can_cancel) {
            return;
        }
        self.setup.leave_operation();
        let to = match self.setup.step {
            SetupStep::Welcome | SetupStep::Done => return,
            SetupStep::SignIn => match self.setup.after_sign_in {
                AfterSignIn::AccountList | AfterSignIn::CheckEarlier => SetupStep::Welcome,
                AfterSignIn::Prepare => SetupStep::Prepare,
                AfterSignIn::Wifi => SetupStep::Wifi,
            },
            SetupStep::AccountList | SetupStep::Find => SetupStep::Welcome,
            SetupStep::Connection => SetupStep::Find,
            // After a registration that got somewhere there is no choice to go back to
            SetupStep::Prepare if self.setup.failure.is_some() => SetupStep::Progress,
            SetupStep::Prepare => {
                self.setup.stop_download();
                SetupStep::Connection
            }
            SetupStep::Wifi => SetupStep::Prepare,
            // Only after a failure: the page is locked while something is written
            SetupStep::Progress => match self.setup.failure {
                Some(FailureKind::NotAttempted) => SetupStep::Wifi,
                _ => return,
            },
        };
        if matches!(to, SetupStep::Welcome | SetupStep::Connection) {
            // Nothing may use the internet for a choice that was taken back
            netpolicy::set_cloud_allowed(self.is_cloud_mode());
        }
        self.setup.go(to);
        if to == SetupStep::Wifi {
            self.setup.failure = None;
        }
    }

    // ------------------------------------------------------------------------------------------ the first page

    pub fn setup_choose_journey(&mut self, idx: i32) {
        if self.setup.step != SetupStep::Welcome || self.setup.busy {
            return;
        }
        self.setup.journey = match idx {
            0 => Some(Journey::Account),
            1 => Some(Journey::NewCharger),
            2 => Some(Journey::Bluetooth),
            _ => return,
        };
    }

    /// The main button of the page. Sign-in and registration have their own calls, because they carry what was typed.
    pub fn setup_continue(&mut self) {
        if self.setup.busy || self.setup.provisioning_locked {
            return;
        }
        match self.setup.step {
            SetupStep::Welcome => match self.setup.journey {
                None => {}
                Some(Journey::Account) => {
                    self.setup.connection = Some(Connection::Cloud);
                    self.setup_read_account(AfterSignIn::AccountList);
                }
                Some(j) => {
                    self.setup.connection = (j == Journey::Bluetooth).then_some(Connection::Bluetooth);
                    self.setup.go(SetupStep::Find);
                    self.setup_search();
                }
            },
            SetupStep::AccountList => {
                if let Some(i) = self.setup.selected_account {
                    self.setup_connect_account_charger(i);
                }
            }
            SetupStep::Find => {
                if self.setup.checked.is_some() && self.setup.journey == Some(Journey::Bluetooth) {
                    // Chosen on the first page: not asked a second time
                    self.setup.connection = Some(Connection::Bluetooth);
                    self.setup_connect_bluetooth();
                } else if self.setup.checked.is_some() {
                    self.setup.go(SetupStep::Connection);
                } else {
                    self.setup_check_charger();
                }
            }
            SetupStep::Connection => match self.setup.connection {
                None => {}
                Some(Connection::Bluetooth) => self.setup_connect_bluetooth(),
                Some(Connection::Cloud) => self.setup_prepare_registration(),
            },
            SetupStep::Prepare => self.setup_read_wifi(),
            SetupStep::Progress => match self.setup.failure {
                Some(FailureKind::NotAttempted) => match self.setup.remedy() {
                    Remedy::TryAgain => self.setup_register_now(),
                    Remedy::Wifi => {
                        self.setup.failure = None;
                        self.setup.go(SetupStep::Wifi);
                    }
                    Remedy::Prepare => {
                        self.setup.failure = None;
                        self.setup_prepare_registration();
                    }
                },
                Some(FailureKind::LicenceUnclear | FailureKind::ConfirmationPending) => self.setup_check_earlier(),
                // First what UGREEN knows. The page then offers the registration that exists, or what a new one needs
                Some(kind) => {
                    self.setup_prepare_registration();
                    self.setup.reset_needed = kind.is_partial();
                    self.setup.reset_confirmed = false;
                }
                None => {}
            },
            SetupStep::SignIn | SetupStep::Wifi | SetupStep::Done => {}
        }
    }

    // ------------------------------------------------------------------------------------------ account

    /// Read the chargers of the account, with a sign-in first if there is no usable session.
    pub fn setup_read_account(&mut self, then: AfterSignIn) {
        self.setup.after_sign_in = then;
        self.setup.account_read = false;
        if self.simulated() {
            self.setup.account_chargers = vec![AccountChargerEntry {
                address: "02:00:00:00:07:83".into(),
                iot_id: String::new(),
                name: "Simulated charger".into(),
                device_code: String::new(),
                online: Some(true),
            }];
            self.setup.account_read = true;
            self.setup.selected_account = Some(0);
            self.setup.go(SetupStep::AccountList);
            return;
        }
        let snap = self.auth_broker.snapshot();
        if !snap.signed_in {
            self.setup.go(SetupStep::SignIn);
            self.prefill_sign_in();
            return;
        }
        let region = if snap.region.is_empty() { self.settings.cloud_region.clone() } else { snap.region };
        let broker = self.auth_broker.clone();
        netpolicy::set_cloud_allowed(true);
        let reply = self.setup.begin("Reading the chargers of your UGREEN account…", true);
        let log = self.async_tx.clone();
        self.rt.spawn(async move {
            let read = async {
                let managed = broker.ensure_account(Some(&region), AuthPurpose::AccountOperation, None).await?;
                let list = AccountFlowCoordinator::read_devices_with_retry(&managed).await;
                let region = managed.region().to_string();
                managed.sign_out();
                Ok::<_, x783_cloud::CloudError>((region, listed_chargers(&list?)))
            };
            reply.send(match read.await {
                Ok((region, chargers)) => SetupEvent::AccountRead { region, chargers },
                Err(e) if e.is_session_expired() => SetupEvent::SignInNeeded { notice: SESSION_ENDED.into(), then },
                Err(e) => SetupEvent::Failed { message: format!("Your UGREEN account could not be read. {}", told(&log, "setup, account", &e)), code: "account_read" },
            });
        });
    }

    /// The button on the list of chargers and on the page before a registration.
    pub fn setup_read_account_again(&mut self) {
        if !self.setup.busy {
            let then = if self.setup.step == SetupStep::Prepare { AfterSignIn::Prepare } else { AfterSignIn::AccountList };
            self.setup_read_account(then);
        }
    }

    pub fn setup_toggle_account(&mut self) {
        self.setup.show_account = !self.setup.show_account;
    }

    /// The charger found over Bluetooth is in the account already: no registration.
    pub fn setup_use_registration(&mut self) {
        if let (false, Some(i)) = (self.setup.busy, self.setup.listed()) {
            self.setup_connect_account_charger(i);
        }
    }

    pub fn setup_sign_in(&mut self, region: String, email: String, password: String) {
        let password = Zeroizing::new(password);
        if self.setup.busy || self.setup.step != SetupStep::SignIn {
            return;
        }
        if email.trim().is_empty() || password.is_empty() {
            self.setup.error_text = "Enter the e-mail address and the password of your UGREEN account.".into();
            return;
        }
        if self.simulated() {
            self.setup.error_text = "There is no sign-in while telemetry is simulated.".into();
            return;
        }
        self.settings.cloud_region = region.clone();
        self.save_settings();
        let broker = self.auth_broker.clone();
        let gw_tr = self.gateway_transport();
        let healthy = self.is_cloud_gateway_healthy();
        netpolicy::set_cloud_allowed(true);
        let reply = self.setup.begin("Signing in at UGREEN and reading your chargers…", true);
        let log = self.async_tx.clone();
        self.rt.spawn(async move {
            let res = broker.sign_in_and_link(&region, email.trim(), password, None, healthy, false, gw_tr, 2.0).await;
            reply.send(match res {
                Ok(out) => SetupEvent::AccountRead { region: out.region, chargers: out.chargers },
                Err(e) => SetupEvent::Failed { message: told(&log, "setup, sign-in", &e), code: "sign_in" },
            });
        });
    }

    fn gateway_transport(&self) -> Arc<dyn x783_cloud::HttpTransport> {
        self.transport.as_cloud().map(|c| c.gateway_transport()).unwrap_or_else(|| self.http_transport.clone())
    }

    pub fn setup_choose_account(&mut self, idx: usize) {
        if !self.setup.busy && idx < self.setup.account_chargers.len() {
            self.setup.selected_account = Some(idx);
        }
    }

    /// Cloud monitoring of a charger that is already registered. Nothing is sent to the charger.
    pub fn setup_connect_account_charger(&mut self, idx: usize) {
        let Some(charger) = self.setup.account_chargers.get(idx).cloned() else {
            return;
        };
        self.setup.selected_account = Some(idx);
        self.setup.connection = Some(Connection::Cloud);
        if self.simulated() {
            self.ensure_profile_and_select(&charger.address, &charger.name);
            self.setup_wait_for_reading(&charger.name);
            return;
        }
        // A working gateway session for exactly this charger is used again
        if self.transport.as_cloud().is_some_and(|c| c.is_gateway_healthy_for(&charger.address)) {
            self.ensure_profile_and_select(&charger.address, &charger.name);
            netpolicy::set_cloud_allowed(true);
            if let Some(cloud) = self.transport.as_cloud_mut() {
                cloud.merge_account_chargers(self.setup.account_chargers.clone());
            }
            self.setup_wait_for_reading(&charger.name);
            self.connect_backend();
            return;
        }
        let broker = self.auth_broker.clone();
        let region = self.settings.cloud_region.clone();
        let gw_tr = self.gateway_transport();
        netpolicy::set_cloud_allowed(true);
        let reply = self.setup.begin("Connecting to the charger through UGREEN Cloud…", true);
        let log = self.async_tx.clone();
        self.rt.spawn(async move {
            let res = broker.establish_gateway_for_charger(Some(&region), &charger.address, gw_tr, 2.0).await;
            reply.send(match res {
                Ok((stored, gateway, chargers)) => SetupEvent::AccountLinked {
                    link: GatewayBundle { stored: Box::new(stored), gateway, chargers },
                    address: charger.address,
                    name: charger.name,
                },
                Err(e) if e.is_session_expired() => {
                    SetupEvent::SignInNeeded { notice: SESSION_ENDED.into(), then: AfterSignIn::AccountList }
                }
                Err(e) => SetupEvent::Failed {
                    message: format!("The connection through UGREEN Cloud could not be made. {}", told(&log, "setup, cloud link", &e)),
                    code: "gateway_link",
                },
            });
        });
    }

    /// Hand the gateway session to the Cloud engine, its only owner, and start monitoring.
    fn start_cloud_monitoring(&mut self, address: &str, name: &str, link: GatewayBundle) {
        self.ensure_profile_and_select(address, name);
        if !self.is_cloud_mode() {
            self.select_transport(0);
        }
        self.account_devices = self.map_account_devices(&link.chargers);
        netpolicy::set_cloud_allowed(true);
        let installed = match self.transport.as_cloud_mut() {
            Some(cloud) => {
                cloud.merge_account_chargers(link.chargers);
                cloud.install_session(*link.stored, link.gateway).map_err(|e| e.explain())
            }
            None => Err("The Bluetooth connection did not end. Close the app and start it again.".into()),
        };
        self.setup_wait_for_reading(name);
        match installed {
            Ok(()) => self.connect_backend(),
            Err(e) => {
                self.setup.first_reading = FirstReading::Overdue;
                self.setup.error_text = format!("Cloud monitoring could not start. {e}");
            }
        }
    }

    // ------------------------------------------------------------------------------------------ find and check

    /// Nothing else may hold the Bluetooth radio while setup uses it.
    fn release_ble_for_setup(&mut self) {
        let _ = self.ble_probe.stop(5.0);
        self.ble_probe_busy = false;
        self.ble_check.cancel_active();
        if !self.is_cloud_mode() && !self.simulated() {
            self.setup.monitoring_stopped |= self.telemetry.conn_state != ConnState::Disconnected;
            self.transport.as_backend_mut().disconnect(None);
        }
    }

    /// Listen for chargers. Nothing is sent, not even a scan request.
    pub fn setup_search(&mut self) {
        if self.setup.step != SetupStep::Find || (self.setup.busy && !self.setup.can_cancel) {
            return;
        }
        self.setup.leave_operation();
        self.setup.found.clear();
        self.setup.selected_found = None;
        self.setup.checked = None;
        self.setup.survey = None;
        self.setup.scan_done = false;
        self.setup.error_text.clear();
        if self.simulated() {
            self.setup.found = vec![simulated_device()];
            self.setup.selected_found = Some(0);
            self.setup.scan_done = true;
            return;
        }
        self.release_ble_for_setup();
        let cancel = CancellationToken::new();
        self.setup.cancel = Some(cancel.clone());
        self.setup.scanning = true;
        let (radio, reply) = (self.ble_radio.clone(), self.setup.reply());
        self.rt.spawn(async move {
            let supported = radio.adapter_le_supported().await;
            let res = match supported {
                Ok(true) => scan_devices(radio.as_ref(), Duration::from_secs(SCAN_S), cancel, |_| {}).await,
                Ok(false) => Err(BleError::AdapterUnavailable(String::new())),
                Err(e) => Err(e),
            };
            let (devices, error) = match res {
                Ok(d) => (d, None),
                Err(e) => (Vec::new(), Some(describe_ble(&e))),
            };
            reply.send(SetupEvent::ScanDone { devices, error });
        });
    }

    pub fn setup_choose_found(&mut self, idx: usize) {
        if !self.setup.busy && self.setup.found.get(idx).is_some_and(FoundDevice::selectable) {
            if self.setup.selected_found != Some(idx) {
                self.setup.checked = None;
                self.setup.survey = None;
            }
            self.setup.selected_found = Some(idx);
        }
    }

    /// Connect, read the state and the ports, disconnect. Nothing is written.
    pub fn setup_check_charger(&mut self) {
        let Some(dev) = self.setup.selected_found.and_then(|i| self.setup.found.get(i)).cloned() else {
            return;
        };
        if !dev.selectable() || self.setup.busy {
            return;
        }
        if self.simulated() {
            self.setup.checked = Some((simulated_check(&dev.address), "Simulated charger".into()));
            return;
        }
        self.setup.leave_operation();
        self.release_ble_for_setup();
        let reply = self.setup.begin("Connecting over Bluetooth and reading the charger…", true);
        let cancel = CancellationToken::new();
        self.setup.cancel = Some(cancel.clone());
        let radio = self.ble_radio.clone();
        self.rt.spawn(async move {
            let res =
                verify_device(radio.as_ref(), &dev.address, Duration::from_secs(12), Duration::from_secs(15), cancel).await;
            reply.send(match res {
                Ok(r) => SetupEvent::Checked(Box::new(r)),
                Err(e) => SetupEvent::Failed { message: describe_ble(&e), code: "bluetooth_check" },
            });
        });
    }

    // ------------------------------------------------------------------------------------------ the connection

    pub fn setup_choose_connection(&mut self, idx: i32) {
        if self.setup.step != SetupStep::Connection || self.setup.busy {
            return;
        }
        self.setup.connection = match idx {
            0 => Some(Connection::Bluetooth),
            1 => Some(Connection::Cloud),
            _ => return,
        };
    }

    /// Bluetooth monitoring of the checked charger. No account, no internet, no registration.
    fn setup_connect_bluetooth(&mut self) {
        let Some((res, name)) = self.setup.checked.clone() else {
            return;
        };
        self.ensure_profile_and_select(&res.address, &name);
        if self.is_cloud_mode() {
            self.select_transport(1);
        }
        self.setup_wait_for_reading(&name);
        if self.simulated() {
            return;
        }
        if self.is_cloud_mode() {
            // `select_transport` refuses while Windows still holds an old connection
            self.setup.first_reading = FirstReading::Overdue;
            self.setup.error_text = "The connection could not be changed to Bluetooth. Restart the Dashboard and try again.".into();
            return;
        }
        netpolicy::set_cloud_allowed(false);
        self.connect_backend();
    }

    fn setup_wait_for_reading(&mut self, name: &str) {
        self.setup.leave_operation();
        self.setup.go(SetupStep::Done);
        self.setup.done_name = name.to_string();
        self.setup.waiting_since = now_epoch_s();
        self.setup.first_reading = if self.simulated() { FirstReading::Received } else { FirstReading::Waiting };
        self.setup.monitoring_stopped = false;
        self.pending_journal_banner = !self.simulated() && self.provisioning_dir().unconfirmed_setup(None);
    }

    /// Whether the reading that proves the connection has arrived.
    fn setup_look_for_reading(&mut self) {
        if self.setup.step != SetupStep::Done || self.setup.first_reading == FirstReading::Received {
            return;
        }
        let since = self.setup.waiting_since;
        if self.telemetry.last_ports.as_ref().is_some_and(|p| p.timestamp >= since) {
            self.setup.first_reading = FirstReading::Received;
            self.setup.error_text.clear();
            return;
        }
        let limit = if self.is_cloud_mode() { FIRST_READING_CLOUD_S } else { FIRST_READING_BLUETOOTH_S };
        if now_epoch_s() - since > limit {
            self.setup.first_reading = FirstReading::Overdue;
        }
    }

    // ------------------------------------------------------------------------------------------ registration

    /// The page that lists what a registration needs. Reads the account if there is a session.
    fn setup_prepare_registration(&mut self) {
        if self.simulated() {
            self.setup.error_text = "A registration is not possible while telemetry is simulated.".into();
            return;
        }
        self.setup.go(SetupStep::Prepare);
        self.setup.after_sign_in = AfterSignIn::Prepare;
        self.setup_look_at_material();
        if self.auth_broker.snapshot().signed_in {
            self.setup_read_account(AfterSignIn::Prepare);
        }
    }

    pub fn setup_look_at_material(&mut self) {
        self.setup.material = Some(self.provisioning_dir().factor_status());
    }

    pub fn setup_download_material(&mut self) {
        if self.setup.material_busy || self.simulated() || self.setup.step != SetupStep::Prepare {
            return;
        }
        let cancel = CancellationToken::new();
        self.setup.material_cancel = Some(cancel.clone());
        self.setup.material_busy = true;
        self.setup.material_progress = 0.0;
        self.setup.material_text = "Asking UGREEN for the app…".into();
        self.setup.error_text.clear();
        let prov = self.provisioning_dir();
        let reply = Reply { op: 0, tx: self.setup.tx.clone() };
        netpolicy::set_cloud_allowed(true);
        self.rt.spawn(async move {
            let progress = reply.clone();
            let mut last = Instant::now() - Duration::from_secs(1);
            let mut on_progress = move |downloaded: u64, total: u64| {
                if last.elapsed() >= Duration::from_millis(150) || downloaded >= total {
                    last = Instant::now();
                    progress.send(SetupEvent::MaterialProgress { downloaded, total });
                }
            };
            let res = prov.download_factor(Some(&cancel), Some(&mut on_progress)).await;
            reply.send(SetupEvent::MaterialDone {
                ok: res.is_ok(),
                message: res.err().map(|e| e.friendly_message()).unwrap_or_default(),
            });
        });
    }

    pub fn setup_cancel_download(&mut self) {
        if self.setup.material_cancel.is_some() {
            self.setup.stop_download();
            self.setup.status_text = "Download cancelled. Nothing was kept.".into();
        }
    }

    /// The package chosen in the file dialog. Checking it takes a moment, so it does not hold up the window.
    pub fn setup_import_material(&mut self, path: &std::path::Path) {
        if self.simulated() || self.setup.material_busy {
            return;
        }
        self.setup.error_text.clear();
        self.setup.material_busy = true;
        self.setup.material_progress = -1.0;
        self.setup.material_text = "Checking the file…".into();
        let (prov, path) = (self.provisioning_dir(), path.to_path_buf());
        let reply = Reply { op: 0, tx: self.setup.tx.clone() };
        std::thread::spawn(move || {
            let res = prov.import_factor(&path);
            reply.send(SetupEvent::MaterialDone {
                ok: res.is_ok(),
                message: res.err().map(|e| e.friendly_message()).unwrap_or_default(),
            });
        });
    }

    pub fn setup_replace_material(&mut self) {
        self.setup.error_text.clear();
        if let Err(e) = self.provisioning_dir().replace_unreadable_factor() {
            self.setup.error_text = e.friendly_message();
        }
        self.setup_look_at_material();
    }

    pub fn setup_toggle_reset_confirmed(&mut self) {
        if self.setup.reset_needed && !self.setup.busy {
            self.setup.reset_confirmed = !self.setup.reset_confirmed;
        }
    }

    /// Open the encrypted session and read which Wi-Fi networks the charger sees. Nothing is written to the charger.
    fn setup_read_wifi(&mut self) {
        if !self.setup.prepared(self.auth_broker.snapshot().signed_in) {
            return;
        }
        let Some((checked, _)) = &self.setup.checked else {
            return;
        };
        let near = [norm_address(&checked.address), norm_address(&checked.advertising_address)];
        self.release_ble_for_setup();
        let job = self.setup_job("Reading the Wi-Fi networks the charger sees…", false);
        job.read_wifi(near, self.setup.reset_needed && self.setup.reset_confirmed);
    }

    fn setup_job(&mut self, text: &str, can_cancel: bool) -> jobs::Job {
        netpolicy::set_cloud_allowed(true);
        jobs::Job {
            broker: self.auth_broker.clone(),
            region: self.settings.cloud_region.clone(),
            radio: self.ble_radio.clone(),
            provisioning_dir: self.paths.provisioning_dir.clone(),
            settings_dir: self.paths.settings_dir.clone(),
            gateway_transport: self.gateway_transport(),
            servers: self.setup_servers.clone(),
            rt: self.rt.handle().clone(),
            reply: self.setup.begin(text, can_cancel),
        }
    }

    pub fn setup_choose_wifi(&mut self, idx: usize) {
        if self.setup.busy {
            return;
        }
        if let Some(net) = self.setup.survey.as_ref().and_then(|s| s.networks.get(idx)) {
            self.setup.prefill_ssid = Some(net.ssid.clone());
            self.setup.selected_wifi = Some(idx);
        }
    }

    /// The confirmed registration: account, Wi-Fi details and licence. Never repeated by itself.
    pub fn setup_register(&mut self, ssid: String, wifi_password: String) {
        let password = Zeroizing::new(wifi_password);
        if self.setup.busy || self.setup.provisioning_locked {
            return;
        }
        if let Err(why) = self.setup.may_register() {
            self.setup.error_text = why.into();
            return;
        }
        if self.simulated() {
            return;
        }
        let ssid = ssid.trim().to_string();
        if ssid.is_empty() {
            self.setup.error_text = "Choose the Wi-Fi network for the charger, or type its name.".into();
            return;
        }
        let networks = self.setup.survey.as_ref().map(|s| s.networks.as_slice()).unwrap_or_default();
        if password.is_empty() && networks.iter().any(|n| n.ssid == ssid && n.locked) {
            self.setup.error_text = "Enter the password of this Wi-Fi network.".into();
            return;
        }
        let wifi = WifiCredentials { ssid: Zeroizing::new(ssid), password };
        if let Err(e) = wifi.validate() {
            self.setup.error_text = e.friendly_message();
            return;
        }
        self.setup.wifi = Some(wifi);
        self.setup_register_now();
    }

    /// Start with the network that was entered. Also the second try, if the first one sent nothing.
    fn setup_register_now(&mut self) {
        if self.setup.may_register().is_err() || self.simulated() {
            return;
        }
        let (Some(survey), Some(wifi)) = (self.setup.survey.clone(), self.setup.wifi.clone()) else {
            return;
        };
        self.release_ble_for_setup();
        let job = self.setup_job("", false);
        self.setup.go(SetupStep::Progress);
        self.setup.provisioning_locked = true;
        self.setup.provisioning_started = Some(Instant::now());
        self.setup.elapsed_s = 0.0;
        self.setup.stages = [1, 0, 0, 0, 0];
        self.setup.progress_text = "Checking your sign-in, the account and the charger. Nothing has been sent yet.".into();
        self.setup.failure = None;
        self.setup.failure_code.clear();
        self.setup.report.clear();
        self.push_log("SETUP registration started");
        job.register(survey, wifi);
    }

    /// The text of *Copy diagnostics*, also written to the log: how far it got and why it stopped, nothing private.
    fn setup_report(&self, kind: FailureKind, code: &str, journal: &str) -> String {
        let firmware = self.setup.checked.as_ref().and_then(|(r, _)| r.state.mcu_version);
        let lines = [
            format!("{} {}, setup report", crate::buildinfo::APP_NAME, crate::buildinfo::APP_VERSION),
            format!("Result: {kind:?}"),
            format!("Reason: {code}"),
            format!("Steps recorded: {}", if journal.is_empty() { "none, nothing was sent" } else { journal }),
            format!("After: {:.0} s", self.setup.elapsed_s),
            format!("Firmware: {}", firmware.map_or("unknown".into(), |v| v.to_string())),
        ];
        x783_core::logsafe::scrub(&lines.join("\n"))
    }

    /// Ask UGREEN whether an earlier registration is complete. Only reads.
    pub fn setup_check_earlier(&mut self) {
        if self.setup.busy || self.setup.provisioning_locked {
            return;
        }
        if self.simulated() {
            self.pending_journal_banner = false;
            return;
        }
        if !self.auth_broker.snapshot().signed_in {
            self.setup.after_sign_in = AfterSignIn::CheckEarlier;
            self.setup.go(SetupStep::SignIn);
            self.setup.status_text = "Sign in, so that UGREEN can be asked about the earlier registration.".into();
            self.prefill_sign_in();
            return;
        }
        self.setup_job("Asking UGREEN about the earlier registration…", true).check_earlier();
    }

    // ------------------------------------------------------------------------------------------ results

    pub fn drain_setup_events(&mut self) {
        while let Ok((op, ev)) = self.setup.rx.try_recv() {
            if op == 0 || op == self.setup.op {
                self.handle_setup_event(ev);
            }
        }
        if let Some(t) = self.setup.provisioning_started.filter(|_| self.setup.provisioning_locked) {
            self.setup.elapsed_s = t.elapsed().as_secs_f64();
        }
        self.setup_look_for_reading();
    }

    fn handle_setup_event(&mut self, ev: SetupEvent) {
        // Progress leaves the running operation alone; everything else is its result
        if !matches!(ev, SetupEvent::MaterialProgress { .. } | SetupEvent::MaterialDone { .. } | SetupEvent::Stage(_)) {
            self.setup.busy = false;
            self.setup.can_cancel = false;
            self.setup.scanning = false;
            self.setup.cancel = None;
            self.setup.status_text.clear();
        }
        match ev {
            SetupEvent::AccountRead { region, chargers } => {
                self.settings.cloud_region = region;
                self.save_settings();
                self.account_devices = self.map_account_devices(&chargers);
                // An unfinished registration can only be removed, under Devices: there is nothing to connect to
                let chargers: Vec<_> = chargers.into_iter().filter(AccountChargerEntry::is_finished).collect();
                // One charger needs no choice; with several the owner chooses
                self.setup.selected_account = (chargers.len() == 1).then_some(0);
                self.setup.account_chargers = chargers;
                self.setup.account_read = true;
                match self.setup.after_sign_in {
                    AfterSignIn::AccountList => self.setup.go(SetupStep::AccountList),
                    AfterSignIn::Prepare => self.setup.go(SetupStep::Prepare),
                    AfterSignIn::Wifi => {
                        self.setup.go(SetupStep::Wifi);
                        self.setup.status_text = "Signed in again. The charger and the network are kept; enter the Wi-Fi password.".into();
                    }
                    AfterSignIn::CheckEarlier => {
                        self.setup.go(SetupStep::Welcome);
                        self.setup_check_earlier();
                    }
                }
            }
            SetupEvent::SignInNeeded { notice, then } => {
                self.push_log("SETUP the account session ended, a new sign-in is needed");
                self.setup.provisioning_locked = false;
                self.setup.after_sign_in = then;
                self.setup.go(SetupStep::SignIn);
                self.setup.status_text = notice;
                self.prefill_sign_in();
            }
            SetupEvent::Failed { message, code } => {
                self.push_log(format!("SETUP {:?} did not succeed: {code}", self.setup.step));
                self.setup.error_text = message;
            }
            SetupEvent::AccountLinked { link, address, name } => self.start_cloud_monitoring(&address, &name, link),
            SetupEvent::ScanDone { devices, error } => {
                self.setup.scan_done = true;
                let usable: Vec<usize> = (0..devices.len()).filter(|i| devices[*i].kind == DeviceKind::X783).collect();
                self.setup.selected_found = (usable.len() == 1).then(|| usable[0]);
                self.setup.found = devices;
                self.setup.error_text = error.unwrap_or_default();
            }
            SetupEvent::Checked(result) => {
                let name = self
                    .setup
                    .selected_found
                    .and_then(|i| self.setup.found.get(i))
                    .and_then(|d| d.name.clone())
                    .filter(|n| !n.trim().is_empty())
                    .unwrap_or_else(|| "UGREEN X783".into());
                self.setup.checked = Some((*result, name));
            }
            SetupEvent::MaterialProgress { downloaded, total } => {
                if self.setup.material_busy && total > 0 {
                    let mb = |b: u64| b as f64 / (1024.0 * 1024.0);
                    self.setup.material_progress = (downloaded as f32 / total as f32).clamp(0.0, 1.0);
                    self.setup.material_text = format!("Downloading: {:.0} of {:.0} MB", mb(downloaded), mb(total));
                }
            }
            SetupEvent::MaterialDone { ok, message } => {
                if self.setup.material_busy {
                    self.setup.stop_download();
                    self.setup.error_text = if ok { String::new() } else { message };
                    self.setup_look_at_material();
                }
            }
            SetupEvent::WifiRead(mut survey) => {
                survey.networks.sort_by(|a, b| b.rssi.cmp(&a.rssi).then_with(|| a.ssid.cmp(&b.ssid)));
                self.setup.survey = Some(*survey);
                self.setup.failure = None;
                self.setup.selected_wifi = None;
                self.setup.prefill_ssid = Some(String::new());
                self.setup.reset_needed = false;
                self.setup.go(SetupStep::Wifi);
            }
            SetupEvent::ResetNeeded => {
                self.setup.reset_needed = true;
                self.setup.reset_confirmed = false;
            }
            SetupEvent::Stage(st) => {
                if let Some((stages, text)) = view::stages_of(st) {
                    if stages[0] == 2 {
                        // From here on it cannot simply be repeated
                        self.setup.wifi = None;
                    }
                    self.setup.stages = stages;
                    self.setup.progress_text = text.into();
                }
            }
            SetupEvent::Registered { name, address, link } => {
                self.setup.provisioning_locked = false;
                self.setup.stages = [2; 5];
                self.setup.failure = None;
                self.pending_journal_banner = false;
                self.push_log("SETUP registered, online and answering through the Cloud");
                match link {
                    Some(link) => self.start_cloud_monitoring(&address, &name, link),
                    None => {
                        // Registered for certain, only the session for readings is missing: the ordinary way to get it
                        self.setup.connection = Some(Connection::Cloud);
                        self.setup.journey = Some(Journey::Account);
                        self.setup.go(SetupStep::Welcome);
                        self.setup_read_account(AfterSignIn::AccountList);
                    }
                }
            }
            SetupEvent::RegistrationFailed { kind, code, message, journal } => {
                self.setup.provisioning_locked = false;
                if let Some(t) = self.setup.provisioning_started {
                    self.setup.elapsed_s = t.elapsed().as_secs_f64();
                }
                self.setup.failure = Some(kind);
                self.setup.error_text = message;
                self.setup.report = self.setup_report(kind, &code, &journal);
                self.push_log(format!("SETUP {}", self.setup.report.replace('\n', "; ")));
                self.setup.failure_code = code;
                if kind != FailureKind::NotAttempted {
                    self.setup.wifi = None;
                }
                self.pending_journal_banner = self.provisioning_dir().unconfirmed_setup(None);
                match kind.stage() {
                    // The journal knows better than the last message how far it got
                    Some(at) => self.setup.stages = std::array::from_fn(|i| if i < at { 2 } else if i == at { 3 } else { 0 }),
                    None => self.setup.stages.iter_mut().filter(|s| **s == 1).for_each(|s| *s = 3),
                }
            }
            SetupEvent::EarlierChecked { still_pending, message } => {
                self.pending_journal_banner = still_pending;
                self.setup.status_text = message;
            }
        }
    }
}

fn simulated_device() -> FoundDevice {
    let (address, now) = ("02:00:00:00:07:83".to_string(), now_epoch_s());
    FoundDevice {
        key: address.clone(),
        address: address.clone(),
        kind: DeviceKind::X783,
        name: Some("Simulated charger".into()),
        rssi: Some(-54),
        best_rssi: Some(-54),
        product_id: Some(0x030002),
        embedded_mac: Some(address.clone()),
        device_status: None,
        first_seen: now,
        last_seen: now,
        count: 1,
        addresses: vec![address],
    }
}

/// An answer as a factory-new charger gives it, for the simulator and for pictures of the window.
pub fn simulated_check(address: &str) -> VerifyDeviceResult {
    VerifyDeviceResult {
        address: address.into(),
        advertising_address: address.into(),
        mtu: 517,
        state: x783_protocol::StateSnapshot {
            timestamp: now_epoch_s(),
            mode_code: 0,
            mode_label: "Adaptive".into(),
            mode_detail: String::new(),
            mode_block: vec![0, 0],
            brightness: Some(100),
            sleep_time: Some(5),
            mcu_version: Some(58),
            screensaver: None,
            raw_frame: String::new(),
        },
        ports: x783_protocol::PortSnapshot {
            timestamp: now_epoch_s(),
            ports: Vec::new(),
            total_watts: 0.0,
            raw_frame: String::new(),
            warnings: Vec::new(),
        },
    }
}

/// The advertisement of a charger the owner chose. Older ones are refused before anything is written.
pub(crate) fn is_near(c: &Candidate, near: &[String; 2]) -> bool {
    near.contains(&norm_address(&c.advertisement.address)) || near.contains(&norm_address(&c.advertisement.mac))
}
