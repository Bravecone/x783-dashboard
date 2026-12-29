//! Native Rust encrypted BLE provisioning, APK Signature Scheme v2 verifier, A08/A09 parsers,
//! DPAPI setup-factor store, and crash-safe append-only SQLite provisioning journal for UGREEN X783.

pub mod account;
pub mod authorization;
pub mod cloud_telemetry;
pub mod compatibility;
pub mod crypto;
pub mod discovery;
pub mod error;
pub mod framing;
pub mod journal;
pub mod official_download;
pub mod orchestrator;
pub mod package_review;
pub mod packetization;
pub mod payloads;
pub mod setup_service;
pub mod transport;

pub use account::{
    APP_IDENTITY_HEADERS, AccountApi, AccountBackend, AccountContext, AccountPreflight, BindPhase,
    BindRequest, BindResponse, CatalogProduct, CloudDevice, LiveAccountBackend, OnboardingHttp,
    ReqwestAccountHttp, TelemetryChecker, X783_CATALOG_NAME, bind_reply_shape, build_bind_request,
    common_headers, inventory_records, lookup_rtcx_domain, normalize_x783_inventory,
    parse_unique_json, parse_x783_inventory, preflight_account, reconcile_inventory, region_host,
    require_account_ok, validate_rtcx_domain,
};
pub use authorization::{RUN_DEADLINE_S, STEPS, WriteScope, append_audit, open_user_confirmed_scope};
pub use cloud_telemetry::{
    CloudTelemetry, GatewayCredentials, GatewayReply, GatewayTransport, PATH_QUERY, PATH_READ,
    PATH_STATUS, ReqwestGatewayTransport, expected_aa06_query_hex, validate_gateway_origin,
};
pub use compatibility::{
    COMPANION_MEMBER, COMPANION_SHA256, COMPANION_SIZE, EXTRACTION_PROFILE, EXTRACTION_PROFILE_V2,
    FACTOR_VA, FACTOR_VA_V2, IMPLEMENTATIONS, Implementation, KNOWN_RELEASES, KnownRelease,
    LIBRARY_MEMBER, LIBRARY_SHA256, LIBRARY_SIZE, LIBRARY_V2_SHA256, LIBRARY_V2_SIZE,
    SIGNER_DIRECT, SIGNER_PLAY, ZC_ARM64_V1, ZC_ARM64_V2, crypto_self_test, implementation_for,
    known_release, sha256_hex,
};
pub use crypto::{EncryptedSession, FactorProvider, ImportedFactor, MemoryFactor, SessionState, TrafficCipher};
pub use discovery::{
    CHARACTERISTIC_UUID, COMPANY, Candidate, FRESH_ADVERTISEMENT_MAX_AGE_S, GattProfile,
    OnboardingAdvertisement, SERVICE_UUID, TargetPin, X783_PRODUCT, choose_candidate,
    parse_ad_record, parse_ble_manufacturer_map, parse_manufacturer, select_device,
    target_fingerprint,
};
pub use error::{AUTH_CODES, ErrorKind, OnboardingError, ReviewIdentity, WRITE_PHASES, friendly};
pub use framing::{Frame, FrameStream, MAX_PAYLOAD, NOTIFY, QUERY, SET, crc16, fragment};
pub use journal::{
    BindEntry, BindJournal, COMPLETE_PHASES, COMPLETION_KIND, COMPLETION_KINDS, GENERATION_KIND,
    Generation, IN_RUN_COMPLETION_KIND, LICENCE_COMPLETION_KIND, RECONCILIATION_KINDS,
    RECOVERY_KINDS, RECOVERY_OFFICIAL_APP, RECOVERY_VERIFIED_ABSENT, ReconciliationRecord,
    entries_all_accepted, entries_cloud_verifiable, generation_workflow_id, workflow_id_for,
};
pub use official_download::{
    DEADLINE_S, DOWNLOAD_HOSTS, DownloadBody, DownloadHttpResponse, DownloadOpener, FactorStatus,
    FactorStoreState, MAX_METADATA, MAX_REDIRECTS, METADATA_HOSTS, METADATA_URL, MIN_PACKAGE,
    MIN_VERSION_CODE, OVERSEAS_PACKAGE, PublishedRelease, READ_TIMEOUT_S, ReqwestDownloadOpener,
    acquire_official, check_store, checked_url, download_release, factor_status, fetch_release,
    import_package, provenance_path, save_factor, set_aside_unreadable,
};
pub use orchestrator::{
    BeforeBindHook, LATE_REPLY_WINDOW_S, LICENSE_RESULT_TIMEOUT_S, MIN_PROVISIONING_WINDOW_S,
    Onboarding, OnboardingOptions, SetupIntent, State, StateCallback, USER_ID_PRODUCTS,
    WIFI_RESULT_TIMEOUT_S,
};
pub use package_review::{
    BoundedZip, MAX_APK, MAX_BUNDLE, MAX_ENTRIES, MAX_LIBRARY, MAX_MANIFEST, MAX_NESTED,
    MAX_NESTED_APK, MAX_STRING_POOL_CHARS, MAX_STRING_POOL_STRINGS, ManifestIdentity,
    PackageProvenance, PackageReview, REVIEWED_PACKAGES, ReviewPolicy, V2_BLOCK_ID, V2_CHUNK,
    ZipEntry, content_digest, extract_elf_factor, extract_elf_factor_at, manifest_identity,
    parse_axml_string_pool, review_package_bytes, review_package_bytes_with_policy,
    review_package_file, review_package_file_with_policy, verify_apk_v2,
};
pub use packetization::{PacketAssembler, packetize};
pub use payloads::{
    IdentityProof, PROOF_SERIAL_BYTES, SERIAL_MAX_BYTES, WifiCredentials, WifiNetwork,
    canonical_mac, format_colon_mac, license_payload, parse_identity_proof, parse_proof_serial,
    parse_serial, parse_wifi_list, prefixed, reconcile_proof, require_success, text_bytes,
    user_id_payload, utf8, wifi_payload, wifi_result,
};
pub use setup_service::{
    AccountHttpFactory, live_account_http,
    PendingCompletion, ProvisionOutcome, ProvisioningDir, RecoverOutcome, SCAN_SECONDS,
    SurveyResult, attempt_workflow, bounded_timeout, provision_with_adapters, recover, scan_x783,
    survey, unconfirmed_in_account, verify_completion, write_diagnostics_file,
};
pub use transport::{
    BoxFuture, DiagnosticFailure, GattTransport, LiveSchedule, MAX_STRAY_NOTIFICATIONS,
    OnboardingGattBackend, SecureChannel, TransportDiagnostics, WinRtOnboardingBackend,
};
