//! What the setup window shows. It only reads the controller, and hands over a list only when it changed: a new list
//! would take the keyboard focus away from its rows.

use std::cell::RefCell;
use std::rc::Rc;

use slint::{Model, ModelRc, SharedString, VecModel};
use x783_core::config::norm_address;
use x783_onboarding::State as OnbState;
use x783_protocol::DeviceKind;

use super::{AfterSignIn, Connection, FailureKind, FirstReading, Journey, Remedy, SetupFlowState, SetupStep};
use crate::graphics::UiHealth;
use crate::state::AppController;
use crate::{SetupCompareData, SetupRowData, SetupWizardWindow};

/// Bluetooth and Cloud side by side. Evidence: `docs/onboarding/2-CONNECTIONS.md`.
pub const COMPARISON: [(&str, &str, &str); 9] = [
    ("UGREEN account", "Not needed", "Needed. This PC signs in once"),
    ("Internet", "Not needed", "Needed by this PC and by the charger"),
    ("Distance", "This PC has to stay in Bluetooth range", "Anywhere with internet"),
    ("New readings", "About every 2 seconds", "About every 10 seconds"),
    (
        "Data sent to UGREEN",
        "None by this app. A charger that knows a Wi-Fi network can still contact UGREEN itself",
        "Readings and changes pass through UGREEN's servers",
    ),
    (
        "UGREEN phone app",
        "Cannot use Bluetooth with the charger while this PC does",
        "Keeps working. A sign-in there can end the sign-in here; readings continue",
    ),
    (
        "Clock on the charger",
        "Set when the app connects. Without internet it then loses up to 2 minutes an hour",
        "Corrected by the charger itself",
    ),
    ("Display, brightness, night", "All settings. Pictures already stored", "All settings. Own pictures can be uploaded"),
    (
        "Changing later",
        "To the Cloud: run setup again and register the charger",
        "To Bluetooth: the charger may first need 30 seconds without power",
    ),
];

pub const STAGES: [&str; 5] = [
    "Check the account and the charger",
    "Register in your account",
    "Join the Wi-Fi network",
    "Install the licence",
    "Confirm through UGREEN Cloud",
];

/// The stages of a registration, and what happens now. `None` where a state says nothing new: how a run ended is told
/// by its result, which knows how far it got.
pub(super) fn stages_of(st: OnbState) -> Option<([i32; 5], &'static str)> {
    use OnbState as S;
    Some(match st {
        S::New | S::Selected | S::Connected | S::Authenticated | S::UserIdConfirmed | S::Identified => {
            ([1, 0, 0, 0, 0], "Opening the encrypted Bluetooth connection. Nothing has been changed yet.")
        }
        S::BleBindPending => ([2, 1, 0, 0, 0], "Registering the charger in your UGREEN account."),
        S::BleBound | S::WifiScanned => ([2, 2, 1, 0, 0], "The charger looks for your Wi-Fi network."),
        S::WifiConfiguring => ([2, 2, 1, 0, 0], "Sending the Wi-Fi details. The charger joins the network."),
        S::WifiConnected | S::ProofReceived | S::WifiBindPending | S::WifiBound => {
            ([2, 2, 2, 1, 0], "The charger is on the network. Requesting its licence from UGREEN.")
        }
        S::LicensePending => ([2, 2, 2, 1, 0], "Installing the licence. The charger can take up to 90 seconds."),
        S::LicenseInstalled | S::Reconciling => ([2, 2, 2, 2, 1], "Checking the registration in your account."),
        S::WaitingTelemetry => ([2, 2, 2, 2, 1], "Waiting for a first answer of the charger through UGREEN Cloud."),
        S::Complete => ([2; 5], "Registered, online and answering."),
        S::Failed | S::Cancelled | S::ReconciliationRequired => return None,
    })
}

/// Title and text for a registration that did not finish. They say what is known from the journal, not more.
fn failure_text(kind: FailureKind) -> (&'static str, &'static str) {
    match kind {
        FailureKind::NotAttempted => {
            ("The registration has not started", "It stopped during the checks before it. Nothing was sent to your account or to the charger.")
        }
        FailureKind::AccountRejected => ("UGREEN refused the registration", "The charger itself was not changed."),
        FailureKind::AccountUnknown => (
            "It is not known whether UGREEN registered the charger",
            "The request was sent, but no answer came. The charger got no Wi-Fi details. Check your account next.",
        ),
        FailureKind::WifiNotAttempted => (
            "Registered only in part",
            "UGREEN accepted the charger, but it got no Wi-Fi details yet. Check your account next.",
        ),
        FailureKind::WifiFailed => (
            "The Wi-Fi step did not finish",
            "UGREEN accepted the charger, and the Wi-Fi details were sent to it. It did not get online with them. Check your account next.",
        ),
        FailureKind::LicenceFailed => (
            "The licence was not installed",
            "The charger is registered and on your Wi-Fi, but its licence is missing. Check your account next.",
        ),
        FailureKind::LicenceUnclear => (
            "The licence is not confirmed",
            "The charger is registered and on your Wi-Fi, but it did not confirm the licence. That happens when its Wi-Fi has no internet. Check that, then check again.",
        ),
        FailureKind::ConfirmationPending => (
            "Almost done",
            "Every step was sent, but UGREEN has not confirmed the charger yet. That can take a minute.",
        ),
        FailureKind::Unknown => (
            "It is not known how far the registration got",
            "This PC's record of it is incomplete. The charger or your account may have been changed. Check your account next.",
        ),
    }
}

struct Page {
    title: &'static str,
    text: &'static str,
    /// What this step, or the next button, does to the charger
    effect: &'static str,
    changes: bool,
    button: &'static str,
    ready: bool,
}

impl Default for Page {
    fn default() -> Self {
        Self { title: "", text: "", effect: "", changes: false, button: "", ready: true }
    }
}

fn page(s: &SetupFlowState, signed_in: bool) -> Page {
    let cloud = s.connection == Some(Connection::Cloud);
    match s.step {
        SetupStep::Welcome => Page {
            title: "Set up a charger",
            text: "What do you want to do?",
            effect: "Nothing is connected or changed yet. This is an independent app, not made or supported by UGREEN.",
            button: "Continue",
            ready: s.journey.is_some(),
            ..Page::default()
        },
        SetupStep::SignIn => Page {
            title: "Sign in to UGREEN",
            text: "Use the account of the UGREEN app.",
            effect: "Signs in on this PC only. Nothing is sent to the charger.",
            button: "Sign in",
            ..Page::default()
        },
        SetupStep::AccountList => Page {
            title: "Choose your charger",
            text: "These chargers are registered in your UGREEN account.",
            effect: "Connects through UGREEN Cloud. Nothing on the charger is changed.",
            button: "Connect",
            ready: s.selected_account.is_some(),
            ..Page::default()
        },
        SetupStep::Find => Page {
            title: "Find the charger",
            text: "This PC listens for chargers nearby and reads the one you choose.",
            effect: if s.checked.is_some() && s.journey == Some(Journey::Bluetooth) {
                "Next: connects and sets the charger's clock. Nothing else is changed."
            } else if s.checked.is_some() {
                "Checked by reading only. Nothing was changed."
            } else {
                "Only reads. Nothing on the charger is changed."
            },
            button: match (s.checked.is_some(), s.journey) {
                (false, _) => "Check this charger",
                (true, Some(Journey::Bluetooth)) => "Connect over Bluetooth",
                (true, _) => "Continue",
            },
            ready: s.selected_found.is_some() && !s.scanning,
            ..Page::default()
        },
        SetupStep::Connection => Page {
            title: "How should this app reach the charger?",
            text: "You can change this later.",
            effect: match s.connection {
                None => "Nothing is changed by choosing.",
                Some(Connection::Bluetooth) => "Next: connects and sets the charger's clock. Nothing else is changed.",
                Some(Connection::Cloud) => "Next: what a registration needs. The charger is not changed yet.",
            },
            button: match s.connection {
                Some(Connection::Bluetooth) => "Connect over Bluetooth",
                _ => "Continue",
            },
            ready: s.connection.is_some(),
            ..Page::default()
        },
        SetupStep::Prepare => Page {
            title: "Prepare the registration",
            text: "A new charger has to be registered in your UGREEN account before the Cloud can reach it.",
            effect: "Next: reads the Wi-Fi networks the charger sees. Nothing is changed.",
            button: "Read Wi-Fi networks",
            ready: s.prepared(signed_in),
            ..Page::default()
        },
        SetupStep::Wifi => Page {
            title: "Wi-Fi for the charger",
            text: "The charger joins this network by itself. It needs 2.4 GHz and access to the internet.",
            effect: "Next: registers the charger in your account, and gives it these Wi-Fi details and its licence.",
            changes: true,
            button: "Register charger",
            ..Page::default()
        },
        SetupStep::Progress if s.failure.is_none() => Page {
            title: "Registering the charger",
            text: "This usually takes about a minute.",
            effect: "Keep the charger powered and near this PC. This window stays open until it is done.",
            changes: true,
            ..Page::default()
        },
        SetupStep::Progress => {
            let kind = s.failure.unwrap_or(FailureKind::Unknown);
            let (title, text) = failure_text(kind);
            Page {
                title,
                text,
                effect: match kind {
                    FailureKind::NotAttempted => "",
                    _ => "Next: only reads. Nothing is sent a second time by itself.",
                },
                button: match kind {
                    FailureKind::NotAttempted => match s.remedy() {
                        Remedy::TryAgain => "Try again",
                        Remedy::Wifi => "Choose the Wi-Fi again",
                        Remedy::Prepare => "Back to the preparation",
                    },
                    FailureKind::LicenceUnclear | FailureKind::ConfirmationPending => "Check again",
                    _ => "Check the account",
                },
                changes: false,
                ..Page::default()
            }
        }
        SetupStep::Done => Page {
            title: match s.first_reading {
                FirstReading::Received => "Connected",
                FirstReading::Waiting => "Connecting",
                FirstReading::Overdue => "No reading yet",
            },
            text: if cloud { "Through UGREEN Cloud" } else { "Over Bluetooth" },
            button: "Open Dashboard",
            ..Page::default()
        },
    }
}

fn trail(s: &SetupFlowState) -> (&'static [&'static str], i32) {
    use SetupStep as P;
    if s.journey == Some(Journey::Account) {
        let at = match s.step {
            P::Welcome | P::SignIn => 0,
            P::AccountList => 1,
            _ => 2,
        };
        return (&["Sign in", "Choose charger", "Connect"], at);
    }
    if s.journey == Some(Journey::Bluetooth) {
        return (&["Find", "Connect"], i32::from(s.step == P::Done));
    }
    let at = match s.step {
        P::Welcome | P::Find => 0,
        P::Connection => 1,
        P::SignIn | P::AccountList | P::Prepare => 2,
        P::Wifi => 3,
        P::Progress => 4,
        P::Done if s.connection == Some(Connection::Cloud) => 5,
        P::Done => 2,
    };
    if s.connection == Some(Connection::Cloud) {
        (&["Find", "Connection", "Prepare", "Wi-Fi", "Register", "Connect"], at)
    } else {
        (&["Find", "Connection", "Connect"], at)
    }
}

/// Give the window a new list only if it differs from the one it has.
fn put<T: Clone + PartialEq + 'static>(has: ModelRc<T>, rows: Vec<T>, set: impl FnOnce(ModelRc<T>)) {
    if has.row_count() != rows.len() || !has.iter().eq(rows.iter().cloned()) {
        set(ModelRc::new(VecModel::from(rows)));
    }
}

fn index(i: Option<usize>) -> i32 {
    i.map_or(-1, |i| i as i32)
}

fn signal(rssi: Option<i16>) -> SharedString {
    match rssi {
        None => "".into(),
        Some(r) if r >= -60 => "Strong signal".into(),
        Some(r) if r >= -75 => "Good signal".into(),
        Some(_) => "Weak signal".into(),
    }
}

/// Enough of an address to tell two chargers apart.
fn short_address(a: &str) -> String {
    let n = norm_address(a);
    n.get(n.len().saturating_sub(5)..).unwrap_or_default().to_string()
}

/// Everything the window reports, except closing it and the file dialog. Also used by the tests, so that they click
/// on what the application shows.
pub fn wire_setup(win: &SetupWizardWindow, ctrl: &Rc<RefCell<AppController>>, refresh: &Rc<dyn Fn()>) {
    macro_rules! wire {
        ($($on:ident($($arg:ident),*) => |$c:ident| $do:expr;)*) => { $({
            let (ctrl, refresh) = (ctrl.clone(), refresh.clone());
            win.$on(move |$($arg),*| {
                { let $c = &mut *ctrl.borrow_mut(); $do; }
                refresh();
            });
        })* };
    }
    wire! {
        on_choose_journey(i) => |c| c.setup_choose_journey(i);
        on_choose_connection(i) => |c| c.setup_choose_connection(i);
        on_choose_account(i) => |c| c.setup_choose_account(i.max(0) as usize);
        on_choose_found(i) => |c| c.setup_choose_found(i.max(0) as usize);
        on_choose_network(i) => |c| c.setup_choose_wifi(i.max(0) as usize);
        on_go_on() => |c| c.setup_continue();
        on_go_back() => |c| c.setup_go_back();
        on_cancel() => |c| c.setup_cancel();
        on_sign_in(region, email, password) => |c| c.setup_sign_in(region.into(), email.into(), password.into());
        on_register(ssid, password) => |c| c.setup_register(ssid.into(), password.into());
        on_search_again() => |c| c.setup_search();
        on_check_earlier() => |c| c.setup_check_earlier();
        on_open_sign_in() => |c| c.setup_read_account(AfterSignIn::Prepare);
        on_read_account() => |c| c.setup_read_account_again();
        on_use_registration() => |c| c.setup_use_registration();
        on_download_material() => |c| c.setup_download_material();
        on_cancel_download() => |c| c.setup_cancel_download();
        on_replace_material() => |c| c.setup_replace_material();
        on_toggle_account() => |c| c.setup_toggle_account();
        on_toggle_reset_confirmed() => |c| c.setup_toggle_reset_confirmed();
    }
}

impl AppController {
    pub fn sync_setup_window(&mut self, win: &SetupWizardWindow) {
        let snap = self.auth_broker.snapshot();
        let pal = self.appearance.resolved_palette(Some(self.dark));
        win.set_pal(self.theme_palette_data(&pal, UiHealth::Live));
        win.set_dark(self.dark);
        win.set_window_title(
            format!("Set up a charger ({}){}", crate::buildinfo::APP_NAME, self.paths.instance_badge).into(),
        );
        win.set_simulated(self.simulated());

        let s = &mut self.setup;
        if let Some(v) = s.prefill_region.take() {
            win.set_region(v.into());
        }
        if let Some(v) = s.prefill_email.take() {
            win.set_email(v.into());
        }
        if let Some(v) = s.prefill_ssid.take() {
            win.set_ssid(v.into());
        }

        let s = &self.setup;
        let p = page(s, snap.signed_in);
        win.set_step(s.step as i32);
        win.set_heading(p.title.into());
        win.set_intro(p.text.into());
        win.set_effect(p.effect.into());
        win.set_effect_changes(p.changes);
        win.set_main_text(p.button.into());
        win.set_main_ready(p.ready && !s.busy);
        let (names, at) = trail(s);
        put(win.get_trail(), names.iter().map(|n| (*n).into()).collect(), |m| win.set_trail(m));
        win.set_trail_at(at);
        win.set_can_go_back(
            !matches!(s.step, SetupStep::Welcome | SetupStep::Done)
                && !s.provisioning_locked
                // Not next to a main button that leads to the same page
                && !(s.step == SetupStep::Progress && (s.failure != Some(FailureKind::NotAttempted) || s.remedy() == Remedy::Wifi))
                && (!s.busy || s.can_cancel),
        );
        win.set_locked(s.provisioning_locked);
        win.set_busy(s.busy);
        win.set_can_cancel((s.busy && s.can_cancel) || s.scanning);
        win.set_status(s.status_text.as_str().into());
        win.set_error(s.error_text.as_str().into());

        // First page
        win.set_journey(s.journey.map_or(-1, |j| j as i32));
        win.set_earlier_open(self.pending_journal_banner);

        // Account
        let accounts = s
            .account_chargers
            .iter()
            .map(|c| SetupRowData {
                title: if c.name.is_empty() { "UGREEN X783".into() } else { c.name.as_str().into() },
                detail: if s.account_chargers.len() > 1 {
                    format!("Address ends in {}", short_address(&c.address)).into()
                } else {
                    "UGREEN Nexode Pro 300W".into()
                },
                state: match c.online {
                    Some(true) => "Online",
                    Some(false) => "Offline",
                    None => "",
                }
                .into(),
                good: c.online == Some(true),
                usable: true,
            })
            .collect();
        put(win.get_accounts(), accounts, |m| win.set_accounts(m));
        win.set_account_selected(index(s.selected_account));

        // Chargers nearby
        let found = s
            .found
            .iter()
            .map(|d| SetupRowData {
                title: match d.kind {
                    DeviceKind::X783 => "UGREEN Nexode Pro 300W (X783)",
                    DeviceKind::Possible => "Possibly a UGREEN charger",
                    DeviceKind::Ugreen => "Another UGREEN product, not supported",
                }
                .into(),
                detail: format!("Address ends in {}", short_address(&d.address)).into(),
                state: signal(d.rssi),
                good: d.rssi.is_some_and(|r| r >= -75),
                usable: d.selectable(),
            })
            .collect();
        put(win.get_found(), found, |m| win.set_found(m));
        win.set_found_selected(index(s.selected_found));
        win.set_scanning(s.scanning);
        win.set_scan_done(s.scan_done);
        win.set_checked(match &s.checked {
            Some((r, _)) => {
                let mut t = "Charger verified. ".to_string();
                if let Some(v) = r.state.mcu_version {
                    t += &format!("Firmware {v}, ");
                }
                t += &format!("{} mode, {:.1} W output.", r.state.mode_label, r.ports.total_watts);
                t.into()
            }
            None => SharedString::new(),
        });

        // Connection
        win.set_connection(s.connection.map_or(-1, |c| c as i32));
        let rows = COMPARISON
            .iter()
            .map(|(t, b, c)| SetupCompareData { topic: (*t).into(), bluetooth: (*b).into(), cloud: (*c).into() })
            .collect();
        put(win.get_comparison(), rows, |m| win.set_comparison(m));

        // Registration
        let listed = s.listed();
        win.set_account_ready(snap.signed_in && s.account_read);
        win.set_account_text(
            if !snap.signed_in {
                "Not signed in. The charger will be registered in the account you sign in with.".to_string()
            } else if !s.account_read {
                format!("{}.", snap.status_headline())
            } else if listed.is_some() {
                format!("{}. This charger is already registered in it.", snap.status_headline())
            } else {
                format!("{}. The charger is not registered yet; the last step does that.", snap.status_headline())
            }
            .into(),
        );
        win.set_account_shown(if s.show_account { snap.email.as_str().into() } else { SharedString::new() });
        win.set_account_signed_in(snap.signed_in);
        win.set_listed(match listed.map(|i| s.account_chargers[i].online == Some(true)) {
            None => 0,
            Some(true) => 1,
            Some(false) => 2,
        });
        let (ready, unreadable) = s.material.as_ref().map_or((false, false), |m| (m.ready, m.unreadable));
        win.set_material_ready(ready);
        win.set_material_unreadable(unreadable);
        win.set_material_busy(s.material_busy);
        win.set_material_can_cancel(s.material_cancel.is_some());
        win.set_material_progress(s.material_progress);
        win.set_material_text(s.material_text.as_str().into());
        win.set_reset_needed(s.reset_needed);
        win.set_reset_confirmed(s.reset_confirmed);

        // Wi-Fi
        let networks = s.survey.as_ref().map(|v| v.networks.as_slice()).unwrap_or_default();
        let nets = networks
            .iter()
            .map(|n| SetupRowData {
                title: n.ssid.as_str().into(),
                detail: if n.locked { "Password needed" } else { "Open network" }.into(),
                state: signal(Some(n.rssi.into())),
                good: n.rssi >= -75,
                usable: true,
            })
            .collect();
        put(win.get_networks(), nets, |m| win.set_networks(m));
        win.set_network_selected(index(s.selected_wifi));

        // Progress and end
        put(win.get_stages(), s.stages.to_vec(), |m| win.set_stages(m));
        put(win.get_stage_names(), STAGES.iter().map(|n| (*n).into()).collect(), |m| win.set_stage_names(m));
        win.set_report(s.report.as_str().into());
        win.set_progress_text(s.progress_text.as_str().into());
        win.set_elapsed(format!("{:.0} s", s.elapsed_s).into());
        win.set_failed(s.failure.is_some());
        win.set_first_reading(s.first_reading as i32);
        win.set_done_text(self.done_text().into());
    }

    fn done_text(&self) -> String {
        let s = &self.setup;
        let cloud = s.connection == Some(Connection::Cloud);
        match s.first_reading {
            FirstReading::Received if self.simulated() => "Simulated readings. No charger is connected.".into(),
            FirstReading::Received => {
                let watts = self.telemetry.last_ports.as_ref().map_or(0.0, |p| p.total_watts);
                format!("{} sent its first reading: {watts:.1} W in total.", s.done_name)
            }
            _ if self.readings_suspended() => {
                "Readings are paused by the night settings, so that the display stays dark. They resume by themselves.".into()
            }
            FirstReading::Waiting if cloud => "Waiting for the first reading. This can take up to a minute.".into(),
            FirstReading::Waiting => "Waiting for the first reading. This usually takes a few seconds.".into(),
            FirstReading::Overdue if cloud => {
                "The charger is in your account, but no reading has arrived. Check that it has power and that its Wi-Fi network has internet. The app keeps trying; nothing has to be set up again.".into()
            }
            FirstReading::Overdue => {
                "The charger has not answered. Close the UGREEN app on your phone and move closer. The app keeps trying; nothing has to be set up again.".into()
            }
        }
    }
}
