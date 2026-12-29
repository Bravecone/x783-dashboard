//! Single app-identity UGREEN account session manager (`desktop/x783_dashboard/account_session.py`).
//!
//! Enforces:
//! - One UGREEN CONNECT (`app`) session per process stored via DPAPI in `account-session.bin`.
//! - Passwords are never persisted.
//! - Lightweight [`ManagedAccountApi`] copies isolate per-flow `sign_out()`.
//! - Single-flight refresh with `generation` fencing prevents stale concurrent writes.
//! - Corrupt/foreign files are set aside (`.unreadable`), never silently overwritten.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use x783_core::dpapi::{AccountLoadOutcome, AccountSessionStore};
use x783_core::logsafe;

use crate::account::{
    AccountApi, AccountIdentity, AccountSession, account_tag, now_epoch_s, session_to_record,
};
use crate::error::CloudError;
use crate::http::HttpTransport;

pub const APP_IDENTITY: AccountIdentity = AccountIdentity::App;
pub const PHONE_SESSION_NOTICE: &str = "UGREEN keeps one app session per account. Signing in here may sign out the UGREEN phone app, and signing in on your phone ends this PC account session (live monitoring is unaffected).";

#[derive(Debug, Clone, Default)]
pub struct AccountStatus {
    pub signed_in: bool,
    pub email: String,
    pub region: String,
    pub user_id: String,
    pub account_tag: String,
    pub identity: String,
    pub expires_at: f64,
    pub renewable: bool,
    pub ended: String,
    pub serial: i64,
}

#[derive(Debug, Clone)]
struct StoredState {
    identity: AccountIdentity,
    region: String,
    email: String,
    session: Option<AccountSession>,
    ended: String,
    serial: i64,
    generation: u64,
}

impl Default for StoredState {
    fn default() -> Self {
        Self {
            identity: APP_IDENTITY,
            region: String::new(),
            email: String::new(),
            session: None,
            ended: String::new(),
            serial: 0,
            generation: 0,
        }
    }
}

/// Process-wide owner of the single UGREEN CONNECT app-identity account session.
pub struct AccountSessionManager {
    folder: PathBuf,
    transport: Arc<dyn HttpTransport>,
    state: Mutex<StoredState>,
    refresh_lock: tokio::sync::Mutex<()>,
    retry_delay_s: f64,
    unsaved: std::sync::atomic::AtomicBool,
}

impl AccountSessionManager {
    pub fn new(folder: impl Into<PathBuf>, transport: Arc<dyn HttpTransport>) -> Arc<Self> {
        let folder = folder.into();
        let initial = Self::load_initial(&folder);
        Arc::new(Self {
            folder,
            transport,
            state: Mutex::new(initial),
            refresh_lock: tokio::sync::Mutex::new(()),
            retry_delay_s: crate::account::RETRY_DELAY_S,
            unsaved: false.into(),
        })
    }

    pub fn with_retry_delay(
        folder: impl Into<PathBuf>,
        transport: Arc<dyn HttpTransport>,
        retry_delay_s: f64,
    ) -> Arc<Self> {
        let folder = folder.into();
        let initial = Self::load_initial(&folder);
        Arc::new(Self {
            folder,
            transport,
            state: Mutex::new(initial),
            refresh_lock: tokio::sync::Mutex::new(()),
            retry_delay_s,
            unsaved: false.into(),
        })
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    pub fn transport(&self) -> Arc<dyn HttpTransport> {
        self.transport.clone()
    }

    fn load_initial(folder: &Path) -> StoredState {
        match AccountSessionStore::load(folder) {
            AccountLoadOutcome::Missing => StoredState::default(),
            AccountLoadOutcome::Unreadable => {
                let _ = AccountSessionStore::set_aside(folder);
                StoredState {
                    ended: "unreadable".into(),
                    ..Default::default()
                }
            }
            AccountLoadOutcome::Ok(map) => {
                let identity = map
                    .get("identity")
                    .and_then(Value::as_str)
                    .and_then(AccountIdentity::parse)
                    .unwrap_or(APP_IDENTITY);
                let region = map
                    .get("region")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let email = map
                    .get("email")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let user_id = map
                    .get("user_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let country_code = map
                    .get("country")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let token = map
                    .get("token")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let refresh_token = map
                    .get("refresh_token")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let expires_at = map
                    .get("expires_at")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                let ended = map
                    .get("ended")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let serial = map.get("serial").and_then(Value::as_i64).unwrap_or(0);

                if !email.is_empty() {
                    logsafe::remember(&email, "email");
                }
                let session = if !token.is_empty() && !user_id.is_empty() {
                    logsafe::remember(&token, "token");
                    if !refresh_token.is_empty() {
                        logsafe::remember(&refresh_token, "refresh-token");
                    }
                    logsafe::remember(&user_id, "user-id");
                    Some(AccountSession {
                        token,
                        user_id,
                        country_code,
                        expires_at,
                        refresh_token,
                    })
                } else {
                    None
                };

                StoredState {
                    identity,
                    region,
                    email,
                    session,
                    ended,
                    serial,
                    generation: 1,
                }
            }
        }
    }

    fn persist_locked(&self, st: &StoredState) {
        if st.region.is_empty() && st.email.is_empty() && st.session.is_none() {
            return;
        }
        let rec = session_to_record(
            st.identity,
            &st.region,
            &st.email,
            st.session.as_ref(),
            &st.ended,
            st.serial,
        );
        let failed = !matches!(AccountSessionStore::save(&self.folder, &rec), Ok(true));
        self.unsaved.store(failed, std::sync::atomic::Ordering::Relaxed);
    }

    /// Signed in, but the next start will not know it.
    pub fn unsaved(&self) -> bool {
        self.unsaved.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn retry_saving(&self) {
        if self.unsaved() {
            self.persist_locked(&self.state.lock().unwrap_or_else(|e| e.into_inner()));
        }
    }

    pub fn status(&self) -> AccountStatus {
        let g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (signed_in, user_id, expires_at, renewable) = match &g.session {
            Some(s) if !s.token.is_empty() => (
                true,
                s.user_id.clone(),
                s.expires_at,
                !s.refresh_token.is_empty(),
            ),
            _ => (false, String::new(), 0.0, false),
        };
        AccountStatus {
            signed_in,
            email: g.email.clone(),
            region: g.region.clone(),
            account_tag: account_tag(&g.region, &user_id),
            user_id,
            identity: g.identity.as_str().to_string(),
            expires_at,
            renewable,
            ended: g.ended.clone(),
            serial: g.serial,
        }
    }

    /// Sign in fresh with email and password, persisting the resulting app session via DPAPI.
    pub async fn sign_in(
        self: &Arc<Self>,
        region: &str,
        email: &str,
        password: &str,
        transport_override: Option<Arc<dyn HttpTransport>>,
    ) -> Result<ManagedAccountApi, CloudError> {
        let tr = transport_override.unwrap_or_else(|| self.transport.clone());
        let api = AccountApi::new(region, APP_IDENTITY, tr)?.with_retry_delay(self.retry_delay_s);
        let sess = api.sign_in(email, password).await?;
        let issued = (sess.token.clone(), sess.expires_at);
        {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            g.generation += 1;
            g.serial += 1;
            g.identity = APP_IDENTITY;
            g.region = region.to_string();
            g.email = email.trim().to_string();
            g.session = Some(sess.clone());
            g.ended.clear();
            self.persist_locked(&g);
        }
        Ok(ManagedAccountApi {
            manager: self.clone(),
            api,
            issued: Mutex::new(issued),
        })
    }

    /// Borrow a lightweight copy of the kept account session, enforcing region/account/identity checks.
    pub fn api(
        self: &Arc<Self>,
        region: Option<&str>,
        expected_account_tag: Option<&str>,
        required_identity: AccountIdentity,
        transport_override: Option<Arc<dyn HttpTransport>>,
    ) -> Result<ManagedAccountApi, CloudError> {
        let g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(ref sess) = g.session else {
            let reason = if g.ended.is_empty() {
                "signed_out"
            } else {
                g.ended.as_str()
            };
            return Err(CloudError::SignInRequired {
                reason: reason.to_string(),
                detail: "no stored UGREEN account session".into(),
            });
        };
        if g.identity != required_identity {
            return Err(CloudError::SignInRequired {
                reason: "identity".into(),
                detail: "stored account session has wrong identity".into(),
            });
        }
        if let Some(req_region) = region
            && !req_region.is_empty()
            && g.region != req_region
        {
            return Err(CloudError::SignInRequired {
                reason: "other_region".into(),
                detail: "stored account session is for another region".into(),
            });
        }
        if let Some(req_tag) = expected_account_tag
            && !req_tag.is_empty()
            && account_tag(&g.region, &sess.user_id) != req_tag
        {
            return Err(CloudError::SignInRequired {
                reason: "other_account".into(),
                detail: "stored account session belongs to a different account".into(),
            });
        }

        let tr = transport_override.unwrap_or_else(|| self.transport.clone());
        let api = AccountApi::new(&g.region, g.identity, tr)?.with_retry_delay(self.retry_delay_s);
        api.set_session(Some(sess.clone()));
        let issued = (sess.token.clone(), sess.expires_at);
        Ok(ManagedAccountApi {
            manager: self.clone(),
            api,
            issued: Mutex::new(issued),
        })
    }

    /// Borrow a valid account API copy, refreshing automatically if near/past JWT expiry.
    pub async fn ensure(
        self: &Arc<Self>,
        region: Option<&str>,
        expected_account_tag: Option<&str>,
        required_identity: AccountIdentity,
        transport_override: Option<Arc<dyn HttpTransport>>,
    ) -> Result<ManagedAccountApi, CloudError> {
        let managed = self.api(region, expected_account_tag, required_identity, transport_override)?;
        let valid = managed
            .api
            .session()
            .is_some_and(|s| s.valid(now_epoch_s()));
        if !valid {
            managed.refresh().await?;
        }
        Ok(managed)
    }

    /// Single-flight renewal with generation fencing (`AccountSessionManager._renew`).
    async fn renew(
        &self,
        issued: (String, f64),
        transport: Arc<dyn HttpTransport>,
    ) -> Result<AccountSession, CloudError> {
        let _rf = self.refresh_lock.lock().await;

        let (gen_before, region, identity, snapshot) = {
            let g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(ref cur) = g.session else {
                return Err(CloudError::SignInRequired {
                    reason: if g.ended.is_empty() {
                        "signed_out".into()
                    } else {
                        g.ended.clone()
                    },
                    detail: "account session ended".into(),
                });
            };
            // Another caller already renewed while we waited on `_rf`!
            if (cur.token.as_str(), cur.expires_at) != (issued.0.as_str(), issued.1)
                && cur.valid(now_epoch_s())
            {
                return Ok(cur.clone());
            }
            (g.generation, g.region.clone(), g.identity, cur.clone())
        };

        let temp_api = AccountApi::new(&region, identity, transport)?
            .with_retry_delay(self.retry_delay_s);
        temp_api.set_session(Some(snapshot));

        match temp_api.refresh_account_token().await {
            Ok(fresh) => {
                let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if g.generation != gen_before || g.session.is_none() {
                    return Err(CloudError::SignInRequired {
                        reason: "superseded".into(),
                        detail: "account session changed during refresh".into(),
                    });
                }
                g.session = Some(fresh.clone());
                g.ended.clear();
                self.persist_locked(&g);
                Ok(fresh)
            }
            Err(err) if err.is_transient() || err.is_cancelled_or_offline() => Err(err),
            Err(_) => {
                let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if g.generation == gen_before {
                    if let Some(old) = g.session.take() {
                        logsafe::forget(&old.token);
                        logsafe::forget(&old.refresh_token);
                    }
                    g.ended = "refused".into();
                    self.persist_locked(&g);
                }
                Err(CloudError::SignInRequired {
                    reason: "refused".into(),
                    detail: "UGREEN account session was refused; sign in again".into(),
                })
            }
        }
    }

    /// Sign out (`forget = false` keeps email/region hint; `forget = true` deletes `account-session.bin`).
    pub fn sign_out(&self, forget: bool) {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        g.generation += 1;
        if let Some(old) = g.session.take() {
            logsafe::forget(&old.token);
            logsafe::forget(&old.refresh_token);
        }
        if forget {
            logsafe::forget(&g.email);
            g.email.clear();
            g.region.clear();
            g.ended.clear();
            AccountSessionStore::delete(&self.folder);
        } else {
            g.ended = "signed_out".into();
            self.persist_locked(&g);
        }
    }
}

/// Lightweight per-operation handle backed by [`AccountSessionManager`].
/// Calling [`Self::sign_out`] clears only this copy, never the manager.
pub struct ManagedAccountApi {
    manager: Arc<AccountSessionManager>,
    api: AccountApi,
    issued: Mutex<(String, f64)>,
}

impl ManagedAccountApi {
    pub fn inner(&self) -> &AccountApi {
        &self.api
    }

    pub fn region(&self) -> &str {
        self.api.region()
    }

    pub fn session(&self) -> Option<AccountSession> {
        self.api.session()
    }

    pub fn sign_out(&self) {
        self.api.sign_out();
    }

    /// Renew through the manager's single-flight lock and update this copy's token.
    pub async fn refresh(&self) -> Result<AccountSession, CloudError> {
        let issued = self.issued.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let fresh = self.manager.renew(issued, self.api.transport()).await?;
        self.api.set_session(Some(fresh.clone()));
        *self.issued.lock().unwrap_or_else(|e| e.into_inner()) =
            (fresh.token.clone(), fresh.expires_at);
        Ok(fresh)
    }
}
