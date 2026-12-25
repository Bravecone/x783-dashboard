//! UI-agnostic connection coordinator: transport switching, health channel computation, and help cases.
//!
//! Exact behavioural port of `desktop/x783_dashboard/app_core/connection.py`.

use serde::{Deserialize, Serialize};

use crate::config::Settings;
use crate::connectivity::{self as cx, BleProbeSnapshot, Channel, CloudHealth};
use crate::netpolicy;
use crate::transport::{STOP_TIMEOUT_S, TransportBackend, TransportEngine, TransportKind};

pub const PC_OFFLINE: &str = "pc_offline";
pub const CHARGER_OFFLINE: &str = "charger_offline";
pub const CLOUD_UNREACHABLE: &str = "cloud_unreachable";
pub const NOT_LINKED: &str = "not_linked";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitchOutcome {
    pub changed: bool,
    pub clean: bool,
    pub problem: String,
    pub blocked_reason: String,
}

#[derive(Debug, Default, Clone)]
pub struct ConnectionCoordinator {
    pub cloud_setup_required: bool,
    pub health_channels: Option<(Channel, Channel, Channel)>,
}

impl ConnectionCoordinator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Stop the current transport cleanly, enforce offline policy, and switch to `target`.
    pub fn switch_transport<F>(
        &mut self,
        engine: &mut TransportEngine<F>,
        settings: &mut Settings,
        target: TransportKind,
        management_busy: bool,
        probe_stopped: bool,
    ) -> SwitchOutcome
    where
        F: FnMut(TransportKind) -> Box<dyn TransportBackend>,
    {
        if target == engine.kind() {
            return SwitchOutcome {
                changed: false,
                clean: true,
                problem: String::new(),
                blocked_reason: String::new(),
            };
        }
        if management_busy {
            return SwitchOutcome {
                changed: false,
                clean: true,
                problem: String::new(),
                blocked_reason: "management_busy".into(),
            };
        }
        if !probe_stopped {
            return SwitchOutcome {
                changed: false,
                clean: false,
                problem: "The Bluetooth check is still stopping. Try again in a few seconds.".into(),
                blocked_reason: "probe_busy".into(),
            };
        }
        if target != TransportKind::Cloud {
            netpolicy::set_cloud_allowed(false);
            self.cloud_setup_required = false;
        }
        let res = engine.switch(target, STOP_TIMEOUT_S);
        netpolicy::set_cloud_allowed(engine.is_cloud());
        if !res.changed {
            return SwitchOutcome {
                changed: false,
                clean: false,
                problem: res.problem,
                blocked_reason: String::new(),
            };
        }
        settings.transport = target.as_str().to_string();
        SwitchOutcome {
            changed: true,
            clean: res.clean,
            problem: res.problem,
            blocked_reason: String::new(),
        }
    }

    pub fn connection_help_case(
        &self,
        is_cloud: bool,
        c: &Channel,
        i: &Channel,
        is_stale: bool,
    ) -> &'static str {
        if !is_cloud || c.state == cx::AUTH_REQUIRED {
            return "";
        }
        if matches!(i.state.as_str(), cx::UNAVAILABLE | cx::LOCAL_ONLY)
            && i.detail.starts_with("this PC")
        {
            return PC_OFFLINE;
        }
        if c.state == cx::CHARGER_OFFLINE {
            return CHARGER_OFFLINE;
        }
        if c.state == cx::UNAVAILABLE && c.detail.starts_with(cx::NOT_LINKED_DETAIL) {
            return NOT_LINKED;
        }
        if c.state == cx::UNAVAILABLE
            || (matches!(c.state.as_str(), cx::CHECKING | cx::UNKNOWN) && is_stale)
        {
            return CLOUD_UNREACHABLE;
        }
        ""
    }

    #[allow(clippy::too_many_arguments)]
    pub fn connection_health(
        &mut self,
        is_cloud: bool,
        conn_state: &str,
        status_detail: &str,
        address: &str,
        health: Option<&CloudHealth>,
        probe: Option<&BleProbeSnapshot>,
        probing: bool,
        windows_network: &str,
        now: f64,
        stale_after: f64,
        removed_at: Option<f64>,
        account_signed_in: bool,
    ) -> (Channel, Channel, Channel) {
        let mut c = cx::cloud_channel(is_cloud, conn_state, health, now, stale_after);
        if is_cloud
            && c.state == cx::AUTH_REQUIRED
            && health.is_some_and(|h| h.auth_state == "not signed in")
            && !address.is_empty()
        {
            if self.cloud_setup_required || removed_at.is_some() {
                c = Channel::new(cx::SETUP_REQUIRED, "this charger is not in your UGREEN account");
            } else if account_signed_in {
                c = Channel::new(
                    cx::CONNECT_REQUIRED,
                    "signed in; select Connect (no password needed)",
                );
            }
        }
        let b = cx::bluetooth_channel(
            is_cloud,
            conn_state,
            status_detail,
            probe,
            probing,
            now,
            c.state == cx::CONNECTED,
        );
        let i = cx::internet_channel(windows_network, is_cloud, health, now);
        self.health_channels = Some((c.clone(), b.clone(), i.clone()));
        (c, b, i)
    }
}
