//! Error hierarchy for UGREEN Cloud operations.
//!
//! Security invariant: error messages NEVER contain URLs, tokens, emails, passwords,
//! account IDs, or arbitrary server error bodies (gateway errors carry numeric codes only).

use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CloudError {
    #[error("sign-in failed: {0}")]
    Auth(String),

    #[error("session expired ({code})")]
    SessionExpired { code: i64, detail: String },

    #[error("sign-in required ({reason})")]
    SignInRequired { reason: String, detail: String },

    #[error("rate limited by UGREEN Cloud")]
    RateLimited { code: i64 },

    #[error("UGREEN Cloud service error (status {status}, code {code})")]
    Service {
        status: u16,
        code: i64,
        detail: String,
    },

    #[error("network error ({kind})")]
    Network { kind: String },

    #[error("offline (Bluetooth mode): the UGREEN cloud is not contacted")]
    Offline,

    #[error("request cancelled (shutting down)")]
    Cancelled,

    #[error("charger identity mismatch: {0}")]
    Identity(String),

    #[error("operation not permitted: {0}")]
    Permission(String),

    #[error("operation already in progress: {0}")]
    Busy(String),

    #[error("invalid wallpaper image: {0}")]
    Image(String),

    #[error("cloud protocol error ({code}): {detail}")]
    Protocol { code: i64, detail: String },
}

impl CloudError {
    pub fn is_session_expired(&self) -> bool {
        matches!(
            self,
            Self::SessionExpired { .. } | Self::SignInRequired { .. }
        )
    }

    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            Self::Network { .. } | Self::RateLimited { .. } | Self::Service { .. }
        )
    }

    pub fn is_cancelled_or_offline(&self) -> bool {
        matches!(self, Self::Cancelled | Self::Offline)
    }

    pub fn code(&self) -> Option<i64> {
        match self {
            Self::SessionExpired { code, .. }
            | Self::RateLimited { code }
            | Self::Service { code, .. }
            | Self::Protocol { code, .. } => Some(*code),
            _ => None,
        }
    }

    pub fn outcome_tag(&self) -> &'static str {
        match self {
            Self::Offline => "offline",
            Self::Cancelled => "cancelled",
            Self::RateLimited { .. } => "rate_limited",
            Self::Network { .. } => "network",
            Self::Service { status, .. } if *status >= 500 => "server_5xx",
            Self::Service { .. } => "http_error",
            Self::SessionExpired { .. } | Self::SignInRequired { .. } => "session_expired",
            Self::Auth(_) => "auth",
            Self::Identity(_) => "identity",
            Self::Permission(_) => "permission",
            Self::Busy(_) => "busy",
            Self::Image(_) => "image",
            Self::Protocol { .. } => "protocol",
        }
    }
}
