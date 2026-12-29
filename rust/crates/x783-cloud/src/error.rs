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

    /// Why it did not work, as the rest of a sentence, in words for the user.
    pub fn reason(&self) -> String {
        match self {
            Self::Network { kind } if kind == "Timeout" => "UGREEN Cloud did not answer in time".into(),
            Self::Network { .. } => "UGREEN Cloud could not be reached".into(),
            Self::Service { status, .. } => format!("UGREEN Cloud has a problem at the moment (number {status})"),
            Self::RateLimited { .. } => "UGREEN Cloud received too many requests".into(),
            Self::Auth(why) if why == "invalid email or password" => "the e-mail address or the password is wrong".into(),
            Self::Auth(_) => "UGREEN did not accept the sign-in".into(),
            Self::SessionExpired { .. } | Self::SignInRequired { .. } => "UGREEN ended the sign-in".into(),
            Self::Offline => "UGREEN Cloud is not used while Bluetooth is chosen".into(),
            Self::Cancelled => "the connection was ended".into(),
            Self::Identity(_) => "the charger was not found in your UGREEN account".into(),
            Self::Permission(_) => "the app does not allow this command".into(),
            Self::Busy(_) => "the same is already being done".into(),
            Self::Image(why) => format!("the picture cannot be used ({why})"),
            Self::Protocol { code: 0, .. } => "UGREEN Cloud sent an unexpected answer".into(),
            Self::Protocol { code, .. } => format!("UGREEN refused it (number {code})"),
        }
    }

    /// The reason as a sentence, and what the user can do about it.
    pub fn explain(&self) -> String {
        let next = match self {
            Self::Network { kind } if kind == "Timeout" => "Try again in a few minutes.",
            Self::Network { .. } => "Check the internet connection of this PC, then try again.",
            Self::Service { .. } | Self::Protocol { .. } => "Try again later.",
            Self::RateLimited { .. } => "Wait a few minutes, then try again.",
            Self::Auth(why) if why == "invalid email or password" => "Correct it and try again.",
            Self::Auth(_) => "Check whether the UGREEN app can sign in, then try again.",
            Self::SessionExpired { .. } | Self::SignInRequired { .. } => {
                "This happens when you sign in with the phone app. Sign in here again."
            }
            Self::Offline => "Choose UGREEN Cloud under Devices first.",
            Self::Identity(_) => "Refresh the list of your account and choose the charger there.",
            Self::Busy(_) => "Wait a moment.",
            Self::Image(_) => "Choose another picture.",
            Self::Cancelled | Self::Permission(_) => "Nothing further was sent.",
        };
        let reason = self.reason();
        let mut c = reason.chars();
        let head: String = c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default();
        format!("{head}. {next}")
    }

    /// For the log: kind and number, never the text of a server.
    pub fn technical(&self) -> String {
        match self {
            Self::Network { kind } => format!("network, {kind}"),
            Self::Service { status, code, .. } => format!("service, status {status}, code {code}"),
            other => match other.code() {
                Some(n) => format!("{}, code {n}", other.outcome_tag()),
                None => other.outcome_tag().into(),
            },
        }
    }

    /// The request may have been carried out although no answer says so.
    pub fn leaves_open(&self) -> bool {
        matches!(self, Self::Network { .. } | Self::Service { .. } | Self::Cancelled | Self::Protocol { code: 0, .. })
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
