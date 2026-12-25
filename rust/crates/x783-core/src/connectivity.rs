//! Three-channel connection health model (`UGREEN Cloud`, `Bluetooth`, `Internet`) — pure logic, zero I/O.
//!
//! Exact behavioural port of `desktop/x783_dashboard/connectivity.py`.

use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};

pub const CONNECTED: &str = "connected";
pub const CHARGER_OFFLINE: &str = "charger_offline";
pub const UNAVAILABLE: &str = "unavailable";
pub const AUTH_REQUIRED: &str = "auth_required";
pub const CHECKING: &str = "checking";
pub const UNKNOWN: &str = "unknown";
pub const NOT_USED: &str = "not_used";
pub const DISCOVERABLE: &str = "discoverable";
pub const NOT_DETECTED: &str = "not_detected";
pub const NOT_CHECKED: &str = "not_checked";
pub const AVAILABLE: &str = "available";
pub const LOCAL_ONLY: &str = "local_only";
pub const SERVICE_DOWN: &str = "service_down";
pub const SETUP_REQUIRED: &str = "setup_required";
pub const CONNECT_REQUIRED: &str = "connect_required";

pub const WIN_ONLINE: &str = "online";
pub const WIN_SITE: &str = "site";
pub const WIN_LOCAL: &str = "local";
pub const WIN_DISCONNECTED: &str = "disconnected";
pub const WIN_UNKNOWN: &str = "unknown";

pub const DISCOVERABLE_VALID_S: f64 = 60.0;
pub const NOT_DETECTED_VALID_S: f64 = 300.0;
pub const ANSWER_RECENT_S: f64 = 180.0;

pub const P_DNS: &str = "dns";
pub const P_TIMEOUT: &str = "timeout";
pub const P_NETWORK: &str = "network";
pub const P_SERVICE: &str = "service";
pub const P_GATEWAY: &str = "gateway";
pub const P_RATE: &str = "rate_limit";
pub const P_OFFLINE: &str = "charger_offline";
pub const P_NOT_LINKED: &str = "not_linked";
pub const NOT_LINKED_DETAIL: &str = "UGREEN no longer lists this charger in your account";
pub const P_RECOVERING: &str = "gateway_recovering";
pub const RECOVERING_DETAIL: &str =
    "renewing the Cloud gateway session with your saved UGREEN sign-in";

fn is_network_kind(kind: &str) -> bool {
    matches!(kind, P_DNS | P_TIMEOUT | P_NETWORK)
}

pub fn label_for(state: &str) -> &str {
    match state {
        CONNECTED => "Connected",
        CHARGER_OFFLINE => "Charger offline",
        UNAVAILABLE => "Unavailable",
        AUTH_REQUIRED => "Sign-in required",
        CHECKING => "Checking…",
        UNKNOWN => "Unknown",
        NOT_USED => "Not in use",
        DISCOVERABLE => "Discoverable nearby",
        NOT_DETECTED => "Not detected in the last scan",
        NOT_CHECKED => "Not checked",
        AVAILABLE => "Available",
        LOCAL_ONLY => "Local network only",
        SERVICE_DOWN => "UGREEN unreachable",
        SETUP_REQUIRED => "Cloud setup required",
        CONNECT_REQUIRED => "Not connected",
        other => other,
    }
}

pub fn tone_for(state: &str) -> &'static str {
    match state {
        CONNECTED | DISCOVERABLE | AVAILABLE => "good",
        CHECKING => "info",
        CHARGER_OFFLINE | SERVICE_DOWN | SETUP_REQUIRED => "warn",
        LOCAL_ONLY | UNAVAILABLE | AUTH_REQUIRED => "bad",
        _ => "neutral",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Channel {
    pub state: String,
    pub detail: String,
}

impl Channel {
    pub fn new(state: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            state: state.into(),
            detail: detail.into(),
        }
    }

    pub fn label(&self) -> &str {
        label_for(&self.state)
    }

    pub fn tone(&self) -> &'static str {
        tone_for(&self.state)
    }

    pub fn text(&self) -> String {
        if self.detail.is_empty() {
            self.label().to_string()
        } else {
            format!("{} · {}", self.label(), self.detail)
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CloudProblem {
    pub kind: String,
    pub since: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CloudHealth {
    pub signin_required: bool,
    pub auth_why: String,
    pub auth_state: String,
    pub last_reply: Option<f64>,
    pub last_answer: Option<f64>,
    pub quiet: bool,
    pub problem: Option<CloudProblem>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BleProbeSnapshot {
    pub outcome: String,
    pub finished: f64,
    pub seen_at: Option<f64>,
    pub rssi: Option<i16>,
    pub window_s: f64,
    pub others_heard: u32,
    pub detail: String,
}

pub fn network_problem_kind(message: &str) -> &'static str {
    if message.contains("gaierror") {
        P_DNS
    } else if message.contains("Timeout") || message.contains("timeout") {
        P_TIMEOUT
    } else {
        P_NETWORK
    }
}

pub fn ago(seconds: f64) -> String {
    let s = (seconds.max(0.0)) as u64;
    if s < 90 {
        format!("{s} s ago")
    } else if s < 5400 {
        format!("{} min ago", s / 60)
    } else {
        format!("{} h {} min ago", s / 3600, (s % 3600) / 60)
    }
}

pub fn hm(ts: Option<f64>, with_seconds: bool) -> String {
    let Some(t) = ts else {
        return "never".into();
    };
    let dt = TimeZone::system()
        .to_datetime(Timestamp::from_second(t.floor() as i64).unwrap_or(Timestamp::UNIX_EPOCH));
    if with_seconds {
        format!("{:02}:{:02}:{:02}", dt.hour(), dt.minute(), dt.second())
    } else {
        format!("{:02}:{:02}", dt.hour(), dt.minute())
    }
}

fn since_suffix(problem: &CloudProblem) -> String {
    match problem.since {
        Some(s) => format!(" · since {}", hm(Some(s), false)),
        None => String::new(),
    }
}

pub fn cloud_channel(
    cloud_mode: bool,
    conn_state: &str,
    health: Option<&CloudHealth>,
    now: f64,
    stale_after: f64,
) -> Channel {
    if !cloud_mode {
        return Channel::new(NOT_USED, "Bluetooth mode: UGREEN is not contacted");
    }
    let default_h = CloudHealth::default();
    let h = health.unwrap_or(&default_h);
    if h.signin_required {
        let why = if h.auth_why.is_empty() {
            "no usable UGREEN sign-in"
        } else {
            &h.auth_why
        };
        return Channel::new(AUTH_REQUIRED, why);
    }
    if conn_state == "Connected" && h.problem.is_none() {
        if h.quiet {
            let tail = match h.last_answer {
                Some(a) => format!(" · UGREEN answered {}", ago(now - a)),
                None => String::new(),
            };
            return Channel::new(CONNECTED, format!("readings paused at night{tail}"));
        }
        if let Some(last) = h.last_reply {
            if now - last <= stale_after {
                return Channel::new(CONNECTED, format!("updated {}", ago(now - last)));
            }
            return Channel::new(
                CHECKING,
                format!("waiting for replies · last reading {}", ago(now - last)),
            );
        }
        return Channel::new(CHECKING, "waiting for the first reading");
    }
    if let Some(ref prob) = h.problem {
        let kind = prob.kind.as_str();
        if kind == P_OFFLINE {
            let tail = match prob.since {
                Some(s) => format!(" since {}", hm(Some(s), false)),
                None => String::new(),
            };
            return Channel::new(
                CHARGER_OFFLINE,
                format!("UGREEN reports the charger offline{tail}"),
            );
        }
        if kind == P_RECOVERING {
            return Channel::new(
                CHECKING,
                format!("{RECOVERING_DETAIL}{}", since_suffix(prob)),
            );
        }
        if is_network_kind(kind) {
            let what = match kind {
                P_DNS => "UGREEN's server name could not be resolved",
                P_TIMEOUT => "UGREEN did not answer in time",
                _ => "no connection to UGREEN",
            };
            return Channel::new(UNAVAILABLE, format!("{what}{}", since_suffix(prob)));
        }
        if kind == P_SERVICE {
            return Channel::new(
                UNAVAILABLE,
                format!("UGREEN service error{}", since_suffix(prob)),
            );
        }
        if kind == P_GATEWAY {
            return Channel::new(
                UNAVAILABLE,
                format!("unexpected answer from UGREEN{}", since_suffix(prob)),
            );
        }
        if kind == P_NOT_LINKED {
            return Channel::new(
                UNAVAILABLE,
                format!("{NOT_LINKED_DETAIL}{}", since_suffix(prob)),
            );
        }
        if kind == P_RATE {
            return Channel::new(UNAVAILABLE, "UGREEN rate limit, pausing");
        }
    }
    if matches!(conn_state, "Connecting" | "Reconnecting") {
        return Channel::new(CHECKING, "contacting UGREEN");
    }
    if conn_state == "Disconnected" {
        return Channel::new(UNKNOWN, "not connected (Connect)");
    }
    Channel::new(UNKNOWN, "")
}

pub fn bluetooth_channel(
    cloud_mode: bool,
    conn_state: &str,
    conn_detail: &str,
    probe: Option<&BleProbeSnapshot>,
    probing: bool,
    now: f64,
    cloud_online: bool,
) -> Channel {
    let ch = bluetooth_channel_inner(cloud_mode, conn_state, conn_detail, probe, probing, now);
    if ch.state == NOT_DETECTED && cloud_mode && cloud_online {
        return Channel::new(
            NOT_DETECTED,
            format!("{} · expected while the charger is online in the cloud", ch.detail),
        );
    }
    ch
}

fn bluetooth_channel_inner(
    cloud_mode: bool,
    conn_state: &str,
    conn_detail: &str,
    probe: Option<&BleProbeSnapshot>,
    probing: bool,
    now: f64,
) -> Channel {
    if !cloud_mode {
        if conn_state == "Connected" {
            return Channel::new(CONNECTED, "direct connection");
        }
        match conn_state {
            "Discovering" => return Channel::new(CHECKING, "searching for the charger"),
            "Connecting" => return Channel::new(CHECKING, "connecting"),
            "Reconnecting" => return Channel::new(CHECKING, "reconnecting"),
            _ => {}
        }
        if conn_detail.contains("no Bluetooth advertisements at all")
            || conn_detail.contains("Bluetooth scan failed")
        {
            return Channel::new(UNAVAILABLE, "Windows Bluetooth heard nothing: is it on?");
        }
        if conn_detail.contains("not advertising") || conn_detail.contains("not found") {
            return Channel::new(NOT_DETECTED, "the charger was not advertising");
        }
        return Channel::new(NOT_CHECKED, "not connected");
    }
    if probing {
        return Channel::new(CHECKING, "listening for the charger (no connection)");
    }
    let Some(p) = probe else {
        return Channel::new(NOT_CHECKED, "direct connection inactive");
    };
    let age = now - p.finished;
    if p.outcome == "found" {
        let seen = p.seen_at.unwrap_or(p.finished);
        if now - seen <= DISCOVERABLE_VALID_S {
            let rssi_tail = match p.rssi {
                Some(r) => format!(" · {r} dBm"),
                None => String::new(),
            };
            return Channel::new(
                DISCOVERABLE,
                format!("seen {}, not connected{rssi_tail}", hm(Some(seen), true)),
            );
        }
        return Channel::new(
            NOT_CHECKED,
            format!("last seen {} (no longer current)", hm(Some(seen), true)),
        );
    }
    if age > NOT_DETECTED_VALID_S {
        return Channel::new(
            NOT_CHECKED,
            format!("last check {}", hm(Some(p.finished), false)),
        );
    }
    if p.outcome == "not_found" {
        let others = if p.others_heard > 0 {
            format!(" ({} other devices heard)", p.others_heard)
        } else {
            String::new()
        };
        return Channel::new(
            NOT_DETECTED,
            format!(
                "scan at {}: no advertisement in {} s{others}",
                hm(Some(p.finished), false),
                p.window_s
            ),
        );
    }
    if p.outcome == "adapter" {
        return Channel::new(
            UNAVAILABLE,
            if p.detail.is_empty() {
                "Windows Bluetooth is off or missing"
            } else {
                &p.detail
            },
        );
    }
    Channel::new(
        UNKNOWN,
        if p.detail.is_empty() {
            "check not completed"
        } else {
            &p.detail
        },
    )
}

pub fn internet_channel(
    windows: &str,
    cloud_mode: bool,
    health: Option<&CloudHealth>,
    now: f64,
) -> Channel {
    let default_h = CloudHealth::default();
    let h = health.unwrap_or(&default_h);
    let prob = if cloud_mode { h.problem.as_ref() } else { None };
    let answer = if cloud_mode { h.last_answer } else { None };
    let answered_recently = answer.is_some_and(|a| now - a <= ANSWER_RECENT_S);

    if windows == WIN_DISCONNECTED {
        return Channel::new(UNAVAILABLE, "this PC has no network connection (Windows)");
    }
    if matches!(windows, WIN_LOCAL | WIN_SITE) {
        return Channel::new(LOCAL_ONLY, "this PC has no internet access (Windows)");
    }
    if let Some(p) = prob
        && is_network_kind(&p.kind)
        && !answer.is_some_and(|a| p.since.is_some_and(|s| a > s))
    {
        if windows == WIN_ONLINE {
            let suffix = if p.kind == P_DNS {
                " (name lookup failed)"
            } else {
                ""
            };
            return Channel::new(
                SERVICE_DOWN,
                format!("Windows reports internet access, but UGREEN could not be reached{suffix}"),
            );
        }
        return Channel::new(
            UNAVAILABLE,
            "UGREEN could not be reached; Windows network state unknown",
        );
    }
    if cloud_mode && prob.is_some_and(|p| p.kind == P_SERVICE) {
        return Channel::new(
            SERVICE_DOWN,
            "internet works, but UGREEN's service answers with errors",
        );
    }
    if answered_recently {
        return Channel::new(AVAILABLE, "UGREEN service reachable");
    }
    if windows == WIN_ONLINE {
        return Channel::new(AVAILABLE, "internet appears available (Windows)");
    }
    Channel::new(UNKNOWN, "Windows network state unknown")
}

#[allow(clippy::too_many_arguments)]
pub fn headline(
    cloud_mode: bool,
    configured: bool,
    conn_state: &str,
    cloud: &Channel,
    bluetooth: &Channel,
    last_reading: Option<f64>,
    now: f64,
    starting: bool,
) -> Channel {
    let age = last_reading
        .map(|lr| format!(" · updated {}", ago(now - lr)))
        .unwrap_or_default();
    if !configured {
        return Channel::new(UNKNOWN, "No charger set up");
    }
    if cloud_mode {
        if cloud.state == CONNECTED {
            return Channel::new(CONNECTED, format!("Cloud connected{age}"));
        }
        if cloud.state == CHECKING && cloud.detail.starts_with(RECOVERING_DETAIL) {
            return Channel::new(CHECKING, "Renewing UGREEN Cloud session…");
        }
        if cloud.state == CHECKING {
            return Channel::new(
                CHECKING,
                if conn_state == "Connected" {
                    "Connected — loading charger data…"
                } else {
                    "Connecting to UGREEN Cloud…"
                },
            );
        }
        let known = match cloud.state.as_str() {
            CHARGER_OFFLINE => Some("Charger offline in UGREEN Cloud"),
            UNAVAILABLE => Some("UGREEN Cloud unavailable"),
            AUTH_REQUIRED => Some("UGREEN sign-in required"),
            SETUP_REQUIRED => Some("UGREEN Cloud setup required"),
            CONNECT_REQUIRED => Some("Cloud not connected — select Connect"),
            _ => None,
        };
        if starting && known.is_none() {
            return Channel::new(CHECKING, "Connecting to UGREEN Cloud…");
        }
        return Channel::new(
            cloud.state.clone(),
            known.unwrap_or("Cloud not connected"),
        );
    }
    if bluetooth.state == CONNECTED {
        return Channel::new(CONNECTED, format!("Bluetooth connected{age}"));
    }
    if bluetooth.state == CHECKING {
        let msg = match conn_state {
            "Discovering" => "Searching for the charger over Bluetooth…",
            "Connecting" => "Connecting over Bluetooth…",
            _ => "Reconnecting over Bluetooth…",
        };
        return Channel::new(CHECKING, msg);
    }
    if starting && !matches!(bluetooth.state.as_str(), NOT_DETECTED | UNAVAILABLE) {
        return Channel::new(CHECKING, "Connecting over Bluetooth…");
    }
    let msg = match bluetooth.state.as_str() {
        NOT_DETECTED => "Charger not found over Bluetooth",
        UNAVAILABLE => "Bluetooth unavailable",
        _ => "Bluetooth not connected",
    };
    Channel::new(bluetooth.state.clone(), msg)
}

pub fn explain_outage(cloud: &Channel, internet: &Channel, bluetooth: &Channel) -> String {
    if cloud.state == AUTH_REQUIRED {
        let detail = if cloud.detail.is_empty() {
            "UGREEN needs a new sign-in"
        } else {
            &cloud.detail
        };
        return format!("Cloud readings stopped: {detail}. Sign in again (Connect).");
    }
    let why: String = if matches!(internet.state.as_str(), UNAVAILABLE | LOCAL_ONLY)
        && internet.detail.starts_with("this PC")
    {
        if internet.state == UNAVAILABLE {
            "this PC has lost its network connection".into()
        } else {
            "this PC is on a network without internet access".into()
        }
    } else if cloud.state == CHARGER_OFFLINE {
        "UGREEN reports the charger offline (its own internet connection or cloud link)".into()
    } else if cloud.state == UNAVAILABLE && cloud.detail.starts_with(NOT_LINKED_DETAIL) {
        let mut chars = NOT_LINKED_DETAIL.chars();
        let lower = match chars.next() {
            Some(c) => format!("{}{}", c.to_lowercase(), chars.as_str()),
            None => String::new(),
        };
        format!("{lower} (removed or replaced?)")
    } else if internet.state == SERVICE_DOWN {
        "UGREEN's service is not reachable from this PC, although Windows reports internet access"
            .into()
    } else if cloud.state == UNAVAILABLE {
        "the UGREEN cloud cannot be reached; the cause is not known yet".into()
    } else {
        return String::new();
    };
    let tail = if bluetooth.state == DISCOVERABLE {
        " The charger is discoverable over Bluetooth nearby."
    } else {
        ""
    };
    format!("Cloud readings stopped: {why}.{tail}")
}
