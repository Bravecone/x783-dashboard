//! Account Flow Coordinator (`desktop/x783_dashboard/app_core/account_flow.py`).
//!
//! Coordinates account acquisition, single-retry read-only inventory fetching, temporary-cloud
//! registration checks from Bluetooth mode, and strict separation of account wallpaper libraries
//! from charger-reported stored IDs.

use std::sync::Arc;

use serde_json::Value;

use crate::account::{AccountIdentity, X783_PRODUCT_SERIAL};
use crate::account_session::{AccountSessionManager, ManagedAccountApi};
use crate::devices::match_charger;
use crate::error::CloudError;
use crate::http::{BoxFuture, HttpRequest, HttpResponse, HttpTransport};

/// Scoped transport wrapper enabling read-only temporary Cloud access for a single flow
/// without ever flipping global `netpolicy::cloud_allowed()` for other tasks or threads.
struct TemporaryCloudTransport {
    inner: Arc<dyn HttpTransport>,
}

impl HttpTransport for TemporaryCloudTransport {
    fn request<'a>(&'a self, mut req: HttpRequest) -> BoxFuture<'a, Result<HttpResponse, CloudError>> {
        req.temporary_cloud = true;
        self.inner.request(req)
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistrationCheck {
    Registered(String),
    Absent(String),
    Unavailable(String),
}

#[derive(Debug, Clone, Default)]
pub struct WallpaperSources {
    pub library: Vec<Value>,
    pub stock_ids: Vec<String>,
    pub device_ids: Vec<String>,
    pub device_source: String,
    pub selected: String,
    pub errors: Vec<String>,
}

/// Canonical management error codes matching `app_core/account_flow.py`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagementError {
    pub code: &'static str,
    pub detail: String,
}

impl std::fmt::Display for ManagementError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

impl std::error::Error for ManagementError {}

pub struct AccountFlowCoordinator;

impl AccountFlowCoordinator {
    /// Acquire a managed account API via fresh credentials or kept session (`ensure`).
    pub async fn acquire_api(
        accounts: &Arc<AccountSessionManager>,
        region: &str,
        credentials: Option<(&str, &str)>,
        account_tag: Option<&str>,
        transport: Option<Arc<dyn HttpTransport>>,
        identity: AccountIdentity,
    ) -> Result<ManagedAccountApi, CloudError> {
        if let Some((email, password)) = credentials {
            accounts.sign_in(region, email, password, transport).await
        } else {
            accounts
                .ensure(Some(region), account_tag, identity, transport)
                .await
        }
    }

    /// Read-only device list fetch with at most one account token refresh on `SessionExpired`.
    pub async fn read_devices_with_retry(
        api: &ManagedAccountApi,
    ) -> Result<Vec<Value>, CloudError> {
        match api.inner().devices().await {
            Ok(list) => Ok(list),
            Err(CloudError::SessionExpired { .. }) => {
                api.refresh().await?;
                api.inner().devices().await
            }
            Err(err) => Err(err),
        }
    }

    /// Read-only strict inventory fetch with at most one account token refresh on `SessionExpired`.
    pub async fn read_inventory_with_retry(
        api: &ManagedAccountApi,
    ) -> Result<Vec<Value>, CloudError> {
        match api.inner().read_inventory_strict().await {
            Ok(list) => Ok(list),
            Err(CloudError::SessionExpired { .. }) => {
                api.refresh().await?;
                api.inner().read_inventory_strict().await
            }
            Err(err) => Err(err),
        }
    }

    /// Fetch account device inventory, canonicalizing errors and always signing out the copy.
    pub async fn fetch_inventory(
        accounts: &Arc<AccountSessionManager>,
        region: &str,
        credentials: Option<(&str, &str)>,
        account_tag: Option<&str>,
        transport: Option<Arc<dyn HttpTransport>>,
    ) -> Result<Vec<Value>, ManagementError> {
        let managed = match Self::acquire_api(
            accounts,
            region,
            credentials,
            account_tag,
            transport,
            AccountIdentity::App,
        )
        .await
        {
            Ok(m) => m,
            Err(err) => return Err(canonicalize_error(err)),
        };

        let res = Self::read_inventory_with_retry(&managed)
            .await
            .map_err(canonicalize_error);
        managed.sign_out();
        res
    }

    /// Read-only registration precheck usable even while the Dashboard is in Bluetooth mode
    /// (uses scoped [`TemporaryCloudTransport`] so no other task or thread is opened to the Cloud).
    pub async fn check_registration(
        accounts: &Arc<AccountSessionManager>,
        region: &str,
        ble_address: &str,
        transport: Option<Arc<dyn HttpTransport>>,
    ) -> RegistrationCheck {
        if !accounts.status().signed_in {
            return RegistrationCheck::Unavailable("no kept UGREEN account session".into());
        }
        let base_tr = transport.unwrap_or_else(|| accounts.transport());
        let scoped: Arc<dyn HttpTransport> = Arc::new(TemporaryCloudTransport { inner: base_tr });
        let managed = match accounts
            .ensure(Some(region), None, AccountIdentity::App, Some(scoped))
            .await
        {
            Ok(m) => m,
            Err(err) => return RegistrationCheck::Unavailable(err.to_string()),
        };
        let devices_res = Self::read_devices_with_retry(&managed).await;
        managed.sign_out();

        match devices_res {
            Ok(devices) => match match_charger(&devices, ble_address) {
                Ok(matched) => RegistrationCheck::Registered(format!(
                    "{} ({})",
                    matched.name,
                    matched.match_kind.as_str()
                )),
                Err(err) => RegistrationCheck::Absent(err.to_string()),
            },
            Err(err) => RegistrationCheck::Unavailable(err.to_string()),
        }
    }

    /// Read wallpaper sources while keeping account library and charger-stored IDs strictly separate.
    /// Never contacts UGREEN when `is_cloud` is `false`.
    #[allow(clippy::too_many_arguments)]
    pub async fn read_wallpaper_sources(
        accounts: &Arc<AccountSessionManager>,
        is_cloud: bool,
        region: &str,
        ble_address: &str,
        device_ids: Vec<String>,
        device_source: &str,
        selected: &str,
        transport: Option<Arc<dyn HttpTransport>>,
    ) -> WallpaperSources {
        let mut out = WallpaperSources {
            library: Vec::new(),
            stock_ids: Vec::new(),
            device_ids,
            device_source: device_source.to_string(),
            selected: selected.to_string(),
            errors: Vec::new(),
        };
        if !is_cloud {
            return out;
        }
        let managed = match accounts
            .ensure(Some(region), None, AccountIdentity::App, transport)
            .await
        {
            Ok(m) => m,
            Err(err) => {
                out.errors.push(err.to_string());
                return out;
            }
        };

        let fetch_res: Result<(), CloudError> = async {
            let devices = Self::read_devices_with_retry(&managed).await?;
            let matched = match_charger(&devices, ble_address)?;
            let lists = managed
                .inner()
                .wallpapers(X783_PRODUCT_SERIAL, &matched.device_code)
                .await?;
            out.stock_ids = lists
                .stock
                .iter()
                .filter_map(|v| v.get("fileNameMd5").and_then(Value::as_str).map(str::to_string))
                .collect();
            out.library = lists.custom;
            Ok(())
        }
        .await;
        managed.sign_out();
        if let Err(err) = fetch_res {
            out.errors.push(err.to_string());
        }
        out
    }
}

fn canonicalize_error(err: CloudError) -> ManagementError {
    match err {
        CloudError::SignInRequired { detail, .. } => ManagementError {
            code: "sign_in_required",
            detail,
        },
        CloudError::Auth(detail) => ManagementError {
            code: "sign_in_refused",
            detail,
        },
        CloudError::SessionExpired { detail, .. } => ManagementError {
            code: "reauthentication_required",
            detail,
        },
        CloudError::Network { .. } | CloudError::Offline | CloudError::Cancelled => ManagementError {
            code: "account_unavailable",
            detail: err.to_string(),
        },
        CloudError::RateLimited { .. } | CloudError::Service { .. } => ManagementError {
            code: "inventory_unavailable",
            detail: err.to_string(),
        },
        CloudError::Protocol { code: 0, detail } => ManagementError {
            code: "invalid_inventory",
            detail,
        },
        other => ManagementError {
            code: "inventory_rejected",
            detail: other.to_string(),
        },
    }
}
