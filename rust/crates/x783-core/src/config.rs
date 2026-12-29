//! Persistent user settings (`settings.json` v1/v2) with total A10 validation, reversible v1->v2
//! migration, secret-key identity filtering, atomic `fsync` writes, and dev/prod isolation.
//!
//! Exact compatibility with `desktop/x783_dashboard/config.py`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};

use jiff::Timestamp;
use jiff::tz::TimeZone;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use x783_protocol::advert::norm_address as proto_norm_address;
use x783_protocol::{BRIGHTNESS_APP_LEVELS, valid_wallpaper_id};

use crate::brightness::{
    Override, OwnLevel, ScheduleEntrySetting, default_schedule_entries, entries_to_settings, parse_entries,
    parse_time,
};
use crate::history::Acquisition;
use crate::night::{
    self, BLE_STAY_DARK, DEFAULT_DIM_LEVEL, DEFAULT_END, DEFAULT_SAMPLE_MIN, DEFAULT_START, DisplayState, MODE_OFF,
    SAMPLE_INTERVALS_MIN,
};
use crate::transport::TransportKind;

pub const APP_DIR_NAME: &str = "UGREEN X783 Dashboard";
pub const CONFIG_VERSION: u32 = 2;
pub const EXAMPLE_ADDRESS: &str = "AA:BB:CC:DD:EE:FF";
pub const CUSTOM_HISTORY: usize = 20;

const VALID_TRANSPORTS: &[&str] = &["bluetooth", "cloud"];
const VALID_REGIONS: &[&str] = &["europe", "america", "asia", "china"];

static DEVELOPMENT: AtomicBool = AtomicBool::new(false);
static LOCAL_OVERRIDE: LazyLock<Mutex<Option<PathBuf>>> = LazyLock::new(|| Mutex::new(None));

static SECRET_KEY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)pass|token|secret|session|cookie|auth|oauth|\bsid\b|signature|iot_?id|unique_?code|device_?code|user_?id|e_?mail|url|key",
    )
    .unwrap()
});

pub fn set_development(on: bool) {
    DEVELOPMENT.store(on, Ordering::SeqCst);
}

pub fn set_local_override(path: Option<PathBuf>) {
    *LOCAL_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()) = path;
}

pub fn config_dir() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join(APP_DIR_NAME)
}

pub fn dev_config_dir() -> PathBuf {
    config_dir().join("dev")
}

pub fn shared_local_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join(APP_DIR_NAME)
}

pub fn local_dir() -> PathBuf {
    if let Some(ref p) = *LOCAL_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()) {
        return p.clone();
    }
    if DEVELOPMENT.load(Ordering::SeqCst) {
        shared_local_dir().join("dev")
    } else {
        shared_local_dir()
    }
}

pub fn log_dir() -> PathBuf {
    local_dir().join("logs")
}

pub fn default_csv_dir() -> String {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join("Documents")
        .join("UGREEN X783 Telemetry")
        .to_string_lossy()
        .into_owned()
}

pub fn norm_address(address: &str) -> String {
    proto_norm_address(address)
}

pub fn valid_address(address: &str) -> bool {
    let norm = norm_address(address);
    let parts: Vec<&str> = norm.split(':').collect();
    parts.len() == 6
        && parts
            .iter()
            .all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CustomWallpaperEntry {
    pub id: String,
    pub uploaded: f64,
    pub size: u64,
    pub md5: String,
    pub state: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClockLastSetting {
    pub at: f64,
    pub status: String,
    pub reason: String,
    pub transport: String,
    pub detail: String,
    pub offset: Option<i32>,
    pub sent: String,
}

fn is_false(v: &bool) -> bool {
    !v
}

fn default_dim_level() -> u8 {
    DEFAULT_DIM_LEVEL
}

fn is_default_dim_level(v: &u8) -> bool {
    *v == DEFAULT_DIM_LEVEL
}

/// Per-charger profile fields (stored inside `Settings::profiles` and mirrored at top level).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProfileData {
    pub address: String,
    pub brightness_schedule_enabled: bool,
    pub brightness_schedule: Vec<ScheduleEntrySetting>,
    pub brightness_timezone: String,
    pub brightness_override: Option<Override>,
    pub night_mode: String,
    pub night_start: String,
    pub night_end: String,
    pub night_backup: Option<Value>,
    pub night_hold: Option<Value>,
    pub night_ble_policy: String,
    pub night_sample_min: u16,
    /// Dim the clock at night. Not known to Python and to versions before r5.5.0, which drop the three fields
    /// when they save: then nothing is dimmed. Written only once dimming has been used.
    #[serde(default, skip_serializing_if = "is_false")]
    pub night_dim_enabled: bool,
    #[serde(default = "default_dim_level", skip_serializing_if = "is_default_dim_level")]
    pub night_dim_level: u8,
    /// [`OwnLevel`] with the address of its charger.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub night_brightness_backup: Option<Value>,
    pub clock_sync_enabled: bool,
    pub clock_sync_last: f64,
    pub clock_sync_attempt: f64,
    pub clock_sync_attempt_result: String,
    pub clock_last: Option<ClockLastSetting>,
    pub wallpaper_labels: BTreeMap<String, String>,
    pub wallpaper_aliases: BTreeMap<String, String>,
    pub custom_wallpapers: Vec<CustomWallpaperEntry>,
}

impl Default for ProfileData {
    fn default() -> Self {
        Self {
            address: String::new(),
            brightness_schedule_enabled: false,
            brightness_schedule: entries_to_settings(&default_schedule_entries()),
            brightness_timezone: String::new(),
            brightness_override: None,
            night_mode: MODE_OFF.to_string(),
            night_start: DEFAULT_START.to_string(),
            night_end: DEFAULT_END.to_string(),
            night_backup: None,
            night_hold: None,
            night_ble_policy: BLE_STAY_DARK.to_string(),
            night_sample_min: DEFAULT_SAMPLE_MIN,
            night_dim_enabled: false,
            night_dim_level: DEFAULT_DIM_LEVEL,
            night_brightness_backup: None,
            clock_sync_enabled: false,
            clock_sync_last: 0.0,
            clock_sync_attempt: 0.0,
            clock_sync_attempt_result: String::new(),
            clock_last: None,
            wallpaper_labels: BTreeMap::new(),
            wallpaper_aliases: BTreeMap::new(),
            custom_wallpapers: Vec::new(),
        }
    }
}

/// One saved charger entry in `settings.json`'s `profiles` array.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChargerProfile {
    pub id: String,
    pub name: String,
    pub identity: Option<BTreeMap<String, Value>>,
    pub csv_tag: String,
    #[serde(flatten)]
    pub data: ProfileData,
}

/// Complete `settings.json` v2 structure (exact JSON field compatibility with Python `Settings`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    pub config_version: u32,
    pub poll_interval: f64,
    pub discovery_timeout: f64,
    pub auto_connect: bool,
    pub auto_reconnect: bool,
    pub minimize_to_tray: bool,
    pub start_minimized: bool,
    pub csv_enabled: bool,
    pub csv_dir: String,
    pub graph_window_s: i64,
    pub mode_control_enabled: bool,
    pub cloud_mode_control_enabled: bool,
    pub window_geometry: String,
    pub port_details_geometry: String,
    pub autostart_enabled: bool,
    pub connect_delay_s: f64,
    pub close_to_tray: bool,
    pub wallpaper_previews: bool,
    pub cloud_features: bool,
    pub transport: String,
    pub cloud_region: String,
    pub cloud_poll_interval: f64,
    #[serde(flatten)]
    pub active_data: ProfileData,
    pub profiles: Vec<ChargerProfile>,
    pub active_profile: String,
    pub charger_selection_removed: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            config_version: CONFIG_VERSION,
            poll_interval: 2.0,
            discovery_timeout: 120.0,
            auto_connect: true,
            auto_reconnect: true,
            minimize_to_tray: true,
            start_minimized: false,
            csv_enabled: false,
            csv_dir: default_csv_dir(),
            graph_window_s: 300,
            mode_control_enabled: false,
            cloud_mode_control_enabled: false,
            window_geometry: String::new(),
            port_details_geometry: String::new(),
            autostart_enabled: false,
            connect_delay_s: 0.0,
            close_to_tray: true,
            wallpaper_previews: false,
            cloud_features: false,
            transport: "bluetooth".to_string(),
            cloud_region: "america".to_string(),
            cloud_poll_interval: 10.0,
            active_data: ProfileData::default(),
            profiles: Vec::new(),
            active_profile: String::new(),
            charger_selection_removed: false,
        }
    }
}

impl Settings {
    pub fn active(&self) -> Option<&ChargerProfile> {
        self.profile(&self.active_profile)
    }

    pub fn profile(&self, profile_id: &str) -> Option<&ChargerProfile> {
        if profile_id.is_empty() {
            return None;
        }
        self.profiles.iter().find(|p| p.id == profile_id)
    }

    pub fn store_active(&mut self) {
        if let Some(p) = self
            .profiles
            .iter_mut()
            .find(|p| p.id == self.active_profile)
        {
            p.data = self.active_data.clone();
        }
    }

    pub fn select(&mut self, profile_id: &str) -> Result<&ChargerProfile, String> {
        if !self.profiles.iter().any(|p| p.id == profile_id) {
            return Err(format!("unknown profile {profile_id}"));
        }
        self.store_active();
        self.active_profile = profile_id.to_string();
        self.charger_selection_removed = false;
        let data = self
            .profiles
            .iter()
            .find(|p| p.id == profile_id)
            .unwrap()
            .data
            .clone();
        self.active_data = data;
        Ok(self.active().unwrap())
    }

    pub fn new_profile(
        &self,
        address: &str,
        name: &str,
        identity: Option<BTreeMap<String, Value>>,
    ) -> ChargerProfile {
        let taken: BTreeSet<String> = self.profiles.iter().map(|p| p.id.clone()).collect();
        let pid = new_id(&taken);
        let clean_name = name.trim();
        let final_name = if clean_name.is_empty() {
            default_profile_name(&self.profiles)
        } else {
            clean_name.to_string()
        };
        let data = ProfileData {
            address: norm_address(address),
            ..Default::default()
        };
        ChargerProfile {
            id: pid.clone(),
            name: final_name,
            identity: identity.and_then(|m| clean_identity(&Value::Object(m.into_iter().collect()))),
            csv_tag: pid,
            data,
        }
    }

    pub fn add_profile(&mut self, profile: ChargerProfile, activate: bool) -> String {
        let pid = profile.id.clone();
        self.profiles.push(profile);
        if activate {
            let _ = self.select(&pid);
        }
        pid
    }

    pub fn remove_profile(&mut self, profile_id: &str) -> Result<(), &'static str> {
        if profile_id == self.active_profile {
            return Err("switch to another charger before removing the active one");
        }
        self.profiles.retain(|p| p.id != profile_id);
        Ok(())
    }

    /// Return the active transport's effective polling interval (`cloud_poll_interval` when
    /// Cloud is active, `poll_interval` when Bluetooth is active), matching Python `_poll_s()`.
    pub fn effective_poll_interval(&self) -> f64 {
        if self.transport == "cloud" {
            self.cloud_poll_interval
        } else {
            self.poll_interval
        }
    }

    /// How the active transport acquires readings.
    pub fn acquisition(&self) -> Acquisition {
        Acquisition {
            transport: TransportKind::from_setting(&self.transport),
            poll_s: self.effective_poll_interval(),
        }
    }

    pub fn validated(&mut self) {
        self.config_version = CONFIG_VERSION;
        self.poll_interval = clamp_finite(self.poll_interval, 2.0, 0.5, 60.0);
        self.discovery_timeout = clamp_finite(self.discovery_timeout, 120.0, 10.0, 600.0);
        if !matches!(self.graph_window_s, 60 | 300 | 900 | 3600) {
            self.graph_window_s = 300;
        }
        if self.csv_dir.is_empty() {
            self.csv_dir = default_csv_dir();
        }
        self.connect_delay_s = clamp_finite(self.connect_delay_s, 0.0, 0.0, 120.0);
        if !VALID_TRANSPORTS.contains(&self.transport.as_str()) {
            self.transport = "bluetooth".to_string();
        }
        if !VALID_REGIONS.contains(&self.cloud_region.as_str()) {
            self.cloud_region = "america".to_string();
        }
        self.cloud_poll_interval = clamp_finite(self.cloud_poll_interval, 10.0, 10.0, 120.0);
        validate_profile_data(&mut self.active_data);

        let mut taken = BTreeSet::new();
        let mut clean_profiles = Vec::new();
        for mut p in std::mem::take(&mut self.profiles) {
            if !valid_address(&p.data.address) {
                continue;
            }
            validate_profile_data(&mut p.data);
            if p.id.is_empty() || taken.contains(&p.id) {
                p.id = new_id(&taken);
            }
            taken.insert(p.id.clone());
            p.name = if p.name.is_empty() {
                "X783".to_string()
            } else {
                truncate_chars(&p.name, 40)
            };
            p.csv_tag = truncate_chars(&p.csv_tag, 16);
            p.identity = p
                .identity
                .take()
                .and_then(|m| clean_identity(&Value::Object(m.into_iter().collect())));
            clean_profiles.push(p);
        }
        self.profiles = clean_profiles;

        if self.active().is_none() {
            self.active_profile.clear();
            if let Some(first_id) = self.profiles.first().map(|p| p.id.clone())
                && !self.charger_selection_removed
            {
                let _ = self.select(&first_id);
            }
        }
        if self.active_profile.is_empty() {
            self.active_data.address.clear();
        }
    }
}

fn clamp_finite(v: f64, default: f64, lo: f64, hi: f64) -> f64 {
    if v.is_finite() { v.clamp(lo, hi) } else { default }
}

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn new_id(existing: &BTreeSet<String>) -> String {
    loop {
        let u = uuid::Uuid::new_v4();
        let b = u.as_bytes();
        let id = format!("{:02x}{:02x}{:02x}", b[0], b[1], b[2]);
        if !existing.contains(&id) {
            return id;
        }
    }
}

fn default_profile_name(profiles: &[ChargerProfile]) -> String {
    let names: BTreeSet<&str> = profiles.iter().map(|p| p.name.as_str()).collect();
    if !names.contains("X783") {
        return "X783".to_string();
    }
    let mut n = 2usize;
    loop {
        let cand = format!("X783 ({n})");
        if !names.contains(cand.as_str()) {
            return cand;
        }
        n += 1;
    }
}

/// Filter BLE identity dictionary to flat scalars only, stripping any secret-like keys.
pub fn clean_identity(val: &Value) -> Option<BTreeMap<String, Value>> {
    let obj = val.as_object()?;
    let mut out = BTreeMap::new();
    for (k, v) in obj {
        if SECRET_KEY_RE.is_match(k) {
            continue;
        }
        let scalar_ok = matches!(
            v,
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)
        );
        if !scalar_ok {
            continue;
        }
        let s_len = match v {
            Value::String(s) => s.chars().count(),
            Value::Null => 4,
            Value::Bool(b) => if *b { 4 } else { 5 },
            Value::Number(n) => n.to_string().len(),
            _ => 999,
        };
        if s_len <= 80 {
            out.insert(truncate_chars(k, 40), v.clone());
        }
    }
    Some(out)
}

fn validate_profile_data(d: &mut ProfileData) {
    d.address = if valid_address(&d.address) {
        norm_address(&d.address)
    } else {
        String::new()
    };
    let sched_vals: Vec<Value> = d
        .brightness_schedule
        .iter()
        .map(|e| serde_json::json!({ "time": e.time, "level": e.level }))
        .collect();
    d.brightness_schedule = entries_to_settings(&parse_entries(&sched_vals));
    d.brightness_timezone = d.brightness_timezone.trim().to_string();
    if let Some(ref ov) = d.brightness_override {
        let valid_until = ov.until.is_none_or(f64::is_finite);
        if !valid_until || !ov.set_at.is_finite() {
            d.brightness_override = None;
        }
    }
    if night::mode_label(&d.night_mode).is_none() {
        d.night_mode = MODE_OFF.to_string();
    }
    if parse_time(&d.night_start).is_none() {
        d.night_start = DEFAULT_START.to_string();
    }
    if parse_time(&d.night_end).is_none() {
        d.night_end = DEFAULT_END.to_string();
    }
    if let Some(ref nb) = d.night_backup
        && DisplayState::from_json(nb).is_none()
    {
        d.night_backup = None;
    }
    if let Some(ref nh) = d.night_hold {
        let ok = nh
            .as_object()
            .and_then(|m| m.get("until"))
            .and_then(Value::as_f64)
            .is_some_and(f64::is_finite);
        if !ok {
            d.night_hold = None;
        }
    }
    if night::ble_policy_label(&d.night_ble_policy).is_none() {
        d.night_ble_policy = BLE_STAY_DARK.to_string();
    }
    if !SAMPLE_INTERVALS_MIN.contains(&d.night_sample_min) {
        d.night_sample_min = DEFAULT_SAMPLE_MIN;
    }
    if !BRIGHTNESS_APP_LEVELS.contains(&d.night_dim_level) {
        d.night_dim_level = DEFAULT_DIM_LEVEL;
    }
    d.night_brightness_backup = d.night_brightness_backup.take().filter(|v| OwnLevel::from_json(v).is_some());
    d.clock_sync_last = clamp_finite(d.clock_sync_last, 0.0, 0.0, 1e12);
    d.clock_sync_attempt = clamp_finite(d.clock_sync_attempt, 0.0, 0.0, 1e12);
    d.clock_sync_attempt_result = truncate_chars(&d.clock_sync_attempt_result, 20);
    if let Some(ref mut cl) = d.clock_last {
        if !cl.at.is_finite() || !matches!(cl.status.as_str(), "accepted" | "failed" | "unknown") {
            d.clock_last = None;
        } else {
            cl.status = truncate_chars(&cl.status, 12);
            cl.reason = truncate_chars(&cl.reason, 24);
            cl.transport = truncate_chars(&cl.transport, 10);
            cl.detail = truncate_chars(&cl.detail, 120);
            cl.sent = truncate_chars(&cl.sent, 8);
        }
    }
    d.wallpaper_labels = std::mem::take(&mut d.wallpaper_labels)
        .into_iter()
        .filter_map(|(k, v)| {
            let trimmed = truncate_chars(v.trim(), 30);
            (valid_wallpaper_id(&k) && !trimmed.is_empty()).then_some((k, trimmed))
        })
        .collect();
    let raw_aliases: BTreeMap<String, String> = std::mem::take(&mut d.wallpaper_aliases)
        .into_iter()
        .filter(|(k, v)| valid_wallpaper_id(k) && valid_wallpaper_id(v) && k != v)
        .collect();
    d.wallpaper_aliases = raw_aliases
        .iter()
        .filter(|(_, v)| !raw_aliases.contains_key(*v))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    let mut clean_hist: Vec<CustomWallpaperEntry> = std::mem::take(&mut d.custom_wallpapers)
        .into_iter()
        .filter(|e| valid_wallpaper_id(&e.id) && e.uploaded.is_finite())
        .map(|mut e| {
            e.md5 = truncate_chars(&e.md5, 32);
            e.state = truncate_chars(&e.state, 20);
            e
        })
        .collect();
    if clean_hist.len() > CUSTOM_HISTORY {
        clean_hist = clean_hist.split_off(clean_hist.len() - CUSTOM_HISTORY);
    }
    d.custom_wallpapers = clean_hist;
}

// ----------------------------------------------------------------------------- Total JSON parsing (A10)
fn val_float(obj: &Map<String, Value>, key: &str, default: f64, lo: f64, hi: f64) -> f64 {
    match obj.get(key) {
        Some(Value::Number(n)) => n
            .as_f64()
            .map_or(default, |x| clamp_finite(x, default, lo, hi)),
        Some(Value::String(s)) => s
            .trim()
            .parse::<f64>()
            .map_or(default, |x| clamp_finite(x, default, lo, hi)),
        _ => default,
    }
}

fn val_bool_loose(obj: &Map<String, Value>, key: &str, default: bool) -> bool {
    match obj.get(key) {
        None => default,
        Some(Value::Bool(b)) => *b,
        Some(Value::Null) => false,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn val_bool_strict(obj: &Map<String, Value>, key: &str) -> bool {
    matches!(obj.get(key), Some(Value::Bool(true)))
}

fn val_str(obj: &Map<String, Value>, key: &str, default: &str) -> String {
    obj.get(key)
        .and_then(Value::as_str)
        .map_or_else(|| default.to_string(), str::to_string)
}

fn parse_profile_data(obj: &Map<String, Value>, base: &ProfileData) -> ProfileData {
    let mut d = base.clone();
    if let Some(v) = obj.get("address").and_then(Value::as_str) {
        d.address = v.to_string();
    }
    d.brightness_schedule_enabled =
        val_bool_loose(obj, "brightness_schedule_enabled", base.brightness_schedule_enabled);
    if let Some(Value::Array(arr)) = obj.get("brightness_schedule") {
        d.brightness_schedule = entries_to_settings(&parse_entries(arr));
    }
    if obj.contains_key("brightness_timezone") {
        d.brightness_timezone = val_str(obj, "brightness_timezone", "");
    }
    if let Some(v) = obj.get("brightness_override") {
        d.brightness_override = Override::from_json(v);
    }
    if obj.contains_key("night_mode") {
        d.night_mode = val_str(obj, "night_mode", MODE_OFF);
    }
    if obj.contains_key("night_start") {
        d.night_start = val_str(obj, "night_start", DEFAULT_START);
    }
    if obj.contains_key("night_end") {
        d.night_end = val_str(obj, "night_end", DEFAULT_END);
    }
    if let Some(v) = obj.get("night_backup") {
        d.night_backup = DisplayState::from_json(v).map(|_| v.clone());
    }
    if let Some(v) = obj.get("night_hold") {
        d.night_hold = if v
            .as_object()
            .and_then(|m| m.get("until"))
            .and_then(Value::as_f64)
            .is_some_and(f64::is_finite)
        {
            Some(v.clone())
        } else {
            None
        };
    }
    if obj.contains_key("night_ble_policy") {
        d.night_ble_policy = val_str(obj, "night_ble_policy", BLE_STAY_DARK);
    }
    if let Some(v) = obj.get("night_sample_min") {
        let parsed = match v {
            Value::Number(n) => n.as_i64(),
            Value::String(s) => s.trim().parse::<i64>().ok(),
            _ => None,
        };
        d.night_sample_min = parsed
            .and_then(|n| u16::try_from(n).ok())
            .filter(|n| SAMPLE_INTERVALS_MIN.contains(n))
            .unwrap_or(DEFAULT_SAMPLE_MIN);
    }
    // Strict: only a real `true` may start automatic changes of the brightness
    if obj.contains_key("night_dim_enabled") {
        d.night_dim_enabled = val_bool_strict(obj, "night_dim_enabled");
    }
    if let Some(v) = obj.get("night_dim_level") {
        d.night_dim_level = v.as_u64().and_then(|n| u8::try_from(n).ok()).unwrap_or(DEFAULT_DIM_LEVEL);
    }
    if let Some(v) = obj.get("night_brightness_backup") {
        d.night_brightness_backup = Some(v.clone());
    }
    d.clock_sync_enabled = val_bool_loose(obj, "clock_sync_enabled", base.clock_sync_enabled);
    d.clock_sync_last = val_float(obj, "clock_sync_last", base.clock_sync_last, 0.0, 1e12);
    d.clock_sync_attempt = val_float(obj, "clock_sync_attempt", base.clock_sync_attempt, 0.0, 1e12);
    if obj.contains_key("clock_sync_attempt_result") {
        d.clock_sync_attempt_result = val_str(obj, "clock_sync_attempt_result", "");
    }
    if let Some(Value::Object(cl)) = obj.get("clock_last") {
        let at = cl.get("at").and_then(Value::as_f64);
        let status = cl.get("status").and_then(Value::as_str);
        if let (Some(at_val), Some(st_val)) = (at, status)
            && at_val.is_finite()
            && matches!(st_val, "accepted" | "failed" | "unknown")
        {
            let offset = cl
                .get("offset")
                .and_then(Value::as_f64)
                .filter(|x| x.is_finite())
                .map(|x| x as i32);
            d.clock_last = Some(ClockLastSetting {
                at: at_val,
                status: st_val.to_string(),
                reason: val_str(cl, "reason", ""),
                transport: val_str(cl, "transport", ""),
                detail: val_str(cl, "detail", ""),
                offset,
                sent: val_str(cl, "sent", ""),
            });
        } else {
            d.clock_last = None;
        }
    }
    if let Some(Value::Object(m)) = obj.get("wallpaper_labels") {
        d.wallpaper_labels = m
            .iter()
            .map(|(k, v)| (k.clone(), value_to_display_str(v)))
            .collect();
    }
    if let Some(Value::Object(m)) = obj.get("wallpaper_aliases") {
        d.wallpaper_aliases = m
            .iter()
            .map(|(k, v)| (k.clone(), value_to_display_str(v)))
            .collect();
    }
    if let Some(Value::Array(arr)) = obj.get("custom_wallpapers") {
        let mut hist = Vec::new();
        for item in arr {
            let Some(m) = item.as_object() else { continue };
            let id = val_str(m, "id", "");
            if !valid_wallpaper_id(&id) {
                continue;
            }
            let uploaded = m.get("uploaded").and_then(Value::as_f64).unwrap_or(0.0);
            let size = m.get("size").and_then(Value::as_u64).unwrap_or(0);
            hist.push(CustomWallpaperEntry {
                id,
                uploaded,
                size,
                md5: val_str(m, "md5", ""),
                state: val_str(m, "state", ""),
            });
        }
        d.custom_wallpapers = hist;
    }
    validate_profile_data(&mut d);
    d
}

fn value_to_display_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn parse_settings_object(obj: &Map<String, Value>) -> Settings {
    let csv_dir = val_str(obj, "csv_dir", "");
    let base_data = ProfileData::default();
    let mut s = Settings {
        poll_interval: val_float(obj, "poll_interval", 2.0, 0.5, 60.0),
        discovery_timeout: val_float(obj, "discovery_timeout", 120.0, 10.0, 600.0),
        auto_connect: val_bool_loose(obj, "auto_connect", true),
        auto_reconnect: val_bool_loose(obj, "auto_reconnect", true),
        minimize_to_tray: val_bool_loose(obj, "minimize_to_tray", true),
        start_minimized: val_bool_loose(obj, "start_minimized", false),
        csv_enabled: val_bool_loose(obj, "csv_enabled", false),
        csv_dir: if csv_dir.is_empty() {
            default_csv_dir()
        } else {
            csv_dir
        },
        graph_window_s: obj
            .get("graph_window_s")
            .and_then(|v| match v {
                Value::Number(n) => n.as_i64(),
                _ => None,
            })
            .filter(|g| matches!(g, 60 | 300 | 900 | 3600))
            .unwrap_or(300),
        mode_control_enabled: val_bool_strict(obj, "mode_control_enabled"),
        cloud_mode_control_enabled: val_bool_strict(obj, "cloud_mode_control_enabled"),
        window_geometry: val_str(obj, "window_geometry", ""),
        port_details_geometry: val_str(obj, "port_details_geometry", ""),
        autostart_enabled: val_bool_loose(obj, "autostart_enabled", false),
        connect_delay_s: val_float(obj, "connect_delay_s", 0.0, 0.0, 120.0),
        close_to_tray: val_bool_loose(obj, "close_to_tray", true),
        wallpaper_previews: val_bool_strict(obj, "wallpaper_previews"),
        cloud_features: val_bool_strict(obj, "cloud_features"),
        transport: val_str(obj, "transport", "bluetooth"),
        cloud_region: val_str(obj, "cloud_region", "america"),
        cloud_poll_interval: val_float(obj, "cloud_poll_interval", 10.0, 10.0, 120.0),
        active_data: parse_profile_data(obj, &base_data),
        active_profile: val_str(obj, "active_profile", ""),
        charger_selection_removed: val_bool_strict(obj, "charger_selection_removed"),
        ..Default::default()
    };

    let mut taken = BTreeSet::new();
    if let Some(Value::Array(arr)) = obj.get("profiles") {
        for item in arr {
            let Some(m) = item.as_object() else { continue };
            let addr = val_str(m, "address", "");
            if !valid_address(&addr) {
                continue;
            }
            let data = parse_profile_data(m, &base_data);
            let mut pid = val_str(m, "id", "");
            if pid.is_empty() || taken.contains(&pid) {
                pid = new_id(&taken);
            }
            taken.insert(pid.clone());
            let name = {
                let raw = val_str(m, "name", "X783");
                if raw.is_empty() { "X783".to_string() } else { truncate_chars(&raw, 40) }
            };
            let csv_tag = if m.contains_key("csv_tag") {
                truncate_chars(&val_str(m, "csv_tag", ""), 16)
            } else {
                truncate_chars(&pid, 16)
            };
            let identity = m.get("identity").and_then(clean_identity);
            s.profiles.push(ChargerProfile {
                id: pid,
                name,
                identity,
                csv_tag,
                data,
            });
        }
    }

    if let Some(act) = s.active().cloned() {
        s.active_data = act.data;
    }
    s.validated();
    s
}

pub fn settings_path(directory: &Path) -> PathBuf {
    directory.join("settings.json")
}

fn backup_file(path: &Path, label: &str) -> Option<PathBuf> {
    let dt = TimeZone::system().to_datetime(Timestamp::now());
    let stamp = format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second()
    );
    let dest = path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!("settings.{label}-{stamp}.json"));
    fs::copy(path, &dest).ok().map(|_| dest)
}

fn migrate_v1(mut data: Map<String, Value>, path: &Path) -> Map<String, Value> {
    backup_file(path, "v1-backup");
    data.entry("brightness_schedule_enabled")
        .or_insert(Value::Bool(true));
    data.entry("brightness_timezone")
        .or_insert(Value::String(String::new()));
    data.entry("night_mode")
        .or_insert(Value::String("clock".into()));
    data.entry("night_start")
        .or_insert(Value::String("22:30".into()));
    data.entry("night_end")
        .or_insert(Value::String("06:30".into()));
    data.entry("address").or_insert(Value::String(String::new()));

    let mut profiles = Vec::new();
    let addr = val_str(&data, "address", "");
    if valid_address(&addr) {
        let pid = new_id(&BTreeSet::new());
        let mut prof = Map::new();
        for key in [
            "address",
            "brightness_schedule_enabled",
            "brightness_schedule",
            "brightness_timezone",
            "brightness_override",
            "night_mode",
            "night_start",
            "night_end",
            "night_backup",
            "night_hold",
            "night_ble_policy",
            "night_sample_min",
            "clock_sync_enabled",
            "clock_sync_last",
            "clock_sync_attempt",
            "clock_sync_attempt_result",
            "clock_last",
            "wallpaper_labels",
            "wallpaper_aliases",
            "custom_wallpapers",
        ] {
            if let Some(v) = data.get(key) {
                prof.insert(key.to_string(), v.clone());
            }
        }
        prof.insert("id".into(), Value::String(pid.clone()));
        prof.insert("name".into(), Value::String("X783".into()));
        prof.insert("identity".into(), Value::Null);
        prof.insert("csv_tag".into(), Value::String(String::new()));
        profiles.push(Value::Object(prof));
        data.insert("active_profile".into(), Value::String(pid));
    }
    data.insert("profiles".into(), Value::Array(profiles));
    data.insert("config_version".into(), Value::Number(CONFIG_VERSION.into()));
    data
}

/// Load `settings.json` from `directory`, migrating v1 -> v2 with backup and surviving any hostile JSON.
pub fn load(directory: &Path) -> Settings {
    load_checked(directory).0
}

/// What became of the settings file at the start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadState {
    /// Read, or there is none yet.
    Fine,
    /// Damaged. A copy was kept, and the factory settings are used.
    Reset,
    /// Could not be read or could not be copied. The file must not be overwritten: it may be all that is left.
    Untouched,
}

/// A copy of damaged settings lies in the folder, from this start or an earlier one.
pub fn unreadable_copy_exists(directory: &Path) -> bool {
    fs::read_dir(directory).is_ok_and(|d| {
        d.flatten().any(|f| f.file_name().to_string_lossy().starts_with("settings.unreadable-"))
    })
}

/// [`load`], and whether the settings in the file were used.
pub fn load_checked(directory: &Path) -> (Settings, LoadState) {
    let path = settings_path(directory);
    // A backup or a virus scanner holds a file only for a moment
    let mut read = fs::read(&path);
    for _ in 0..8 {
        match &read {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                std::thread::sleep(std::time::Duration::from_millis(150));
                read = fs::read(&path);
            }
            _ => break,
        }
    }
    let mut state = LoadState::Fine;
    let raw = match read {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(map)) => Some(map),
            _ => {
                state = if backup_file(&path, "unreadable").is_some() { LoadState::Reset } else { LoadState::Untouched };
                None
            }
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(_) => {
            state = LoadState::Untouched;
            None
        }
    };

    let Some(mut map) = raw else {
        let mut s = Settings::default();
        s.validated();
        return (s, state);
    };

    let mut migrated = false;
    let version = map.get("config_version").and_then(Value::as_i64);
    match version {
        None => {
            map = migrate_v1(map, &path);
            migrated = true;
        }
        Some(v) if v < 2 => {
            map = migrate_v1(map, &path);
            migrated = true;
        }
        Some(v) if v > i64::from(CONFIG_VERSION) => {
            backup_file(&path, &format!("v{v}-backup"));
        }
        _ => {}
    }

    let s = parse_settings_object(&map);
    if migrated {
        let _ = save(&s, directory);
    }
    (s, state)
}

/// Atomically save a validated copy of `settings` (`fsync` + rename). Does not mutate caller's `s`.
pub fn save(s: &Settings, directory: &Path) -> io::Result<()> {
    let mut clean = s.clone();
    clean.store_active();
    clean.validated();
    let json = serde_json::to_string_pretty(&clean)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    fs::create_dir_all(directory)?;
    let path = settings_path(directory);
    let tmp = directory.join("settings.json.tmp");
    {
        let mut fh = File::create(&tmp)?;
        fh.write_all(json.as_bytes())?;
        fh.flush()?;
        fh.sync_all()?;
    }
    fs::rename(&tmp, &path)?;
    Ok(())
}

/// Read-only lookup of the active charger address (never migrates, never writes).
pub fn saved_address(directory: &Path) -> String {
    let Ok(text) = fs::read_to_string(settings_path(directory)) else {
        return String::new();
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) else {
        return String::new();
    };
    let active_id = map.get("active_profile").and_then(Value::as_str).unwrap_or("");
    let active_addr = map
        .get("profiles")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .find(|p| p.get("id").and_then(Value::as_str) == Some(active_id))
        })
        .and_then(|p| p.get("address"))
        .and_then(Value::as_str);
    let addr = active_addr
        .or_else(|| map.get("address").and_then(Value::as_str))
        .unwrap_or("");
    if valid_address(addr) {
        norm_address(addr)
    } else {
        String::new()
    }
}
