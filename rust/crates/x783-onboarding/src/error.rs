//! Fixed public error codes for provisioning (never interpolate secrets, device IDs, or server text).

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Non-secret identity of an official package carrying an unreviewed native library build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewIdentity {
    pub package: String,
    pub version_name: String,
    pub version_code: Option<i64>,
    pub signer_sha256: String,
    pub apk_sha256: String,
    pub library_member: String,
    pub library_size: usize,
    pub library_sha256: String,
    pub companion_member: String,
    pub companion_size: Option<usize>,
    pub companion_sha256: Option<String>,
}

/// Sanitize a short non-secret detail identifier (matches Python `PackageError`).
pub fn sanitize_detail(detail: &str) -> String {
    if detail.is_empty() || detail.len() > 64 {
        return String::new();
    }
    if detail
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b' ' | b'(' | b')' | b'-'))
    {
        detail.to_string()
    } else {
        String::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Onboarding,
    Protocol,
    Crypto,
    State,
    Identity,
    OfflineOnly,
    BindRejected,
    ReconciliationRequired,
    Wifi,
    Package,
    Download,
    DownloadCancelled,
}

#[derive(Debug, Error)]
#[error("{code}")]
pub struct OnboardingError {
    pub kind: ErrorKind,
    pub code: &'static str,
    pub server_code: Option<i64>,
    pub detail: String,
    pub review: Option<Box<ReviewIdentity>>,
}

impl OnboardingError {
    pub fn new(kind: ErrorKind, code: &'static str) -> Self {
        Self {
            kind,
            code,
            server_code: None,
            detail: String::new(),
            review: None,
        }
    }

    pub fn onboarding(code: &'static str) -> Self {
        Self::new(ErrorKind::Onboarding, code)
    }

    pub fn protocol(code: &'static str) -> Self {
        Self::new(ErrorKind::Protocol, code)
    }

    pub fn crypto(code: &'static str) -> Self {
        Self::new(ErrorKind::Crypto, code)
    }

    pub fn state(code: &'static str) -> Self {
        Self::new(ErrorKind::State, code)
    }

    pub fn identity(code: &'static str) -> Self {
        Self::new(ErrorKind::Identity, code)
    }

    pub fn offline_only(code: &'static str) -> Self {
        Self::new(ErrorKind::OfflineOnly, code)
    }

    pub fn bind_rejected(code: &'static str, server_code: Option<i64>) -> Self {
        Self {
            kind: ErrorKind::BindRejected,
            code,
            server_code,
            detail: String::new(),
            review: None,
        }
    }

    pub fn reconciliation_required(code: &'static str) -> Self {
        Self::new(ErrorKind::ReconciliationRequired, code)
    }

    pub fn wifi(code: &'static str) -> Self {
        Self::new(ErrorKind::Wifi, code)
    }

    pub fn package(code: &'static str, detail: &str, review: Option<ReviewIdentity>) -> Self {
        Self {
            kind: ErrorKind::Package,
            code,
            server_code: None,
            detail: sanitize_detail(detail),
            review: review.map(Box::new),
        }
    }

    pub fn download(code: &'static str, detail: &str) -> Self {
        Self {
            kind: ErrorKind::Download,
            code,
            server_code: None,
            detail: sanitize_detail(detail),
            review: None,
        }
    }

    pub fn download_cancelled() -> Self {
        Self::new(ErrorKind::DownloadCancelled, "download_cancelled")
    }

    pub fn friendly_message(&self) -> String {
        friendly(self.code, self.server_code, &self.detail)
    }
}

/// Pre-write authentication failures that a new sign-in resolves.
pub const AUTH_CODES: &[&str] = &[
    "account_signed_out",
    "account_session_rejected_no_refresh",
    "account_session_unavailable",
    "account_context_too_close_to_expiry",
    "account_window_too_short_for_provisioning",
    "account_preflight_rejected_no_relogin",
    "gateway_unavailable",
];

/// Journal phases for a complete X783 setup (no SET0D).
pub const WRITE_PHASES: [&str; 4] = ["BLUETOOTH", "BLE_WIFI", "WIFI", "BLE_LICENSE"];

/// User-facing text for known fixed error codes (matches `desktop/x783_dashboard/pairing.py`).
pub fn friendly(code: &str, server_code: Option<i64>, detail: &str) -> String {
    let template = match code {
        "target_still_bound_before_first_time_test" => {
            "This charger is still registered to a UGREEN account. Remove it in the UGREEN app (or factory-reset it), then search again."
        }
        "pre_bind_wifi_unavailable" => {
            "The charger cannot see that Wi-Fi network. Choose a 2.4 GHz network the charger lists, or move it closer to the router."
        }
        "selected_wifi_unavailable" => {
            "The charger cannot see that Wi-Fi network any more. Search again."
        }
        "wifi_password_rejected" => "The charger reported a wrong Wi-Fi password.",
        "wifi_connect_failed" => "The charger could not join the Wi-Fi network.",
        "wifi_ap_unavailable" => "The charger could not reach the Wi-Fi access point.",
        "operation_timed_out" => "The charger stopped answering.",
        "hardware_disconnected" => "The Bluetooth connection to the charger was lost.",
        "account_bind_rejected" => "UGREEN refused to register the charger.",
        "account_window_too_short_for_provisioning" => {
            "The UGREEN sign-in is about to expire. Sign in again."
        }
        "previous_setup_attempt_needs_recovery" => {
            "An earlier setup of this charger did not finish."
        }
        "fresh_target_advertisement_required" => {
            "The charger is no longer visible over Bluetooth. Search again."
        }
        "connected_target_mismatch" => "A different device answered. Search again.",
        "charger_still_in_account_remove_it_first" => {
            "The charger is still listed in your UGREEN account. Remove it in the Dashboard under Devices, then check again."
        }
        "package_unreadable" | "factor_artifact_unavailable" => {
            "This file is not an Android app package the Dashboard can read."
        }
        "package_wrong_application" => {
            "This is a different app{detail}. Choose the UGREEN CONNECT app package, or use Download from UGREEN."
        }
        "package_incompatible_build" => {
            "This UGREEN CONNECT version{detail} contains setup code that has not been checked for this Dashboard yet, so nothing was used. Its details were saved for a review. An already checked package can still be imported manually."
        }
        "unsupported_factor_artifact" => {
            "This UGREEN CONNECT version has not been checked for this Dashboard. Use Download from UGREEN."
        }
        "factor_library_not_in_package" => {
            "This package does not include the 64-bit (ARM64) part setup needs. Choose the complete package or its ARM64 part, or use Download from UGREEN."
        }
        "package_signature_invalid" => {
            "The package's signature is not valid, so it was not used."
        }
        "package_signer_not_reviewed" => {
            "The package is not signed the way UGREEN signs it, so it was not used."
        }
        "official_release_not_reviewed" => {
            "UGREEN's download service offers an app version{detail} this Dashboard does not use. Nothing was downloaded. Import a checked package manually."
        }
        "stored_factor_unreadable" => {
            "The setup data saved on this PC can no longer be read (for example after a Windows profile change). Choose Replace setup data; the old file is kept."
        }
        "crypto_self_test_failed" => {
            "This PC's encryption check failed, so no setup data was stored. Reinstall the Dashboard."
        }
        "official_package_changed" => {
            "The downloaded file is not the expected UGREEN package, so it was not used."
        }
        "download_link_expired" => "The download link from UGREEN expired. Try again.",
        "download_failed" => {
            "The download from UGREEN did not finish. Check the internet connection and try again."
        }
        "download_redirect_refused" => {
            "The download was sent to an unexpected server, so it was stopped."
        }
        "download_cancelled" => "Download cancelled. Nothing was changed.",
        "stored_factor_does_not_match_reviewed_artifact" => {
            "The setup data already on this PC differs from this package. Nothing was changed."
        }
        "cloud_disabled" => {
            "UGREEN Cloud is off (Bluetooth mode). Switch to UGREEN Cloud to download."
        }
        "account_signed_out"
        | "account_session_rejected_no_refresh"
        | "account_preflight_rejected_no_relogin" => {
            "UGREEN signed this PC out. This happens when the UGREEN app signs in on a phone."
        }
        "account_session_unavailable" => "The UGREEN sign-in has ended.",
        "account_context_too_close_to_expiry" => "The UGREEN sign-in is about to end.",
        "account_changed" => {
            "That is a different UGREEN account. Close this window and start again to use it."
        }
        "account_unreachable" => {
            "UGREEN's servers did not answer. Check the internet connection."
        }
        "gateway_unavailable" => {
            "UGREEN Cloud did not accept the connection for the new charger. Nothing was sent to the charger."
        }
        "unexpected" => {
            "Setup stopped because of an unexpected problem (details are in the log)."
        }
        "handshake_echo_mismatch"
        | "handshake_rejected"
        | "invalid_handshake_response" => {
            "The charger did not accept the secure Bluetooth connection."
        }
        "hardware_link_unusable" => "The Bluetooth connection to the charger could not be used.",
        "unsolicited_response" | "unexpected_command_response" => {
            "The charger sent an unexpected answer, so setup stopped."
        }
        "device_command_rejected" => "The charger answered a setup step with an error{detail}.",
        "wifi_configuration_rejected" => "The charger refused the Wi-Fi settings.",
        "operation_failed" => "A setup step failed.",
        "live_disconnect_unconfirmed" => {
            "Windows did not release the Bluetooth connection to the charger."
        }
        "invalid_bind_response" => "UGREEN's answer to the registration could not be understood.",
        "binding_identity_changed" | "bind_identity_mismatch" => {
            "UGREEN reported a different charger identity than expected."
        }
        "cloud_identity_mismatch" => {
            "UGREEN lists a charger whose identity does not match this one."
        }
        "cloud_identity_missing_or_ambiguous" => {
            "UGREEN does not list this charger exactly once (yet)."
        }
        "cloud_registration_unresolved" => "UGREEN has not finished registering the charger yet.",
        "cloud_telemetry_unconfirmed" => {
            "The charger is registered, but it is not answering through UGREEN yet."
        }
        "cloud_device_not_online" => {
            "The charger is registered, but UGREEN does not report it online yet. Check that its Wi-Fi network has internet."
        }
        "gateway_session_or_request_rejected_no_refresh"
        | "gateway_session_unavailable_no_refresh" => {
            "UGREEN Cloud did not accept the connection used to check the charger."
        }
        "transport_cleanup_failed" => {
            "Setup finished, but closing the Bluetooth connection reported a problem."
        }
        "setup_not_fully_written" => "There is no finished setup waiting to be confirmed.",
        "gateway_snapshot_unavailable" => {
            "The Cloud session that checks the registration afterwards could not be prepared."
        }
        "target_identity_listed_under_other_product" => {
            "Your UGREEN account lists this charger as a different product, so it was not registered."
        }
        "account_transport_failed" => {
            "UGREEN's servers did not answer. Check the internet connection."
        }
        // Never a sentence without a trace: the code says where it stopped, and none of them holds private data
        other => return with_server_code(format!("Setup stopped at a safety check ({other}). Nothing further was sent."), server_code),
    };
    let clean_detail = sanitize_detail(detail);
    let replacement = if clean_detail.is_empty() {
        String::new()
    } else {
        format!(" ({clean_detail})")
    };
    with_server_code(template.replace("{detail}", &replacement), server_code)
}

fn with_server_code(text: String, server_code: Option<i64>) -> String {
    match server_code {
        Some(sc) => format!("{text} (UGREEN code {sc})"),
        None => text,
    }
}
