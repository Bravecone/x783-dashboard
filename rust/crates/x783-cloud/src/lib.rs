//! Native async UGREEN Cloud engine, account session manager, RTCX gateway client,
//! and custom wallpaper pipeline for UGREEN Nexode Pro 300W (X783) — Phase R2.

pub mod account;
pub mod account_flow;
pub mod account_session;
pub mod auth_broker;
pub mod devices;
pub mod diag;
pub mod engine;
pub mod error;
pub mod gateway;
pub mod http;
pub mod rsa_login;
pub mod wallpapers;

pub use account::{
    APP_IDENTITY_HEADERS, AccountApi, AccountIdentity, AccountSession, AppInfo, REGIONS,
    UnbindOutcome, UploadSlot, WallpaperLists, account_tag, jwt_expiry, region_base_url,
    region_label, valid_gateway_domain, valid_presigned_upload_url,
};
pub use account_flow::{AccountFlowCoordinator, ManagementError, RegistrationCheck, WallpaperSources};
pub use account_session::{
    APP_IDENTITY, AccountSessionManager, AccountStatus, ManagedAccountApi, PHONE_SESSION_NOTICE,
};
pub use auth_broker::{
    AccountAuthSnapshot, AccountEndedReason, AuthBroker, AuthPurpose, BrokerSignInOutcome,
    GatewayLinkOutcome, PROVISIONING_REFRESH_MARGIN_S,
};
pub use devices::{
    AccountChargerEntry, AccountClassification, MatchKind, MatchedCharger, account_chargers, listed_chargers, unfinished_chargers,
    classify_account, extract_macs, match_charger,
};
pub use diag::CloudDiagnostics;
pub use engine::{
    CLOUD_MODES_VALIDATED, CLOUD_WRITES_VALIDATED, CloudEngine, CloudEvent, CloudTiming,
    StoredCloudSession, WriteOutcomeStage, is_validated_cloud_mode, port_snapshot_note,
};
pub use error::CloudError;
pub use gateway::{
    GATEWAY_NOT_LINKED, GATEWAY_OK, GatewayClient, GatewaySessionState, REFRESH_REFUSED,
    SessionOrder, TOKEN_REFUSED, build_string_to_sign, client_unique_key, content_md5_b64,
    parse_http_date, session_order, sign_rtcx,
};
pub use http::{
    HttpRequest, HttpResponse, HttpTransport, RequestStats, ReqwestTransport, StatsSummary,
    TimedTransport, path_of,
};
pub use rsa_login::{MIN_KEY_BITS, encrypt_login, parse_rsa_public_key};
pub use wallpapers::{
    BUILTIN_IDS, BUILTIN_NAMES, CatalogEntry, DECLARED_LIMIT_BYTES, MAX_IMAGE_BYTES,
    MAX_REDIRECTS, MAX_UPLOAD_BYTES, PreflightResult, PreparedWallpaper, SCREEN_H, SCREEN_W,
    StepOutcome, UploadOutcome, UploadStage, WallpaperAdjust, WallpaperFitMode, as_screen,
    KEPT_IDS, as_stored, builtin_name, is_own_picture, download_and_cache_preview_sync_write, download_checked_ugreen,
    fetch_builtin_catalog, is_safe_ugreen_url, load_source_image, pan_delta_to_source,
    prepare_wallpaper, prepare_wallpaper_fit, render_screen_image, render_screen_image_fit,
    run_wallpaper_upload, upload_preflight, validate_upload,
};
