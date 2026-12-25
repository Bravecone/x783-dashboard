//! Unified single-entry authentication broker (Phase R5.2).
//!
//! Consolidates credential entry and session renewal across First-Run, Settings, Devices,
//! Wallpaper Upload, and Guided Enrollment while strictly preserving the two-session architecture:
//! - **Cloud Monitoring Link** (`cloud-session.bin`, owned by `CloudEngine`): independent gateway
//!   lineage that rotates silently via `30314` refresh and is NOT evicted by the phone app.
//! - **UGREEN Account Sign-In** (`account-session.bin`, owned by `AccountSessionManager`): app
//!   identity session used for device management, wallpapers, enrollment, and gateway derivation.
//!
//! Key guarantees:
//! - Passwords are held only in `Zeroizing<String>` during the single RSA sign-in RPC and never
//!   persisted to disk or logged.
//! - Signing in once establishes `account-session.bin` and, when Cloud monitoring needs a link,
//!   silently exchanges it for a gateway session (`GatewayClient::sign_in`) with zero second prompt.
//! - If Cloud monitoring already has a healthy gateway session, signing in or refreshing the
//!   account session never disturbs or replaces that healthy gateway session.
//! - Before Guided Enrollment (`AuthPurpose::Provisioning`), automatically refreshes the account
//!   session single-flight if `< 660 s` remain so provisioning never hits
//!   `account_window_too_short_for_provisioning`.

use std::sync::Arc;

use serde_json::Value;
use x783_core::config::norm_address;
use zeroize::Zeroizing;

use crate::account::{AccountIdentity, account_tag, now_epoch_s, region_label};
use crate::account_flow::AccountFlowCoordinator;
use crate::account_session::{AccountSessionManager, ManagedAccountApi};
use crate::devices::{AccountChargerEntry, MatchKind, account_chargers, match_charger};
use crate::engine::StoredCloudSession;
use crate::error::CloudError;
use crate::gateway::GatewayClient;
use crate::http::HttpTransport;

/// Proactive refresh threshold before entering `x783-onboarding::provision_live` (`>= 600 s` required).
pub const PROVISIONING_REFRESH_MARGIN_S: f64 = 660.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountEndedReason {
    None,
    SignedOut,
    EvictedByOtherSignIn,
    Unreadable,
    Other(String),
}

impl AccountEndedReason {
    pub fn from_ended_str(ended: &str) -> Self {
        match ended.trim() {
            "" => Self::None,
            "signed_out" => Self::SignedOut,
            "refused" => Self::EvictedByOtherSignIn,
            "unreadable" => Self::Unreadable,
            other => Self::Other(other.to_string()),
        }
    }
}

/// Non-contradictory snapshot of the UGREEN Account Sign-In (separate from Cloud Monitoring Link).
#[derive(Debug, Clone)]
pub struct AccountAuthSnapshot {
    pub signed_in: bool,
    pub region: String,
    pub email: String,
    pub masked_email: String,
    pub account_tag: String,
    pub ended: AccountEndedReason,
    pub remaining_s: f64,
    pub renewable: bool,
}

impl AccountAuthSnapshot {
    pub fn status_headline(&self) -> String {
        if self.signed_in {
            format!("Signed in · {}", region_label(&self.region))
        } else {
            match &self.ended {
                AccountEndedReason::EvictedByOtherSignIn => {
                    "Signed out (ended by another sign-in, e.g. phone app)".into()
                }
                AccountEndedReason::Unreadable => {
                    "Signed out (saved session unreadable — sign in again)".into()
                }
                AccountEndedReason::SignedOut => "Signed out".into(),
                AccountEndedReason::None => "Not signed in".into(),
                AccountEndedReason::Other(r) => format!("Signed out ({r})"),
            }
        }
    }

    pub fn status_detail(&self) -> String {
        if self.signed_in {
            if self.renewable {
                "Active app session · renews automatically while active (DPAPI protected)".into()
            } else {
                "Active app session (DPAPI protected)".into()
            }
        } else if !self.masked_email.is_empty() {
            format!(
                "{} · {} · Sign in only when managing devices, wallpapers, or setup.",
                self.masked_email,
                region_label(&self.region)
            )
        } else {
            "Sign in only when adding/removing chargers, uploading wallpapers, or reconnecting Cloud."
                .into()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthPurpose {
    /// Standard account action (device list, unbind, wallpaper upload, gateway re-link).
    AccountOperation,
    /// Guided BLE enrollment (`provision_live`): enforces `>= 660 s` remaining JWT window.
    Provisioning,
}

pub enum GatewayLinkOutcome {
    /// Existing Cloud monitoring link was already healthy and was left completely undisturbed.
    PreservedHealthy,
    /// Gateway session was silently derived from the single sign-in (zero second password prompt).
    Established {
        stored: Box<StoredCloudSession>,
        gateway: Arc<GatewayClient>,
        charger: AccountChargerEntry,
    },
    /// No single exact charger matched yet (0 chargers or user must pick in Setup).
    NoMatchingCharger,
    /// Caller requested account-only sign-in without gateway linking.
    Skipped,
}

impl std::fmt::Debug for GatewayLinkOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PreservedHealthy => f.write_str("GatewayLinkOutcome::PreservedHealthy"),
            Self::Established { charger, .. } => f
                .debug_struct("GatewayLinkOutcome::Established")
                .field("charger_name", &charger.name)
                .finish_non_exhaustive(),
            Self::NoMatchingCharger => f.write_str("GatewayLinkOutcome::NoMatchingCharger"),
            Self::Skipped => f.write_str("GatewayLinkOutcome::Skipped"),
        }
    }
}

#[derive(Debug)]
pub struct BrokerSignInOutcome {
    pub region: String,
    pub email: String,
    pub account_tag: String,
    pub raw_devices: Vec<Value>,
    pub chargers: Vec<AccountChargerEntry>,
    pub gateway: GatewayLinkOutcome,
    pub gateway_error: Option<String>,
}

/// Mask an email address for calm UI display without leaking full PII in screenshots/status cards.
pub fn mask_email(email: &str) -> String {
    let trimmed = email.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let Some((local, domain)) = trimmed.split_once('@') else {
        return "••••".into();
    };
    let mut chars = local.chars();
    let first = chars.next().map(|c| c.to_string()).unwrap_or_default();
    let second = chars.next().map(|c| c.to_string()).unwrap_or_default();
    if local.chars().count() <= 2 {
        format!("{first}•••@{domain}")
    } else {
        format!("{first}{second}•••@{domain}")
    }
}

/// Consolidated single-entry authentication broker shared by all R5 surfaces.
pub struct AuthBroker {
    accounts: Arc<AccountSessionManager>,
}

impl AuthBroker {
    pub fn new(accounts: Arc<AccountSessionManager>) -> Arc<Self> {
        Arc::new(Self { accounts })
    }

    pub fn accounts(&self) -> &Arc<AccountSessionManager> {
        &self.accounts
    }

    /// Return a calm, unambiguous snapshot of the UGREEN Account Sign-In state.
    pub fn snapshot(&self) -> AccountAuthSnapshot {
        let st = self.accounts.status();
        let now = now_epoch_s();
        let remaining_s = if st.signed_in && st.expires_at > 0.0 {
            (st.expires_at - now).max(0.0)
        } else {
            0.0
        };
        let region = if st.region.is_empty() {
            "america".to_string()
        } else {
            st.region
        };
        AccountAuthSnapshot {
            signed_in: st.signed_in,
            region,
            masked_email: mask_email(&st.email),
            email: st.email,
            account_tag: st.account_tag,
            ended: AccountEndedReason::from_ended_str(&st.ended),
            remaining_s,
            renewable: st.renewable,
        }
    }

    /// Ensure an active app-identity account session, transparently refreshing single-flight when
    /// expired OR when `purpose == AuthPurpose::Provisioning` and `< 660 s` remain.
    ///
    /// Never disturbs `cloud-session.bin` or healthy Cloud monitoring if the account session is
    /// missing or refused (`100009`).
    pub async fn ensure_account(
        &self,
        region: Option<&str>,
        purpose: AuthPurpose,
        transport_override: Option<Arc<dyn HttpTransport>>,
    ) -> Result<ManagedAccountApi, CloudError> {
        self.ensure_account_at(region, purpose, transport_override, now_epoch_s())
            .await
    }

    /// Deterministic-clock variant of [`Self::ensure_account`] for exact unit testing.
    pub async fn ensure_account_at(
        &self,
        region: Option<&str>,
        purpose: AuthPurpose,
        transport_override: Option<Arc<dyn HttpTransport>>,
        now_s: f64,
    ) -> Result<ManagedAccountApi, CloudError> {
        let managed = self
            .accounts
            .ensure(region, None, AccountIdentity::App, transport_override)
            .await?;

        if purpose == AuthPurpose::Provisioning {
            let remaining = managed
                .session()
                .map(|s| s.expires_at - now_s)
                .unwrap_or(0.0);
            if remaining < PROVISIONING_REFRESH_MARGIN_S {
                managed.refresh().await?;
            }
        }
        Ok(managed)
    }

    /// Consolidated single-credential-entry sign-in:
    /// 1. Performs one app-identity RSA sign-in (persists `account-session.bin` via DPAPI, zeroizes password).
    /// 2. Reads the account's read-only device inventory.
    /// 3. If `link_gateway_if_needed` is true and `!existing_gateway_healthy`, silently derives a
    ///    fresh Cloud Monitoring Link (`GatewayClient` + `StoredCloudSession`) for the target (or
    ///    sole) X783 charger — **zero second password prompt**.
    /// 4. If `existing_gateway_healthy` is true, leaves the active Cloud Monitoring Link untouched.
    #[allow(clippy::too_many_arguments)]
    pub async fn sign_in_and_link(
        &self,
        region: &str,
        email: &str,
        password: Zeroizing<String>,
        target_address: Option<&str>,
        existing_gateway_healthy: bool,
        link_gateway_if_needed: bool,
        gateway_transport: Arc<dyn HttpTransport>,
        write_settle_s: f64,
    ) -> Result<BrokerSignInOutcome, CloudError> {
        let trimmed_email = email.trim().to_string();
        let managed = self
            .accounts
            .sign_in(region, &trimmed_email, &password, None)
            .await?;
        drop(password);

        let uid = managed
            .session()
            .map(|s| s.user_id)
            .unwrap_or_default();
        let tag = account_tag(managed.region(), &uid);

        let raw_devices = match AccountFlowCoordinator::read_devices_with_retry(&managed).await {
            Ok(list) => list,
            Err(err) => {
                managed.sign_out();
                return Err(err);
            }
        };
        let chargers = account_chargers(&raw_devices);

        let mut gateway_error = None;
        let gateway = if !link_gateway_if_needed {
            GatewayLinkOutcome::Skipped
        } else if existing_gateway_healthy {
            GatewayLinkOutcome::PreservedHealthy
        } else {
            let candidate_addr = target_address
                .map(norm_address)
                .filter(|a| !a.is_empty())
                .or_else(|| {
                    if chargers.len() == 1 {
                        Some(chargers[0].address.clone())
                    } else {
                        None
                    }
                });
            match candidate_addr {
                Some(addr) => match Self::derive_gateway_from_managed(
                    &managed,
                    &raw_devices,
                    &addr,
                    gateway_transport,
                    write_settle_s,
                )
                .await
                {
                    Ok((stored, gw, charger)) => GatewayLinkOutcome::Established {
                        stored: Box::new(stored),
                        gateway: gw,
                        charger,
                    },
                    Err(CloudError::Identity(_)) => GatewayLinkOutcome::NoMatchingCharger,
                    Err(err) => {
                        gateway_error = Some(err.to_string());
                        GatewayLinkOutcome::NoMatchingCharger
                    }
                },
                None => GatewayLinkOutcome::NoMatchingCharger,
            }
        };

        let final_region = managed.region().to_string();
        managed.sign_out();

        Ok(BrokerSignInOutcome {
            region: final_region,
            email: trimmed_email,
            account_tag: tag,
            raw_devices,
            chargers,
            gateway,
            gateway_error,
        })
    }

    /// Derive a fresh Cloud Monitoring Link (`StoredCloudSession` + `GatewayClient`) for a specific
    /// charger using the already-active `account-session.bin` (zero password prompt).
    pub async fn establish_gateway_for_charger(
        &self,
        region: Option<&str>,
        ble_address: &str,
        gateway_transport: Arc<dyn HttpTransport>,
        write_settle_s: f64,
    ) -> Result<(StoredCloudSession, Arc<GatewayClient>, Vec<AccountChargerEntry>), CloudError> {
        let managed = self
            .ensure_account(region, AuthPurpose::AccountOperation, None)
            .await?;
        let raw_devices = match AccountFlowCoordinator::read_devices_with_retry(&managed).await {
            Ok(list) => list,
            Err(err) => {
                managed.sign_out();
                return Err(err);
            }
        };
        let chargers = account_chargers(&raw_devices);
        let res = Self::derive_gateway_from_managed(
            &managed,
            &raw_devices,
            ble_address,
            gateway_transport,
            write_settle_s,
        )
        .await;
        managed.sign_out();
        let (stored, gw, _) = res?;
        Ok((stored, gw, chargers))
    }

    /// Exchange an already-authenticated `ManagedAccountApi` + `deviceList` for an exact-matched
    /// RTCX `GatewayClient` and `StoredCloudSession`.
    pub async fn derive_gateway_from_managed(
        managed: &ManagedAccountApi,
        raw_devices: &[Value],
        ble_address: &str,
        gateway_transport: Arc<dyn HttpTransport>,
        write_settle_s: f64,
    ) -> Result<(StoredCloudSession, Arc<GatewayClient>, AccountChargerEntry), CloudError> {
        let matched = match_charger(raw_devices, ble_address)?;
        if matched.match_kind != MatchKind::Exact {
            return Err(CloudError::Identity(
                "Cloud monitoring requires an exact charger MAC match".into(),
            ));
        }
        let gw = GatewayClient::sign_in(managed.inner(), gateway_transport)
            .await?
            .with_settle(write_settle_s);
        let uid = managed
            .session()
            .map(|s| s.user_id)
            .unwrap_or_default();
        let tag = account_tag(managed.region(), &uid);
        let chargers = account_chargers(raw_devices);
        let norm_addr = norm_address(ble_address);
        let entry = chargers
            .iter()
            .find(|c| norm_address(&c.address) == norm_addr)
            .cloned()
            .unwrap_or(AccountChargerEntry {
                address: norm_addr.clone(),
                iot_id: matched.iot_id.clone(),
                name: matched.name.clone(),
                device_code: matched.device_code.clone(),
                online: matched.online,
            });
        let stored = StoredCloudSession {
            region: managed.region().to_string(),
            account: tag,
            address: norm_addr,
            iot_id: matched.iot_id,
            name: matched.name,
            device_code: matched.device_code,
            chargers,
            gateway: gw.export_session(),
        };
        Ok((stored, gw, entry))
    }

    /// Sign out of the UGREEN Account session.
    /// When `forget == false`, keeps email/region hint and NEVER touches `cloud-session.bin`.
    pub fn sign_out(&self, forget: bool) {
        self.accounts.sign_out(forget);
    }
}
