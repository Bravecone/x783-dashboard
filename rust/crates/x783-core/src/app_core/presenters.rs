//! Headless presenters for Appearance gallery, Custom Wallpaper Upload, and Pairing/Setup wizard.
//!
//! Exact behavioural port of `desktop/x783_dashboard/app_core/presenters.py`.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use x783_protocol::{APPEARANCE_WRITES_VALIDATED, NO_WALLPAPER, ScreensaverConfig, clock_style_label};

use crate::config::{ChargerProfile, CustomWallpaperEntry, norm_address};

/// Known built-in wallpaper IDs for X783 (without any network download).
pub const X783_BUILTIN_IDS: [&str; 4] = ["FCA4BD", "31F207", "1D451E", "C41073"];

// --------------------------------------------------------------------------- AppearancePresenter
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateAction {
    pub state: String,
    pub button_text: String,
    pub enabled: bool,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GalleryPlan {
    pub every: Vec<String>,
    pub builtin: Vec<String>,
    pub others: Vec<String>,
    pub extra: Vec<String>,
    pub grouped: bool,
    pub ordered: Vec<String>,
    pub selected: Option<String>,
}

#[derive(Debug, Default, Clone)]
pub struct AppearancePresenter {
    pub labels: BTreeMap<String, String>,
    pub aliases: BTreeMap<String, String>,
    pub installing: BTreeMap<String, String>,
    pub library_ids: Vec<String>,
    pub want_candidate: String,
    pub pending_apply: String,
    pub pending_apply_until: f64,
}

impl AppearancePresenter {
    pub fn new(labels: BTreeMap<String, String>, aliases: BTreeMap<String, String>) -> Self {
        Self {
            labels,
            aliases,
            ..Default::default()
        }
    }

    pub fn wallpaper_kind(
        &self,
        wid: Option<&str>,
        catalog_ids: &BTreeSet<String>,
        custom_history: &[CustomWallpaperEntry],
    ) -> &'static str {
        let Some(w) = wid.filter(|s| !s.is_empty() && *s != NO_WALLPAPER) else {
            return "none";
        };
        if X783_BUILTIN_IDS.contains(&w) || catalog_ids.contains(w) {
            return "built-in";
        }
        if self.library_ids.iter().any(|x| x == w) || custom_history.iter().any(|e| e.id == w) {
            return "custom";
        }
        if self.aliases.contains_key(w) {
            return "alternate";
        }
        "unknown"
    }

    pub fn display_name(
        &self,
        wid: Option<&str>,
        official_names: &BTreeMap<String, String>,
    ) -> String {
        let Some(w) = wid.filter(|s| !s.is_empty()) else {
            return String::new();
        };
        if let Some(own) = self.labels.get(w).or_else(|| official_names.get(w))
            && !own.is_empty()
        {
            return own.clone();
        }
        if let Some(target) = self.aliases.get(w) {
            let base = self
                .labels
                .get(target)
                .or_else(|| official_names.get(target))
                .map(String::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(target.as_str());
            return format!("{base} (alternate ID)");
        }
        String::new()
    }

    pub fn friendly_name(
        &self,
        wid: Option<&str>,
        official_names: &BTreeMap<String, String>,
        catalog_ids: &BTreeSet<String>,
        custom_history: &[CustomWallpaperEntry],
    ) -> String {
        let Some(w) = wid.filter(|s| !s.is_empty() && *s != NO_WALLPAPER) else {
            return "No wallpaper".into();
        };
        let name = self.display_name(Some(w), official_names);
        if !name.is_empty() {
            return name;
        }
        match self.wallpaper_kind(Some(w), catalog_ids, custom_history) {
            "custom" | "unknown" | "alternate" => "Custom wallpaper".into(),
            _ => "Wallpaper".into(),
        }
    }

    pub fn note_install_result(
        &mut self,
        wid: &str,
        installed: bool,
        acknowledged: Option<bool>,
        instructed: bool,
    ) {
        if installed {
            self.installing.remove(wid);
        } else if instructed && acknowledged != Some(false) {
            self.installing.insert(wid.to_string(), "pending".into());
        } else if instructed {
            self.installing.insert(wid.to_string(), "failed".into());
        }
    }

    pub fn rename(&mut self, wid: Option<&str>, text: &str) -> String {
        let Some(w) = wid.filter(|s| !s.is_empty()) else {
            return String::new();
        };
        let cleaned: String = text.trim().chars().take(30).collect();
        if cleaned.is_empty() {
            self.labels.remove(w);
        } else {
            self.labels.insert(w.to_string(), cleaned);
        }
        self.labels.get(w).cloned().unwrap_or_default()
    }

    pub fn set_alias(
        &mut self,
        wid: Option<&str>,
        target: &str,
        catalog_ids: &BTreeSet<String>,
    ) -> bool {
        let Some(w) = wid.filter(|s| !s.is_empty()) else {
            return false;
        };
        if catalog_ids.contains(w) {
            return false;
        }
        if target.is_empty() {
            self.aliases.remove(w);
        } else {
            self.aliases.insert(w.to_string(), target.to_string());
        }
        true
    }

    pub fn alias_targets(
        &self,
        wid: &str,
        stored: &[String],
        catalog_order: &BTreeMap<String, usize>,
    ) -> Vec<String> {
        let mut list: Vec<(usize, String)> = stored
            .iter()
            .enumerate()
            .filter(|(_, w)| w.as_str() != wid && !self.aliases.contains_key(w.as_str()))
            .map(|(i, w)| (i, w.clone()))
            .collect();
        list.sort_by_key(|(idx, w)| match catalog_order.get(w) {
            Some(&ord) => (0u8, ord),
            None => (1u8, *idx),
        });
        list.into_iter().map(|(_, w)| w).collect()
    }

    pub fn plan_gallery(
        &mut self,
        stored: &[String],
        catalog_order: &BTreeMap<String, usize>,
        selected: Option<&str>,
        active_wid: Option<&str>,
        has_config: bool,
    ) -> GalleryPlan {
        let stored_v: Vec<String> = if has_config { stored.to_vec() } else { Vec::new() };
        let extra: Vec<String> = if has_config {
            self.library_ids
                .iter()
                .filter(|id| !stored_v.contains(id))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        let mut every = stored_v;
        every.extend(extra.iter().cloned());

        let mut effective = selected.map(str::to_string);
        if !self.want_candidate.is_empty() && every.contains(&self.want_candidate) {
            effective = Some(std::mem::take(&mut self.want_candidate));
        }

        let mut builtin: Vec<String> = every
            .iter()
            .filter(|w| catalog_order.contains_key(w.as_str()))
            .cloned()
            .collect();
        builtin.sort_by_key(|w| catalog_order[w]);
        let others: Vec<String> = every
            .iter()
            .filter(|w| !catalog_order.contains_key(w.as_str()))
            .cloned()
            .collect();
        let grouped = !catalog_order.is_empty() && !others.is_empty();
        let ordered = if !catalog_order.is_empty() {
            let mut o = builtin.clone();
            o.extend(others.iter().cloned());
            o
        } else {
            every.clone()
        };

        let mut final_sel = effective.or_else(|| active_wid.map(str::to_string));
        if let Some(ref fs) = final_sel
            && !ordered.contains(fs)
        {
            final_sel = active_wid
                .filter(|a| ordered.iter().any(|x| x == a))
                .map(str::to_string);
        }
        GalleryPlan {
            every,
            builtin,
            others,
            extra,
            grouped,
            ordered,
            selected: final_sel,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn candidate_state(
        &self,
        wid: Option<&str>,
        cfg: Option<&ScreensaverConfig>,
        is_cloud: bool,
        appearance_supported: Option<&str>,
        locked_appearance: bool,
        writes_validated: Option<bool>,
    ) -> CandidateAction {
        let validated = writes_validated.unwrap_or(APPEARANCE_WRITES_VALIDATED);
        let Some(cfg) = cfg else {
            let note = match appearance_supported {
                Some(why) => format!("Can't apply now: {why}."),
                None => "The charger's wallpapers have not been read yet.".into(),
            };
            return CandidateAction {
                state: "unknown".into(),
                button_text: "Apply".into(),
                enabled: false,
                note,
            };
        };
        let Some(w) = wid.filter(|s| !s.is_empty()) else {
            return CandidateAction {
                state: "none".into(),
                button_text: "Apply".into(),
                enabled: false,
                note: "Select a wallpaper.".into(),
            };
        };
        if w == cfg.wallpaper {
            return CandidateAction {
                state: "active".into(),
                button_text: "Applied".into(),
                enabled: false,
                note: "This wallpaper is showing on the charger now.".into(),
            };
        }
        if cfg.stored.iter().any(|s| s == w) {
            if let Some(why) = appearance_supported {
                return CandidateAction {
                    state: "installed".into(),
                    button_text: "Apply".into(),
                    enabled: false,
                    note: format!("Can't apply now: {why}."),
                };
            }
            if !validated {
                return CandidateAction {
                    state: "installed".into(),
                    button_text: "Apply".into(),
                    enabled: false,
                    note: "Changing the wallpaper is awaiting a supervised test.".into(),
                };
            }
            if locked_appearance || !self.pending_apply.is_empty() {
                return CandidateAction {
                    state: "installed".into(),
                    button_text: "Apply".into(),
                    enabled: false,
                    note: "A wallpaper change is already being applied.".into(),
                };
            }
            return CandidateAction {
                state: "installed".into(),
                button_text: "Apply".into(),
                enabled: true,
                note: "Installed on the charger.".into(),
            };
        }
        if self.library_ids.iter().any(|s| s == w) {
            if !is_cloud {
                return CandidateAction {
                    state: "library".into(),
                    button_text: "Install and apply".into(),
                    enabled: false,
                    note: "Installing from your UGREEN library needs Cloud mode.".into(),
                };
            }
            return match self.installing.get(w).map(String::as_str) {
                Some("pending") => CandidateAction {
                    state: "pending".into(),
                    button_text: "Check status".into(),
                    enabled: true,
                    note: "The charger was asked to install it; its list does not show it yet."
                        .into(),
                },
                Some("failed") => CandidateAction {
                    state: "failed".into(),
                    button_text: "Retry install and apply".into(),
                    enabled: true,
                    note: "The charger did not install it. Nothing is uploaded again.".into(),
                },
                _ => CandidateAction {
                    state: "library".into(),
                    button_text: "Install and apply".into(),
                    enabled: true,
                    note: "In your UGREEN library; not on the charger yet.".into(),
                },
            };
        }
        CandidateAction {
            state: "unavailable".into(),
            button_text: "Apply".into(),
            enabled: false,
            note: "This wallpaper is neither on the charger nor in your library.".into(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn pending_clock_changes(
        &self,
        cfg: Option<&ScreensaverConfig>,
        clock_on: bool,
        time_24h: bool,
        clock_style: u8,
        locked_clock: bool,
        locked_appearance: bool,
        writes_validated: Option<bool>,
    ) -> (Option<bool>, Option<(bool, u8, String)>, String) {
        let validated = writes_validated.unwrap_or(APPEARANCE_WRITES_VALIDATED);
        let Some(cfg) = cfg else {
            return (None, None, String::new());
        };
        let want_clock = if !locked_clock && clock_on != cfg.enabled {
            Some(clock_on)
        } else {
            None
        };
        let want = (time_24h, clock_style, cfg.wallpaper.clone());
        let have = (cfg.time_24h, cfg.clock_style, cfg.wallpaper.clone());
        if want == have || locked_appearance {
            return (want_clock, None, String::new());
        }
        if !validated {
            return (
                want_clock,
                None,
                "Not sent: changing the time format, clock style or wallpaper is awaiting the supervised live test."
                    .into(),
            );
        }
        if clock_style_label(want.1).is_none() {
            return (
                want_clock,
                None,
                "Not sent: the charger reports a clock style this app does not know.".into(),
            );
        }
        (want_clock, Some(want), String::new())
    }

    pub fn schedule_pending_apply(&mut self, wid: &str, now: f64, timeout: f64) {
        self.pending_apply = wid.to_string();
        self.pending_apply_until = now + timeout;
    }

    pub fn poll_pending_apply(
        &mut self,
        cfg: Option<&ScreensaverConfig>,
        now: f64,
    ) -> (&'static str, String) {
        if self.pending_apply.is_empty() {
            return ("none", String::new());
        }
        if now > self.pending_apply_until {
            let wid = std::mem::take(&mut self.pending_apply);
            return ("expired", wid);
        }
        if cfg.is_some_and(|c| c.stored.iter().any(|s| s == &self.pending_apply)) {
            let wid = std::mem::take(&mut self.pending_apply);
            return ("apply", wid);
        }
        ("none", String::new())
    }
}

// --------------------------------------------------------------------------- UploadPresenter
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadPreflightView {
    pub online: Option<bool>,
    pub duplicate_id: String,
    pub charger_ble_address: String,
    pub needs_confirmation: bool,
    pub custom_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadResultView {
    pub wallpaper_id: String,
    pub reused: bool,
    pub registered: bool,
    pub reported: bool,
    pub installed: bool,
    pub list_checked: bool,
    pub instructed: bool,
}

#[derive(Debug, Clone)]
pub struct UploadPresenter {
    pub preflight_only: bool,
    pub existing_id: String,
    pub apply_after: bool,
    pub auto_install: bool,
    pub applied_once: bool,
    pub auto_installed: bool,
}

impl UploadPresenter {
    pub fn new(preflight_only: bool, existing_id: &str, apply_after: bool, auto_install: bool) -> Self {
        Self {
            preflight_only,
            existing_id: existing_id.to_ascii_uppercase(),
            apply_after,
            auto_install,
            applied_once: false,
            auto_installed: false,
        }
    }

    pub fn signed_in_line(email: &str, persisted: bool, renewable: bool) -> String {
        let who = if email.is_empty() {
            "your UGREEN account"
        } else {
            email
        };
        let kept = if persisted && renewable {
            "kept encrypted, renewed automatically"
        } else if persisted {
            "kept encrypted"
        } else {
            "this session only"
        };
        format!("{who} ({kept})")
    }

    pub fn resolve_duplicate_id(
        pre: Option<&UploadPreflightView>,
        prepared_md5: Option<&str>,
        custom_history: &[CustomWallpaperEntry],
    ) -> String {
        let Some(pre) = pre else {
            return String::new();
        };
        if !pre.duplicate_id.is_empty() {
            return pre.duplicate_id.clone();
        }
        let Some(md5) = prepared_md5.filter(|s| !s.is_empty()) else {
            return String::new();
        };
        custom_history
            .iter()
            .rev()
            .find(|e| e.md5 == md5 && pre.custom_ids.contains(&e.id))
            .map(|e| e.id.clone())
            .unwrap_or_default()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_blocked(
        &self,
        pre: Option<&UploadPreflightView>,
        has_prepared: bool,
        active_address: &str,
        busy: bool,
        has_job: bool,
        confirm_identity: bool,
        confirm_replace: bool,
    ) -> String {
        if !self.existing_id.is_empty() {
            return String::new();
        }
        if self.preflight_only || !has_prepared {
            return "This is a read-only check; nothing can be uploaded from here.".into();
        }
        let Some(pre) = pre else {
            return "Sign in first: the charger and your custom wallpaper are checked before anything is sent.".into();
        };
        if has_job || busy {
            return String::new();
        }
        if pre.online == Some(false) {
            return "The charger is offline in UGREEN Cloud, so it cannot download the picture. Check again later.".into();
        }
        if !pre.duplicate_id.is_empty() {
            return format!(
                "This exact picture is already in your UGREEN library ({}); nothing to upload: use the existing wallpaper.",
                pre.duplicate_id
            );
        }
        if norm_address(active_address) != norm_address(&pre.charger_ble_address) {
            return "The dashboard's active charger changed after the check. Press Check again."
                .into();
        }
        if pre.needs_confirmation && !confirm_identity {
            return "Confirm that this is the charger you want to change.".into();
        }
        if !pre.custom_ids.is_empty() && !confirm_replace {
            return "Confirm that the current custom wallpaper will be replaced.".into();
        }
        String::new()
    }

    pub fn record_history(
        history: &[CustomWallpaperEntry],
        result: &UploadResultView,
        prepared_size: u64,
        prepared_md5: &str,
        now: f64,
        max_history: usize,
    ) -> Option<Vec<CustomWallpaperEntry>> {
        if result.wallpaper_id.is_empty() || result.reused {
            return None;
        }
        let state = if result.installed {
            "installed"
        } else if result.reported {
            "reported"
        } else {
            "registered"
        };
        let mut updated: Vec<CustomWallpaperEntry> = history
            .iter()
            .filter(|e| e.id != result.wallpaper_id)
            .cloned()
            .collect();
        updated.push(CustomWallpaperEntry {
            id: result.wallpaper_id.clone(),
            uploaded: now,
            size: prepared_size,
            md5: prepared_md5.to_string(),
            state: state.to_string(),
        });
        if updated.len() > max_history {
            updated = updated.split_off(updated.len() - max_history);
        }
        Some(updated)
    }

    pub fn consume_auto_action(&mut self, result: &UploadResultView) -> &'static str {
        if !self.apply_after {
            return "";
        }
        if result.installed && !self.applied_once {
            self.applied_once = true;
            return "apply";
        }
        if !self.existing_id.is_empty()
            && self.auto_install
            && result.reused
            && result.registered
            && !result.installed
            && result.list_checked
            && !result.instructed
            && !self.auto_installed
        {
            self.auto_installed = true;
            return "resend";
        }
        ""
    }
}

// --------------------------------------------------------------------------- PairingPresenter
pub const PAIRING_PAGES: [&str; 9] = [
    "Sign in",
    "Your account",
    "Find",
    "Your charger",
    "Setup data",
    "Wi-Fi",
    "Confirm",
    "Setting up",
    "Done",
];
pub const PAGE_SIGN_IN: usize = 0;
pub const PAGE_ACCOUNT: usize = 1;
pub const PAGE_FIND: usize = 2;
pub const PAGE_REGISTERED: usize = 3;
pub const PAGE_PREPARE: usize = 4;
pub const PAGE_WIFI: usize = 5;
pub const PAGE_CONFIRM: usize = 6;
pub const PAGE_RUN: usize = 7;
pub const PAGE_DONE: usize = 8;

pub const PAIRING_STAGES: [&str; 3] = [
    "Find your charger",
    "Connect it if necessary",
    "Start monitoring",
];

pub const PAIRING_STEPS: &[(&str, &[&str])] = &[
    ("Check your UGREEN sign-in", &["CHECKING"]),
    ("Connect to UGREEN Cloud", &["GATEWAY"]),
    (
        "Connect to the charger",
        &["SELECTED", "CONNECTED", "AUTHENTICATED", "USER_ID_CONFIRMED", "IDENTIFIED"],
    ),
    ("Register with your account", &["BLE_BIND_PENDING", "BLE_BOUND"]),
    (
        "Connect the charger to Wi-Fi",
        &["WIFI_SCANNED", "WIFI_CONFIGURING", "WIFI_CONNECTED", "PROOF_RECEIVED"],
    ),
    (
        "Finish registration",
        &["WIFI_BIND_PENDING", "WIFI_BOUND", "LICENSE_PENDING", "LICENSE_INSTALLED"],
    ),
    (
        "Check the charger is online",
        &["RECONCILING", "WAITING_TELEMETRY", "COMPLETE"],
    ),
    ("Start monitoring", &["MONITORING"]),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepState {
    Pending,
    Active,
    Done,
    Failed,
}

const AUTH_CODES: &[&str] = &[
    "auth_failed",
    "session_expired",
    "sign_in_required",
    "reauthentication_required",
    "wrong_account",
];

pub struct PairingPresenter;

impl PairingPresenter {
    pub fn stage_of(page: usize) -> usize {
        match page {
            PAGE_SIGN_IN | PAGE_ACCOUNT | PAGE_FIND | PAGE_REGISTERED => 0,
            PAGE_PREPARE | PAGE_WIFI | PAGE_CONFIRM | PAGE_RUN => 1,
            _ => 2,
        }
    }

    pub fn back_target(page: usize, has_account_chargers: bool) -> Option<usize> {
        match page {
            PAGE_SIGN_IN | PAGE_RUN | PAGE_DONE => None,
            PAGE_ACCOUNT => Some(PAGE_SIGN_IN),
            PAGE_FIND => Some(if has_account_chargers {
                PAGE_ACCOUNT
            } else {
                PAGE_SIGN_IN
            }),
            PAGE_REGISTERED | PAGE_PREPARE | PAGE_WIFI => Some(PAGE_FIND),
            PAGE_CONFIRM => Some(PAGE_WIFI),
            _ => Some(PAGE_SIGN_IN),
        }
    }

    pub fn is_close_blocked(busy_task: &str) -> bool {
        busy_task == "provision"
    }

    pub fn classify_failure(
        code: &str,
        recoverable: bool,
        cloud_verifiable: bool,
    ) -> &'static str {
        if cloud_verifiable {
            return "written";
        }
        if !recoverable {
            return "uncertain";
        }
        if AUTH_CODES.contains(&code) {
            "auth"
        } else {
            "before_write"
        }
    }

    pub fn default_charger_name(profiles: &[ChargerProfile]) -> String {
        let taken: BTreeSet<&str> = profiles.iter().map(|p| p.name.as_str()).collect();
        if !taken.contains("X783") {
            return "X783".into();
        }
        let mut n = 2usize;
        loop {
            let cand = format!("X783 ({n})");
            if !taken.contains(cand.as_str()) {
                return cand;
            }
            n += 1;
        }
    }

    pub fn step_of(state_name: &str) -> Option<usize> {
        PAIRING_STEPS
            .iter()
            .position(|(_, states)| states.contains(&state_name))
    }

    pub fn advance_steps(step_states: &mut [StepState], state_name: &str) -> Option<usize> {
        let step = Self::step_of(state_name)?;
        for s in step_states.iter_mut().take(step) {
            *s = StepState::Done;
        }
        if let Some(cur) = step_states.get_mut(step) {
            *cur = if state_name == "COMPLETE" {
                StepState::Done
            } else {
                StepState::Active
            };
        }
        Some(step)
    }
}
