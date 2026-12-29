//! The long operations of setup that need the account, the charger and the journal together. Each runs on its own
//! thread, because the journal may not move between threads, and each ends with exactly one result.

use std::path::PathBuf;
use std::sync::Arc;


use tokio_util::sync::CancellationToken;
use x783_ble::BleRadio;
use x783_cloud::{AuthBroker, AuthPurpose, GatewayClient, HttpTransport, ManagedAccountApi};
use x783_core::dpapi::CloudSessionStore;
use x783_onboarding::{
    AUTH_CODES, AccountContext, Candidate, CloudTelemetry, GatewayCredentials, OnboardingError, ProvisioningDir,
    State as OnbState, SurveyResult, TelemetryChecker, WifiCredentials,
    attempt_workflow, format_colon_mac, recover, scan_x783, survey, unconfirmed_in_account, verify_completion,
};

use super::{AfterSignIn, FailureKind, GatewayBundle, Reply, SESSION_ENDED, SetupEvent, SetupServers, classify_failure, is_near};
use crate::state::{build_onboarding_context, now_epoch_s};

pub(super) struct Job {
    pub broker: Arc<AuthBroker>,
    pub region: String,
    pub radio: Arc<dyn BleRadio>,
    pub provisioning_dir: PathBuf,
    pub settings_dir: PathBuf,
    pub gateway_transport: Arc<dyn HttpTransport>,
    pub servers: SetupServers,
    pub rt: tokio::runtime::Handle,
    pub reply: Reply,
}

/// Why an operation ended before its result.
enum Stop {
    SignIn,
    Message(String),
    Onboarding(OnboardingError),
}

impl From<OnboardingError> for Stop {
    fn from(e: OnboardingError) -> Self {
        if AUTH_CODES.contains(&e.code) && e.code != "gateway_unavailable" { Self::SignIn } else { Self::Onboarding(e) }
    }
}

impl From<x783_cloud::CloudError> for Stop {
    fn from(e: x783_cloud::CloudError) -> Self {
        if e.is_session_expired() { Self::SignIn } else { Self::Message(e.explain()) }
    }
}

impl Stop {
    fn code(&self) -> &'static str {
        match self {
            Self::SignIn => "account_session_ended",
            Self::Message(_) => "ugreen_not_reached",
            Self::Onboarding(e) => e.code,
        }
    }

    fn message(self) -> String {
        match self {
            Self::SignIn => SESSION_ENDED.into(),
            Self::Message(m) => m,
            Self::Onboarding(e) => e.friendly_message(),
        }
    }
}

/// The journal as one line for the report: names of the steps and their states, nothing else is in it.
fn steps(entries: &std::collections::BTreeMap<String, String>) -> String {
    ["BLUETOOTH", "BLE_WIFI", "WIFI", "BLE_LICENSE"]
        .iter()
        .filter_map(|p| entries.get(*p).map(|s| format!("{p} {s}")))
        .collect::<Vec<_>>()
        .join(", ")
}

impl Job {
    fn run<F>(self, work: F)
    where
        F: AsyncFnOnce(&Self) -> SetupEvent + Send + 'static,
    {
        std::thread::spawn(move || {
            let ev = self.rt.clone().block_on(work(&self));
            self.reply.send(ev);
        });
    }

    async fn account(&self, purpose: AuthPurpose) -> Result<(ManagedAccountApi, AccountContext), Stop> {
        let managed = self.broker.ensure_account(Some(&self.region), purpose, None).await?;
        match build_onboarding_context(&managed) {
            Ok(ctx) => Ok((managed, ctx)),
            Err(e) => {
                managed.sign_out();
                Err(Stop::Message(e))
            }
        }
    }

    /// The gateway session that proves readings: the stored one if there is one, otherwise a new one.
    async fn telemetry(
        &self,
        managed: &ManagedAccountApi,
        region: &str,
        serial: &str,
        mac: &str,
        polls: usize,
    ) -> Result<Arc<dyn TelemetryChecker>, Stop> {
        let stored = CloudSessionStore::load(&self.settings_dir)
            .and_then(|m| GatewayCredentials::from_state(&m, region, now_epoch_s()).ok());
        let creds = match stored {
            Some(c) => c,
            None => {
                let gw = GatewayClient::sign_in(managed.inner(), self.gateway_transport.clone()).await?;
                GatewayCredentials::from_new_session(gw.export_session().to_json_map(), region, now_epoch_s())?
            }
        };
        let http = (self.servers.gateway)(&creds.origin)?;
        Ok(Arc::new(CloudTelemetry::new(creds, serial, mac, http, self.servers.settle, polls, None)?))
    }

    /// A new advertisement of the charger: the backend refuses one older than a minute, and typing a password can
    /// take longer than that. After a connection the charger needs a few seconds before it can be heard again.
    async fn fresh(&self, near: &[String; 2]) -> Result<Candidate, OnboardingError> {
        for _ in 0..6 {
            let heard = scan_x783(self.radio.as_ref(), 3.0, CancellationToken::new()).await?;
            if let Some(c) = heard.into_iter().find(|c| is_near(c, near)) {
                return Ok(c);
            }
        }
        Err(OnboardingError::state("fresh_target_advertisement_required"))
    }

    async fn link(&self, region: &str, address: &str) -> Option<GatewayBundle> {
        let gw = self.gateway_transport.clone();
        let (stored, gateway, chargers) =
            self.broker.establish_gateway_for_charger(Some(region), address, gw, 2.0).await.ok()?;
        Some(GatewayBundle { stored: Box::new(stored), gateway, chargers })
    }

    // -------------------------------------------------------------------------------------- read the Wi-Fi list

    pub(super) fn read_wifi(self, near: [String; 2], reset_confirmed: bool) {
        self.run(async move |job: &Self| {
            let res: Result<SetupEvent, Stop> = async {
                let candidate = job.fresh(&near).await?;
                let prov = ProvisioningDir::new(&job.provisioning_dir);
                let read = survey(job.radio.as_ref(), &candidate, prov.factor_provider(), 20.0).await?;
                // Has this PC registered this charger before? Then a new attempt has to be opened first
                let (managed, ctx) = job.account(AuthPurpose::AccountOperation).await?;
                managed.sign_out();
                let journal = prov.open_journal()?;
                let entries = journal.entries_map(&attempt_workflow(&journal, &ctx, &read.serial, &read.mac)?);
                if !entries.is_empty() {
                    if !reset_confirmed && classify_failure(&entries) != FailureKind::AccountRejected {
                        return Ok(SetupEvent::ResetNeeded);
                    }
                    recover(&read, &ctx, &journal, (job.servers.account)(&ctx.region, None)?.as_ref(), None).await?;
                }
                Ok(SetupEvent::WifiRead(Box::new(read)))
            }
            .await;
            match res {
                Ok(ev) => ev,
                Err(Stop::SignIn) => {
                    SetupEvent::SignInNeeded { notice: SESSION_ENDED.into(), then: AfterSignIn::Prepare }
                }
                Err(stop) => SetupEvent::Failed { code: stop.code(), message: stop.message() },
            }
        });
    }

    // -------------------------------------------------------------------------------------- registration

    pub(super) fn register(self, read: SurveyResult, wifi: WifiCredentials) {
        self.run(async move |job: &Self| {
            // Until `provision_live` nothing is written, so these failures can be tried again at once
            let ready: Result<_, Stop> = async {
                let (managed, ctx) = job.account(AuthPurpose::Provisioning).await?;
                let telemetry = job.telemetry(&managed, &ctx.region, &read.serial, &read.mac, 10).await;
                managed.sign_out();
                let near = [x783_core::config::norm_address(&read.address), x783_core::config::norm_address(&read.mac)];
                Ok((ctx, telemetry?, job.fresh(&near).await?))
            }
            .await;
            let (ctx, telemetry, candidate) = match ready {
                Ok(r) => r,
                Err(Stop::SignIn) => {
                    return SetupEvent::SignInNeeded { notice: SESSION_ENDED.into(), then: AfterSignIn::Wifi };
                }
                Err(stop) => {
                    // The page before opened a new attempt if there was an old one, so the journal has nothing of this run
                    return SetupEvent::RegistrationFailed {
                        kind: FailureKind::NotAttempted,
                        code: stop.code().into(),
                        message: stop.message(),
                        journal: String::new(),
                    };
                }
            };
            let prov = ProvisioningDir::new(&job.provisioning_dir);
            let stage = job.reply.clone();
            let on_state: x783_onboarding::StateCallback =
                Box::new(move |st: OnbState| stage.send(SetupEvent::Stage(st)));
            let res = prov
                .provision_live(
                    &read,
                    &candidate,
                    job.radio.as_ref(),
                    &ctx,
                    wifi,
                    telemetry.clone(),
                    Some(on_state),
                    &job.servers.account,
                )
                .await;
            let device = match res {
                Ok(outcome) => outcome.device,
                Err(err) => match job.confirm(&prov, &ctx, &read.serial, &read.mac, telemetry.as_ref()).await {
                    // The licence answer can come late: then UGREEN itself confirms the registration
                    Ok(device) => device,
                    Err(_) => {
                        let entries = prov.open_journal().and_then(|j| {
                            Ok(j.entries_map(&attempt_workflow(&j, &ctx, &read.serial, &read.mac)?))
                        });
                        // An unreadable journal is no proof that nothing was sent
                        let (kind, journal) = entries.map_or((FailureKind::Unknown, "unreadable".into()), |e| {
                            (classify_failure(&e), steps(&e))
                        });
                        if kind == FailureKind::NotAttempted && AUTH_CODES.contains(&err.code) {
                            return SetupEvent::SignInNeeded { notice: SESSION_ENDED.into(), then: AfterSignIn::Wifi };
                        }
                        let mut code = err.server_code.map_or(err.code.to_string(), |n| format!("{} ({n})", err.code));
                        if err.code == "device_command_rejected" && !err.detail.is_empty() {
                            code = format!("{code} ({})", x783_onboarding::error::sanitize_detail(&err.detail));
                        }
                        return SetupEvent::RegistrationFailed { kind, code, message: err.friendly_message(), journal };
                    }
                },
            };
            job.registered(&ctx.region, device, &read.address).await
        });
    }

    async fn confirm(
        &self,
        prov: &ProvisioningDir,
        ctx: &AccountContext,
        serial: &str,
        mac: &str,
        telemetry: &dyn TelemetryChecker,
    ) -> Result<x783_onboarding::CloudDevice, OnboardingError> {
        let journal = prov.open_journal()?;
        let http = (self.servers.account)(&ctx.region, None)?;
        let device = verify_completion(serial, mac, ctx, &journal, telemetry, http.as_ref(), None).await?;
        prov.clear_pending_completion();
        Ok(device)
    }

    async fn registered(&self, region: &str, device: x783_onboarding::CloudDevice, fallback: &str) -> SetupEvent {
        let address = format_colon_mac(&device.mac).unwrap_or_else(|_| fallback.to_string());
        let link = self.link(region, &address).await;
        SetupEvent::Registered { name: device.device_name, address, link }
    }

    // -------------------------------------------------------------------------------------- an earlier registration

    pub(super) fn check_earlier(self) {
        self.run(async move |job: &Self| {
            let prov = ProvisioningDir::new(&job.provisioning_dir);
            let res: Result<SetupEvent, Stop> = async {
                let (managed, ctx) = job.account(AuthPurpose::AccountOperation).await?;
                let journal = prov.open_journal();
                let checked = async {
                    let journal = journal?;
                    let target = match prov.load_pending_completion(None) {
                        Some(p) => Some((p.serial, p.mac)),
                        None => unconfirmed_in_account(&ctx, &journal, (job.servers.account)(&ctx.region, None)?.as_ref(), None)
                            .await?
                            .into_iter()
                            .next()
                            .map(|d| (d.serial, d.mac)),
                    };
                    let Some((serial, mac)) = target else {
                        return Err(Stop::Message(
                            "UGREEN does not list that charger. Reset it on its own display, then set it up as a new charger.".into(),
                        ));
                    };
                    let telemetry = job.telemetry(&managed, &ctx.region, &serial, &mac, 5).await?;
                    Ok(job.confirm(&prov, &ctx, &serial, &mac, telemetry.as_ref()).await?)
                }
                .await;
                managed.sign_out();
                let device = checked?;
                Ok(job.registered(&ctx.region, device, "").await)
            }
            .await;
            match res {
                Ok(ev) => ev,
                Err(Stop::SignIn) => {
                    SetupEvent::SignInNeeded { notice: SESSION_ENDED.into(), then: AfterSignIn::CheckEarlier }
                }
                Err(stop) => SetupEvent::EarlierChecked {
                    still_pending: prov.unconfirmed_setup(None),
                    message: format!("Not confirmed. {}", stop.message()),
                },
            }
        });
    }
}
